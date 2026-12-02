//! The pipeline's statistics: counters the compositor, mixer and output add to, reported every
//! interval as one JSON line on stderr (`--stats <seconds>`), for tuning and for finding where a
//! show outgrows the machine.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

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

fn round(milliseconds: f64) -> f64 {
    (milliseconds * 100.0).round() / 100.0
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
    /// One report line: rates over `elapsed`, then every counter starts over.
    pub(crate) fn report(&self, elapsed: Duration) -> serde_json::Value {
        let seconds = elapsed.as_secs_f64().max(1e-3);
        let take = |counter: &AtomicU64| counter.swap(0, Ordering::Relaxed);
        let rate = |count: u64| round(count as f64 / seconds);
        let (draw, draw_longest) = self.draw.take();
        let (readback, readback_longest) = self.readback.take();
        let (encode, encode_longest) = self.encode.take();
        serde_json::json!({
            "stats": {
                "seconds": round(seconds),
                "fps": rate(take(&self.frames)),
                "lateFrames": take(&self.late),
                "drawMs": draw,
                "drawMaxMs": draw_longest,
                "readbackMs": readback,
                "readbackMaxMs": readback_longest,
                "encodedFps": rate(take(&self.encoded)),
                "encodeMs": encode,
                "encodeMaxMs": encode_longest,
                "videoDropped": take(&self.video_dropped),
                "audioDropped": take(&self.audio_dropped),
                "audioBlocksPerSecond": rate(take(&self.mixed)),
                "audioLateBlocks": take(&self.audio_late),
                "sourceFramesPerSecond": rate(crate::video::PRESENTED.swap(0, Ordering::Relaxed)),
                "items": self.items.load(Ordering::Relaxed),
                "audible": self.audible.load(Ordering::Relaxed),
            }
        })
    }
}

/// Writes a report line every `interval` until `stop` is set.
pub(crate) fn report_every(stats: &Stats, interval: Duration, stop: &std::sync::atomic::AtomicBool) {
    let mut since = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(50));
        if since.elapsed() >= interval {
            let now = Instant::now();
            eprintln!("{}", stats.report(now - since));
            since = now;
        }
    }
}
