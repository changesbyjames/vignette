//! One consistent read of OBS for one show (`bootstrap.ts`): capabilities, scenes, the program
//! scene, the show's inputs with their settings, audio and filters, and the items of its scenes.
//! Resources outside `vignette/<show>` are listed by name only and never read further.

use serde::Deserialize;
use serde_json::Value;

use crate::json::JsonObject;
use crate::model::{ObsAudioState, ObservedFilter, ObservedInput, ObservedScene, ObservedSceneItem, ObservedState};
use crate::naming::parse_managed_name;
use crate::obs::protocol::{
    GetCurrentProgramScene, GetInputAudioBalance, GetInputAudioMonitorType, GetInputAudioSyncOffset,
    GetInputAudioTracks, GetInputKindList, GetInputList, GetInputMute, GetInputSettings, GetInputVolume,
    GetSceneItemList, GetSceneList, GetSourceFilterList, GetVersion,
};
use crate::obs::{BatchRequest, ObsClient, ObsError, RESOURCE_NOT_FOUND};

/// obs-websocket requests convergence needs; an OBS missing one is a planning problem.
pub const REQUIRED_REQUESTS: &[&str] = &[
    "GetVersion",
    "GetInputKindList",
    "GetSceneList",
    "GetCurrentProgramScene",
    "GetInputList",
    "GetInputSettings",
    "GetInputMute",
    "GetInputVolume",
    "GetInputAudioBalance",
    "GetInputAudioSyncOffset",
    "GetInputAudioMonitorType",
    "GetInputAudioTracks",
    "GetSourceFilterList",
    "GetSceneItemList",
    "CreateScene",
    "RemoveScene",
    "CreateInput",
    "RemoveInput",
    "SetInputSettings",
    "SetInputMute",
    "SetInputVolume",
    "SetInputAudioBalance",
    "SetInputAudioSyncOffset",
    "SetInputAudioMonitorType",
    "SetInputAudioTracks",
    "CreateSourceFilter",
    "RemoveSourceFilter",
    "SetSourceFilterIndex",
    "SetSourceFilterSettings",
    "CreateSceneItem",
    "RemoveSceneItem",
    "SetSceneItemTransform",
    "SetSceneItemIndex",
    "SetSceneItemEnabled",
    "SetCurrentProgramScene",
];

/// The transform fields convergence compares; a transform missing one is not comparable.
const TRANSFORM_FIELDS: &[&str] = &[
    "positionX",
    "positionY",
    "rotation",
    "alignment",
    "boundsType",
    "boundsAlignment",
    "boundsWidth",
    "boundsHeight",
    "cropTop",
    "cropRight",
    "cropBottom",
    "cropLeft",
];

/// Whether an obs-websocket version takes `cropToBounds` in item transforms (5.5.0 and later).
pub fn takes_crop_to_bounds(version: Option<&str>) -> bool {
    let mut parts = version.unwrap_or_default().split('.');
    let major = parts.next().and_then(|part| part.parse::<u32>().ok());
    let minor = parts
        .next()
        .and_then(|part| part.chars().take_while(char::is_ascii_digit).collect::<String>().parse::<u32>().ok());
    match (major, minor) {
        (Some(major), Some(minor)) => major > 5 || (major == 5 && minor >= 5),
        _ => false,
    }
}

fn malformed(request_type: &str) -> ObsError {
    ObsError::Malformed { request_type: request_type.to_owned(), message: "a required field is missing".into() }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NamedScene {
    scene_name: String,
    scene_uuid: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NamedInput {
    input_name: String,
    input_uuid: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListedItem {
    scene_item_id: f64,
    scene_item_index: f64,
    source_name: String,
    source_uuid: String,
    scene_item_enabled: bool,
    #[serde(default)]
    scene_item_transform: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListedFilter {
    filter_name: String,
    filter_kind: String,
    filter_index: f64,
    filter_settings: JsonObject,
}

fn decode<T: serde::de::DeserializeOwned>(request_type: &str, values: Vec<JsonObject>) -> Result<Vec<T>, ObsError> {
    values
        .into_iter()
        .map(|value| {
            serde_json::from_value(Value::Object(value)).map_err(|error| ObsError::Malformed {
                request_type: request_type.to_owned(),
                message: error.to_string(),
            })
        })
        .collect()
}

/// Reads everything the planner needs about `show`.
pub async fn observe(client: &ObsClient, show: &str) -> Result<ObservedState, ObsError> {
    let (get_version, get_kinds, get_scenes, get_program, get_inputs) = (
        GetVersion {},
        GetInputKindList { unversioned: Some(false) },
        GetSceneList::default(),
        GetCurrentProgramScene::default(),
        GetInputList::default(),
    );
    let (version, kinds, scenes, program, inputs) = tokio::try_join!(
        client.call(&get_version),
        client.call(&get_kinds),
        client.call(&get_scenes),
        client.call(&get_program),
        client.call(&get_inputs),
    )?;
    let scenes: Vec<NamedScene> = decode("GetSceneList", scenes.scenes.ok_or_else(|| malformed("GetSceneList"))?)?;
    let inputs: Vec<NamedInput> = decode("GetInputList", inputs.inputs.ok_or_else(|| malformed("GetInputList"))?)?;
    let available = version.available_requests.ok_or_else(|| malformed("GetVersion"))?;
    let managed_inputs: Vec<&NamedInput> = inputs
        .iter()
        .filter(|input| parse_managed_name(&input.input_name, show).and_then(|name| name.id).is_some())
        .collect();
    let managed_scenes: Vec<&NamedScene> =
        scenes.iter().filter(|scene| parse_managed_name(&scene.scene_name, show).is_some()).collect();

    let input_reads = futures_util::future::try_join_all(managed_inputs.iter().map(|input| read_input(client, input)));
    let item_reads = futures_util::future::try_join_all(managed_scenes.iter().map(|scene| read_items(client, scene)));
    let (observed_inputs, item_lists) = tokio::try_join!(input_reads, item_reads)?;

    Ok(ObservedState {
        show: show.to_owned(),
        input_kinds: kinds.input_kinds.ok_or_else(|| malformed("GetInputKindList"))?,
        missing_requests: REQUIRED_REQUESTS
            .iter()
            .filter(|request| !available.iter().any(|available| available == *request))
            .map(|request| (*request).to_owned())
            .collect(),
        crop_to_bounds: takes_crop_to_bounds(version.obs_web_socket_version.as_deref()),
        program_scene_name: program.current_program_scene_name.filter(|name| !name.is_empty()),
        scenes: scenes
            .into_iter()
            .map(|scene| ObservedScene { scene_name: scene.scene_name, scene_uuid: scene.scene_uuid })
            .collect(),
        // An input OBS freed after listing it is absent, as the next observation will show.
        inputs: observed_inputs.into_iter().flatten().collect(),
        scene_items: item_lists.into_iter().flatten().collect(),
    })
}

/// A managed scene's items; none when OBS removed the scene after listing it.
async fn read_items(client: &ObsClient, scene: &NamedScene) -> Result<Vec<ObservedSceneItem>, ObsError> {
    let list = match client
        .call(&GetSceneItemList { scene_uuid: Some(scene.scene_uuid.clone()), ..GetSceneItemList::default() })
        .await
    {
        Ok(list) => list,
        Err(error) if error.code() == Some(RESOURCE_NOT_FOUND) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let items: Vec<ListedItem> = decode("GetSceneItemList", list.scene_items.unwrap_or_default())?;
    Ok(items
        .into_iter()
        .map(|item| ObservedSceneItem {
            scene_uuid: scene.scene_uuid.clone(),
            scene_item_id: item.scene_item_id,
            scene_item_index: item.scene_item_index,
            source_name: item.source_name,
            source_uuid: item.source_uuid,
            scene_item_enabled: item.scene_item_enabled,
            scene_item_transform: comparable_transform(item.scene_item_transform),
        })
        .collect())
}

/// The transform, when OBS sent every field convergence compares (it sends more, which are kept).
fn comparable_transform(value: Option<Value>) -> Option<JsonObject> {
    let Some(Value::Object(transform)) = value else { return None };
    let complete = TRANSFORM_FIELDS.iter().all(|field| match (field, transform.get(*field)) {
        (&"boundsType", Some(Value::String(_))) => true,
        (&"boundsType", _) => false,
        (_, Some(Value::Number(_))) => true,
        _ => false,
    });
    complete.then_some(transform)
}

/// Settings, filters and audio in one batch; inputs without audio fail the audio requests, which
/// is fine. `None` when OBS freed the input after listing it.
async fn read_input(client: &ObsClient, input: &NamedInput) -> Result<Option<ObservedInput>, ObsError> {
    let uuid = Some(input.input_uuid.clone());
    let requests = vec![
        BatchRequest::of(&GetInputSettings { input_uuid: uuid.clone(), ..GetInputSettings::default() }),
        BatchRequest::of(&GetSourceFilterList {
            source_name: Some(input.input_name.clone()),
            ..GetSourceFilterList::default()
        }),
        BatchRequest::of(&GetInputMute { input_uuid: uuid.clone(), ..GetInputMute::default() }),
        BatchRequest::of(&GetInputVolume { input_uuid: uuid.clone(), ..GetInputVolume::default() }),
        BatchRequest::of(&GetInputAudioBalance { input_uuid: uuid.clone(), ..GetInputAudioBalance::default() }),
        BatchRequest::of(&GetInputAudioSyncOffset { input_uuid: uuid.clone(), ..GetInputAudioSyncOffset::default() }),
        BatchRequest::of(&GetInputAudioMonitorType { input_uuid: uuid.clone(), ..GetInputAudioMonitorType::default() }),
        BatchRequest::of(&GetInputAudioTracks { input_uuid: uuid, ..GetInputAudioTracks::default() }),
    ];
    let mut responses = client.call_batch(&requests, false).await?.into_iter();
    let settings = responses.next().ok_or_else(|| malformed("GetInputSettings"))?;
    if !settings.ok {
        if settings.code == RESOURCE_NOT_FOUND {
            return Ok(None);
        }
        return Err(ObsError::Request {
            request_type: settings.request_type,
            code: settings.code,
            comment: settings.comment,
        });
    }
    let input_kind =
        settings.response_data.get("inputKind").and_then(Value::as_str).ok_or_else(|| malformed("GetInputSettings"))?;
    let input_settings = settings
        .response_data
        .get("inputSettings")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| malformed("GetInputSettings"))?;
    let filters = responses.next().filter(|response| response.ok).and_then(|response| {
        let filters =
            response.response_data.get("filters")?.as_array()?.iter().filter_map(Value::as_object).cloned().collect();
        decode::<ListedFilter>("GetSourceFilterList", filters).ok()
    });
    let audio_responses: Vec<_> = responses.collect();
    Ok(Some(ObservedInput {
        input_name: input.input_name.clone(),
        input_uuid: input.input_uuid.clone(),
        input_kind: input_kind.to_owned(),
        input_settings,
        audio: input_audio(&audio_responses),
        filters: filters.map(|filters| {
            filters
                .into_iter()
                .map(|filter| ObservedFilter {
                    filter_name: filter.filter_name,
                    filter_kind: filter.filter_kind,
                    filter_index: filter.filter_index,
                    filter_settings: filter.filter_settings,
                })
                .collect()
        }),
    }))
}

/// The input's audio when every audio read succeeded. OBS reports a silent volume's dB as null.
fn input_audio(responses: &[crate::obs::BatchResponse]) -> Option<ObsAudioState> {
    if responses.len() != 6 || !responses.iter().all(|response| response.ok) {
        return None;
    }
    let mut merged = JsonObject::new();
    for response in responses {
        merged.extend(response.response_data.clone());
    }
    Some(ObsAudioState {
        muted: merged.get("inputMuted")?.as_bool()?,
        volume_db: match merged.get("inputVolumeDb")? {
            Value::Null => f64::NEG_INFINITY,
            value => value.as_f64()?,
        },
        balance: merged.get("inputAudioBalance")?.as_f64()?,
        sync_offset_ms: merged.get("inputAudioSyncOffset")?.as_f64()?,
        monitor_type: merged.get("monitorType")?.as_str()?.to_owned(),
        tracks: merged.get("inputAudioTracks")?.as_object()?.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crop_to_bounds_from_five_five() {
        assert!(takes_crop_to_bounds(Some("5.5.0")));
        assert!(takes_crop_to_bounds(Some("5.7.4")));
        assert!(!takes_crop_to_bounds(Some("5.4.2")));
        assert!(!takes_crop_to_bounds(None));
    }
}
