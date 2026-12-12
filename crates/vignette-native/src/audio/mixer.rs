//! The mixer: every [`BLOCK_FRAMES`] frames on the pipeline's clock, the audible channels, each
//! through its processing, summed, then the show mix's volume and limiter.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant};

use super::dsp::{ChannelProcessor, MixLimiterState, gain, silence_faults};
use super::{BLOCK_FRAMES, SAMPLE_RATE};
use crate::output::Media;
use crate::state::Shared;
use crate::stats::Stats;

pub(crate) fn run(
    shared: &Arc<Shared>,
    start: Instant,
    output: Option<&SyncSender<Media>>,
    stop: &AtomicBool,
    stats: &Stats,
) {
    let mut processors: HashMap<String, ChannelProcessor> = HashMap::new();
    let mut limiter = MixLimiterState::default();
    let mut scratch = vec![[0.0f32; 2]; BLOCK_FRAMES];
    let mut blocks: u64 = 0;
    while !stop.load(Ordering::Relaxed) {
        let due = start + Duration::from_secs_f64((blocks * BLOCK_FRAMES as u64) as f64 / f64::from(SAMPLE_RATE));
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
        let state = shared.current();
        let mut mix = vec![[0.0f32; 2]; BLOCK_FRAMES];
        for input in &state.audio {
            scratch.fill([0.0; 2]);
            input.ring.pull(&mut scratch);
            processors.entry(input.source_id.clone()).or_default().process(&input.channel, &mut scratch);
            for (sum, frame) in mix.iter_mut().zip(&scratch) {
                sum[0] += frame[0];
                sum[1] += frame[1];
            }
        }
        processors.retain(|id, _| state.audio.iter().any(|input| &input.source_id == id));
        for ring in &state.silent {
            ring.pull(&mut scratch);
        }
        if let Some(show_mix) = &state.mix {
            let volume = gain(show_mix.volume_db);
            mix.iter_mut().for_each(|frame| frame.iter_mut().for_each(|sample| *sample *= volume));
            if let Some(show_limiter) = &show_mix.limiter {
                limiter.process(show_limiter, &mut mix);
            }
        }
        // The encoder must never see NaN or infinity, whatever the parameters.
        silence_faults(&mut mix);
        if let Some(output) = output {
            let pts = (blocks * BLOCK_FRAMES as u64) as i64;
            if output.try_send(Media::Audio { pts, samples: mix }).is_err() {
                stats.audio_dropped.fetch_add(1, Ordering::Relaxed);
                tracing::debug!("output busy: dropped an audio block");
            }
        }
        stats.mixed.fetch_add(1, Ordering::Relaxed);
        stats.audible.store(state.audio.len() as u64, Ordering::Relaxed);
        blocks += 1;
        // After a stall, skip ahead rather than mix a burst of late blocks.
        let behind = Instant::now().saturating_duration_since(due);
        if behind > Duration::from_millis(500) {
            let skipped = (behind.as_secs_f64() * f64::from(SAMPLE_RATE) / BLOCK_FRAMES as f64) as u64;
            stats.audio_late.fetch_add(skipped, Ordering::Relaxed);
            blocks += skipped;
        }
    }
}
