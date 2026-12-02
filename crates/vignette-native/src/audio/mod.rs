//! A source's sound: the PCM its handle pushes, buffered for the mixer, and the mixer itself.

pub(crate) mod dsp;
pub(crate) mod mixer;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// The mix's sample rate.
pub const SAMPLE_RATE: u32 = 48_000;
/// Frames per mixed block: one AAC frame.
pub const BLOCK_FRAMES: usize = 1024;
/// The most a source buffers before its oldest samples are dropped: half a second.
const CAPACITY_FRAMES: usize = SAMPLE_RATE as usize / 2;
/// A source starts (and, after running dry, restarts) playing once this much is buffered, so the
/// bursts sources push in do not leave gaps.
const PREBUFFER_FRAMES: usize = BLOCK_FRAMES * 2;

#[derive(Debug, Default)]
struct Ring {
    frames: VecDeque<[f32; 2]>,
    playing: bool,
    resampler: Resampler,
}

/// The samples one source has pushed and the mixer has not taken yet.
#[derive(Debug, Default)]
pub(crate) struct AudioRing {
    ring: Mutex<Ring>,
}

impl AudioRing {
    /// Fills `out` with what is buffered, from the start; returns how many frames it filled.
    pub(crate) fn pull(&self, out: &mut [[f32; 2]]) -> usize {
        let mut ring = self.ring.lock().expect("audio ring");
        if !ring.playing {
            if ring.frames.len() < PREBUFFER_FRAMES {
                return 0;
            }
            ring.playing = true;
        }
        let count = out.len().min(ring.frames.len());
        for (slot, frame) in out.iter_mut().zip(ring.frames.drain(..count)) {
            *slot = frame;
        }
        // Ran dry: wait for a prebuffer again rather than play in fragments.
        if count < out.len() {
            ring.playing = false;
            tracing::debug!("audio underrun: {count} of {} frames", out.len());
        }
        count
    }
}

/// Where a source's handle pushes its sound. Cloning shares the buffer.
#[derive(Debug, Clone, Default)]
pub struct AudioOutput {
    pub(crate) ring: Arc<AudioRing>,
}

impl AudioOutput {
    /// Queues interleaved samples with `channels` channels at `rate` Hz. Mono is played on both
    /// sides; channels past the second are dropped. The mixer plays them in the order pushed.
    pub fn push_interleaved(&self, samples: &[f32], channels: usize, rate: u32) {
        if channels == 0 || rate == 0 {
            return;
        }
        let stereo = samples.chunks_exact(channels).map(|frame| match frame {
            [mono] => [*mono, *mono],
            [left, right, ..] => [*left, *right],
            [] => [0.0, 0.0],
        });
        let mut ring = self.ring.ring.lock().expect("audio ring");
        let Ring { frames, resampler, .. } = &mut *ring;
        resampler.run(rate, stereo, |frame| frames.push_back(frame));
        let excess = frames.len().saturating_sub(CAPACITY_FRAMES);
        frames.drain(..excess);
    }

    /// Queues planar samples: one slice per channel, all the same length.
    pub fn push_planar(&self, planes: &[&[f32]], rate: u32) {
        let Some(first) = planes.first() else { return };
        let mut interleaved = Vec::with_capacity(first.len() * planes.len());
        for index in 0..first.len() {
            for plane in planes {
                interleaved.push(plane.get(index).copied().unwrap_or(0.0));
            }
        }
        self.push_interleaved(&interleaved, planes.len(), rate);
    }

    /// Drops everything queued, as when playback restarts.
    pub fn clear(&self) {
        let mut ring = self.ring.ring.lock().expect("audio ring");
        ring.frames.clear();
        ring.playing = false;
        ring.resampler = Resampler::default();
    }
}

/// Linear resampling to [`SAMPLE_RATE`], continuous across pushes.
#[derive(Debug, Default)]
struct Resampler {
    /// The last input frame, for interpolating across a push boundary.
    previous: Option<[f32; 2]>,
    /// Where the next output frame falls, in input frames after `previous`.
    position: f64,
}

impl Resampler {
    fn run(&mut self, rate: u32, input: impl Iterator<Item = [f32; 2]>, mut emit: impl FnMut([f32; 2])) {
        if rate == SAMPLE_RATE {
            input.for_each(emit);
            return;
        }
        let step = f64::from(rate) / f64::from(SAMPLE_RATE);
        for frame in input {
            let Some(previous) = self.previous else {
                self.previous = Some(frame);
                emit(frame);
                self.position = step;
                continue;
            };
            while self.position <= 1.0 {
                let t = self.position as f32;
                emit([previous[0] + (frame[0] - previous[0]) * t, previous[1] + (frame[1] - previous[1]) * t]);
                self.position += step;
            }
            self.position -= 1.0;
            self.previous = Some(frame);
        }
    }
}
