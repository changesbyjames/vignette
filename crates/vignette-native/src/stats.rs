//! The pipeline's statistics: counters the compositor, mixer and encoder add to, reported every
//! interval as a [`StatsReport`], with each output's traffic and each source's frame rate: for
//! the program driving the runtime, for tuning, and for finding where a show outgrows the machine.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use tokio::sync::watch;
use vignette_native_process::protocol::{FrameInfo, SourceStats, StatsReport};

use crate::output::Outputs;

/// A duration's total and longest over an interval, in microseconds.
#[derive(Debug, Default)]
pub(crate) struct Timer {
    total: AtomicU64,
    count: AtomicU64,
    longest: AtomicU64,
}

impl Timer {
    pub(crate) fn record(&self, elapsed: Duration) {
        let micros = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
        self.total.fetch_add(micros, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
        self.longest.fetch_max(micros, Ordering::Relaxed);
    }

    /// The mean and longest, in milliseconds, since the last take; then starts over.
    fn take(&self) -> (f64, f64) {
        let total = self.total.swap(0, Ordering::Relaxed);
        let count = self.count.swap(0, Ordering::Relaxed);
        let longest = self.longest.swap(0, Ordering::Relaxed);
        let mean = if count == 0 { 0.0 } else { total as f64 / count as f64 / 1000.0 };
        (round(mean), round(longest as f64 / 1000.0))
    }
}

pub(crate) fn round(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

/// What the pipeline did since the last report.
#[derive(Debug, Default)]
pub(crate) struct Stats {
    /// Frames composited.
    pub(crate) frames: AtomicU64,
    /// Frames skipped because compositing fell behind the frame clock.
    pub(crate) late: AtomicU64,
    /// Drawing the scene, from the frame's start to its submission.
    pub(crate) draw: Timer,
    /// Reading the frame back as NV12 for the encoder.
    pub(crate) readback: Timer,
    /// Encoding (and muxing) one video frame.
    pub(crate) encode: Timer,
    /// Frames encoded.
    pub(crate) encoded: AtomicU64,
    /// Frames and audio blocks dropped because the output was behind.
    pub(crate) video_dropped: AtomicU64,
    pub(crate) audio_dropped: AtomicU64,
    /// Audio blocks mixed, and blocks skipped after the mixer stalled.
    pub(crate) mixed: AtomicU64,
    pub(crate) audio_late: AtomicU64,
    /// The last frame's items and audible channels.
    pub(crate) items: AtomicU64,
    pub(crate) audible: AtomicU64,
}

impl Stats {
    /// The pipeline's part of a report: rates over `elapsed`, then every counter starts over.
    pub(crate) fn take(&self, elapsed: Duration) -> StatsReport {
        let seconds = elapsed.as_secs_f64().max(1e-3);
        let take = |counter: &AtomicU64| counter.swap(0, Ordering::Relaxed);
        let rate = |count: u64| round(count as f64 / seconds);
        let (draw_ms, draw_max_ms) = self.draw.take();
        let (readback_ms, readback_max_ms) = self.readback.take();
        let (encode_ms, encode_max_ms) = self.encode.take();
        StatsReport {
            seconds: round(seconds),
            fps: rate(take(&self.frames)),
            late_frames: take(&self.late),
            dropped_frames: take(&self.video_dropped),
            encoded_fps: rate(take(&self.encoded)),
            draw_ms,
            draw_max_ms,
            readback_ms,
            readback_max_ms,
            encode_ms,
            encode_max_ms,
            audio_blocks_per_second: rate(take(&self.mixed)),
            audio_late_blocks: take(&self.audio_late),
            audio_dropped: take(&self.audio_dropped),
            items: self.items.load(Ordering::Relaxed),
            audible: self.audible.load(Ordering::Relaxed),
            ..StatsReport::default()
        }
    }
}

/// Frames each source presented a second, over `seconds`, by source ID; counters start over.
pub(crate) type SourceCounter = Arc<dyn Fn(f64) -> IndexMap<String, SourceStats> + Send + Sync>;

/// Where reports go, and how often: kept by the runtime across pipelines.
pub(crate) struct Reporting {
    /// The interval in milliseconds; 0 reports nothing.
    pub(crate) interval_ms: AtomicU64,
    pub(crate) reports: watch::Sender<Option<StatsReport>>,
    pub(crate) sources: SourceCounter,
}

/// Reports every interval, while the interval is set, until `stop` is set.
pub(crate) fn report_every(
    stats: &Stats,
    frame: FrameInfo,
    outputs: &Outputs,
    reporting: &Reporting,
    stop: &std::sync::atomic::AtomicBool,
) {
    let mut since = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(50));
        let interval = Duration::from_millis(reporting.interval_ms.load(Ordering::Relaxed));
        if interval.is_zero() {
            since = Instant::now();
            continue;
        }
        if since.elapsed() >= interval {
            let now = Instant::now();
            let elapsed = now - since;
            let mut report = stats.take(elapsed);
            report.frame = frame;
            report.encoder = outputs.encoder();
            report.outputs = outputs.stats(elapsed.as_secs_f64());
            report.sources = (reporting.sources)(elapsed.as_secs_f64());
            reporting.reports.send_replace(Some(report));
            since = now;
        }
    }
}
