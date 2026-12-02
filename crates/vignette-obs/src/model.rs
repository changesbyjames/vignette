//! What the planner reads and writes: one observation of OBS, and the operations of a plan.

use std::collections::HashMap;

use indexmap::IndexMap;

use serde::{Deserialize, Deserializer, Serialize};

use crate::json::JsonObject;
use crate::naming::parse_managed_name;

/// An input's audio as OBS reports and takes it. `balance` runs from 0 (left) to 1 (right).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObsAudioState {
    /// Muted.
    pub muted: bool,
    /// Volume in dB; minus infinity is silence (JSON `null`).
    #[serde(deserialize_with = "volume")]
    pub volume_db: f64,
    /// Balance, 0 (left) to 1 (right).
    pub balance: f64,
    /// Audio sync offset in ms.
    pub sync_offset_ms: f64,
    /// `OBS_MONITORING_TYPE_…`.
    pub monitor_type: String,
    /// Track number to whether the input feeds it.
    pub tracks: JsonObject,
}

/// A scene observed in OBS.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservedScene {
    /// Its name.
    pub scene_name: String,
    /// Its UUID.
    pub scene_uuid: String,
}

/// A filter observed on a managed input, managed or an operator's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservedFilter {
    /// Its name.
    pub filter_name: String,
    /// Its kind.
    pub filter_kind: String,
    /// Its position among the input's filters.
    pub filter_index: f64,
    /// Its settings.
    pub filter_settings: JsonObject,
}

/// A managed input observed in OBS. `audio` is absent for inputs without audio; `filters` when
/// OBS did not list them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservedInput {
    /// Its name.
    pub input_name: String,
    /// Its UUID.
    pub input_uuid: String,
    /// Its kind.
    pub input_kind: String,
    /// Its settings.
    pub input_settings: JsonObject,
    /// Its audio, if it has any.
    pub audio: Option<ObsAudioState>,
    /// Its filters in order, if OBS listed them.
    pub filters: Option<Vec<ObservedFilter>>,
}

/// A scene item observed in a managed scene.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservedSceneItem {
    /// The scene it is in.
    pub scene_uuid: String,
    /// Its ID in that scene.
    pub scene_item_id: f64,
    /// Its stacking position, bottom first.
    pub scene_item_index: f64,
    /// The source it shows.
    pub source_name: String,
    /// That source's UUID.
    pub source_uuid: String,
    /// Whether it is enabled.
    pub scene_item_enabled: bool,
    /// Its transform, when OBS sent a complete one.
    pub scene_item_transform: Option<JsonObject>,
}

/// One authoritative read of OBS for one show.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservedState {
    /// The show it was read for.
    pub show: String,
    /// Input kinds this OBS advertises.
    pub input_kinds: Vec<String>,
    /// Requests convergence needs that this OBS lacks; any blocks planning.
    pub missing_requests: Vec<String>,
    /// Whether scene item transforms take `cropToBounds` (obs-websocket 5.5.0 and later).
    #[serde(default)]
    pub crop_to_bounds: bool,
    /// The current program scene, managed or not.
    pub program_scene_name: Option<String>,
    /// Every scene; only managed ones matter.
    pub scenes: Vec<ObservedScene>,
    /// The show's managed inputs.
    pub inputs: Vec<ObservedInput>,
    /// The items of the show's managed scenes.
    pub scene_items: Vec<ObservedSceneItem>,
}

/// A volume in dB, where JSON `null` is minus infinity (silence).
fn volume<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    Ok(Option::<f64>::deserialize(deserializer)?.unwrap_or(f64::NEG_INFINITY))
}

/// One source placed more than once in one managed scene, which makes its items ambiguous.
#[derive(Debug, Clone, PartialEq)]
pub struct DuplicatePlacement {
    /// The scene.
    pub scene_uuid: String,
    /// The source.
    pub source_uuid: String,
    /// Its items there.
    pub scene_item_ids: Vec<f64>,
}

/// The managed subset of an observation, indexed by show scene and source IDs. Maps keep the
/// order OBS listed things in, as the TypeScript runtime's do, so plans list operations alike.
#[derive(Debug, Clone)]
pub struct ManagedIndex {
    /// The registry scene, if OBS has it.
    pub registry: Option<ObservedScene>,
    /// Managed scenes by scene ID.
    pub scenes: IndexMap<String, ObservedScene>,
    /// Managed inputs by source ID.
    pub inputs: IndexMap<String, ObservedInput>,
    /// Items of each managed scene (registry included) by scene UUID, in stacking order.
    pub items_by_scene: IndexMap<String, Vec<ObservedSceneItem>>,
    /// Sources placed twice in one scene.
    pub duplicate_placements: Vec<DuplicatePlacement>,
}

impl ManagedIndex {
    /// Indexes only resources in the observed show's namespace; everything else is invisible.
    pub fn of(state: &ObservedState) -> Self {
        let mut registry = None;
        let mut scenes = IndexMap::new();
        for scene in &state.scenes {
            let Some(managed) = parse_managed_name(&scene.scene_name, &state.show) else { continue };
            match managed.id {
                None => registry = Some(scene.clone()),
                Some(id) => {
                    scenes.insert(id, scene.clone());
                }
            }
        }
        let mut inputs = IndexMap::new();
        for input in &state.inputs {
            if let Some(id) = parse_managed_name(&input.input_name, &state.show).and_then(|name| name.id) {
                inputs.insert(id, input.clone());
            }
        }
        let managed_uuids: Vec<&str> =
            registry.iter().chain(scenes.values()).map(|scene| scene.scene_uuid.as_str()).collect();
        let mut items_by_scene: IndexMap<String, Vec<ObservedSceneItem>> = IndexMap::new();
        for item in &state.scene_items {
            if managed_uuids.contains(&item.scene_uuid.as_str()) {
                items_by_scene.entry(item.scene_uuid.clone()).or_default().push(item.clone());
            }
        }
        for items in items_by_scene.values_mut() {
            // A stable sort, as JavaScript's is.
            items.sort_by(|left, right| left.scene_item_index.total_cmp(&right.scene_item_index));
        }
        let duplicate_placements = duplicates(&items_by_scene);
        Self { registry, scenes, inputs, items_by_scene, duplicate_placements }
    }
}

/// Sources placed more than once in one scene.
fn duplicates(items_by_scene: &IndexMap<String, Vec<ObservedSceneItem>>) -> Vec<DuplicatePlacement> {
    let mut found = Vec::new();
    for (scene_uuid, items) in items_by_scene {
        let mut by_source: IndexMap<&str, Vec<f64>> = IndexMap::new();
        for item in items {
            by_source.entry(item.source_uuid.as_str()).or_default().push(item.scene_item_id);
        }
        for (source_uuid, scene_item_ids) in by_source {
            if scene_item_ids.len() > 1 {
                found.push(DuplicatePlacement {
                    scene_uuid: scene_uuid.clone(),
                    source_uuid: source_uuid.to_owned(),
                    scene_item_ids,
                });
            }
        }
    }
    found
}

/// The phase an operation runs in; phases run in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Phase {
    /// Create scenes.
    Scenes,
    /// Create inputs.
    Inputs,
    /// Create scene items.
    Placements,
    /// Converge input settings.
    Settings,
    /// Converge input audio.
    Audio,
    /// Converge managed filters.
    Filters,
    /// Converge item transforms.
    Transforms,
    /// Converge stacking order.
    Ordering,
    /// Converge visibility.
    Enable,
    /// Switch the program scene.
    Program,
    /// Remove items.
    RemovePlacements,
    /// Remove scenes.
    RemoveScenes,
    /// Remove inputs.
    RemoveInputs,
}

impl Phase {
    /// Every phase, in execution order.
    pub const ALL: [Phase; 13] = [
        Phase::Scenes,
        Phase::Inputs,
        Phase::Placements,
        Phase::Settings,
        Phase::Audio,
        Phase::Filters,
        Phase::Transforms,
        Phase::Ordering,
        Phase::Enable,
        Phase::Program,
        Phase::RemovePlacements,
        Phase::RemoveScenes,
        Phase::RemoveInputs,
    ];

    /// Phases that never create addresses later operations need, so they run as one batch.
    pub fn batched(self) -> bool {
        !matches!(self, Phase::Scenes | Phase::Inputs | Phase::Placements | Phase::Program)
    }

    /// Phases that remove things.
    pub fn removes(self) -> bool {
        matches!(self, Phase::RemovePlacements | Phase::RemoveScenes | Phase::RemoveInputs)
    }
}

/// A scene item: one observed in OBS, or one this plan creates, by its scene and layer.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum PlacementRef {
    /// An observed item.
    #[serde(rename_all = "camelCase")]
    Existing {
        /// Its scene.
        scene_uuid: String,
        /// Its ID.
        scene_item_id: f64,
    },
    /// An item created earlier in this plan.
    #[serde(rename_all = "camelCase")]
    Created {
        /// Its show scene.
        scene_id: String,
        /// Its layer.
        layer_id: String,
    },
}

/// One part of an input's audio, as the request that sets it takes it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "field", content = "value", rename_all = "camelCase")]
pub enum AudioChange {
    /// Mute or unmute.
    Muted(bool),
    /// Volume in dB.
    VolumeDb(f64),
    /// Balance, 0 (left) to 1 (right).
    Balance(f64),
    /// Sync offset in ms.
    SyncOffsetMs(f64),
    /// Monitoring type.
    MonitorType(String),
    /// Tracks the input feeds.
    Tracks(JsonObject),
}

impl AudioChange {
    /// The field it sets, as operation keys spell it.
    pub fn field(&self) -> &'static str {
        match self {
            Self::Muted(_) => "muted",
            Self::VolumeDb(_) => "volumeDb",
            Self::Balance(_) => "balance",
            Self::SyncOffsetMs(_) => "syncOffsetMs",
            Self::MonitorType(_) => "monitorType",
            Self::Tracks(_) => "tracks",
        }
    }
}

/// What an operation does.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum OperationKind {
    /// Creates a managed scene, or the registry scene.
    #[serde(rename_all = "camelCase")]
    CreateScene {
        /// Its name.
        scene_name: String,
    },
    /// Creates a managed input in the registry scene.
    #[serde(rename_all = "camelCase")]
    CreateInput {
        /// Its source.
        source_id: String,
        /// Its name.
        input_name: String,
        /// Its kind.
        input_kind: String,
        /// Its settings.
        input_settings: JsonObject,
    },
    /// Places a managed input in a managed scene.
    #[serde(rename_all = "camelCase")]
    CreatePlacement {
        /// The scene.
        scene_id: String,
        /// The layer.
        layer_id: String,
        /// The source.
        source_id: String,
    },
    /// Converges an input's settings.
    #[serde(rename_all = "camelCase")]
    SetInputSettings {
        /// The source.
        source_id: String,
        /// The settings.
        input_settings: JsonObject,
    },
    /// Converges one part of an input's audio.
    #[serde(rename_all = "camelCase")]
    SetInputAudio {
        /// The source.
        source_id: String,
        /// The change.
        change: AudioChange,
    },
    /// Removes a managed filter.
    #[serde(rename_all = "camelCase")]
    RemoveFilter {
        /// The source.
        source_id: String,
        /// The filter.
        filter_name: String,
    },
    /// Adds a managed filter after the input's others.
    #[serde(rename_all = "camelCase")]
    CreateFilter {
        /// The source.
        source_id: String,
        /// The filter.
        filter_name: String,
        /// Its kind.
        filter_kind: String,
        /// Its settings.
        filter_settings: JsonObject,
    },
    /// Converges a managed filter's settings.
    #[serde(rename_all = "camelCase")]
    SetFilterSettings {
        /// The source.
        source_id: String,
        /// The filter.
        filter_name: String,
        /// Its settings.
        filter_settings: JsonObject,
    },
    /// Moves a managed filter.
    #[serde(rename_all = "camelCase")]
    SetFilterIndex {
        /// The source.
        source_id: String,
        /// The filter.
        filter_name: String,
        /// Its index.
        filter_index: f64,
    },
    /// Converges an item's transform.
    SetTransform {
        /// The item.
        placement: PlacementRef,
        /// The transform.
        transform: JsonObject,
    },
    /// Converges an item's stacking position.
    #[serde(rename_all = "camelCase")]
    SetOrder {
        /// The item.
        placement: PlacementRef,
        /// Its index.
        scene_item_index: f64,
    },
    /// Converges an item's visibility.
    SetEnabled {
        /// The item.
        placement: PlacementRef,
        /// Whether it is enabled.
        enabled: bool,
    },
    /// Switches the program scene.
    #[serde(rename_all = "camelCase")]
    SetProgramScene {
        /// The show scene.
        scene_id: String,
    },
    /// Removes an obsolete item.
    #[serde(rename_all = "camelCase")]
    RemovePlacement {
        /// Its scene.
        scene_uuid: String,
        /// Its ID.
        scene_item_id: f64,
    },
    /// Removes an obsolete managed scene.
    #[serde(rename_all = "camelCase")]
    RemoveScene {
        /// The scene.
        scene_uuid: String,
    },
    /// Removes an obsolete managed input.
    #[serde(rename_all = "camelCase")]
    RemoveInput {
        /// The input.
        input_uuid: String,
    },
}

/// One step of a plan.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Operation {
    /// Unique within the plan; names what it does, e.g. `input:create:main.bg`.
    pub key: String,
    /// When it runs.
    pub phase: Phase,
    /// Operations that must run first.
    pub depends_on: Vec<String>,
    /// Whether it removes something.
    pub destructive: bool,
    /// What it does.
    #[serde(flatten)]
    pub kind: OperationKind,
}

/// A dependency-ordered plan for one revision against one observation.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Plan {
    /// The show.
    pub show: String,
    /// The revision.
    pub revision: i64,
    /// The operations, in phase order once executed.
    pub operations: Vec<Operation>,
}

/// Reports duplicate, missing, forward or cyclic dependencies.
pub fn validate_dependencies(operations: &[Operation]) -> Vec<String> {
    let mut errors = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for operation in operations {
        if !seen.insert(operation.key.as_str()) {
            errors.push(format!("Duplicate operation key '{}'.", operation.key));
        }
    }
    let index: HashMap<&str, usize> =
        operations.iter().enumerate().map(|(position, operation)| (operation.key.as_str(), position)).collect();
    for operation in operations {
        for dependency in &operation.depends_on {
            let Some(&position) = index.get(dependency.as_str()) else {
                errors.push(format!("Operation '{}' depends on missing '{dependency}'.", operation.key));
                continue;
            };
            let dependency_phase = operations[position].phase;
            if dependency_phase > operation.phase {
                errors.push(format!("Operation '{}' has a forward dependency on '{dependency}'.", operation.key));
            } else if dependency_phase == operation.phase && position >= index[operation.key.as_str()] {
                errors.push(format!(
                    "Operation '{}' has a same-phase forward dependency on '{dependency}'.",
                    operation.key
                ));
            }
        }
    }
    errors
}
