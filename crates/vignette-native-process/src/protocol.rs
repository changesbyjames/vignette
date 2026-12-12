//! The control protocol between `vignette-native - --control` and the program driving it:
//! newline-delimited JSON on stdio, one [`Inbound`] message per line on its stdin and one
//! [`Outbound`] per line on its stdout. Closing its stdin shuts the runtime down: it disposes every
//! source, finishes its outputs and exits.
//!
//! These are also the native runtime's own configuration types (`NativeRuntime::configure`).

use std::path::PathBuf;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use vignette_target::TargetStatus;
use vignette_target::status::ConnectionPhase;
use vignette_target::stream::StreamMessage;

/// The protocol version this crate speaks; the runtime says its own in [`Hello`].
pub const PROTOCOL: u32 = 2;

/// What the program sends: the program's configuration, or a stream message.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Inbound {
    /// Encode and publish as this says from now on; replaces the configuration before.
    Configure {
        /// The program's encoding and outputs.
        #[serde(flatten)]
        config: ProgramConfig,
        /// How often to report [`StatsReport`]s, in seconds; none to report none.
        #[serde(default, rename = "statsSeconds", skip_serializing_if = "Option::is_none")]
        stats_seconds: Option<f64>,
    },
    /// One message of a layer's stream.
    Stream {
        /// The message.
        message: StreamMessage,
        /// The layer whose stream it is; none for the plain layer, `""`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        layer: Option<String>,
    },
    /// Stacks these layers into the program, bottom first, each a show of its own with a stream
    /// of its own: a new ID starts a layer, a missing one stops, disposing its sources. The
    /// runtime starts with one layer, `""`.
    Layers {
        /// The layers' IDs, bottom first.
        layers: Vec<String>,
    },
}

/// What the runtime sends.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Outbound {
    /// First, once: who is answering.
    Hello(Hello),
    /// A layer's target status, whenever it changes.
    Status {
        /// The status.
        status: TargetStatus,
        /// The layer; none for the plain layer, `""`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        layer: Option<String>,
    },
    /// Every output's state, whenever one changes.
    Outputs {
        /// By output ID, in the configuration's order.
        outputs: IndexMap<String, OutputState>,
    },
    /// The statistics of the last interval.
    Stats {
        /// The report.
        stats: StatsReport,
    },
}

/// The runtime introducing itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Hello {
    /// The protocol version it speaks.
    pub protocol: u32,
    /// The runtime's version.
    pub version: String,
    /// The GPU it renders with, as wgpu names its adapter, and the graphics API.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu: Option<GpuInfo>,
    /// The source kinds it renders: its built-ins and its plugins'.
    #[serde(default)]
    pub kinds: Vec<String>,
}

/// The GPU adapter in use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuInfo {
    /// The adapter's name, e.g. `Apple M2`.
    pub name: String,
    /// The graphics API: `metal`, `vulkan`, `dx12` or `gl`.
    pub backend: String,
}

/// How the program is encoded, and where it goes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProgramConfig {
    /// The encoding; without one, the show's canvas decides the frame size and rate, at the
    /// defaults of [`Encoding`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<Encoding>,
    /// Where the program goes; none to encode nothing.
    #[serde(default)]
    pub outputs: Vec<OutputConfig>,
}

/// The program uses H.264 by default with stereo AAC-LC at 48 kHz.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Encoding {
    /// The frame size: the canvas is scaled to it. Without both, the canvas's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    /// The frame height; see `width`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// Frames a second; without it, the canvas's, or 30.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_rate: Option<f64>,
    /// Video bitrate, kb/s. Default 6000.
    #[serde(default = "default_video_kbps")]
    pub video_kbps: u32,
    /// Audio bitrate, kb/s. Default 160.
    #[serde(default = "default_audio_kbps")]
    pub audio_kbps: u32,
    /// Seconds between keyframes. Default 2.
    #[serde(default = "default_keyframe_seconds")]
    pub keyframe_seconds: f64,
    /// `h264` (default) or `hevc` for hardware-first selection, or a specific FFmpeg
    /// encoder name such as `h264_nvenc`. All outputs share the codec.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoder: Option<String>,
}

fn default_video_kbps() -> u32 {
    6000
}

fn default_audio_kbps() -> u32 {
    160
}

fn default_keyframe_seconds() -> f64 {
    2.0
}

impl Default for Encoding {
    fn default() -> Self {
        Self {
            width: None,
            height: None,
            frame_rate: None,
            video_kbps: default_video_kbps(),
            audio_kbps: default_audio_kbps(),
            keyframe_seconds: default_keyframe_seconds(),
            encoder: None,
        }
    }
}

/// One place the program goes, by an ID of the program's choosing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputConfig {
    /// Names the output in [`Outbound::Outputs`] and [`StatsReport::outputs`].
    pub id: String,
    /// What it is.
    #[serde(flatten)]
    pub kind: OutputKind,
}

/// What an output is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum OutputKind {
    /// Published to `url`, reconnecting after a failure: `rtmp://…` (FLV), `rtsp://…` (announced
    /// to a server such as MediaMTX), `srt://…` (MPEG-TS), or a file, whose extension names the
    /// container.
    Stream {
        /// Where.
        url: String,
    },
    /// Recorded to a new file in `directory` each time it starts, named by the time it started
    /// (UTC): fragmented MP4, so a file cut short still plays.
    Record {
        /// Where.
        directory: PathBuf,
    },
}

/// An output's state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputState {
    /// `connecting` (opening, and waiting for a keyframe), `open` (writing), `retry-wait` (failed,
    /// opening again shortly), or `closed` (finished).
    pub phase: ConnectionPhase,
    /// Why it last failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// A recording's current file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<PathBuf>,
}

/// What the runtime did over one interval. Rates are per second over the interval; counts are
/// since the last report.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatsReport {
    /// The interval's length, in seconds.
    pub seconds: f64,
    /// The frame being composited: width, height and frames a second.
    pub frame: FrameInfo,
    /// The FFmpeg video encoder in use, once one opened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoder: Option<String>,
    /// Frames composited a second.
    pub fps: f64,
    /// Frames skipped because compositing fell behind the frame clock.
    pub late_frames: u64,
    /// Frames composited but dropped before encoding, because the encoder was behind.
    pub dropped_frames: u64,
    /// Frames encoded a second.
    pub encoded_fps: f64,
    /// Drawing one frame: mean and longest, milliseconds.
    pub draw_ms: f64,
    /// See `draw_ms`.
    pub draw_max_ms: f64,
    /// Reading one frame back for the encoder: mean and longest, milliseconds.
    pub readback_ms: f64,
    /// See `readback_ms`.
    pub readback_max_ms: f64,
    /// Encoding one frame: mean and longest, milliseconds.
    pub encode_ms: f64,
    /// See `encode_ms`.
    pub encode_max_ms: f64,
    /// Audio blocks mixed a second.
    pub audio_blocks_per_second: f64,
    /// Audio blocks skipped after the mixer stalled.
    pub audio_late_blocks: u64,
    /// Audio blocks dropped before encoding, because the encoder was behind.
    pub audio_dropped: u64,
    /// The last frame's items, and its audible channels.
    pub items: u64,
    /// See `items`.
    pub audible: u64,
    /// Each output's traffic, by ID.
    #[serde(default)]
    pub outputs: IndexMap<String, OutputStats>,
    /// Frames each source presented a second, by source ID, for the sources that show pictures.
    #[serde(default)]
    pub sources: IndexMap<String, SourceStats>,
}

/// The frame being composited.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrameInfo {
    /// Pixels.
    pub width: u32,
    /// Pixels.
    pub height: u32,
    /// Frames a second.
    pub rate: f64,
}

/// One output's traffic over the interval.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputStats {
    /// Bytes written since the output was configured.
    pub bytes: u64,
    /// Bits a second written.
    pub bitrate: f64,
    /// How full its queue got, from 0 to 1: near 1, it cannot keep up and is dropping.
    pub congestion: f64,
    /// Packets dropped because its queue was full.
    pub dropped: u64,
}

/// One source's pictures over the interval.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceStats {
    /// Frames presented a second.
    pub fps: f64,
}

impl Inbound {
    /// The message as one JSON line, without its newline.
    pub fn to_line(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

impl Outbound {
    /// The message as one JSON line, without its newline.
    pub fn to_line(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configure_reads_as_written() {
        let line = r#"{"type":"configure","encoding":{"width":1920,"height":1080,"frameRate":30,"videoKbps":6000,"keyframeSeconds":2},"outputs":[{"id":"program","kind":"stream","url":"rtmp://127.0.0.1/show/program"},{"id":"rec","kind":"record","directory":"/tmp/rec"}],"statsSeconds":5}"#;
        let Inbound::Configure { config, stats_seconds } = serde_json::from_str(line).expect("configure") else {
            panic!("not configure");
        };
        assert_eq!(stats_seconds, Some(5.0));
        let encoding = config.encoding.as_ref().expect("encoding");
        assert_eq!((encoding.width, encoding.height, encoding.frame_rate), (Some(1920), Some(1080), Some(30.0)));
        assert_eq!(encoding.audio_kbps, 160);
        assert_eq!(
            config.outputs[1],
            OutputConfig { id: "rec".into(), kind: OutputKind::Record { directory: "/tmp/rec".into() } }
        );
        let again: Inbound =
            serde_json::from_str(&Inbound::Configure { config, stats_seconds }.to_line()).expect("again");
        assert!(matches!(again, Inbound::Configure { .. }));
    }

    #[test]
    fn status_lines_read_back() {
        let status = TargetStatus::default();
        let line = Outbound::Status { status: status.clone(), layer: Some("overlay".into()) }.to_line();
        let Outbound::Status { status: read, layer } = serde_json::from_str(&line).expect("status") else {
            panic!("not status");
        };
        assert_eq!((read, layer.as_deref()), (status, Some("overlay")));
    }

    #[test]
    fn layers_read_as_written() {
        let layers: Inbound = serde_json::from_str(r#"{"type":"layers","layers":["grid","overlay"]}"#).expect("layers");
        assert!(matches!(layers, Inbound::Layers { layers } if layers == ["grid", "overlay"]));
    }
}
