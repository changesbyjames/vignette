//! The OBS safety invariant as a property: whatever OBS holds, the planner addresses only the
//! show's own namespace. It creates only `vignette/<show>…` resources, removes only resources it
//! observed there, and never touches an operator's scene, input or item, nor another show's.

use std::collections::{HashMap, HashSet};

use proptest::prelude::*;
use serde::Deserialize;
use vignette_obs::ObsInput;
use vignette_obs::json::JsonObject;
use vignette_obs::model::{
    ObservedInput, ObservedScene, ObservedSceneItem, ObservedState, OperationKind, PlacementRef,
};
use vignette_obs::plan::{PlannerInput, plan};
use vignette_obs::stream::Snapshot;

#[derive(Deserialize)]
struct RecordedInput {
    kind: String,
    settings: JsonObject,
    #[serde(default)]
    audio: bool,
}

#[derive(Deserialize)]
struct Call {
    desired: Snapshot,
    inputs: HashMap<String, RecordedInput>,
}

/// The snapshots and handle inputs the TypeScript planner was called with, as desired states.
fn desired_states() -> &'static [(Snapshot, HashMap<String, ObsInput>)] {
    static STATES: std::sync::OnceLock<Vec<(Snapshot, HashMap<String, ObsInput>)>> = std::sync::OnceLock::new();
    STATES.get_or_init(decode_states)
}

fn decode_states() -> Vec<(Snapshot, HashMap<String, ObsInput>)> {
    let calls: Vec<Call> = serde_json::from_str(include_str!("fixtures/planner.json")).expect("fixtures decode");
    calls
        .into_iter()
        .map(|call| {
            let inputs = call
                .inputs
                .into_iter()
                .map(|(id, input)| (id, ObsInput { kind: input.kind, settings: input.settings, audio: input.audio }))
                .collect();
            (call.desired, inputs)
        })
        .collect()
}

/// Names a resource may have: the show's, another show's, an operator's.
fn name(show: String) -> impl Strategy<Value = String> {
    prop_oneof![
        Just(format!("vignette/{show}")),
        "[a-z]{1,4}".prop_map(move |id| format!("vignette/{}/{id}", show.clone())),
        "[a-z]{1,4}".prop_map(|id| format!("vignette/other/{id}")),
        "[a-z]{1,6}".prop_map(|id| format!("operator/{id}")),
        "[A-Z][a-z]{1,6}",
    ]
}

/// An observation of OBS holding a mix of everyone's scenes, inputs and items.
fn observation(show: String) -> impl Strategy<Value = ObservedState> {
    let scenes = prop::collection::vec(name(show.clone()), 0..6);
    let inputs = prop::collection::vec(name(show.clone()), 0..6);
    (scenes, inputs, prop::collection::vec((0usize..6, 0usize..12, any::<bool>()), 0..10)).prop_map(
        move |(scene_names, input_names, items)| {
            let scenes: Vec<ObservedScene> = dedup(scene_names)
                .into_iter()
                .enumerate()
                .map(|(index, scene_name)| ObservedScene { scene_name, scene_uuid: format!("scene-{index}") })
                .collect();
            let inputs: Vec<ObservedInput> = dedup(input_names)
                .into_iter()
                .filter(|input| !scenes.iter().any(|scene| scene.scene_name == *input))
                .enumerate()
                .map(|(index, input_name)| ObservedInput {
                    input_name,
                    input_uuid: format!("input-{index}"),
                    input_kind: "color_source_v3".into(),
                    input_settings: JsonObject::new(),
                    audio: None,
                    filters: Some(Vec::new()),
                })
                .collect();
            let scene_items = items
                .into_iter()
                .enumerate()
                .filter_map(|(index, (scene, source, enabled))| {
                    let scene = scenes.get(scene % scenes.len().max(1))?;
                    // Items show an input or a scene, anyone's.
                    let (source_name, source_uuid) = match inputs.get(source % inputs.len().max(1)) {
                        Some(input) if source < 6 => (input.input_name.clone(), input.input_uuid.clone()),
                        _ => {
                            let nested = scenes.get(source % scenes.len())?;
                            (nested.scene_name.clone(), nested.scene_uuid.clone())
                        }
                    };
                    Some(ObservedSceneItem {
                        scene_uuid: scene.scene_uuid.clone(),
                        scene_item_id: index as f64 + 1.0,
                        scene_item_index: index as f64,
                        source_name,
                        source_uuid,
                        scene_item_enabled: enabled,
                        scene_item_transform: None,
                    })
                })
                .collect();
            ObservedState {
                show: show.clone(),
                input_kinds: vec![
                    "color_source_v3".into(),
                    "image_source".into(),
                    "browser_source".into(),
                    "ffmpeg_source".into(),
                ],
                missing_requests: Vec::new(),
                crop_to_bounds: true,
                program_scene_name: None,
                scenes,
                inputs,
                scene_items,
            }
        },
    )
}

fn dedup(names: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    names.into_iter().filter(|name| seen.insert(name.clone())).collect()
}

fn in_namespace(name: &str, show: &str) -> bool {
    name == format!("vignette/{show}") || name.starts_with(&format!("vignette/{show}/"))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn the_planner_never_leaves_the_shows_namespace(
        (index, observed) in (0..desired_states().len()).prop_flat_map(|index| {
            let show = desired_states()[index].0.id.clone();
            (Just(index), observation(show))
        })
    ) {
        let (desired, inputs) = &desired_states()[index];
        let show = desired.id.clone();
        let Ok(plan) = plan(PlannerInput { desired, observed: &observed, inputs, settled_active_scene: None, program: true }) else {
            return Ok(());
        };
        let managed_scenes: HashSet<&str> = observed.scenes.iter().filter(|scene| in_namespace(&scene.scene_name, &show)).map(|scene| scene.scene_uuid.as_str()).collect();
        let managed_inputs: HashSet<&str> = observed.inputs.iter().filter(|input| in_namespace(&input.input_name, &show)).map(|input| input.input_uuid.as_str()).collect();
        for operation in &plan.operations {
            match &operation.kind {
                OperationKind::CreateScene { scene_name } => prop_assert!(in_namespace(scene_name, &show), "{scene_name}"),
                OperationKind::CreateInput { input_name, .. } => prop_assert!(in_namespace(input_name, &show), "{input_name}"),
                OperationKind::RemoveScene { scene_uuid } => prop_assert!(managed_scenes.contains(scene_uuid.as_str()), "removes {scene_uuid}"),
                OperationKind::RemoveInput { input_uuid } => prop_assert!(managed_inputs.contains(input_uuid.as_str()), "removes {input_uuid}"),
                OperationKind::RemovePlacement { scene_uuid, scene_item_id } => {
                    prop_assert!(managed_scenes.contains(scene_uuid.as_str()), "removes an item from {scene_uuid}");
                    let item = observed.scene_items.iter().find(|item| item.scene_uuid == *scene_uuid && item.scene_item_id == *scene_item_id).expect("an observed item");
                    prop_assert!(in_namespace(&item.source_name, &show), "removes {}'s item", item.source_name);
                }
                OperationKind::SetTransform { placement, .. } | OperationKind::SetOrder { placement, .. } | OperationKind::SetEnabled { placement, .. } => {
                    if let PlacementRef::Existing { scene_uuid, scene_item_id } = placement {
                        prop_assert!(managed_scenes.contains(scene_uuid.as_str()), "changes an item in {scene_uuid}");
                        let item = observed.scene_items.iter().find(|item| item.scene_uuid == *scene_uuid && item.scene_item_id == *scene_item_id).expect("an observed item");
                        prop_assert!(in_namespace(&item.source_name, &show), "changes {}'s item", item.source_name);
                    }
                }
                _ => {}
            }
        }
    }
}
