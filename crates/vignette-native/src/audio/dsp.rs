//! A source channel's processing (its filters, volume, mono, balance, mute and sync offset) and the
//! show mix's limiter, block by block at [`SAMPLE_RATE`].

use std::collections::{HashMap, VecDeque};

use vignette_target::stream::{AudioChannel, AudioFilter, MixLimiter};

use super::SAMPLE_RATE;

/// The longest sync offset, as the schema allows (`MAX_SYNC_OFFSET_MS`).
const MAX_SYNC_OFFSET_MS: i64 = 20_000;

/// Decibels to a linear gain.
pub(crate) fn gain(db: f64) -> f32 {
    10f64.powf(db / 20.0) as f32
}

/// Linear level to decibels, with silence at -150 dB.
fn level_db(level: f32) -> f64 {
    if level <= 1e-8 { -150.0 } else { 20.0 * f64::from(level).log10() }
}

/// The one-pole coefficient for a time constant in milliseconds.
fn coefficient(ms: f64) -> f32 {
    if ms <= 0.0 { 0.0 } else { (-1.0 / (ms * 0.001 * f64::from(SAMPLE_RATE))).exp() as f32 }
}

/// The running state of one filter, kept by filter ID while the filter keeps its kind.
#[derive(Debug)]
enum FilterState {
    Compressor { envelope: f32 },
    Limiter { envelope: f32 },
    Gate { gain: f32, open: bool, held: f32 },
    Eq { low: [f32; 2], high_input: [f32; 2], high: [f32; 2] },
    Stateless,
}

impl FilterState {
    fn for_filter(filter: &AudioFilter) -> Self {
        match filter {
            AudioFilter::Compressor { .. } => Self::Compressor { envelope: 0.0 },
            AudioFilter::Limiter { .. } => Self::Limiter { envelope: 0.0 },
            AudioFilter::NoiseGate { .. } => Self::Gate { gain: 0.0, open: false, held: 0.0 },
            AudioFilter::Eq { .. } => Self::Eq { low: [0.0; 2], high_input: [0.0; 2], high: [0.0; 2] },
            AudioFilter::Gain { .. } | AudioFilter::NoiseSuppression { .. } => Self::Stateless,
        }
    }

    fn matches(&self, filter: &AudioFilter) -> bool {
        matches!(
            (self, filter),
            (Self::Compressor { .. }, AudioFilter::Compressor { .. })
                | (Self::Limiter { .. }, AudioFilter::Limiter { .. })
                | (Self::Gate { .. }, AudioFilter::NoiseGate { .. })
                | (Self::Eq { .. }, AudioFilter::Eq { .. })
                | (Self::Stateless, AudioFilter::Gain { .. } | AudioFilter::NoiseSuppression { .. })
        )
    }
}

fn filter_id(filter: &AudioFilter) -> &str {
    match filter {
        AudioFilter::Gain { id, .. }
        | AudioFilter::Compressor { id, .. }
        | AudioFilter::Limiter { id, .. }
        | AudioFilter::NoiseGate { id, .. }
        | AudioFilter::NoiseSuppression { id, .. }
        | AudioFilter::Eq { id, .. } => id,
    }
}

/// One source channel's state across blocks.
#[derive(Debug, Default)]
pub(crate) struct ChannelProcessor {
    filters: HashMap<String, FilterState>,
    delay: VecDeque<[f32; 2]>,
}

impl ChannelProcessor {
    /// Processes one block in place.
    pub(crate) fn process(&mut self, channel: &AudioChannel, block: &mut [[f32; 2]]) {
        self.filters.retain(|id, _| channel.filters.iter().any(|filter| filter_id(filter) == id));
        for filter in &channel.filters {
            let state = self
                .filters
                .entry(filter_id(filter).to_owned())
                .and_modify(|state| {
                    if !state.matches(filter) {
                        *state = FilterState::for_filter(filter);
                    }
                })
                .or_insert_with(|| FilterState::for_filter(filter));
            apply_filter(filter, state, block);
        }

        let volume = if channel.muted { 0.0 } else { gain(channel.volume_db) };
        // Balance from -1 (left) to 1 (right) attenuates the other side, as a pan pot does.
        let balance = channel.balance.clamp(-1.0, 1.0) as f32;
        let left_gain = volume * (1.0 - balance).min(1.0);
        let right_gain = volume * (1.0 + balance).min(1.0);
        for frame in block.iter_mut() {
            if channel.mono {
                let mono = (frame[0] + frame[1]) * 0.5;
                *frame = [mono, mono];
            }
            frame[0] *= left_gain;
            frame[1] *= right_gain;
        }

        // A positive sync offset delays the sound; a negative one cannot be honoured live.
        let delay = channel.sync_offset_ms.clamp(0, MAX_SYNC_OFFSET_MS) as usize * SAMPLE_RATE as usize / 1000;
        if delay > 0 || !self.delay.is_empty() {
            while self.delay.len() < delay {
                self.delay.push_back([0.0; 2]);
            }
            while self.delay.len() > delay {
                self.delay.pop_front();
            }
            for frame in block.iter_mut() {
                self.delay.push_back(*frame);
                *frame = self.delay.pop_front().unwrap_or([0.0; 2]);
            }
        }

        // Parameters outside the schema's ranges can still overflow: silence what did, and start
        // the filters afresh rather than carry the fault into every later block.
        if !finite(block) {
            silence_faults(block);
            *self = Self::default();
        }
    }
}

fn finite(block: &[[f32; 2]]) -> bool {
    block.iter().flatten().all(|sample| sample.is_finite())
}

pub(crate) fn silence_faults(block: &mut [[f32; 2]]) {
    block.iter_mut().flatten().filter(|sample| !sample.is_finite()).for_each(|sample| *sample = 0.0);
}

#[allow(clippy::too_many_lines)]
fn apply_filter(filter: &AudioFilter, state: &mut FilterState, block: &mut [[f32; 2]]) {
    match (filter, state) {
        (AudioFilter::Gain { db, .. }, _) => {
            let factor = gain(*db);
            block.iter_mut().for_each(|frame| frame.iter_mut().for_each(|sample| *sample *= factor));
        }
        (
            AudioFilter::Compressor { attack_ms, release_ms, ratio, threshold_db, output_db, .. },
            FilterState::Compressor { envelope },
        ) => {
            let attack = coefficient(*attack_ms);
            let release = coefficient(*release_ms);
            let slope = 1.0 - 1.0 / ratio.max(1.0);
            let output = gain(*output_db);
            for frame in block.iter_mut() {
                let peak = frame[0].abs().max(frame[1].abs());
                let coefficient = if peak > *envelope { attack } else { release };
                *envelope = peak + coefficient * (*envelope - peak);
                let over = level_db(*envelope) - threshold_db;
                let reduction = if over > 0.0 { gain(-over * slope) } else { 1.0 };
                frame[0] *= reduction * output;
                frame[1] *= reduction * output;
            }
        }
        (AudioFilter::Limiter { threshold_db, release_ms, .. }, FilterState::Limiter { envelope }) => {
            limit(block, envelope, *threshold_db, *release_ms);
        }
        (
            AudioFilter::NoiseGate { open_db, close_db, attack_ms, hold_ms, release_ms, .. },
            FilterState::Gate { gain: current, open, held },
        ) => {
            let attack_step = 1.0 / (attack_ms.max(0.1) * 0.001 * f64::from(SAMPLE_RATE)) as f32;
            let release_step = 1.0 / (release_ms.max(0.1) * 0.001 * f64::from(SAMPLE_RATE)) as f32;
            let hold = (hold_ms * 0.001 * f64::from(SAMPLE_RATE)) as f32;
            for frame in block.iter_mut() {
                let level = level_db(frame[0].abs().max(frame[1].abs()));
                if level >= *open_db {
                    *open = true;
                    *held = 0.0;
                } else if *open && level < *close_db {
                    *held += 1.0;
                    if *held >= hold {
                        *open = false;
                    }
                }
                *current = if *open { (*current + attack_step).min(1.0) } else { (*current - release_step).max(0.0) };
                frame[0] *= *current;
                frame[1] *= *current;
            }
        }
        (AudioFilter::Eq { low_db, mid_db, high_db, .. }, FilterState::Eq { low, high_input, high }) => {
            // Three bands split at 800 Hz and 5 kHz by one-pole filters, which sum back to the
            // input exactly, so a flat EQ is transparent.
            let low_coefficient = (-2.0 * std::f32::consts::PI * 800.0 / SAMPLE_RATE as f32).exp();
            let high_coefficient = (-2.0 * std::f32::consts::PI * 5000.0 / SAMPLE_RATE as f32).exp();
            let (low_gain, mid_gain, high_gain) = (gain(*low_db), gain(*mid_db), gain(*high_db));
            for frame in block.iter_mut() {
                for side in 0..2 {
                    let input = frame[side];
                    low[side] = input + low_coefficient * (low[side] - input);
                    high[side] = high_coefficient * (high[side] + input - high_input[side]);
                    high_input[side] = input;
                    let mid = input - low[side] - high[side];
                    frame[side] = low[side] * low_gain + mid * mid_gain + high[side] * high_gain;
                }
            }
        }
        // Noise suppression needs a speech model (OBS uses RNNoise or Speex); it passes through.
        _ => {}
    }
}

/// A peak limiter: instant attack, `release_ms` release.
fn limit(block: &mut [[f32; 2]], envelope: &mut f32, threshold_db: f64, release_ms: f64) {
    let threshold = gain(threshold_db);
    let release = coefficient(release_ms);
    for frame in block.iter_mut() {
        let peak = frame[0].abs().max(frame[1].abs());
        *envelope = if peak > *envelope { peak } else { peak + release * (*envelope - peak) };
        if *envelope > threshold {
            let reduction = threshold / *envelope;
            frame[0] *= reduction;
            frame[1] *= reduction;
        }
    }
}

/// The show mix's limiter state.
#[derive(Debug, Default)]
pub(crate) struct MixLimiterState {
    envelope: f32,
}

impl MixLimiterState {
    pub(crate) fn process(&mut self, limiter: &MixLimiter, block: &mut [[f32; 2]]) {
        silence_faults(block);
        limit(block, &mut self.envelope, limiter.threshold_db, limiter.release_ms);
        if !self.envelope.is_finite() || !finite(block) {
            silence_faults(block);
            self.envelope = 0.0;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use proptest::prelude::*;
    use vignette_target::stream::AudioMonitor;

    use super::*;

    fn channel(filters: Vec<AudioFilter>) -> AudioChannel {
        AudioChannel {
            balance: 0.0,
            filters,
            monitor: AudioMonitor::Off,
            mono: false,
            muted: false,
            sync_offset_ms: 0,
            tracks: vec![NonZeroU64::new(1).expect("one")],
            volume_db: 0.0,
        }
    }

    /// Any filter, with parameters in the schema's ranges.
    fn filter() -> impl Strategy<Value = AudioFilter> {
        let id = "[a-c]";
        prop_oneof![
            (id, -30.0f64..30.0).prop_map(|(id, db)| AudioFilter::Gain { id, db }),
            (id, 1.0f64..1000.0, 1.0f64..1000.0, 1.0f64..32.0, -60.0f64..0.0, -32.0f64..32.0).prop_map(
                |(id, attack_ms, release_ms, ratio, threshold_db, output_db)| AudioFilter::Compressor {
                    id,
                    attack_ms,
                    release_ms,
                    ratio,
                    threshold_db,
                    output_db
                }
            ),
            (id, -60.0f64..0.0, 1.0f64..1000.0).prop_map(|(id, threshold_db, release_ms)| AudioFilter::Limiter {
                id,
                threshold_db,
                release_ms
            }),
            (id, -60.0f64..0.0, -60.0f64..0.0, 1.0f64..1000.0, 1.0f64..1000.0, 1.0f64..1000.0).prop_map(
                |(id, open_db, close_db, attack_ms, hold_ms, release_ms)| AudioFilter::NoiseGate {
                    id,
                    open_db,
                    close_db,
                    attack_ms,
                    hold_ms,
                    release_ms
                }
            ),
            (id, -60.0f64..0.0).prop_map(|(id, level_db)| AudioFilter::NoiseSuppression { id, level_db }),
            (id, -20.0f64..20.0, -20.0f64..20.0, -20.0f64..20.0)
                .prop_map(|(id, low_db, mid_db, high_db)| AudioFilter::Eq { id, low_db, mid_db, high_db }),
        ]
    }

    /// A channel with parameters in the schema's ranges.
    fn any_channel() -> impl Strategy<Value = AudioChannel> {
        (
            prop::collection::vec(filter(), 0..5),
            -100.0f64..26.0,
            -1.0f64..1.0,
            any::<bool>(),
            any::<bool>(),
            -950i64..20_000,
        )
            .prop_map(|(filters, volume_db, balance, mono, muted, sync_offset_ms)| AudioChannel {
                volume_db,
                balance,
                mono,
                muted,
                sync_offset_ms,
                ..channel(filters)
            })
    }

    fn block(samples: &[f32]) -> Vec<[f32; 2]> {
        samples.chunks_exact(2).map(|pair| [pair[0], pair[1]]).collect()
    }

    proptest! {
        /// In-range parameters and samples as loud as a source may push: every output is finite,
        /// block after block, while the channel's settings change between blocks.
        #[test]
        fn processing_stays_finite(
            channels in prop::collection::vec(any_channel(), 1..6),
            samples in prop::collection::vec(-64.0f32..64.0, 0..4096),
        ) {
            let mut processor = ChannelProcessor::default();
            for channel in &channels {
                let mut frames = block(&samples);
                processor.process(channel, &mut frames);
                prop_assert!(finite(&frames));
            }
        }

        /// A NaN or infinity reaching a channel (say, from a plugin that bypasses the ring) is
        /// silenced, and the filters recover: the next clean block is finite.
        #[test]
        fn a_fault_does_not_poison_later_blocks(
            channel in any_channel(),
            fault in prop_oneof![Just(f32::NAN), Just(f32::INFINITY), Just(f32::NEG_INFINITY)],
            at in 0usize..1024,
        ) {
            let mut processor = ChannelProcessor::default();
            let mut faulty = vec![[0.25f32, -0.25]; 1024];
            faulty[at] = [fault, fault];
            processor.process(&channel, &mut faulty);
            prop_assert!(finite(&faulty));
            let mut clean = vec![[0.25f32, -0.25]; 1024];
            processor.process(&channel, &mut clean);
            prop_assert!(finite(&clean));
        }

        /// The limiter's attack is instant: nothing leaves it above its threshold.
        #[test]
        fn the_limiter_holds_its_threshold(
            threshold_db in -60.0f64..0.0,
            release_ms in 1.0f64..1000.0,
            samples in prop::collection::vec(-64.0f32..64.0, 2..4096),
        ) {
            let mut frames = block(&samples);
            let mut envelope = 0.0;
            limit(&mut frames, &mut envelope, threshold_db, release_ms);
            let threshold = gain(threshold_db);
            prop_assert!(frames.iter().flatten().all(|sample| sample.abs() <= threshold * 1.0001));
        }

        /// The mix limiter holds too, and turns faults into silence.
        #[test]
        fn the_mix_limiter_holds_and_recovers(
            threshold_db in -60.0f64..0.0,
            samples in prop::collection::vec(prop_oneof![9 => -64.0f32..64.0, 1 => Just(f32::NAN)], 2..2048),
        ) {
            let mut state = MixLimiterState::default();
            let limiter = MixLimiter { threshold_db, release_ms: 60.0 };
            let mut frames = block(&samples);
            state.process(&limiter, &mut frames);
            let threshold = gain(threshold_db);
            prop_assert!(frames.iter().flatten().all(|sample| sample.is_finite() && sample.abs() <= threshold * 1.0001));
        }

        /// A flat EQ is transparent: its three bands sum back to the input.
        #[test]
        fn a_flat_eq_is_transparent(samples in prop::collection::vec(-1.0f32..1.0, 2..4096)) {
            let mut processor = ChannelProcessor::default();
            let eq = AudioFilter::Eq { id: "eq".into(), low_db: 0.0, mid_db: 0.0, high_db: 0.0 };
            let mut frames = block(&samples);
            processor.process(&channel(vec![eq]), &mut frames);
            for (output, input) in frames.iter().flatten().zip(&samples) {
                prop_assert!((output - input).abs() < 1e-4, "{output} for {input}");
            }
        }

        /// A positive sync offset delays the sound by exactly that many frames, across blocks.
        #[test]
        fn the_sync_offset_is_an_exact_delay(
            offset_ms in 0i64..100,
            samples in prop::collection::vec(-1.0f32..1.0, 2..8192),
            block_frames in 1usize..2048,
        ) {
            let mut processor = ChannelProcessor::default();
            let channel = AudioChannel { sync_offset_ms: offset_ms, ..channel(Vec::new()) };
            let input = block(&samples);
            let mut output = Vec::new();
            for chunk in input.chunks(block_frames) {
                let mut frames = chunk.to_vec();
                processor.process(&channel, &mut frames);
                output.extend(frames);
            }
            let delay = offset_ms as usize * SAMPLE_RATE as usize / 1000;
            for (index, frame) in output.iter().enumerate() {
                let expected = if index < delay { [0.0, 0.0] } else { input[index - delay] };
                prop_assert_eq!(*frame, expected);
            }
        }

        /// Mute silences; mono makes both sides equal; full balance silences the other side; the
        /// gain filter scales exactly.
        #[test]
        fn the_channel_controls_do_what_they_say(
            samples in prop::collection::vec(-1.0f32..1.0, 2..2048),
            db in -30.0f64..30.0,
        ) {
            let run = |channel: AudioChannel| {
                let mut frames = block(&samples);
                ChannelProcessor::default().process(&channel, &mut frames);
                frames
            };
            let muted = run(AudioChannel { muted: true, ..channel(Vec::new()) });
            let mono = run(AudioChannel { mono: true, ..channel(Vec::new()) });
            let left = run(AudioChannel { balance: -1.0, ..channel(Vec::new()) });
            let right = run(AudioChannel { balance: 1.0, ..channel(Vec::new()) });
            prop_assert!(muted.iter().flatten().all(|sample| *sample == 0.0));
            prop_assert!(mono.iter().all(|frame| frame[0] == frame[1]));
            prop_assert!(left.iter().all(|frame| frame[1] == 0.0));
            prop_assert!(right.iter().all(|frame| frame[0] == 0.0));
            let scaled = run(channel(vec![AudioFilter::Gain { id: "g".into(), db }]));
            for (output, input) in scaled.iter().flatten().zip(&samples) {
                prop_assert!((output - input * gain(db)).abs() <= 1e-6 * gain(db).max(1.0));
            }
        }
    }

    /// Outside the schema's range, a sync offset used to overflow (`usize` multiplication) or ask
    /// for a buffer of hours.
    #[test]
    fn an_out_of_range_sync_offset_is_clamped() {
        let mut processor = ChannelProcessor::default();
        let channel = AudioChannel { sync_offset_ms: i64::MAX, ..channel(Vec::new()) };
        let mut frames = vec![[0.5f32; 2]; 1024];
        processor.process(&channel, &mut frames);
        assert_eq!(processor.delay.len(), MAX_SYNC_OFFSET_MS as usize * SAMPLE_RATE as usize / 1000);
    }
}
