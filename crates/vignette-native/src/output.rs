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
use crate::stats::Stats;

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
    /// FFmpeg's name for the H.264 encoder. By default the first of [`ENCODERS`] that opens.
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
    stats: std::sync::Arc<Stats>,
) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("vignette-output".into())
        .spawn(move || run(&options, (width, height, frame_rate), &media, &connection, &stats))
        .expect("spawn the output thread")
}

fn report(connection: &watch::Sender<Option<Connection>>, phase: ConnectionPhase, error: Option<String>) {
    connection.send_replace(Some(Connection { phase, error }));
}

fn run(
    options: &OutputOptions,
    (width, height, frame_rate): (u32, u32, f64),
    media: &Receiver<Media>,
    connection: &watch::Sender<Option<Connection>>,
    stats: &Stats,
) {
    if let Err(error) = ffmpeg::init() {
        report(connection, ConnectionPhase::Closed, Some(error.to_string()));
        return;
    }
    ffmpeg::format::network::init();
    // The encoder that opened, kept for every later session.
    let mut encoder = options.encoder.clone();
    loop {
        report(connection, ConnectionPhase::Connecting, None);
        let failure = match Session::open(options, &mut encoder, width, height, frame_rate) {
            Ok(mut session) => {
                report(connection, ConnectionPhase::Open, None);
                loop {
                    match media.recv_timeout(Duration::from_millis(250)) {
                        Ok(item) => {
                            let video = matches!(item, Media::Video { .. });
                            let started = Instant::now();
                            if let Err(error) = session.write(item) {
                                break error.to_string();
                            }
                            if video {
                                stats.encode.record(started.elapsed());
                                stats.encoded.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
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

/// The H.264 encoders tried, in order, when none is named: the platform's hardware encoders,
/// then a software one. (The bundled FFmpeg is LGPL, without libx264; name it to use a build
/// that has it.)
pub const ENCODERS: &[&str] = if cfg!(target_os = "macos") {
    &["h264_videotoolbox", "libopenh264", "libx264"]
} else if cfg!(target_os = "windows") {
    &["h264_nvenc", "h264_qsv", "h264_amf", "h264_mf", "libopenh264", "libx264"]
} else {
    &["h264_nvenc", "h264_qsv", "h264_amf", "libopenh264", "libx264"]
};

/// An open H.264 encoder and the picture format it takes.
struct VideoEncoder {
    codec: ffmpeg::Codec,
    encoder: ffmpeg::encoder::Video,
    format: ffmpeg::format::Pixel,
}

/// Opens `name`, or, with none, the first of [`ENCODERS`] that opens, and remembers it in `name`.
fn open_video_encoder(
    name: &mut Option<String>,
    options: &OutputOptions,
    width: u32,
    height: u32,
    frame_rate: f64,
    global_header: bool,
) -> Result<VideoEncoder, ffmpeg::Error> {
    if let Some(name) = name.as_deref() {
        return open_named_encoder(name, options, width, height, frame_rate, global_header);
    }
    let mut last = ffmpeg::Error::EncoderNotFound;
    for candidate in ENCODERS {
        match open_named_encoder(candidate, options, width, height, frame_rate, global_header) {
            Ok(encoder) => {
                tracing::info!("encoding H.264 with {candidate}");
                *name = Some((*candidate).to_owned());
                return Ok(encoder);
            }
            Err(error) => {
                tracing::debug!("H.264 encoder {candidate}: {error}");
                last = error;
            }
        }
    }
    Err(last)
}

fn open_named_encoder(
    name: &str,
    options: &OutputOptions,
    width: u32,
    height: u32,
    frame_rate: f64,
    global_header: bool,
) -> Result<VideoEncoder, ffmpeg::Error> {
    use ffmpeg::format::Pixel;

    let codec = ffmpeg::encoder::find_by_name(name).ok_or(ffmpeg::Error::EncoderNotFound)?;
    // The canvas is NV12; encoders that do not take it get planar 4:2:0.
    let takes_nv12 = codec.video()?.formats().is_none_or(|mut formats| formats.any(|format| format == Pixel::NV12));
    let format = if takes_nv12 { Pixel::NV12 } else { Pixel::YUV420P };
    let mut video = ffmpeg::codec::context::Context::new_with_codec(codec).encoder().video()?;
    video.set_width(width);
    video.set_height(height);
    video.set_format(format);
    video.set_time_base((1, VIDEO_TIME_BASE));
    video.set_frame_rate(Some(frame_rate_rational(frame_rate)));
    video.set_bit_rate(options.video_bitrate);
    // VideoToolbox takes a maximum as a hard one-second data-rate limit and stays well under it:
    // capped at the target it delivered about 70% of it (6 Mb/s gave 4.2), while uncapped it holds
    // the average (6.02) with one-second peaks within 5%. The other encoders' constant-bitrate
    // modes expect the maximum to be the target.
    if name != "h264_videotoolbox" {
        video.set_max_bit_rate(options.video_bitrate);
    }
    video.set_gop((frame_rate * options.keyframe_seconds).round().max(1.0) as u32);
    video.set_max_b_frames(0);
    video.set_colorspace(ffmpeg::color::Space::BT709);
    video.set_color_range(ffmpeg::color::Range::MPEG);
    if global_header {
        video.set_flags(ffmpeg::codec::Flags::GLOBAL_HEADER);
    }
    // Live settings: constant bitrate, low latency, no lookahead.
    let mut settings = ffmpeg::Dictionary::new();
    match name {
        "libx264" => {
            settings.set("preset", "veryfast");
            settings.set("tune", "zerolatency");
        }
        "h264_videotoolbox" => {
            settings.set("realtime", "1");
            settings.set("profile", "high");
        }
        "h264_nvenc" => {
            settings.set("preset", "p4");
            settings.set("tune", "ll");
            settings.set("rc", "cbr");
            settings.set("profile", "high");
        }
        "h264_qsv" => {
            settings.set("preset", "veryfast");
            settings.set("profile", "high");
        }
        "h264_amf" => {
            settings.set("usage", "lowlatency");
            settings.set("rc", "cbr");
            settings.set("profile", "high");
        }
        "h264_mf" => {
            settings.set("rate_control", "cbr");
            settings.set("scenario", "live_streaming");
        }
        "libopenh264" => settings.set("rc_mode", "bitrate"),
        _ => {}
    }
    let encoder = video.open_as_with(codec, settings)?;
    Ok(VideoEncoder { codec, encoder, format })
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
    /// The picture format the video encoder takes.
    format: ffmpeg::format::Pixel,
    /// The pipeline time, in seconds, this session's timestamps start from.
    origin: Option<f64>,
}

impl Session {
    fn open(
        options: &OutputOptions,
        encoder: &mut Option<String>,
        width: u32,
        height: u32,
        frame_rate: f64,
    ) -> Result<Self, ffmpeg::Error> {
        let url = options.url.as_str();
        let mut output = open_output(url, container(url))?;
        let global_header = output.format().flags().contains(ffmpeg::format::Flags::GLOBAL_HEADER);

        let VideoEncoder { codec, encoder: video, format } =
            open_video_encoder(encoder, options, width, height, frame_rate, global_header)?;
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
        Ok(Self { output, video, audio, video_index, audio_index, width, height, format, origin: None })
    }

    fn write(&mut self, media: Media) -> Result<(), ffmpeg::Error> {
        let origin = *self.origin.get_or_insert_with(|| media.seconds());
        match media {
            Media::Video { pts, frame } => {
                let pts = pts - (origin * f64::from(VIDEO_TIME_BASE)).round() as i64;
                if pts < 0 {
                    return Ok(());
                }
                let (width, rows) = (self.width as usize, self.height as usize);
                let mut picture = ffmpeg::frame::Video::new(self.format, self.width, self.height);
                copy_plane(&mut picture, 0, &frame.y, width, rows);
                if self.format == ffmpeg::format::Pixel::NV12 {
                    copy_plane(&mut picture, 1, &frame.uv, width, rows / 2);
                } else {
                    split_chroma(&mut picture, &frame.uv, width / 2, rows / 2);
                }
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

/// Splits NV12's interleaved chroma (`width` U, V pairs per row) into planar U and V.
fn split_chroma(picture: &mut ffmpeg::frame::Video, uv: &[u8], width: usize, rows: usize) {
    let (u_stride, v_stride) = (picture.stride(1), picture.stride(2));
    for row in 0..rows {
        let pairs = &uv[row * width * 2..(row + 1) * width * 2];
        let u = &mut picture.data_mut(1)[row * u_stride..row * u_stride + width];
        for (sample, pair) in u.iter_mut().zip(pairs.chunks_exact(2)) {
            *sample = pair[0];
        }
        let v = &mut picture.data_mut(2)[row * v_stride..row * v_stride + width];
        for (sample, pair) in v.iter_mut().zip(pairs.chunks_exact(2)) {
            *sample = pair[1];
        }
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

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        /// NV12's interleaved chroma splits into planar U and V, sample for sample, whatever
        /// FFmpeg's strides.
        #[test]
        fn chroma_splits_into_planes(half_width in 1usize..200, half_height in 1usize..120, seed in any::<u64>()) {
            let (width, height) = (half_width * 2, half_height * 2);
            let uv: Vec<u8> = (0..half_width * 2 * half_height).map(|index| (index as u64).wrapping_mul(seed | 1).rotate_left(7) as u8).collect();
            let mut picture = ffmpeg::frame::Video::new(ffmpeg::format::Pixel::YUV420P, width as u32, height as u32);
            split_chroma(&mut picture, &uv, half_width, half_height);
            for row in 0..half_height {
                for column in 0..half_width {
                    prop_assert_eq!(picture.data(1)[row * picture.stride(1) + column], uv[(row * half_width + column) * 2]);
                    prop_assert_eq!(picture.data(2)[row * picture.stride(2) + column], uv[(row * half_width + column) * 2 + 1]);
                }
            }
        }

        /// The frame rate's rational is the rate: exact for whole rates, NTSC's /1001 for the rest.
        #[test]
        fn frame_rates_become_close_rationals(rate in 1.0f64..240.0) {
            let rational = frame_rate_rational(rate);
            prop_assert!(rational.denominator() > 0);
            let value = f64::from(rational.numerator()) / f64::from(rational.denominator());
            prop_assert!((value - rate).abs() < 0.001, "{value} for {rate}");
        }
    }

    #[test]
    fn ntsc_rates_are_exact() {
        assert_eq!(frame_rate_rational(30_000.0 / 1001.0), ffmpeg::Rational::new(30_000, 1001));
        assert_eq!(frame_rate_rational(60.0), ffmpeg::Rational::new(60, 1));
    }
}
