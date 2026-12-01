//! A source's audio channel as OBS takes it: per-input audio and managed filters.

use serde_json::Value;

use crate::json::{JsonObject, number};
use crate::model::ObsAudioState;
use crate::stream::{AudioChannel, AudioFilter, AudioMonitor, Mix, Snapshot};

/// OBS's output tracks.
const OBS_TRACKS: [u64; 6] = [1, 2, 3, 4, 5, 6];
/// The quietest volume a channel takes; OBS's silence is below it.
const MIN_VOLUME_DB: f64 = -100.0;
/// The loudest volume OBS takes.
const MAX_VOLUME_DB: f64 = 26.0;

/// A new input's audio, before the runtime changes any of it.
pub fn obs_default_audio() -> ObsAudioState {
    ObsAudioState {
        muted: false,
        volume_db: 0.0,
        balance: 0.5,
        sync_offset_ms: 0.0,
        monitor_type: "OBS_MONITORING_TYPE_NONE".into(),
        tracks: obs_tracks(&OBS_TRACKS),
    }
}

/// The parts of an input's audio the runtime converges; `None` parts are left as they are.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DesiredAudio {
    /// Muted.
    pub muted: Option<bool>,
    /// Volume in dB.
    pub volume_db: Option<f64>,
    /// Balance, 0 to 1.
    pub balance: Option<f64>,
    /// Sync offset in ms.
    pub sync_offset_ms: Option<f64>,
    /// Monitoring type.
    pub monitor_type: Option<String>,
    /// Tracks.
    pub tracks: Option<JsonObject>,
}

/// What an input should sound like for a source's channel and the show's mix. A source without a
/// channel (`audio={false}`) has an input that is only muted.
pub fn desired_audio(channel: Option<&AudioChannel>, mix: &Mix) -> DesiredAudio {
    let Some(channel) = channel else {
        return DesiredAudio { muted: Some(true), ..DesiredAudio::default() };
    };
    let tracks: Vec<u64> = channel.tracks.iter().map(|track| track.get()).collect();
    DesiredAudio {
        muted: Some(channel.muted),
        volume_db: Some((channel.volume_db + mix.volume_db).clamp(MIN_VOLUME_DB, MAX_VOLUME_DB)),
        balance: Some((channel.balance + 1.0) / 2.0),
        sync_offset_ms: Some(channel.sync_offset_ms as f64),
        monitor_type: Some(monitor_type(channel.monitor).into()),
        tracks: Some(obs_tracks(&tracks)),
    }
}

fn monitor_type(monitor: AudioMonitor) -> &'static str {
    match monitor {
        AudioMonitor::Off => "OBS_MONITORING_TYPE_NONE",
        AudioMonitor::MonitorOnly => "OBS_MONITORING_TYPE_MONITOR_ONLY",
        AudioMonitor::MonitorAndOutput => "OBS_MONITORING_TYPE_MONITOR_AND_OUTPUT",
    }
}

/// `SetInputAudioTracks`'s map: every OBS track, on when the channel names it.
fn obs_tracks(on: &[u64]) -> JsonObject {
    OBS_TRACKS.iter().map(|track| (track.to_string(), Value::Bool(on.contains(track)))).collect()
}

/// The mix of a snapshot that sets none.
pub fn default_mix() -> Mix {
    Mix { limiter: None, volume_db: 0.0 }
}

/// A managed audio filter as OBS creates it.
#[derive(Debug, Clone, PartialEq)]
pub struct ObsFilter {
    /// The filter kind, e.g. `gain_filter`.
    pub filter_kind: &'static str,
    /// Its settings.
    pub filter_settings: JsonObject,
}

/// The OBS filter of one of a channel's filters, and its ID.
pub fn obs_filter(filter: &AudioFilter) -> (&str, ObsFilter) {
    let (id, filter_kind, settings): (&str, &'static str, Vec<(&str, f64)>) = match filter {
        AudioFilter::Gain { id, db } => (id, "gain_filter", vec![("db", *db)]),
        AudioFilter::Compressor { id, ratio, threshold_db, attack_ms, release_ms, output_db } => (
            id,
            "compressor_filter",
            vec![
                ("ratio", *ratio),
                ("threshold", *threshold_db),
                ("attack_time", *attack_ms),
                ("release_time", *release_ms),
                ("output_gain", *output_db),
            ],
        ),
        AudioFilter::Limiter { id, threshold_db, release_ms } => {
            (id, "limiter_filter", vec![("threshold", *threshold_db), ("release_time", *release_ms)])
        }
        AudioFilter::NoiseGate { id, open_db, close_db, attack_ms, hold_ms, release_ms } => (
            id,
            "noise_gate_filter",
            vec![
                ("open_threshold", *open_db),
                ("close_threshold", *close_db),
                ("attack_time", *attack_ms),
                ("hold_time", *hold_ms),
                ("release_time", *release_ms),
            ],
        ),
        AudioFilter::NoiseSuppression { id, level_db } => {
            // OBS reads the level as a whole number of dB; JavaScript's Math.round rounds halves up.
            let mut filter_settings = JsonObject::new();
            filter_settings.insert("method".into(), "speex".into());
            filter_settings.insert("suppress_level".into(), number((level_db + 0.5).floor()));
            return (id, ObsFilter { filter_kind: "noise_suppress_filter_v2", filter_settings });
        }
        AudioFilter::Eq { id, low_db, mid_db, high_db } => {
            (id, "basic_eq_filter", vec![("low", *low_db), ("mid", *mid_db), ("high", *high_db)])
        }
    };
    let filter_settings = settings.into_iter().map(|(key, value)| (key.to_owned(), number(value))).collect();
    (id, ObsFilter { filter_kind, filter_settings })
}

/// What of a snapshot's audio OBS cannot apply: obs-websocket does not expose an input's mono
/// downmix, and OBS has no master bus to limit.
pub fn unsupported_audio(snapshot: &Snapshot) -> (Vec<(String, Vec<String>)>, Vec<String>) {
    let sources = snapshot
        .sources
        .iter()
        .filter(|source| source.audio.as_ref().is_some_and(|audio| audio.mono))
        .map(|source| (source.id.clone(), vec!["mono".to_owned()]))
        .collect();
    let limited = snapshot.mix.as_ref().is_some_and(|mix| mix.limiter.is_some());
    (sources, if limited { vec!["limiter".to_owned()] } else { Vec::new() })
}
