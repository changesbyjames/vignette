//! The output: H.264 and AAC through FFmpeg's libraries, muxed to RTSP (or anything else FFmpeg
//! writes), reopened after a failure.

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ffmpeg_next as ffmpeg;
use tokio::sync::watch;
use vignette_target::status::{Connection, ConnectionPhase};

use crate::audio::{BLOCK_FRAMES, SAMPLE_RATE};
use crate::compositor::Nv12Frame;

/// Video timestamps are in 1/90000 s.
pub(crate) const VIDEO_TIME_BASE: i32 = 90_000;
/// How long a failed output waits before reopening.
const RETRY_DELAY: Duration = Duration::from_secs(2);

/// Where and how to publish.
#[derive(Debug, Clone)]
pub struct OutputOptions {
    /// `rtsp://…` (announced to a server such as MediaMTX), `rtmp://…`, `srt://…`, or a file path
    /// whose extension names the container.
    pub url: String,
    /// Video bitrate, bits per second.
    pub video_bitrate: usize,
    /// Audio bitrate, bits per second.
    pub audio_bitrate: usize,
    /// FFmpeg's name for the H.264 encoder: `h264_videotoolbox` on macOS by default, else
    /// `libx264`.
    pub encoder: Option<String>,
    /// Seconds between keyframes.
    pub keyframe_seconds: f64,
}

impl OutputOptions {
    /// Defaults for `url`: 6 Mb/s video, 160 kb/s audio, a keyframe every 2 s.
    pub fn new(url: impl Into<String>) -> Self {
        Self { url: url.into(), video_bitrate: 6_000_000, audio_bitrate: 160_000, encoder: None, keyframe_seconds: 2.0 }
    }
}

/// What the compositor and the mixer send the output.
#[derive(Debug)]
pub(crate) enum Media {
    /// A frame, at `pts` in 1/90000 s from the pipeline's start.
    Video { pts: i64, frame: Nv12Frame },
    /// A block of [`BLOCK_FRAMES`] stereo frames, at `pts` samples from the pipeline's start.
    Audio { pts: i64, samples: Vec<[f32; 2]> },
}

impl Media {
    fn seconds(&self) -> f64 {
        match self {
            Self::Video { pts, .. } => *pts as f64 / f64::from(VIDEO_TIME_BASE),
            Self::Audio { pts, .. } => *pts as f64 / f64::from(SAMPLE_RATE),
        }
    }
}

/// Starts the output thread. It ends, finishing the file or stream, when every sender is dropped.
pub(crate) fn spawn(
    options: OutputOptions,
    width: u32,
    height: u32,
    frame_rate: f64,
    media: Receiver<Media>,
    connection: watch::Sender<Option<Connection>>,
) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("vignette-output".into())
        .spawn(move || run(&options, width, height, frame_rate, &media, &connection))
        .expect("spawn the output thread")
}

fn report(connection: &watch::Sender<Option<Connection>>, phase: ConnectionPhase, error: Option<String>) {
    connection.send_replace(Some(Connection { phase, error }));
}

fn run(
    options: &OutputOptions,
    width: u32,
    height: u32,
    frame_rate: f64,
    media: &Receiver<Media>,
    connection: &watch::Sender<Option<Connection>>,
) {
    if let Err(error) = ffmpeg::init() {
        report(connection, ConnectionPhase::Closed, Some(error.to_string()));
        return;
    }
    ffmpeg::format::network::init();
    loop {
        report(connection, ConnectionPhase::Connecting, None);
        let failure = match Session::open(options, width, height, frame_rate) {
            Ok(mut session) => {
                report(connection, ConnectionPhase::Open, None);
                loop {
                    match media.recv_timeout(Duration::from_millis(250)) {
                        Ok(item) => {
                            if let Err(error) = session.write(item) {
                                break error.to_string();
                            }
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => {
                            if let Err(error) = session.finish() {
                                tracing::warn!("finishing the output: {error}");
                            }
                            report(connection, ConnectionPhase::Closed, None);
                            return;
                        }
                    }
                }
            }
            Err(error) => error.to_string(),
        };
        tracing::warn!("output {}: {failure}", options.url);
        report(connection, ConnectionPhase::RetryWait, Some(failure));
        // Drop what arrives while waiting; the stream resumes live.
        let until = Instant::now() + RETRY_DELAY;
        while let Some(left) = until.checked_duration_since(Instant::now()) {
            match media.recv_timeout(left) {
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    report(connection, ConnectionPhase::Closed, None);
                    return;
                }
            }
        }
    }
}

/// The container FFmpeg should write for a URL, when its scheme decides it.
fn container(url: &str) -> Option<&'static str> {
    let scheme = url.split_once("://").map(|(scheme, _)| scheme.to_ascii_lowercase());
    match scheme.as_deref() {
        Some("rtsp" | "rtsps") => Some("rtsp"),
        Some("rtmp" | "rtmps") => Some("flv"),
        Some("srt" | "udp" | "tcp") => Some("mpegts"),
        _ => None,
    }
}

fn default_encoder() -> &'static str {
    if cfg!(target_os = "macos") && ffmpeg::encoder::find_by_name("h264_videotoolbox").is_some() {
        "h264_videotoolbox"
    } else {
        "libx264"
    }
}

/// A rational close to `rate`, for FFmpeg's frame rate: 30 is 30/1, 29.97 is 30000/1001.
fn frame_rate_rational(rate: f64) -> ffmpeg::Rational {
    if (rate - rate.round()).abs() < 1e-6 {
        ffmpeg::Rational::new(rate.round() as i32, 1)
    } else {
        ffmpeg::Rational::new((rate * 1001.0).round() as i32, 1001)
    }
}

struct Session {
    output: ffmpeg::format::context::Output,
    video: ffmpeg::encoder::Video,
    audio: ffmpeg::encoder::Audio,
    video_index: usize,
    audio_index: usize,
    width: u32,
    height: u32,
    /// The pipeline time, in seconds, this session's timestamps start from.
    origin: Option<f64>,
}

impl Session {
    #[allow(clippy::too_many_lines)]
    fn open(options: &OutputOptions, width: u32, height: u32, frame_rate: f64) -> Result<Self, ffmpeg::Error> {
        let url = options.url.as_str();
        let mut output = open_output(url, container(url))?;
        let global_header = output.format().flags().contains(ffmpeg::format::Flags::GLOBAL_HEADER);

        let name = match options.encoder.as_deref() {
            Some(name) => name,
            None => default_encoder(),
        };
        let codec = ffmpeg::encoder::find_by_name(name).ok_or(ffmpeg::Error::EncoderNotFound)?;
        let mut video = ffmpeg::codec::context::Context::new_with_codec(codec).encoder().video()?;
        video.set_width(width);
        video.set_height(height);
        video.set_format(ffmpeg::format::Pixel::NV12);
        video.set_time_base((1, VIDEO_TIME_BASE));
        video.set_frame_rate(Some(frame_rate_rational(frame_rate)));
        video.set_bit_rate(options.video_bitrate);
        video.set_max_bit_rate(options.video_bitrate);
        video.set_gop((frame_rate * options.keyframe_seconds).round().max(1.0) as u32);
        video.set_max_b_frames(0);
        video.set_colorspace(ffmpeg::color::Space::BT709);
        video.set_color_range(ffmpeg::color::Range::MPEG);
        if global_header {
            video.set_flags(ffmpeg::codec::Flags::GLOBAL_HEADER);
        }
        let mut video_options = ffmpeg::Dictionary::new();
        if name == "libx264" {
            video_options.set("preset", "veryfast");
            video_options.set("tune", "zerolatency");
        } else if name.ends_with("_videotoolbox") {
            video_options.set("realtime", "1");
            video_options.set("profile", "high");
        }
        let video = video.open_as_with(codec, video_options)?;
        let video_index = {
            let mut stream = output.add_stream(codec)?;
            stream.set_parameters(&video);
            stream.set_time_base((1, VIDEO_TIME_BASE));
            stream.index()
        };

        let audio_codec = ffmpeg::encoder::find(ffmpeg::codec::Id::AAC).ok_or(ffmpeg::Error::EncoderNotFound)?;
        let mut audio = ffmpeg::codec::context::Context::new_with_codec(audio_codec).encoder().audio()?;
        audio.set_rate(SAMPLE_RATE as i32);
        audio.set_format(ffmpeg::format::Sample::F32(ffmpeg::format::sample::Type::Planar));
        audio.set_channel_layout(ffmpeg::ChannelLayout::STEREO);
        audio.set_bit_rate(options.audio_bitrate);
        audio.set_time_base((1, SAMPLE_RATE as i32));
        if global_header {
            audio.set_flags(ffmpeg::codec::Flags::GLOBAL_HEADER);
        }
        let audio = audio.open_as(audio_codec)?;
        let audio_index = {
            let mut stream = output.add_stream(audio_codec)?;
            stream.set_parameters(&audio);
            stream.set_time_base((1, SAMPLE_RATE as i32));
            stream.index()
        };

        let mut header = ffmpeg::Dictionary::new();
        match container(url) {
            Some("rtsp") => header.set("rtsp_transport", "tcp"),
            None if url.ends_with(".mp4") || url.ends_with(".mov") => {
                // Fragmented, so a file cut short by a crash still plays.
                header.set("movflags", "+frag_keyframe+empty_moov+default_base_moof");
            }
            _ => {}
        }
        output.write_header_with(header)?;
        Ok(Self { output, video, audio, video_index, audio_index, width, height, origin: None })
    }

    fn write(&mut self, media: Media) -> Result<(), ffmpeg::Error> {
        let origin = *self.origin.get_or_insert_with(|| media.seconds());
        match media {
            Media::Video { pts, frame } => {
                let pts = pts - (origin * f64::from(VIDEO_TIME_BASE)).round() as i64;
                if pts < 0 {
                    return Ok(());
                }
                let mut picture = ffmpeg::frame::Video::new(ffmpeg::format::Pixel::NV12, self.width, self.height);
                copy_plane(&mut picture, 0, &frame.y, self.width as usize, self.height as usize);
                copy_plane(&mut picture, 1, &frame.uv, self.width as usize, self.height as usize / 2);
                picture.set_pts(Some(pts));
                self.video.send_frame(&picture)?;
                self.drain_video()
            }
            Media::Audio { pts, samples } => {
                let pts = pts - (origin * f64::from(SAMPLE_RATE)).round() as i64;
                if pts < 0 {
                    return Ok(());
                }
                let mut block = ffmpeg::frame::Audio::new(
                    ffmpeg::format::Sample::F32(ffmpeg::format::sample::Type::Planar),
                    BLOCK_FRAMES,
                    ffmpeg::ChannelLayout::STEREO,
                );
                block.set_rate(SAMPLE_RATE);
                for side in 0..2 {
                    let plane = block.plane_mut::<f32>(side);
                    for (sample, frame) in plane.iter_mut().zip(&samples) {
                        *sample = frame[side];
                    }
                }
                block.set_pts(Some(pts));
                self.audio.send_frame(&block)?;
                self.drain_audio()
            }
        }
    }

    fn drain_video(&mut self) -> Result<(), ffmpeg::Error> {
        let time_base = self.output.stream(self.video_index).map(|stream| stream.time_base());
        let mut packet = ffmpeg::Packet::empty();
        while self.video.receive_packet(&mut packet).is_ok() {
            packet.set_stream(self.video_index);
            if let Some(time_base) = time_base {
                packet.rescale_ts((1, VIDEO_TIME_BASE), time_base);
            }
            packet.write_interleaved(&mut self.output)?;
        }
        Ok(())
    }

    fn drain_audio(&mut self) -> Result<(), ffmpeg::Error> {
        let time_base = self.output.stream(self.audio_index).map(|stream| stream.time_base());
        let mut packet = ffmpeg::Packet::empty();
        while self.audio.receive_packet(&mut packet).is_ok() {
            packet.set_stream(self.audio_index);
            if let Some(time_base) = time_base {
                packet.rescale_ts((1, SAMPLE_RATE as i32), time_base);
            }
            packet.write_interleaved(&mut self.output)?;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<(), ffmpeg::Error> {
        self.video.send_eof()?;
        self.drain_video()?;
        self.audio.send_eof()?;
        self.drain_audio()?;
        self.output.write_trailer()
    }
}

/// An output context for `url`, opening it for writing unless the muxer does its own I/O, as RTSP
/// does. (`ffmpeg-next`'s `output_as` always opens it, which fails for `rtsp://`.)
#[allow(unsafe_code)]
fn open_output(url: &str, format: Option<&str>) -> Result<ffmpeg::format::context::Output, ffmpeg::Error> {
    use std::ffi::CString;
    use std::ptr;

    use ffmpeg::ffi;

    let url = CString::new(url).map_err(|_| ffmpeg::Error::InvalidData)?;
    let format = format.map(CString::new).transpose().map_err(|_| ffmpeg::Error::InvalidData)?;
    // SAFETY: the strings outlive the calls; the context is freed on every failure path, and
    // otherwise owned by the returned `Output`, whose destructor closes its I/O (null is allowed).
    unsafe {
        let mut context = ptr::null_mut();
        let result = ffi::avformat_alloc_output_context2(
            &mut context,
            ptr::null(),
            format.as_ref().map_or(ptr::null(), |format| format.as_ptr()),
            url.as_ptr(),
        );
        if result < 0 {
            return Err(ffmpeg::Error::from(result));
        }
        if (*(*context).oformat).flags & ffi::AVFMT_NOFILE == 0 {
            let result = ffi::avio_open(&mut (*context).pb, url.as_ptr(), ffi::AVIO_FLAG_WRITE);
            if result < 0 {
                ffi::avformat_free_context(context);
                return Err(ffmpeg::Error::from(result));
            }
        }
        Ok(ffmpeg::format::context::Output::wrap(context))
    }
}

/// Copies `rows` rows of `width` bytes into a plane with FFmpeg's stride.
fn copy_plane(picture: &mut ffmpeg::frame::Video, plane: usize, source: &[u8], width: usize, rows: usize) {
    let stride = picture.stride(plane);
    let data = picture.data_mut(plane);
    for row in 0..rows {
        let from = &source[row * width..(row + 1) * width];
        data[row * stride..row * stride + width].copy_from_slice(from);
    }
}
