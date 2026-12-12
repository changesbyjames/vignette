//! A player for anything FFmpeg opens, for plugins: a file (looping, restarting) or a live URL
//! (reconnecting), decoded on its own thread and paced by its timestamps, presenting pictures to a
//! source's video output and pushing sound to its audio output.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, sync_channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ffmpeg_next as ffmpeg;

use crate::plugin::{PluginError, SourceContext};
use crate::video::{CpuFrame, VideoFrame, VideoOutput, YuvMatrix};

mod decode;

/// File sound is pushed this far ahead of its picture, for the mixer's prebuffer and block.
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
            if let Err(error) =
                play(input, options.video, Playback::File { looping: options.looping }, context, control)
            {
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
                let finished = Arc::new(AtomicBool::new(false));
                let done = Arc::clone(&finished);
                let interrupted = move || stop.load(Ordering::Relaxed) || done.load(Ordering::Relaxed);
                match ffmpeg::format::input_with_interrupt_and_dictionary(&url, interrupted, options) {
                    Ok(input) => match play(input, video, Playback::Live { finished }, context, control) {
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
    decoder: decode::Decoder,
    decoded: ffmpeg::frame::Video,
    scaler: Option<ffmpeg::software::scaling::Context>,
    time_base: f64,
    frame_seconds: f64,
}

struct AudioDecoding {
    index: usize,
    decoder: ffmpeg::decoder::Audio,
    decoded: ffmpeg::frame::Audio,
    time_base: f64,
}

impl VideoDecoding {
    fn receive(&mut self, queue: &mut PresentationQueue, context: &SourceContext) {
        while self.decoder.receive_frame(&mut self.decoded).is_ok() {
            let time = self.decoded.timestamp().or(self.decoded.pts()).unwrap_or(0) as f64 * self.time_base;
            let duration = self.decoded.packet().duration as f64 * self.time_base;
            let duration = if duration > 0.0 { duration } else { self.frame_seconds };
            // Video::clone copies all pixels. Transfer the decoder's reference instead.
            let picture = std::mem::replace(&mut self.decoded, ffmpeg::frame::Video::empty());
            queue.push(time, duration, Pending::Picture(picture), context);
        }
    }
}

impl AudioDecoding {
    fn receive(&mut self, queue: &mut PresentationQueue, context: &SourceContext) {
        while self.decoder.receive_frame(&mut self.decoded).is_ok() {
            let time = self.decoded.timestamp().or(self.decoded.pts()).unwrap_or(0) as f64 * self.time_base;
            let Some((mut samples, channels, rate)) = to_f32(&self.decoded) else { continue };
            if rate == 0 {
                continue;
            }
            // Some containers describe a partial final AAC frame. The decoded buffer
            // includes padding. Only trust sample-accurate durations, so a coarse
            // millisecond time base cannot shave samples off every block.
            let ticks = self.decoded.packet().duration;
            if !queue.live && ticks > 0 && self.time_base * f64::from(rate) <= 1.0 {
                let frames = (ticks as f64 * self.time_base * f64::from(rate)).round() as usize;
                if frames > 0 && frames < self.decoded.samples() {
                    samples.truncate(frames * channels);
                }
            }
            let duration = (samples.len() / channels) as f64 / f64::from(rate);
            queue.push(time, duration, Pending::Sound(samples, channels, rate), context);
        }
    }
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

/// Leave a little time for jitter and for the mixer to start. A live reader must never
/// wait for another packet instead of presenting a frame that is already due.
const LIVE_DELAY: Duration = Duration::from_millis(100);
/// Keep at most a few decoded surfaces per camera, even when a track disappears. Also
/// bound the queue when there is only sound, or a camera has yet to send a keyframe.
const LIVE_PICTURES: usize = 6;
const LIVE_PENDING: usize = 32;
/// The first mixer pull with two blocks buffered comes one to two blocks after
/// the first push. Aim for the middle at the mixer's 48 kHz.
const LIVE_AUDIO_LEAD: Duration = Duration::from_millis(32);

enum Playback {
    File { looping: bool },
    Live { finished: Arc<AtomicBool> },
}

enum Packets {
    File { input: ffmpeg::format::context::Input, looping: bool },
    Live(Receiver<ffmpeg::Packet>),
}

impl Packets {
    fn next(&mut self, deadline: Option<Instant>) -> Result<ffmpeg::Packet, RecvTimeoutError> {
        match self {
            Self::File { input, .. } => {
                input.packets().next().map(|(_, packet)| packet).ok_or(RecvTimeoutError::Disconnected)
            }
            Self::Live(packets) => match deadline {
                Some(due) => packets.recv_timeout(due.saturating_duration_since(Instant::now())),
                None => packets.recv().map_err(|_| RecvTimeoutError::Disconnected),
            },
        }
    }
}

/// Open the decoders before starting a reader. In particular, a sound-only placement of
/// a video-only camera has no stream to play, and needs no reader.
fn play(
    mut input: ffmpeg::format::context::Input,
    with_video: bool,
    playback: Playback,
    context: &SourceContext,
    control: &Receiver<Control>,
) -> Result<Played, ffmpeg::Error> {
    let video = if with_video {
        match input.streams().best(ffmpeg::media::Type::Video) {
            Some(stream) => {
                let decoder = decode::Decoder::open(stream.parameters())?;
                let rate = f64::from(stream.avg_frame_rate());
                Some(VideoDecoding {
                    index: stream.index(),
                    decoder,
                    decoded: ffmpeg::frame::Video::empty(),
                    scaler: None,
                    time_base: f64::from(stream.time_base()),
                    frame_seconds: if rate.is_finite() && rate > 0.0 { rate.recip() } else { 1.0 / 30.0 },
                })
            }
            None => None,
        }
    } else {
        None
    };
    let audio = match input.streams().best(ffmpeg::media::Type::Audio) {
        Some(stream) => {
            let decoder = ffmpeg::codec::context::Context::from_parameters(stream.parameters())?.decoder().audio()?;
            Some(AudioDecoding {
                index: stream.index(),
                decoder,
                decoded: ffmpeg::frame::Audio::empty(),
                time_base: f64::from(stream.time_base()),
            })
        }
        None => None,
    };

    // For example, a sound-only placement of a camera with no audio track. With no decoder
    // the queue can never fill and the loop would spin without reading a packet. Live inputs
    // retry after the usual delay, so a publisher can come back with the missing track.
    if video.is_none() && audio.is_none() {
        return Err(ffmpeg::Error::StreamNotFound);
    }

    let finished = match playback {
        Playback::File { looping } => return present(Packets::File { input, looping }, video, audio, context, control),
        Playback::Live { finished } => finished,
    };
    // av_read_frame can block indefinitely. Let the presentation clock keep running through
    // a quiet connection. Bound the compressed packets too. Dropping the receiver unblocks
    // send, and the interrupt callback unblocks a read before the reader is joined.
    std::thread::scope(|scope| {
        let (tx, rx) = sync_channel(8);
        std::thread::Builder::new()
            .name(format!("vignette-reader-{}", context.id()))
            .spawn_scoped(scope, move || {
                for (_, packet) in input.packets() {
                    if tx.send(packet).is_err() {
                        break;
                    }
                }
            })
            .map_err(|_| ffmpeg::Error::External)?;
        let result = present(Packets::Live(rx), video, audio, context, control);
        finished.store(true, Ordering::Relaxed);
        result
    })
}

/// Deliver decoded frames in timestamp order. Only seekable files need to read far enough
/// to find sound interleaved in long chunks. A live input cannot outrun the wall clock.
#[allow(clippy::too_many_lines)]
fn present(
    mut packets: Packets,
    mut video: Option<VideoDecoding>,
    mut audio: Option<AudioDecoding>,
    context: &SourceContext,
    control: &Receiver<Control>,
) -> Result<Played, ffmpeg::Error> {
    let live = matches!(packets, Packets::Live(_));
    let mut queue = PresentationQueue::new(live);
    let mut ended = false;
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
                let Packets::File { input, .. } = &mut packets else {
                    context.audio().clear();
                    return Ok(Played::Ended);
                };
                context.audio().clear();
                rewind(input, video.as_mut(), audio.as_mut())?;
                queue = PresentationQueue::new(live);
                ended = false;
                continue;
            }
            None => {}
        }

        if !ended && queue.needs_packet(video.is_some(), audio.is_some()) {
            let packet = match packets.next(queue.deadline()) {
                Ok(packet) => packet,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    // File EOF is not decoder EOF. Collect delayed pictures (including
                    // reordered B-frames) and sound on their original presentation clock.
                    // Live disconnects keep their own reconnect and interruption policy.
                    if !live {
                        if let Some(video) = &mut video {
                            video.decoder.send_eof()?;
                            video.receive(&mut queue, context);
                        }
                        if let Some(audio) = &mut audio {
                            audio.decoder.send_eof()?;
                            audio.receive(&mut queue, context);
                        }
                    }
                    ended = true;
                    continue;
                }
            };
            let index = packet.stream();
            if let Some(video) = video.as_mut().filter(|video| video.index == index) {
                if video.decoder.send_packet(&packet).is_ok() {
                    video.receive(&mut queue, context);
                }
            } else if let Some(audio) = audio.as_mut().filter(|audio| audio.index == index)
                && audio.decoder.send_packet(&packet).is_ok()
            {
                audio.receive(&mut queue, context);
            }
            continue;
        }

        let Some((due, pending)) = queue.pending.pop_front() else {
            if !ended {
                continue;
            }
            let Packets::File { input, looping } = &mut packets else {
                return Ok(Played::Ended);
            };
            if *looping {
                // Decode ahead without replacing the last picture before its interval
                // is over. Stay on the same clock, including sound already in the mixer.
                let start = queue.file_end.ok_or(ffmpeg::Error::InvalidData)?;
                rewind(input, video.as_mut(), audio.as_mut())?;
                queue = PresentationQueue::new(false);
                queue.start = start.max(Instant::now());
                ended = false;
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
                if let Some(video) = video.as_mut() {
                    present_picture(context.video(), video, picture);
                }
            }
            Pending::Sound(samples, channels, rate) => context.audio().push_interleaved(&samples, channels, rate),
        }
    }
}

/// Video and sound share one timestamp origin. The queue is ordered by presentation
/// deadline, including the lead needed for sound to reach the mixer.
struct PresentationQueue {
    live: bool,
    pending: VecDeque<(Instant, Pending)>,
    origin: Option<f64>,
    start: Instant,
    /// End of the last decoded file sample, before subtracting audio prebuffer.
    file_end: Option<Instant>,
    latest_picture: Option<Instant>,
    latest_sound: Option<Instant>,
}

impl PresentationQueue {
    fn new(live: bool) -> Self {
        Self {
            live,
            pending: VecDeque::new(),
            origin: None,
            start: Instant::now(),
            file_end: None,
            latest_picture: None,
            latest_sound: None,
        }
    }

    fn deadline(&self) -> Option<Instant> {
        self.pending.front().map(|(due, _)| *due)
    }

    fn needs_packet(&self, video: bool, audio: bool) -> bool {
        let now = Instant::now();
        let pictures = self.pending.iter().filter(|(_, frame)| matches!(frame, Pending::Picture(_))).count();
        if self.live {
            return self.deadline().is_none_or(|due| due > now)
                && pictures < LIVE_PICTURES
                && self.pending.len() < LIVE_PENDING
                && self.pending.back().is_none_or(|(due, _)| *due < now + LIVE_DELAY * 2);
        }
        let horizon = now + READ_AHEAD;
        let behind = |latest: Option<Instant>| latest.is_none_or(|latest| latest < horizon);
        pictures < MAX_PICTURES && ((video && behind(self.latest_picture)) || (audio && behind(self.latest_sound)))
    }

    fn push(&mut self, time: f64, duration: f64, frame: Pending, context: &SourceContext) {
        let now = Instant::now();
        // A publisher can reset its clock without ending the connection. Never sleep for
        // a jump in timestamps or spend minutes playing every frame immediately.
        if self.live
            && self.origin.is_some_and(|origin| {
                (time - origin - now.saturating_duration_since(self.start).as_secs_f64()).abs() > 2.0
            })
        {
            self.pending.clear();
            self.origin = None;
            context.audio().clear();
        }
        let origin = *self.origin.get_or_insert_with(|| {
            if self.live {
                self.start = now + LIVE_DELAY;
            }
            time
        });
        let pts = self.start + Duration::from_secs_f64((time - origin).max(0.0));
        if !self.live
            && let Ok(span) = Duration::try_from_secs_f64(duration)
            && let Some(end) = pts.checked_add(span)
        {
            self.file_end = Some(self.file_end.map_or(end, |last| last.max(end)));
        }
        let due = match &frame {
            Pending::Picture(_) => {
                self.latest_picture = Some(self.latest_picture.map_or(pts, |latest| latest.max(pts)));
                pts
            }
            Pending::Sound(..) => {
                self.latest_sound = Some(self.latest_sound.map_or(pts, |latest| latest.max(pts)));
                let lead = if self.live { LIVE_AUDIO_LEAD } else { AUDIO_LEAD };
                pts.checked_sub(lead).unwrap_or(pts)
            }
        };
        let index = self.pending.partition_point(|(queued, _)| *queued <= due);
        self.pending.insert(index, (due, frame));
    }
}

/// Seeks to the start.
fn rewind(
    input: &mut ffmpeg::format::context::Input,
    video: Option<&mut VideoDecoding>,
    audio: Option<&mut AudioDecoding>,
) -> Result<(), ffmpeg::Error> {
    input.seek(0, ..)?;
    if let Some(video) = video {
        video.decoder.flush();
    }
    if let Some(audio) = audio {
        audio.decoder.flush();
    }
    Ok(())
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
fn present_picture(output: &VideoOutput, video: &mut VideoDecoding, decoded: ffmpeg::frame::Video) {
    use ffmpeg::format::Pixel;
    match decoded.format() {
        Pixel::YUV420P | Pixel::YUVJ420P | Pixel::NV12 => {
            let full_range = decoded.format() == Pixel::YUVJ420P || decoded.color_range() == ffmpeg::color::Range::JPEG;
            output.present_decoded(matrix(&decoded), full_range, decoded);
        }
        _ => {
            if let Some(frame) = to_rgba(video, &decoded) {
                output.present(VideoFrame::Cpu(frame));
            }
        }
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
