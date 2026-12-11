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
/// The loudest sample a source may push, about +36 dBFS: anything louder is a fault, not sound.
const MAX_SAMPLE: f32 = 64.0;

/// A sample fit to mix: silence for NaN or infinity (one would poison every filter's state after
/// it for good), and clamped to [`MAX_SAMPLE`].
fn clean(sample: f32) -> f32 {
    if sample.is_finite() { sample.clamp(-MAX_SAMPLE, MAX_SAMPLE) } else { 0.0 }
}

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
    /// Which handle may push: as [`crate::VideoOutput`]'s epoch.
    epoch: std::sync::atomic::AtomicU64,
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
    epoch: u64,
}

impl AudioOutput {
    /// Queues interleaved samples with `channels` channels at `rate` Hz. Mono is played on both
    /// sides; channels past the second are dropped. The mixer plays them in the order pushed.
    pub fn push_interleaved(&self, samples: &[f32], channels: usize, rate: u32) {
        if channels == 0 || rate == 0 || !self.current() {
            return;
        }
        let stereo = samples.chunks_exact(channels).map(|frame| match frame {
            [mono] => [clean(*mono), clean(*mono)],
            [left, right, ..] => [clean(*left), clean(*right)],
            [] => [0.0, 0.0],
        });
        let mut ring = self.ring.ring.lock().expect("audio ring");
        let Ring { frames, resampler, .. } = &mut *ring;
        // Trimmed as it grows: a push at a very low rate resamples to many more frames than it holds.
        resampler.run(rate, stereo, |frame| {
            if frames.len() == CAPACITY_FRAMES {
                frames.pop_front();
            }
            frames.push_back(frame);
        });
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

    fn current(&self) -> bool {
        self.ring.epoch.load(std::sync::atomic::Ordering::Acquire) == self.epoch
    }

    /// The same buffer for a new handle: from now on only the returned output pushes. Emptied.
    pub(crate) fn renew(&self) -> Self {
        let epoch = self.ring.epoch.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
        let renewed = Self { ring: Arc::clone(&self.ring), epoch };
        renewed.clear();
        renewed
    }

    /// Drops everything queued, as when playback restarts.
    pub fn clear(&self) {
        if !self.current() {
            return;
        }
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

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    /// Everything buffered, in order, ignoring the prebuffer.
    fn drain(output: &AudioOutput) -> Vec<[f32; 2]> {
        output.ring.ring.lock().expect("audio ring").frames.iter().copied().collect()
    }

    fn sample() -> impl Strategy<Value = f32> {
        prop_oneof![
            8 => -1.0f32..1.0,
            1 => any::<f32>(),
            1 => Just(f32::NAN),
            1 => Just(f32::INFINITY),
        ]
    }

    /// Interleaved stereo input split into pushes of the given sizes.
    fn pushes(frames: &[[f32; 2]], sizes: &[usize]) -> Vec<Vec<f32>> {
        let mut out = Vec::new();
        let mut rest = frames;
        for size in sizes.iter().map(|size| size % 300 + 1).cycle() {
            if rest.is_empty() {
                break;
            }
            let (now, later) = rest.split_at(size.min(rest.len()));
            out.push(now.iter().flatten().copied().collect());
            rest = later;
        }
        out
    }

    proptest! {
        /// However a source chunks its sound, the ring holds the same frames: the resampler carries
        /// its position across pushes.
        #[test]
        fn chunking_does_not_change_the_sound(
            frames in prop::collection::vec([-1.0f32..1.0, -1.0f32..1.0], 0..2000),
            sizes in prop::collection::vec(any::<usize>(), 1..10),
            rate in prop_oneof![Just(48_000u32), Just(44_100), Just(22_050), Just(96_000), 8_000u32..192_000],
        ) {
            let whole = AudioOutput::default();
            whole.push_interleaved(&frames.iter().flatten().copied().collect::<Vec<_>>(), 2, rate);
            let chunked = AudioOutput::default();
            for push in pushes(&frames, &sizes) {
                chunked.push_interleaved(&push, 2, rate);
            }
            let (expected, actual) = (drain(&whole), drain(&chunked));
            prop_assert_eq!(expected.len(), actual.len());
            for (expected, actual) in expected.iter().zip(&actual) {
                prop_assert!((expected[0] - actual[0]).abs() < 1e-5 && (expected[1] - actual[1]).abs() < 1e-5);
            }
        }

        /// Resampling makes about `rate`/48 kHz times as many frames, each between its neighbours
        /// (linear interpolation never overshoots).
        #[test]
        fn resampling_keeps_length_and_range(
            frames in prop::collection::vec([-1.0f32..1.0, -1.0f32..1.0], 2..3000),
            rate in 8_000u32..192_000,
        ) {
            let output = AudioOutput::default();
            output.push_interleaved(&frames.iter().flatten().copied().collect::<Vec<_>>(), 2, rate);
            let resampled = drain(&output);
            let expected = (frames.len() - 1) as f64 * f64::from(SAMPLE_RATE) / f64::from(rate);
            prop_assert!((resampled.len() as f64 - expected).abs() <= 2.0, "{} frames for {expected}", resampled.len());
            let (low, high) = frames.iter().flatten().fold((f32::MAX, f32::MIN), |(low, high), sample| (low.min(*sample), high.max(*sample)));
            prop_assert!(resampled.iter().flatten().all(|sample| *sample >= low - 1e-6 && *sample <= high + 1e-6));
        }

        /// Whatever a source pushes (NaN, infinity, any channel count or rate), what the ring holds is
        /// finite, within the sample bound, and never more than its capacity.
        #[test]
        fn the_ring_holds_only_bounded_finite_samples(
            samples in prop::collection::vec(sample(), 0..4000),
            channels in 1usize..8,
            rate in prop_oneof![1u32..1000, 8_000u32..400_000],
        ) {
            let output = AudioOutput::default();
            output.push_interleaved(&samples, channels, rate);
            let held = drain(&output);
            prop_assert!(held.len() <= CAPACITY_FRAMES);
            prop_assert!(held.iter().flatten().all(|sample| sample.is_finite() && sample.abs() <= MAX_SAMPLE));
        }

        /// The mixer pulls what was pushed, in order, once the prebuffer is reached; after running dry
        /// it waits for a prebuffer again.
        #[test]
        fn pulls_return_pushed_frames_in_order(
            frames in prop::collection::vec([-1.0f32..1.0, -1.0f32..1.0], 0..6000),
            pull in 1usize..3000,
        ) {
            let output = AudioOutput::default();
            output.push_interleaved(&frames.iter().flatten().copied().collect::<Vec<_>>(), 2, SAMPLE_RATE);
            let mut pulled = Vec::new();
            let mut buffer = vec![[0.0f32; 2]; pull];
            loop {
                let count = output.ring.pull(&mut buffer);
                pulled.extend_from_slice(&buffer[..count]);
                if count < pull {
                    break;
                }
            }
            let expected: Vec<[f32; 2]> = if frames.len() < PREBUFFER_FRAMES { Vec::new() } else { frames.clone() };
            prop_assert_eq!(pulled, expected);
        }
    }

    /// One push at 1 Hz used to resample to 48,000 frames per input frame before trimming: a
    /// second of input queued gigabytes.
    #[test]
    fn a_very_low_rate_stays_within_capacity() {
        let output = AudioOutput::default();
        output.push_interleaved(&vec![0.5; 2 * 2000], 2, 1);
        assert_eq!(drain(&output).len(), CAPACITY_FRAMES);
    }
}
