//! A player for anything FFmpeg opens, for plugins: a file (looping, restarting) or a live URL
//! (reconnecting), decoded on its own thread and paced by its timestamps, presenting pictures to a
//! source's video output and pushing sound to its audio output.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ffmpeg_next as ffmpeg;

use crate::plugin::{PluginError, SourceContext};
use crate::video::{CpuFrame, VideoFrame, YuvFrame, YuvMatrix};

/// Sound is pushed this far ahead of its picture, for the mixer's prebuffer and block.
const AUDIO_LEAD: Duration = Duration::from_millis(70);
/// How long a live input waits before reconnecting.
const RECONNECT_DELAY: Duration = Duration::from_secs(1);

enum Control {
    Restart,
    Stop,
}

/// How a file plays.
#[derive(Debug, Clone, Copy, Default)]
pub struct FileOptions {
    /// Play it again from the start at its end; otherwise hold the last picture.
    pub looping: bool,
    /// Present its picture; otherwise only its sound plays.
    pub video: bool,
}

/// A playing file or live input. Dropping it stops playback.
#[derive(Debug)]
pub struct Player {
    control: Sender<Control>,
    stopping: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Player {
    /// Plays a file. It is opened here, so a file FFmpeg cannot read fails at once.
    pub fn file(path: &Path, options: FileOptions, context: &SourceContext) -> Result<Self, PluginError> {
        ffmpeg::init().map_err(|error| PluginError::new(error.to_string()))?;
        let input =
            ffmpeg::format::input(&path).map_err(|error| PluginError::new(format!("{}: {error}", path.display())))?;
        let label = path.display().to_string();
        Self::spawn(context, move |context, control, _| {
            if let Err(error) = play(input, options.looping, options.video, true, context, control) {
                tracing::warn!("source '{}': {label}: {error}", context.id());
            }
        })
    }

    /// Plays a live input, such as `rtmp://…`, connecting (and reconnecting whenever it ends or
    /// fails) until stopped.
    pub fn live(url: &str, video: bool, context: &SourceContext) -> Result<Self, PluginError> {
        ffmpeg::init().map_err(|error| PluginError::new(error.to_string()))?;
        ffmpeg::format::network::init();
        let url = url.to_owned();
        Self::spawn(context, move |context, control, stopping| {
            loop {
                let mut options = ffmpeg::Dictionary::new();
                options.set("fflags", "nobuffer");
                options.set("probesize", "500000");
                options.set("analyzeduration", "1000000");
                if url.starts_with("rtmp") {
                    options.set("rtmp_live", "live");
                }
                // The control channel cannot wake a thread inside FFmpeg's open, probe or read.
                let stop = Arc::clone(&stopping);
                let interrupted = move || stop.load(Ordering::Relaxed);
                match ffmpeg::format::input_with_interrupt_and_dictionary(&url, interrupted, options) {
                    Ok(input) => match play(input, false, video, false, context, control) {
                        Ok(Played::Stopped) => return,
                        Ok(Played::Ended) => {}
                        Err(error) => tracing::debug!("source '{}': {url}: {error}", context.id()),
                    },
                    Err(error) => tracing::debug!("source '{}': {url}: {error}", context.id()),
                }
                match control.recv_timeout(RECONNECT_DELAY) {
                    Ok(Control::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                    Ok(Control::Restart) | Err(RecvTimeoutError::Timeout) => {}
                }
            }
        })
    }

    fn spawn(
        context: &SourceContext,
        body: impl FnOnce(&SourceContext, &Receiver<Control>, Arc<AtomicBool>) + Send + 'static,
    ) -> Result<Self, PluginError> {
        let (control, receiver) = std::sync::mpsc::channel();
        let stopping = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&stopping);
        let context = context.clone();
        let thread = std::thread::Builder::new()
            .name(format!("vignette-media-{}", context.id()))
            .spawn(move || body(&context, &receiver, stop))
            .map_err(|error| PluginError::new(error.to_string()))?;
        Ok(Self { control, stopping, thread: Some(thread) })
    }

    /// Plays from the start again, dropping the sound already queued.
    pub fn restart(&self) {
        let _ = self.control.send(Control::Restart);
    }

    fn request_stop(&self) {
        self.stopping.store(true, Ordering::Relaxed);
        let _ = self.control.send(Control::Stop);
    }

    /// Stops playback and waits for the player's thread to end.
    pub async fn stop(mut self) {
        self.request_stop();
        if let Some(thread) = self.thread.take() {
            let _ = tokio::task::spawn_blocking(move || thread.join()).await;
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.request_stop();
    }
}

/// How a play ended.
enum Played {
    Stopped,
    Ended,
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
/// at the end loops, holds the last picture (`hold`), or returns.
#[allow(clippy::too_many_lines)]
fn play(
    mut input: ffmpeg::format::context::Input,
    looping: bool,
    with_video: bool,
    hold: bool,
    context: &SourceContext,
    control: &Receiver<Control>,
) -> Result<Played, ffmpeg::Error> {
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

    // For example, a sound-only placement of a camera with no audio track. With no decoder
    // the queue can never fill and the loop would spin without reading a packet. Live inputs
    // retry after the usual delay, so a publisher can come back with the missing track.
    if video.is_none() && audio.is_none() {
        return Err(ffmpeg::Error::StreamNotFound);
    }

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
            Some(Control::Stop) => return Ok(Played::Stopped),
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
            if !hold {
                return Ok(Played::Ended);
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
                    && let Some(frame) = to_frame(video, &picture)
                {
                    context.video().present(frame);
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

/// A decoded picture as the compositor takes it: 4:2:0 as its own planes (converted on the GPU,
/// through the stream's matrix), anything else converted to RGBA here.
fn to_frame(video: &mut VideoDecoding, decoded: &ffmpeg::frame::Video) -> Option<VideoFrame> {
    use ffmpeg::format::Pixel;
    match decoded.format() {
        Pixel::YUV420P | Pixel::YUVJ420P => to_yuv(decoded).map(VideoFrame::Yuv),
        _ => to_rgba(video, decoded).map(VideoFrame::Cpu),
    }
}

/// The stream's matrix: as tagged, else BT.709, as Chromium (the DOM target) assumes for untagged
/// video of any size (measured: an untagged 360p VP9 shows the same colours as a BT.709 one).
fn matrix(decoded: &ffmpeg::frame::Video) -> YuvMatrix {
    use ffmpeg::color::Space;
    match decoded.color_space() {
        Space::BT470BG | Space::SMPTE170M | Space::FCC => YuvMatrix::Bt601,
        _ => YuvMatrix::Bt709,
    }
}

fn to_yuv(decoded: &ffmpeg::frame::Video) -> Option<YuvFrame> {
    let (width, height) = (decoded.width(), decoded.height());
    if width == 0 || height == 0 {
        return None;
    }
    let rows = [height, height.div_ceil(2), height.div_ceil(2)];
    let mut planes: [Vec<u8>; 3] = Default::default();
    let mut strides = [0u32; 3];
    for plane in 0..3 {
        let stride = decoded.stride(plane);
        let bytes = stride * rows[plane] as usize;
        planes[plane] = decoded.data(plane).get(..bytes)?.to_vec();
        strides[plane] = u32::try_from(stride).ok()?;
    }
    let full_range =
        decoded.format() == ffmpeg::format::Pixel::YUVJ420P || decoded.color_range() == ffmpeg::color::Range::JPEG;
    Some(YuvFrame { width, height, planes, strides, matrix: matrix(decoded), full_range })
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
        if let Some(scaler) = video.scaler.as_mut() {
            use_stream_colors(scaler, matrix(decoded), decoded.color_range() == ffmpeg::color::Range::JPEG);
        }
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

/// Converts through the stream's matrix and range: swscale otherwise assumes BT.601, which shifts
/// the colours of HD video.
#[allow(unsafe_code)]
fn use_stream_colors(scaler: &mut ffmpeg::software::scaling::Context, matrix: YuvMatrix, full_range: bool) {
    use ffmpeg::ffi;
    let colorspace = match matrix {
        YuvMatrix::Bt709 => ffi::SWS_CS_ITU709,
        YuvMatrix::Bt601 => ffi::SWS_CS_ITU601,
    };
    // SAFETY: the context is live and owned here; the coefficient tables are FFmpeg's statics.
    unsafe {
        let coefficients = ffi::sws_getCoefficients(colorspace);
        let output = ffi::sws_getCoefficients(ffi::SWS_CS_DEFAULT);
        ffi::sws_setColorspaceDetails(
            scaler.as_mut_ptr(),
            coefficients,
            i32::from(full_range),
            output,
            1,
            0,
            1 << 16,
            1 << 16,
        );
    }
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
