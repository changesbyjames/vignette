//! What a message must satisfy before a target trusts it: the JSON Schema the Zod schemas export
//! (every bound and pattern in it), and what JSON Schema cannot say: IDs in the stable ID syntax,
//! filter IDs unique within a channel, and source and scene IDs unique within a snapshot. Past
//! this, a target may rely on the schema's ranges.

use std::collections::HashSet;
use std::sync::LazyLock;

use serde_json::Value;

use super::{Snapshot, StreamMessage};

/// One validator per message kind, so an error names the field rather than "matches no message".
struct Validators {
    setup: jsonschema::Validator,
    update: jsonschema::Validator,
    event: jsonschema::Validator,
}

static VALIDATORS: LazyLock<Validators> = LazyLock::new(|| {
    let schema: Value =
        serde_json::from_str(include_str!("../../schema/stream.schema.json")).expect("the stream schema is JSON");
    let definitions = schema.get("$defs").cloned().unwrap_or_default();
    let validator = |definition: &str| {
        let schema = serde_json::json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$ref": format!("#/$defs/{definition}"),
            "$defs": definitions,
        });
        jsonschema::validator_for(&schema).expect("the stream schema compiles")
    };
    Validators {
        setup: validator("SetupMessage"),
        update: validator("UpdateMessage"),
        event: validator("EventMessage"),
    }
});

/// At most this many problems are reported for one message.
const REPORTED: usize = 3;

/// Checks a message's JSON against the schema of its kind.
pub(super) fn schema(value: &Value) -> Result<(), String> {
    let validator = match value.get("kind").and_then(Value::as_str) {
        Some("setup") => &VALIDATORS.setup,
        Some("update") => &VALIDATORS.update,
        Some("event") => &VALIDATORS.event,
        _ => return Err("a stream message's kind is \"setup\", \"update\" or \"event\"".into()),
    };
    let problems: Vec<String> = validator
        .iter_errors(value)
        .take(REPORTED)
        .map(|error| {
            let path = error.instance_path().to_string();
            if path.is_empty() { error.to_string() } else { format!("{path}: {error}") }
        })
        .collect();
    if problems.is_empty() { Ok(()) } else { Err(problems.join("; ")) }
}

/// The stable ID syntax (`isStableId` in `core/ids.ts`): an alphanumeric first character, then
/// letters, digits, `.`, `_` or `-`.
pub fn is_stable_id(id: &str) -> bool {
    let mut characters = id.chars();
    characters.next().is_some_and(|first| first.is_ascii_alphanumeric())
        && characters.all(|character| character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-'))
}

/// Checks what the schema cannot: ID syntax and uniqueness.
pub(super) fn rules(message: &StreamMessage) -> Result<(), String> {
    match message {
        StreamMessage::SetupMessage(setup) => stable("setup id", &setup.id),
        StreamMessage::UpdateMessage(update) => snapshot(&update.snapshot),
        StreamMessage::EventMessage(_) => Ok(()),
    }
}

fn stable(what: &str, id: &str) -> Result<(), String> {
    if is_stable_id(id) {
        Ok(())
    } else {
        Err(format!(
            "{what} \"{id}\" is not a stable ID: it must start with a letter or digit and contain only letters, digits, '.', '_' or '-'"
        ))
    }
}

fn unique<'a>(what: &str, ids: impl IntoIterator<Item = &'a str>) -> Result<(), String> {
    let mut seen = HashSet::new();
    for id in ids {
        if !seen.insert(id) {
            return Err(format!("{what} \"{id}\" is used twice"));
        }
    }
    Ok(())
}

fn snapshot(snapshot: &Snapshot) -> Result<(), String> {
    stable("snapshot id", &snapshot.id)?;
    if let Some(active) = &snapshot.active_scene {
        stable("activeScene", active)?;
    }
    for source in &snapshot.sources {
        stable("source id", &source.id)?;
        if let Some(channel) = &source.audio {
            for filter in &channel.filters {
                stable("filter id", filter_id(filter))?;
            }
            unique(&format!("in source \"{}\", filter id", source.id), channel.filters.iter().map(filter_id))?;
        }
    }
    unique("source id", snapshot.sources.iter().map(|source| source.id.as_str()))?;
    for scene in &snapshot.scenes {
        stable("scene id", &scene.id)?;
        for item in &scene.items {
            stable("item id", &item.id)?;
            stable("item sourceId", &item.source_id)?;
        }
        for id in &scene.audio {
            stable("scene audio source id", id)?;
        }
        for boundary in &scene.pending {
            stable("pending id", &boundary.id)?;
            for id in &boundary.content {
                stable("pending content item id", id)?;
            }
            for item in &boundary.fallback {
                stable("pending fallback item id", &item.id)?;
                stable("pending fallback item sourceId", &item.source_id)?;
            }
        }
        unique(
            &format!("in scene \"{}\", pending id", scene.id),
            scene.pending.iter().map(|boundary| boundary.id.as_str()),
        )?;
    }
    unique("scene id", snapshot.scenes.iter().map(|scene| scene.id.as_str()))
}

fn filter_id(filter: &super::AudioFilter) -> &str {
    use super::AudioFilter;
    match filter {
        AudioFilter::Gain { id, .. }
        | AudioFilter::Compressor { id, .. }
        | AudioFilter::Limiter { id, .. }
        | AudioFilter::NoiseGate { id, .. }
        | AudioFilter::NoiseSuppression { id, .. }
        | AudioFilter::Eq { id, .. } => id,
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use crate::stream::decode_message;

    /// Every stream message the conformance fixtures record.
    fn fixture_messages() -> Vec<Value> {
        let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages/obs-conformance/fixtures");
        let mut messages = Vec::new();
        for entry in std::fs::read_dir(fixtures).expect("the conformance fixtures") {
            let case = entry.expect("a fixture").path().join("case.json");
            let Ok(text) = std::fs::read_to_string(&case) else { continue };
            let case: Value = serde_json::from_str(&text).expect("a fixture is JSON");
            messages.push(case["setup"].clone());
            for step in case["steps"].as_array().into_iter().flatten() {
                match step["kind"].as_str() {
                    Some("update") => messages.push(json!({ "kind": "update", "snapshot": step["snapshot"] })),
                    Some("event") => messages.push(json!({ "kind": "event", "event": step["event"] })),
                    _ => {}
                }
            }
        }
        messages
    }

    use super::*;

    #[test]
    fn every_fixture_message_is_valid() {
        let messages = fixture_messages();
        assert!(messages.len() > 40, "{} fixture messages", messages.len());
        for message in messages {
            if let Err(error) = decode_message(&message.to_string()) {
                panic!("{error}: {message}");
            }
        }
    }

    /// An update with one source carrying an audio channel with a compressor, for bounds tests.
    fn update() -> Value {
        let rect = json!({ "x": 0, "y": 0, "width": 100, "height": 100 });
        json!({
            "kind": "update",
            "snapshot": {
                "id": "show", "revision": 1,
                "canvas": { "width": 1920, "height": 1080, "frameRate": 30 },
                "activeScene": "main",
                "scenes": [{ "id": "main", "audio": [], "items": [{
                    "id": "item", "sourceId": "a", "frame": rect, "visible": true, "opacity": 1, "rotation": 0,
                    "placement": { "destination": rect, "sourceCrop": { "top": 0, "right": 0, "bottom": 0, "left": 0 },
                        "alignment": { "horizontal": "center", "vertical": "center" }, "fit": "stretch" },
                }] }],
                "sources": [{
                    "id": "a", "kind": "color", "props": { "color": "#000000" }, "size": { "width": 100, "height": 100 },
                    "audio": { "volumeDb": 0, "muted": false, "balance": 0, "mono": false, "syncOffsetMs": 0,
                        "monitor": "off", "tracks": [1], "filters": [{ "kind": "compressor", "id": "c", "attackMs": 6,
                        "releaseMs": 60, "ratio": 4, "thresholdDb": -18, "outputDb": 0 }] },
                }],
            }
        })
    }

    #[test]
    fn the_template_update_is_valid() {
        decode_message(&update().to_string()).expect("valid");
    }

    /// Bounded fields: where they are in the template, and the schema's range.
    const BOUNDED: &[(&str, f64, f64)] = &[
        ("/snapshot/sources/0/audio/volumeDb", -100.0, 26.0),
        ("/snapshot/sources/0/audio/balance", -1.0, 1.0),
        ("/snapshot/sources/0/audio/syncOffsetMs", -950.0, 20_000.0),
        ("/snapshot/sources/0/audio/filters/0/ratio", 1.0, 32.0),
        ("/snapshot/sources/0/audio/filters/0/thresholdDb", -60.0, 0.0),
        ("/snapshot/sources/0/audio/filters/0/attackMs", 1.0, 1000.0),
        ("/snapshot/sources/0/audio/tracks/0", 1.0, 6.0),
    ];

    proptest! {
        /// A bounded number is accepted inside its range and rejected outside it.
        #[test]
        fn bounds_are_enforced(field in 0..BOUNDED.len(), position in -2.0f64..3.0) {
            let (pointer, low, high) = BOUNDED[field];
            // Whole numbers, for the fields that must be integers.
            let value = (low + (high - low) * position).round();
            let mut message = update();
            // Whole numbers as JavaScript writes them: `-950`, not `-950.0`.
            *message.pointer_mut(pointer).expect("the field") = json!(value as i64);
            let accepted = decode_message(&message.to_string()).is_ok();
            prop_assert_eq!(accepted, (low..=high).contains(&value), "{} = {}", pointer, value);
        }

        /// A source ID is accepted exactly when it is a stable ID.
        #[test]
        fn ids_must_be_stable(id in prop_oneof!["[A-Za-z0-9][A-Za-z0-9._-]{0,8}", "\\PC{1,8}"]) {
            let mut message = update();
            message["snapshot"]["sources"][0]["id"] = json!(id);
            message["snapshot"]["scenes"][0]["items"][0]["sourceId"] = json!(id);
            let expected = id.chars().next().is_some_and(|first| first.is_ascii_alphanumeric())
                && id.chars().all(|character| character.is_ascii_alphanumeric() || ".-_".contains(character));
            prop_assert_eq!(decode_message(&message.to_string()).is_ok(), expected, "{:?}", id);
        }
    }

    #[test]
    fn duplicate_ids_are_rejected() {
        let mut sources = update();
        let source = sources["snapshot"]["sources"][0].clone();
        sources["snapshot"]["sources"].as_array_mut().expect("sources").push(source);
        assert!(decode_message(&sources.to_string()).is_err());

        let mut scenes = update();
        let scene = scenes["snapshot"]["scenes"][0].clone();
        scenes["snapshot"]["scenes"].as_array_mut().expect("scenes").push(scene);
        assert!(decode_message(&scenes.to_string()).is_err());

        let mut filters = update();
        let filter = filters["snapshot"]["sources"][0]["audio"]["filters"][0].clone();
        filters["snapshot"]["sources"][0]["audio"]["filters"].as_array_mut().expect("filters").push(filter);
        assert!(decode_message(&filters.to_string()).is_err());
    }
}
