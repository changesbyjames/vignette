//! A source channel's processing (its filters, volume, mono, balance, mute and sync offset) and the
//! show mix's limiter, block by block at [`SAMPLE_RATE`].

use std::collections::{HashMap, VecDeque};

use vignette_target::stream::{AudioChannel, AudioFilter, MixLimiter};

use super::SAMPLE_RATE;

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
        let delay = (channel.sync_offset_ms.max(0) as usize) * SAMPLE_RATE as usize / 1000;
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
    }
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
        limit(block, &mut self.envelope, limiter.threshold_db, limiter.release_ms);
    }
}
