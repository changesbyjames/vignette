//! Runs a plan phase by phase (`executor.ts`). Batched phases go as one request; the others one by
//! one, so created item IDs are known and validity is checked between them.

use std::collections::HashMap;

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::json::{JsonObject, number};
use crate::model::{AudioChange, Operation, OperationKind, Phase, PlacementRef, Plan};
use crate::naming::{managed_scene_name, managed_source_name, registry_scene_name};
use crate::obs::{BatchRequest, ObsClient, ObsError, RESOURCE_NOT_FOUND};

/// Plan execution failed after remote state may have changed.
#[derive(Debug, Clone, thiserror::Error)]
#[error("OBS execution failed at operation '{operation_key}'. {cause}")]
pub struct ExecutionError {
    /// The operation that failed.
    pub operation_key: String,
    /// Why.
    pub cause: ObsError,
}

/// A scene item address: its scene selector and ID.
#[derive(Clone)]
struct Address {
    scene: JsonObject,
    scene_item_id: f64,
}

/// Executes `plan`. `cancel` is checked before each phase and each unbatched operation; once
/// cancelled, execution stops early (`Ok(false)`), because its observation no longer holds.
pub async fn execute(client: &ObsClient, plan: &Plan, cancel: &CancellationToken) -> Result<bool, ExecutionError> {
    let mut created: HashMap<String, Address> = HashMap::new();
    for phase in Phase::ALL {
        if cancel.is_cancelled() {
            return Ok(false);
        }
        let operations: Vec<&Operation> = plan.operations.iter().filter(|operation| operation.phase == phase).collect();
        if operations.is_empty() {
            continue;
        }
        if phase.batched() {
            execute_batch(client, &plan.show, &operations, &created).await?;
            continue;
        }
        for operation in operations {
            if cancel.is_cancelled() {
                return Ok(false);
            }
            execute_one(client, &plan.show, operation, &mut created).await?;
        }
    }
    Ok(true)
}

fn failure(operation: &Operation, cause: ObsError) -> ExecutionError {
    ExecutionError { operation_key: operation.key.clone(), cause }
}

/// Sends a phase as one batch and fails at the first unsuccessful response that matters.
async fn execute_batch(
    client: &ObsClient,
    show: &str,
    operations: &[&Operation],
    created: &HashMap<String, Address>,
) -> Result<(), ExecutionError> {
    let requests = operations
        .iter()
        .map(|operation| request(operation, show, created).map_err(|cause| failure(operation, cause)))
        .collect::<Result<Vec<_>, _>>()?;
    let responses = client.call_batch(&requests, false).await.map_err(|cause| failure(operations[0], cause))?;
    for (index, operation) in operations.iter().enumerate() {
        let Some(response) = responses.get(index) else {
            return Err(failure(
                operation,
                ObsError::Malformed {
                    request_type: "RequestBatch".into(),
                    message: "OBS returned too few batch responses.".into(),
                },
            ));
        };
        if !response.ok && !already_gone(operation, response.code) {
            return Err(failure(
                operation,
                ObsError::Request {
                    request_type: response.request_type.clone(),
                    code: response.code,
                    comment: response.comment.clone(),
                },
            ));
        }
    }
    Ok(())
}

/// A removal of something OBS no longer has is done: OBS frees an input when the last item
/// showing it goes, and an operator may delete something between observation and execution.
fn already_gone(operation: &Operation, code: u16) -> bool {
    operation.phase.removes() && code == RESOURCE_NOT_FOUND
}

async fn execute_one(
    client: &ObsClient,
    show: &str,
    operation: &Operation,
    created: &mut HashMap<String, Address>,
) -> Result<(), ExecutionError> {
    let request = request(operation, show, created).map_err(|cause| failure(operation, cause))?;
    let response = client
        .call_raw(&request.request_type, request.request_data)
        .await
        .map_err(|cause| failure(operation, cause))?;
    if let OperationKind::CreatePlacement { scene_id, layer_id, .. } = &operation.kind {
        let scene_item_id = response.get("sceneItemId").and_then(Value::as_f64).ok_or_else(|| {
            failure(
                operation,
                ObsError::Malformed { request_type: "CreateSceneItem".into(), message: "no sceneItemId".into() },
            )
        })?;
        let mut scene = JsonObject::new();
        scene.insert("sceneName".into(), managed_scene_name(show, scene_id).into());
        created.insert(created_key(scene_id, layer_id), Address { scene, scene_item_id });
    }
    Ok(())
}

fn created_key(scene_id: &str, layer_id: &str) -> String {
    format!("{scene_id}:{layer_id}")
}

fn batch(request_type: &str, data: JsonObject) -> BatchRequest {
    BatchRequest { request_type: request_type.to_owned(), request_data: data }
}

/// The obs-websocket request for one operation; created placements resolve to their new IDs.
fn request(operation: &Operation, show: &str, created: &HashMap<String, Address>) -> Result<BatchRequest, ObsError> {
    let input = |source_id: &str| managed_source_name(show, source_id);
    Ok(match &operation.kind {
        OperationKind::CreateScene { scene_name } => {
            batch("CreateScene", crate::object! { "sceneName" => scene_name.clone() })
        }
        OperationKind::CreateInput { input_name, input_kind, input_settings, .. } => batch(
            "CreateInput",
            crate::object! {
                "sceneName" => registry_scene_name(show),
                "inputName" => input_name.clone(),
                "inputKind" => input_kind.clone(),
                "inputSettings" => Value::Object(input_settings.clone()),
                "sceneItemEnabled" => false,
            },
        ),
        OperationKind::CreatePlacement { scene_id, source_id, .. } => batch(
            "CreateSceneItem",
            crate::object! {
                "sceneName" => managed_scene_name(show, scene_id),
                "sourceName" => input(source_id),
                "sceneItemEnabled" => false,
            },
        ),
        OperationKind::SetInputSettings { source_id, input_settings } => batch(
            "SetInputSettings",
            crate::object! {
                "inputName" => input(source_id),
                "inputSettings" => Value::Object(input_settings.clone()),
                "overlay" => false,
            },
        ),
        OperationKind::SetInputAudio { source_id, change } => audio_request(input(source_id), change),
        OperationKind::SetProgramScene { scene_id } => {
            batch("SetCurrentProgramScene", crate::object! { "sceneName" => managed_scene_name(show, scene_id) })
        }
        OperationKind::RemoveFilter { source_id, filter_name } => batch(
            "RemoveSourceFilter",
            crate::object! { "sourceName" => input(source_id), "filterName" => filter_name.clone() },
        ),
        OperationKind::CreateFilter { source_id, filter_name, filter_kind, filter_settings } => batch(
            "CreateSourceFilter",
            crate::object! {
                "sourceName" => input(source_id),
                "filterName" => filter_name.clone(),
                "filterKind" => filter_kind.clone(),
                "filterSettings" => Value::Object(filter_settings.clone()),
            },
        ),
        OperationKind::SetFilterSettings { source_id, filter_name, filter_settings } => batch(
            "SetSourceFilterSettings",
            crate::object! {
                "sourceName" => input(source_id),
                "filterName" => filter_name.clone(),
                "filterSettings" => Value::Object(filter_settings.clone()),
                "overlay" => false,
            },
        ),
        OperationKind::SetFilterIndex { source_id, filter_name, filter_index } => batch(
            "SetSourceFilterIndex",
            crate::object! {
                "sourceName" => input(source_id),
                "filterName" => filter_name.clone(),
                "filterIndex" => number(*filter_index),
            },
        ),
        OperationKind::SetTransform { placement, transform } => item_call(
            "SetSceneItemTransform",
            placement,
            created,
            crate::object! { "sceneItemTransform" => Value::Object(transform.clone()) },
        )?,
        OperationKind::SetOrder { placement, scene_item_index } => item_call(
            "SetSceneItemIndex",
            placement,
            created,
            crate::object! { "sceneItemIndex" => number(*scene_item_index) },
        )?,
        OperationKind::SetEnabled { placement, enabled } => {
            item_call("SetSceneItemEnabled", placement, created, crate::object! { "sceneItemEnabled" => *enabled })?
        }
        OperationKind::RemovePlacement { scene_uuid, scene_item_id } => batch(
            "RemoveSceneItem",
            crate::object! { "sceneUuid" => scene_uuid.clone(), "sceneItemId" => number(*scene_item_id) },
        ),
        OperationKind::RemoveScene { scene_uuid } => {
            batch("RemoveScene", crate::object! { "sceneUuid" => scene_uuid.clone() })
        }
        OperationKind::RemoveInput { input_uuid } => {
            batch("RemoveInput", crate::object! { "inputUuid" => input_uuid.clone() })
        }
    })
}

/// The request that sets one part of an input's audio.
fn audio_request(input_name: String, change: &AudioChange) -> BatchRequest {
    match change {
        AudioChange::Muted(value) => {
            batch("SetInputMute", crate::object! { "inputName" => input_name, "inputMuted" => *value })
        }
        AudioChange::VolumeDb(value) => {
            batch("SetInputVolume", crate::object! { "inputName" => input_name, "inputVolumeDb" => number(*value) })
        }
        AudioChange::Balance(value) => batch(
            "SetInputAudioBalance",
            crate::object! { "inputName" => input_name, "inputAudioBalance" => number(*value) },
        ),
        AudioChange::SyncOffsetMs(value) => batch(
            "SetInputAudioSyncOffset",
            crate::object! { "inputName" => input_name, "inputAudioSyncOffset" => number(*value) },
        ),
        AudioChange::MonitorType(value) => batch(
            "SetInputAudioMonitorType",
            crate::object! { "inputName" => input_name, "monitorType" => value.clone() },
        ),
        AudioChange::Tracks(value) => batch(
            "SetInputAudioTracks",
            crate::object! { "inputName" => input_name, "inputAudioTracks" => Value::Object(value.clone()) },
        ),
    }
}

fn item_call(
    request_type: &str,
    placement: &PlacementRef,
    created: &HashMap<String, Address>,
    data: JsonObject,
) -> Result<BatchRequest, ObsError> {
    let address = match placement {
        PlacementRef::Existing { scene_uuid, scene_item_id } => {
            Address { scene: crate::object! { "sceneUuid" => scene_uuid.clone() }, scene_item_id: *scene_item_id }
        }
        PlacementRef::Created { scene_id, layer_id } => {
            created.get(&created_key(scene_id, layer_id)).cloned().ok_or_else(|| ObsError::Malformed {
                request_type: request_type.to_owned(),
                message: "A scene item was addressed before it was created.".into(),
            })?
        }
    };
    let mut request_data = address.scene;
    request_data.insert("sceneItemId".into(), number(address.scene_item_id));
    request_data.extend(data);
    Ok(batch(request_type, request_data))
}
