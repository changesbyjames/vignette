//! `video` and `audio`: an asset decoded by FFmpeg on its own thread, paced by its timestamps,
//! presenting pictures and pushing sound. `loop` plays it again from the start at its end;
//! `restartOnShow` restarts it whenever it is shown again; `media:restart` restarts it now.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ffmpeg_next as ffmpeg;
use serde::Deserialize;
use vignette_target::BoxFuture;
use vignette_target::stream::{ShowEvent, Source};

use crate::plugin::{PluginError, SourceContext, SourceHandle, SourcePlugin, Updated, props};
use crate::video::{CpuFrame, VideoFrame};

/// Sound is pushed this far ahead of its picture, for the mixer's prebuffer and block.
const AUDIO_LEAD: Duration = Duration::from_millis(70);

#[derive(Deserialize, PartialEq, Clone)]
#[serde(rename_all = "camelCase")]
struct MediaProps {
    src: String,
    #[serde(default)]
    r#loop: bool,
    #[serde(default)]
    restart_on_show: bool,
}

/// The plugin for `video` (`with_video`) or `audio`.
pub(crate) struct MediaPlugin {
    pub(crate) kind: &'static str,
    pub(crate) with_video: bool,
}

enum Control {
    Restart,
    Stop,
}

struct MediaHandle {
    props: MediaProps,
    control: Sender<Control>,
    player: Option<JoinHandle<()>>,
    shown: Option<bool>,
}

impl SourcePlugin for MediaPlugin {
    fn kind(&self) -> &str {
        self.kind
    }

    fn create(
        &self,
        source: Source,
        context: SourceContext,
    ) -> BoxFuture<'_, Result<Box<dyn SourceHandle>, PluginError>> {
        let with_video = self.with_video;
        Box::pin(async move {
            let props: MediaProps = props(&source)?;
            let path = context.resolve_asset(&props.src)?;
            let (control, player) = start(path, props.r#loop, with_video, context)?;
            Ok(Box::new(MediaHandle { props, control, player: Some(player), shown: None }) as Box<dyn SourceHandle>)
        })
    }
}

fn start(
    path: PathBuf,
    looping: bool,
    with_video: bool,
    context: SourceContext,
) -> Result<(Sender<Control>, JoinHandle<()>), PluginError> {
    ffmpeg::init().map_err(|error| PluginError::new(error.to_string()))?;
    // Open on this side, so a file FFmpeg cannot read fails the source.
    let input =
        ffmpeg::format::input(&path).map_err(|error| PluginError::new(format!("{}: {error}", path.display())))?;
    let (control, receiver) = std::sync::mpsc::channel();
    let player = std::thread::Builder::new()
        .name(format!("vignette-media-{}", context.id()))
        .spawn(move || {
            if let Err(error) = play(input, looping, with_video, &context, &receiver) {
                tracing::warn!("source '{}': {}: {error}", context.id(), path.display());
            }
        })
        .map_err(|error| PluginError::new(error.to_string()))?;
    Ok((control, player))
}

impl SourceHandle for MediaHandle {
    fn update(&mut self, source: Source) -> BoxFuture<'_, Result<Updated, PluginError>> {
        Box::pin(async move {
            let props: MediaProps = props(&source)?;
            // Only `restartOnShow` can change in place; another file or looping re-creates.
            if props.src != self.props.src || props.r#loop != self.props.r#loop {
                return Ok(Updated::Recreate);
            }
            self.props = props;
            Ok(Updated::Applied)
        })
    }

    fn event(&mut self, event: &ShowEvent) {
        if event.kind.as_str() == "media:restart" {
            let _ = self.control.send(Control::Restart);
        }
    }

    fn shown(&mut self, shown: bool) {
        if shown && self.shown == Some(false) && self.props.restart_on_show {
            let _ = self.control.send(Control::Restart);
        }
        self.shown = Some(shown);
    }

    fn dispose(mut self: Box<Self>) -> BoxFuture<'static, ()> {
        let _ = self.control.send(Control::Stop);
        let player = self.player.take();
        Box::pin(async move {
            if let Some(player) = player {
                let _ = tokio::task::spawn_blocking(move || player.join()).await;
            }
        })
    }
}

struct VideoDecoding {
    index: usize,
    decoder: ffmpeg::decoder::Video,
    scaler: Option<ffmpeg::software::scaling::Context>,
    time_base: f64,
}

struct AudioDecoding {
    index: usize,
    decoder: ffmpeg::decoder::Audio,
    time_base: f64,
}

/// A decoded frame waiting for its time.
enum Pending {
    Picture(ffmpeg::frame::Video),
    Sound(Vec<f32>, usize, u32),
}

/// How far ahead of the wall clock each stream is decoded, so a file that interleaves its streams
/// in long chunks still delivers sound on time.
const READ_AHEAD: Duration = Duration::from_millis(400);
/// At most this many pictures wait decoded.
const MAX_PICTURES: usize = 90;

/// Plays `input` until stopped: decodes ahead into a queue ordered by due time (each frame's
/// timestamp on the wall clock from the start, sound a little early), delivers each when due, and
/// at the end loops or holds the last picture.
#[allow(clippy::too_many_lines)]
fn play(
    mut input: ffmpeg::format::context::Input,
    looping: bool,
    with_video: bool,
    context: &SourceContext,
    control: &Receiver<Control>,
) -> Result<(), ffmpeg::Error> {
    let mut video = if with_video {
        match input.streams().best(ffmpeg::media::Type::Video) {
            Some(stream) => {
                let decoder =
                    ffmpeg::codec::context::Context::from_parameters(stream.parameters())?.decoder().video()?;
                Some(VideoDecoding {
                    index: stream.index(),
                    decoder,
                    scaler: None,
                    time_base: f64::from(stream.time_base()),
                })
            }
            None => None,
        }
    } else {
        None
    };
    let mut audio = match input.streams().best(ffmpeg::media::Type::Audio) {
        Some(stream) => {
            let decoder = ffmpeg::codec::context::Context::from_parameters(stream.parameters())?.decoder().audio()?;
            Some(AudioDecoding { index: stream.index(), decoder, time_base: f64::from(stream.time_base()) })
        }
        None => None,
    };

    let mut start = Instant::now();
    let mut origin: Option<f64> = None;
    let mut queue: VecDeque<(Instant, Pending)> = VecDeque::new();
    let mut ended = false;
    // The due time of the newest queued picture and sound.
    let mut latest_picture: Option<Instant> = None;
    let mut latest_sound: Option<Instant> = None;
    let mut decoded_video = ffmpeg::frame::Video::empty();
    let mut decoded_audio = ffmpeg::frame::Audio::empty();
    let mut interrupt: Option<Control> = None;
    loop {
        let command = interrupt.take().or_else(|| match control.try_recv() {
            Ok(command) => Some(command),
            Err(TryRecvError::Disconnected) => Some(Control::Stop),
            Err(TryRecvError::Empty) => None,
        });
        match command {
            Some(Control::Stop) => return Ok(()),
            Some(Control::Restart) => {
                restart(&mut input, video.as_mut(), audio.as_mut(), context);
                (start, origin, ended, latest_picture, latest_sound) = (Instant::now(), None, false, None, None);
                queue.clear();
                continue;
            }
            None => {}
        }

        // Decode until each stream is far enough ahead.
        let horizon = Instant::now() + READ_AHEAD;
        let pictures = queue.iter().filter(|(_, pending)| matches!(pending, Pending::Picture(_))).count();
        let behind = |latest: Option<Instant>, present: bool| present && latest.is_none_or(|latest| latest < horizon);
        if !ended
            && (behind(latest_picture, video.is_some()) || behind(latest_sound, audio.is_some()))
            && pictures < MAX_PICTURES
        {
            let next = input.packets().next();
            let Some((stream, packet)) = next else {
                ended = true;
                continue;
            };
            let index = stream.index();
            if let Some(video) = video.as_mut().filter(|video| video.index == index) {
                if video.decoder.send_packet(&packet).is_ok() {
                    while video.decoder.receive_frame(&mut decoded_video).is_ok() {
                        let time =
                            decoded_video.timestamp().or(decoded_video.pts()).unwrap_or(0) as f64 * video.time_base;
                        let origin = *origin.get_or_insert(time);
                        let due = start + Duration::from_secs_f64((time - origin).max(0.0));
                        latest_picture = Some(latest_picture.map_or(due, |latest| latest.max(due)));
                        enqueue(&mut queue, due, Pending::Picture(decoded_video.clone()));
                    }
                }
            } else if let Some(audio) = audio.as_mut().filter(|audio| audio.index == index)
                && audio.decoder.send_packet(&packet).is_ok()
            {
                while audio.decoder.receive_frame(&mut decoded_audio).is_ok() {
                    let time = decoded_audio.timestamp().or(decoded_audio.pts()).unwrap_or(0) as f64 * audio.time_base;
                    let origin = *origin.get_or_insert(time);
                    let due = start + Duration::from_secs_f64((time - origin).max(0.0));
                    latest_sound = Some(latest_sound.map_or(due, |latest| latest.max(due)));
                    if let Some((samples, channels, rate)) = to_f32(&decoded_audio) {
                        enqueue(
                            &mut queue,
                            due.checked_sub(AUDIO_LEAD).unwrap_or(due),
                            Pending::Sound(samples, channels, rate),
                        );
                    }
                }
            }
            continue;
        }

        let Some((due, pending)) = queue.pop_front() else {
            if !ended {
                continue;
            }
            if looping {
                // Seamless: keep what the mixer has buffered and carry on from the end.
                rewind(&mut input, video.as_mut(), audio.as_mut());
                (start, origin, ended, latest_picture, latest_sound) = (Instant::now(), None, false, None, None);
                continue;
            }
            // The end: hold the last picture until restarted or stopped.
            interrupt = Some(control.recv().unwrap_or(Control::Stop));
            continue;
        };
        interrupt = wait_until(due, control);
        if interrupt.is_some() {
            continue;
        }
        match pending {
            Pending::Picture(picture) => {
                if let Some(video) = video.as_mut()
                    && let Some(frame) = to_rgba(video, &picture)
                {
                    context.video().present(VideoFrame::Cpu(frame));
                }
            }
            Pending::Sound(samples, channels, rate) => context.audio().push_interleaved(&samples, channels, rate),
        }
    }
}

/// Inserts in due order, after anything due at the same time.
fn enqueue(queue: &mut VecDeque<(Instant, Pending)>, due: Instant, pending: Pending) {
    let index = queue.partition_point(|(queued, _)| *queued <= due);
    queue.insert(index, (due, pending));
}

/// Seeks to the start and drops what is buffered.
fn restart(
    input: &mut ffmpeg::format::context::Input,
    video: Option<&mut VideoDecoding>,
    audio: Option<&mut AudioDecoding>,
    context: &SourceContext,
) {
    rewind(input, video, audio);
    context.audio().clear();
}

/// Seeks to the start.
fn rewind(
    input: &mut ffmpeg::format::context::Input,
    video: Option<&mut VideoDecoding>,
    audio: Option<&mut AudioDecoding>,
) {
    let _ = input.seek(0, ..);
    if let Some(video) = video {
        video.decoder.flush();
    }
    if let Some(audio) = audio {
        audio.decoder.flush();
    }
}

/// Sleeps until `due`, unless told to stop or restart meanwhile.
fn wait_until(due: Instant, control: &Receiver<Control>) -> Option<Control> {
    loop {
        let left = due.checked_duration_since(Instant::now())?;
        match control.recv_timeout(left) {
            Ok(command) => return Some(command),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Some(Control::Stop),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

fn to_rgba(video: &mut VideoDecoding, decoded: &ffmpeg::frame::Video) -> Option<CpuFrame> {
    let (width, height) = (decoded.width(), decoded.height());
    if width == 0 || height == 0 {
        return None;
    }
    let stale = video.scaler.as_ref().is_none_or(|scaler| {
        scaler.input().width != width || scaler.input().height != height || scaler.input().format != decoded.format()
    });
    if stale {
        video.scaler = ffmpeg::software::scaling::Context::get(
            decoded.format(),
            width,
            height,
            ffmpeg::format::Pixel::RGBA,
            width,
            height,
            ffmpeg::software::scaling::Flags::BILINEAR,
        )
        .ok();
    }
    let scaler = video.scaler.as_mut()?;
    let mut rgba = ffmpeg::frame::Video::empty();
    scaler.run(decoded, &mut rgba).ok()?;
    let stride = rgba.stride(0);
    let row = width as usize * 4;
    let data = rgba.data(0);
    let mut pixels = Vec::with_capacity(row * height as usize);
    for line in 0..height as usize {
        pixels.extend_from_slice(&data[line * stride..line * stride + row]);
    }
    let mut frame = CpuFrame::rgba(width, height, pixels);
    // Video is opaque.
    frame.premultiplied = true;
    Some(frame)
}

/// A decoded audio frame as interleaved `f32` samples, its channel count and its rate. The rate is
/// converted when pushed.
fn to_f32(decoded: &ffmpeg::frame::Audio) -> Option<(Vec<f32>, usize, u32)> {
    use ffmpeg::format::Sample;

    let channels = usize::from(decoded.channels());
    let frames = decoded.samples();
    if channels == 0 || frames == 0 {
        return None;
    }
    let format = decoded.format();
    let planar = format.is_planar();
    let mut out = vec![0.0f32; frames * channels];
    let read = |plane: usize, index: usize| -> f32 {
        let bytes = decoded.data(plane);
        match format {
            Sample::U8(_) => (f32::from(bytes[index]) - 128.0) / 128.0,
            Sample::I16(_) => f32::from(i16::from_le_bytes([bytes[index * 2], bytes[index * 2 + 1]])) / 32768.0,
            Sample::I32(_) => {
                let raw = [bytes[index * 4], bytes[index * 4 + 1], bytes[index * 4 + 2], bytes[index * 4 + 3]];
                i32::from_le_bytes(raw) as f32 / 2_147_483_648.0
            }
            Sample::I64(_) => {
                let mut raw = [0u8; 8];
                raw.copy_from_slice(&bytes[index * 8..index * 8 + 8]);
                (i64::from_le_bytes(raw) as f64 / 9_223_372_036_854_775_808.0) as f32
            }
            Sample::F32(_) => {
                f32::from_le_bytes([bytes[index * 4], bytes[index * 4 + 1], bytes[index * 4 + 2], bytes[index * 4 + 3]])
            }
            Sample::F64(_) => {
                let mut raw = [0u8; 8];
                raw.copy_from_slice(&bytes[index * 8..index * 8 + 8]);
                f64::from_le_bytes(raw) as f32
            }
            Sample::None => 0.0,
        }
    };
    if matches!(format, Sample::None) {
        return None;
    }
    for frame in 0..frames {
        for channel in 0..channels {
            out[frame * channels + channel] =
                if planar { read(channel, frame) } else { read(0, frame * channels + channel) };
        }
    }
    Some((out, channels, decoded.rate()))
}
