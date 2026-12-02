//! The pipeline a show's setup starts: the compositor on the frame clock, the mixer on the block
//! clock, both from one start instant, and the output they feed.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tokio::sync::watch;
use vignette_target::status::Connection;
use vignette_target::stream::Canvas;

use crate::compositor::Compositor;
use crate::gpu::Gpu;
use crate::output::{self, Media, OutputOptions, VIDEO_TIME_BASE};
use crate::preview::PreviewSink;
use crate::state::Shared;

/// The canvas size the pipeline renders: the setup's, rounded to even numbers for 4:2:0.
pub(crate) fn frame_size(canvas: &Canvas) -> (u32, u32) {
    let even = |value: f64| ((value.round().max(2.0) as u32) + 1) & !1;
    (even(canvas.width), even(canvas.height))
}

/// The pipeline's frame rate: the canvas's, or 30.
pub(crate) fn frame_rate(canvas: &Canvas) -> f64 {
    canvas.frame_rate.filter(|rate| rate.is_finite() && *rate > 0.0).unwrap_or(30.0).clamp(1.0, 240.0)
}

pub(crate) struct Pipeline {
    stop: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
    output: Option<JoinHandle<()>>,
}

impl Pipeline {
    pub(crate) fn start(
        gpu: &Gpu,
        shared: &Arc<Shared>,
        canvas: &Canvas,
        output: Option<OutputOptions>,
        preview: Option<PreviewSink>,
        connection: watch::Sender<Option<Connection>>,
    ) -> Self {
        let (width, height) = frame_size(canvas);
        let rate = frame_rate(canvas);
        let stop = Arc::new(AtomicBool::new(false));
        let start = Instant::now();
        let (sender, output_thread) = match output {
            Some(options) => {
                let (sender, receiver) = std::sync::mpsc::sync_channel::<Media>(256);
                (Some(sender), Some(output::spawn(options, width, height, rate, receiver, connection)))
            }
            None => (None, None),
        };
        let compositor = {
            let (gpu, shared, stop, sender) = (gpu.clone(), Arc::clone(shared), Arc::clone(&stop), sender.clone());
            std::thread::Builder::new()
                .name("vignette-compositor".into())
                .spawn(move || composite(gpu, &shared, width, height, rate, start, sender.as_ref(), preview, &stop))
                .expect("spawn the compositor")
        };
        let mixer = {
            let (shared, stop) = (Arc::clone(shared), Arc::clone(&stop));
            std::thread::Builder::new()
                .name("vignette-mixer".into())
                .spawn(move || crate::audio::mixer::run(&shared, start, sender.as_ref(), &stop))
                .expect("spawn the mixer")
        };
        Self { stop, workers: vec![compositor, mixer], output: output_thread }
    }

    /// Stops composing and mixing, then finishes the output.
    pub(crate) fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        for worker in self.workers {
            let _ = worker.join();
        }
        if let Some(output) = self.output {
            let _ = output.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn composite(
    gpu: Gpu,
    shared: &Arc<Shared>,
    width: u32,
    height: u32,
    rate: f64,
    start: Instant,
    output: Option<&SyncSender<Media>>,
    preview: Option<PreviewSink>,
    stop: &AtomicBool,
) {
    let mut compositor = Compositor::new(gpu.clone(), width, height);
    let mut frames: u64 = 0;
    while !stop.load(Ordering::Relaxed) {
        let due = start + Duration::from_secs_f64(frames as f64 / rate);
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
        let state = shared.current();
        let nv12 = compositor.render(&state, output.is_some());
        if let Some(preview) = &preview {
            preview.show(&gpu, compositor.canvas());
        }
        shared.rendered.send_if_modified(|rendered| {
            let changed = *rendered != state.revision;
            *rendered = state.revision;
            changed
        });
        if let (Some(output), Some(frame)) = (output, nv12) {
            let pts = (frames as f64 / rate * f64::from(VIDEO_TIME_BASE)).round() as i64;
            if output.try_send(Media::Video { pts, frame }).is_err() {
                tracing::debug!("output busy: dropped a frame");
            }
        }
        frames += 1;
        // Behind by more than a frame: skip to the current one, as a live encoder must.
        let now_frame = (Instant::now().saturating_duration_since(start).as_secs_f64() * rate) as u64;
        if now_frame > frames {
            frames = now_frame;
        }
    }
}
