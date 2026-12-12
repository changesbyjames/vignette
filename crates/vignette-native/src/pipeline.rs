//! The pipeline a show's setup starts: the compositor on the frame clock, the mixer on the block
//! clock, both from one start instant, and the encoder they feed, which feeds the outputs.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tokio::sync::Semaphore;
use vignette_native_process::protocol::{Encoding, FrameInfo, OutputConfig};
use vignette_target::stream::Canvas;

use crate::compositor::Compositor;
use crate::gpu::Gpu;
use crate::output::{self, Board, EncoderSettings, Media, Outputs, VIDEO_TIME_BASE};
use crate::preview::PreviewSink;
use crate::state::Shared;
use crate::stats::{Reporting, Stats};

/// The frame size the pipeline renders: the setup's canvas, rounded to even numbers for 4:2:0,
/// and scaled down to fit within `largest` (the GPU's largest texture) if it does not.
pub(crate) fn frame_size(canvas: &Canvas, largest: u32) -> (u32, u32) {
    fit(canvas.width, canvas.height, largest)
}

/// `width` × `height`, rounded to even numbers, scaled down to fit within `largest`.
fn fit(width: f64, height: f64, largest: u32) -> (u32, u32) {
    let largest = f64::from(largest.max(2) & !1);
    let (width, height) = (width.max(1.0), height.max(1.0));
    let scale = (largest / width).min(largest / height).min(1.0);
    let even = |value: f64| (((value * scale).round().clamp(2.0, largest) as u32) + 1).min(largest as u32) & !1;
    (even(width), even(height))
}

/// The pipeline's frame rate: the canvas's, or 30.
pub(crate) fn frame_rate(canvas: &Canvas) -> f64 {
    bounded_rate(canvas.frame_rate)
}

fn bounded_rate(rate: Option<f64>) -> f64 {
    rate.filter(|rate| rate.is_finite() && *rate > 0.0).unwrap_or(30.0).clamp(1.0, 240.0)
}

/// The frame the program is composited and encoded at: the encoding's size and rate where it
/// gives them, else the canvas's.
pub(crate) fn program_frame(canvas: &Canvas, encoding: Option<&Encoding>, largest: u32) -> FrameInfo {
    let (width, height) = match encoding.and_then(|encoding| encoding.width.zip(encoding.height)) {
        Some((width, height)) => fit(f64::from(width), f64::from(height), largest),
        None => frame_size(canvas, largest),
    };
    let rate = match encoding.and_then(|encoding| encoding.frame_rate) {
        Some(rate) => bounded_rate(Some(rate)),
        None => frame_rate(canvas),
    };
    FrameInfo { width, height, rate }
}

/// The media channel also carries audio. Admit only this many raw pictures at once, including
/// the one being encoded. Three tightly packed 4K NV12 pictures occupy about 36 MiB.
const VIDEO_IN_FLIGHT: usize = 3;

pub(crate) struct Pipeline {
    stop: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
    encoder: JoinHandle<()>,
    outputs: Arc<Outputs>,
    media: Option<SyncSender<Media>>,
}

impl Pipeline {
    pub(crate) fn start(
        gpu: &Gpu,
        shared: &Arc<Shared>,
        canvas: &Canvas,
        encoding: Option<&Encoding>,
        board: &Arc<Board>,
        preview: Option<PreviewSink>,
        reporting: &Arc<Reporting>,
    ) -> Self {
        let stats = Arc::new(Stats::default());
        let frame = program_frame(canvas, encoding, gpu.device.limits().max_texture_dimension_2d);
        let (width, height, rate) = (frame.width, frame.height, frame.rate);
        let layout = [canvas.width as f32, canvas.height as f32];
        if encoding.is_none()
            && (f64::from(width) < canvas.width.round() - 1.0 || f64::from(height) < canvas.height.round() - 1.0)
        {
            tracing::warn!(
                "the {}x{} canvas is larger than the GPU's largest texture; rendering {width}x{height}",
                canvas.width,
                canvas.height
            );
        }
        let defaults = Encoding::default();
        let encoding = encoding.unwrap_or(&defaults);
        let settings = EncoderSettings {
            width,
            height,
            frame_rate: rate,
            video_bitrate: encoding.video_kbps as usize * 1000,
            audio_bitrate: encoding.audio_kbps as usize * 1000,
            keyframe_seconds: if encoding.keyframe_seconds.is_finite() && encoding.keyframe_seconds > 0.0 {
                encoding.keyframe_seconds
            } else {
                2.0
            },
            encoder: encoding.encoder.clone(),
        };
        let outputs = Outputs::new(Arc::clone(board));
        let stop = Arc::new(AtomicBool::new(false));
        let start = Instant::now();
        let (sender, receiver) = std::sync::mpsc::sync_channel::<Media>(256);
        let encoder = output::spawn(settings, receiver, Arc::clone(&outputs), Arc::clone(&stats));
        let compositor = {
            let (gpu, shared, stop, sender) = (gpu.clone(), Arc::clone(shared), Arc::clone(&stop), sender.clone());
            let (stats, outputs) = (Arc::clone(&stats), Arc::clone(&outputs));
            std::thread::Builder::new()
                .name("vignette-compositor".into())
                .spawn(move || {
                    let clock = Clock { start, rate };
                    let output = Program { sender: &sender, outputs: &outputs };
                    composite(gpu, &shared, (width, height, layout), clock, &output, preview, &stop, &stats);
                })
                .expect("spawn the compositor")
        };
        let mixer = {
            let (shared, stop, stats, sender) =
                (Arc::clone(shared), Arc::clone(&stop), Arc::clone(&stats), sender.clone());
            std::thread::Builder::new()
                .name("vignette-mixer".into())
                .spawn(move || crate::audio::mixer::run(&shared, start, Some(&sender), &stop, &stats))
                .expect("spawn the mixer")
        };
        let reporter = {
            let (stop, stats, outputs, reporting) =
                (Arc::clone(&stop), Arc::clone(&stats), Arc::clone(&outputs), Arc::clone(reporting));
            std::thread::Builder::new()
                .name("vignette-stats".into())
                .spawn(move || crate::stats::report_every(&stats, frame, &outputs, &reporting, &stop))
                .expect("spawn the statistics reporter")
        };
        Self { stop, workers: vec![compositor, mixer, reporter], encoder, outputs, media: Some(sender) }
    }

    /// Converges the outputs to `outputs`, leaving the others as they are.
    pub(crate) fn set_outputs(&self, outputs: &[OutputConfig]) {
        self.outputs.set(outputs);
    }

    /// Stops composing and mixing, flushes the encoder, then finishes the outputs.
    pub(crate) fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for worker in self.workers {
            let _ = worker.join();
        }
        // The compositor's and mixer's senders are gone with them: the encoder flushes and ends.
        self.media.take();
        let _ = self.encoder.join();
        self.outputs.close();
    }
}

/// Where composited frames go: the encoder, while any output wants them.
struct Program<'a> {
    sender: &'a SyncSender<Media>,
    outputs: &'a Outputs,
}

/// The frame clock: frame `n` is due `n / rate` seconds after `start`.
struct Clock {
    start: Instant,
    rate: f64,
}

#[allow(clippy::too_many_arguments)]
fn composite(
    gpu: Gpu,
    shared: &Arc<Shared>,
    (width, height, layout): (u32, u32, [f32; 2]),
    Clock { start, rate }: Clock,
    output: &Program<'_>,
    preview: Option<PreviewSink>,
    stop: &AtomicBool,
    stats: &Stats,
) {
    use std::sync::atomic::Ordering::Relaxed;

    let mut compositor = Compositor::new(gpu.clone(), width, height, layout);
    let permits = Arc::new(Semaphore::new(VIDEO_IN_FLIGHT));
    let mut frames: u64 = 0;
    while !stop.load(Ordering::Relaxed) {
        let due = start + Duration::from_secs_f64(frames as f64 / rate);
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
        let state = shared.current();
        let started = Instant::now();
        // Reserve space before conversion and readback. The preview and the frame clock keep
        // running when an overloaded encoder cannot take a picture.
        let permit = if output.outputs.active() {
            let permit = Arc::clone(&permits).try_acquire_owned().ok();
            if permit.is_none() {
                stats.video_dropped.fetch_add(1, Relaxed);
            }
            permit
        } else {
            None
        };
        let nv12 = compositor.render(&state, permit.is_some());
        if nv12.is_some() {
            stats.draw.record(started.elapsed().saturating_sub(compositor.last_readback));
            stats.readback.record(compositor.last_readback);
        } else {
            stats.draw.record(started.elapsed());
        }
        stats.frames.fetch_add(1, Relaxed);
        stats.items.store(state.items.len() as u64, Relaxed);
        if let Some(preview) = &preview {
            preview.show(&gpu, compositor.canvas());
        }
        shared.rendered.send_if_modified(|rendered| {
            let changed = *rendered != state.revision;
            *rendered = state.revision;
            changed
        });
        if let (Some(frame), Some(permit)) = (nv12, permit) {
            let pts = (frames as f64 / rate * f64::from(VIDEO_TIME_BASE)).round() as i64;
            if output.sender.try_send(Media::Video { pts, frame, _permit: permit }).is_err() {
                stats.video_dropped.fetch_add(1, Relaxed);
                tracing::debug!("encoder busy: dropped a frame");
            }
        }
        frames += 1;
        // Behind by more than a frame: skip to the current one, as a live encoder must.
        let now_frame = (Instant::now().saturating_duration_since(start).as_secs_f64() * rate) as u64;
        if now_frame > frames {
            stats.late.fetch_add(now_frame - frames, Relaxed);
            frames = now_frame;
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        /// Frames are even, at least 2 × 2, within the largest texture, and keep the canvas's aspect
        /// when scaled down to fit.
        #[test]
        fn frame_sizes_are_even_and_fit(width in 0.001f64..100_000.0, height in 0.001f64..100_000.0, largest in prop_oneof![Just(8192u32), Just(16384), 64u32..20_000]) {
            let canvas = Canvas { width, height, frame_rate: None };
            let (frame_width, frame_height) = frame_size(&canvas, largest);
            prop_assert!(frame_width % 2 == 0 && frame_height % 2 == 0);
            prop_assert!(frame_width >= 2 && frame_height >= 2);
            prop_assert!(frame_width <= largest && frame_height <= largest);
            // Each side is the canvas's, scaled to fit, within the rounding to even pixels.
            let scale = (f64::from(largest & !1) / width.max(1.0)).min(f64::from(largest & !1) / height.max(1.0)).min(1.0);
            let near = |frame: u32, side: f64| f64::from(frame) <= (side.max(1.0) * scale).max(2.0) + 2.0 && f64::from(frame) + 2.0 >= (side * scale).min(f64::from(largest & !1));
            prop_assert!(near(frame_width, width), "{frame_width} for {width} at {scale}");
            prop_assert!(near(frame_height, height), "{frame_height} for {height} at {scale}");
        }

        /// The frame rate is finite, positive and bounded whatever the setup says.
        #[test]
        fn frame_rates_are_bounded(rate in prop::option::of(any::<f64>())) {
            let canvas = Canvas { width: 1920.0, height: 1080.0, frame_rate: rate };
            let rate = frame_rate(&canvas);
            prop_assert!(rate.is_finite() && (1.0..=240.0).contains(&rate));
        }
    }
}
