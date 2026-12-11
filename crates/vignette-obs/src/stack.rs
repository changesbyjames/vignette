//! A stack: several shows over each other in one OBS. Each layer's show is converged by a runtime
//! of its own with `program` off; the stack owns one more scene, `vignette/<stack>`, and nests
//! every layer's scenes in it, bottom layer first, with only each layer's active scene enabled,
//! and puts it on program once something is in it. [`plan_stack`] is the pure planner (a port of
//! `obs/stack-planner.ts`), [`ObsStack`] converges the stack's scene to the layers it is given.
//! `@strangecyan/vignette/obs`'s `obsStack` runs it as `vignette-obs - --stack <id>`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;

use crate::clock::{Clock, SystemClock};
use crate::json::JsonObject;
use crate::naming::{managed_scene_name, managed_show_of, registry_scene_name};
use crate::obs::{ObsClient, ObsError, ObsEvent};
use crate::runtime::{RetryOptions, backoff};
use crate::status::{Connection, ConnectionPhase, Revision};

/// One layer of a stack as the planner sees it: its show, that show's scenes, and the one shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackLayer {
    /// The show's ID.
    pub show: String,
    /// The scene IDs of the snapshot its target last settled, in snapshot order.
    pub scenes: Vec<String>,
    /// The scene shown: the snapshot's `activeScene`, else its first scene.
    pub active: String,
}

/// One item of the stack's scene, as `GetSceneItemList` reports it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservedStackItem {
    /// The item's ID.
    pub scene_item_id: i64,
    /// Its place, 0 at the bottom.
    pub scene_item_index: i64,
    /// The scene or input it places.
    pub source_name: String,
    /// Whether it is shown.
    pub scene_item_enabled: bool,
}

/// What the stack planner reads of OBS.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ObservedStack {
    /// Every scene name OBS has.
    pub scenes: Vec<String>,
    /// The stack scene's items; `None` while the scene does not exist.
    pub items: Option<Vec<ObservedStackItem>>,
    /// The scene on program, when OBS reports one.
    pub program: Option<String>,
}

/// What the stack planner converges.
#[derive(Debug, Clone, Copy)]
pub struct StackPlannerInput<'a> {
    /// The stack's scene, `vignette/<stack>`.
    pub scene: &'a str,
    /// The layers, bottom first.
    pub layers: &'a [StackLayer],
    /// One observation of OBS.
    pub observed: &'a ObservedStack,
    /// Whether to put the stack's scene on program, once something is in it.
    pub program: bool,
    /// The shows whose scenes stay: every other show's (`vignette/<show>` and the scenes under
    /// it) are removed, and OBS frees their inputs with the last scene placing them. The stack's
    /// own scene always stays. `None` removes nothing.
    pub keep: Option<&'a HashSet<String>>,
}

/// One obs-websocket request of a stack plan, executed in order.
#[derive(Debug, Clone, PartialEq)]
pub struct StackRequest {
    /// The `requestType`.
    pub request_type: &'static str,
    /// The `requestData`.
    pub request_data: JsonObject,
}

/// An item the stack's scene should have: a show's scene, nested, enabled while it is shown.
struct DesiredItem {
    source_name: String,
    enabled: bool,
}

/// Plans one step towards the stack's scene nesting every layer's scenes, bottom layer first, each
/// layer showing only its active scene. Pure. An empty plan means converged; otherwise execute it,
/// observe again and plan again. Ordering waits for a step without creates or removes, because
/// indices are only meaningful once the scene holds exactly the items it should.
///
/// The stack's scene is managed whole: an item in it that no layer places is removed, whoever
/// added it. Nothing outside it is touched; a layer's scenes are its own runtime's to converge.
pub fn plan_stack(input: StackPlannerInput<'_>) -> Vec<StackRequest> {
    let scene = input.scene;
    let observed = input.observed;
    let existing: HashSet<&str> = observed.scenes.iter().map(String::as_str).collect();
    // A layer's scene is nested only once its runtime has made it.
    let desired: Vec<DesiredItem> = input
        .layers
        .iter()
        .flat_map(|layer| {
            layer.scenes.iter().filter_map(|id| {
                let source_name = managed_scene_name(&layer.show, id);
                existing
                    .contains(source_name.as_str())
                    .then(|| DesiredItem { source_name, enabled: *id == layer.active })
            })
        })
        .collect();
    let Some(items) = &observed.items else {
        // A new scene takes its items in order, each on top of the last.
        let mut requests = vec![request("CreateScene", crate::object! { "sceneName" => scene })];
        requests.extend(desired.iter().map(|item| create_item(scene, item)));
        requests.extend(program_requests(&input, &desired));
        requests.extend(prune_requests(&input, &desired));
        return requests;
    };
    let wanted: HashMap<&str, &DesiredItem> = desired.iter().map(|item| (item.source_name.as_str(), item)).collect();
    let mut sorted: Vec<&ObservedStackItem> = items.iter().collect();
    sorted.sort_by_key(|item| item.scene_item_index);
    let mut seen = HashSet::new();
    let mut removes = Vec::new();
    let mut kept = Vec::new();
    for item in sorted {
        // Anything not placed, and every repeat of an item that is, goes.
        if !wanted.contains_key(item.source_name.as_str()) || seen.contains(item.source_name.as_str()) {
            removes.push(request(
                "RemoveSceneItem",
                crate::object! { "sceneName" => scene, "sceneItemId" => item.scene_item_id },
            ));
            continue;
        }
        seen.insert(item.source_name.as_str());
        kept.push(item);
    }
    let creates: Vec<StackRequest> = desired
        .iter()
        .filter(|item| !seen.contains(item.source_name.as_str()))
        .map(|item| create_item(scene, item))
        .collect();
    // Show before hiding, so a layer switching scenes never shows neither.
    let mut toggles: Vec<(bool, StackRequest)> = kept
        .iter()
        .filter_map(|item| {
            let enabled = wanted.get(item.source_name.as_str()).is_some_and(|wanted| wanted.enabled);
            (item.scene_item_enabled != enabled).then(|| {
                let data = crate::object! {
                    "sceneName" => scene,
                    "sceneItemId" => item.scene_item_id,
                    "sceneItemEnabled" => enabled,
                };
                (enabled, request("SetSceneItemEnabled", data))
            })
        })
        .collect();
    toggles.sort_by_key(|(enabled, _)| !enabled);
    let structural = !removes.is_empty() || !creates.is_empty();
    let ordering = if structural { Vec::new() } else { order_requests(scene, &kept, &desired) };
    let mut requests = creates;
    requests.extend(toggles.into_iter().map(|(_, request)| request));
    requests.extend(removes);
    requests.extend(ordering);
    requests.extend(program_requests(&input, &desired));
    requests.extend(prune_requests(&input, &desired));
    requests
}

fn request(request_type: &'static str, request_data: JsonObject) -> StackRequest {
    StackRequest { request_type, request_data }
}

/// Places a show's scene in the stack's scene, enabled while it is shown.
fn create_item(scene: &str, item: &DesiredItem) -> StackRequest {
    request(
        "CreateSceneItem",
        crate::object! {
            "sceneName" => scene,
            "sourceName" => item.source_name.as_str(),
            "sceneItemEnabled" => item.enabled,
        },
    )
}

/// Moves every item to its place when the scene's order differs from the layers'.
fn order_requests(scene: &str, kept: &[&ObservedStackItem], desired: &[DesiredItem]) -> Vec<StackRequest> {
    let ordered = kept
        .iter()
        .enumerate()
        .all(|(index, item)| desired.get(index).is_some_and(|wanted| wanted.source_name == item.source_name));
    if ordered {
        return Vec::new();
    }
    let ids: HashMap<&str, i64> = kept.iter().map(|item| (item.source_name.as_str(), item.scene_item_id)).collect();
    desired
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let id = ids.get(item.source_name.as_str())?;
            Some(request(
                "SetSceneItemIndex",
                crate::object! { "sceneName" => scene, "sceneItemId" => *id, "sceneItemIndex" => index },
            ))
        })
        .collect()
}

/// Puts the stack's scene on program, when asked to and something is in it.
fn program_requests(input: &StackPlannerInput<'_>, desired: &[DesiredItem]) -> Vec<StackRequest> {
    if !input.program || desired.is_empty() || input.observed.program.as_deref() == Some(input.scene) {
        return Vec::new();
    }
    vec![request("SetCurrentProgramScene", crate::object! { "sceneName" => input.scene })]
}

/// Removes the scenes of every show not kept: last, and while the stack is to go on program only
/// once something is in it to put there, so a scene on program is not removed for nothing. A
/// show's registry scene goes with the rest.
fn prune_requests(input: &StackPlannerInput<'_>, desired: &[DesiredItem]) -> Vec<StackRequest> {
    let Some(keep) = input.keep else { return Vec::new() };
    let waiting = input.program && input.observed.program.as_deref() != Some(input.scene) && desired.is_empty();
    if waiting {
        return Vec::new();
    }
    let own = managed_show_of(input.scene);
    input
        .observed
        .scenes
        .iter()
        .filter(|name| managed_show_of(name).is_some_and(|show| Some(show) != own && !keep.contains(show)))
        .map(|name| request("RemoveScene", crate::object! { "sceneName" => name.as_str() }))
        .collect()
}

/// What the stack's scene should show: its layers, bottom first, and the shows that stay.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackDesired {
    /// Counts what the stack was given; its status reports the last one it settled.
    pub revision: i64,
    /// The layers to nest, bottom first: each one whose runtime settled a snapshot.
    pub layers: Vec<StackLayer>,
    /// With pruning, the shows whose scenes stay, once every layer's show is known; `None`
    /// removes nothing.
    #[serde(default)]
    pub keep: Option<HashSet<String>>,
}

/// Where a stack's scene is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StackPhase {
    /// Not given anything yet.
    Idle,
    /// Connecting to OBS.
    Connecting,
    /// Changing the stack's scene.
    Synchronising,
    /// The stack's scene holds what it was last given.
    Settled,
    /// The last attempt failed; it retries.
    Error,
    /// Shut down.
    Disposed,
}

/// A stack's status: its scene's convergence and its connection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StackStatus {
    /// Where the stack's scene is.
    pub phase: StackPhase,
    /// The revision of [`StackDesired`] last given, and last settled.
    #[serde(default)]
    pub revision: Revision,
    /// The obs-websocket connection, once one was attempted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection: Option<Connection>,
    /// Why the stack's scene last failed to converge; cleared once it does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl StackStatus {
    /// One JSON line, as `vignette-obs --stack --status-json` writes it.
    pub fn to_json_line(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// One human line, for stderr.
    pub fn describe(&self, scene: &str) -> String {
        let phase = serde_json::to_value(self.phase).ok().and_then(|value| value.as_str().map(str::to_owned));
        let mut line = format!("{scene}: {}", phase.unwrap_or_default());
        if let Some(settled) = self.revision.settled {
            line.push_str(&format!(" (revision {settled})"));
        }
        if let Some(error) = &self.error {
            line.push_str(&format!(": {error}"));
        }
        line
    }
}

/// How an [`ObsStack`] is configured.
pub struct ObsStackOptions {
    /// The stack's ID: its scene is `vignette/<id>`. Not the show ID of any layer.
    pub id: String,
    /// The obs-websocket URL.
    pub url: String,
    /// The obs-websocket password.
    pub password: Option<String>,
    /// Whether to put the stack's scene on program once something is in it. It is set once, so
    /// an operator who switches away is not fought.
    pub program: bool,
    /// Backoff for reconnects.
    pub retry: RetryOptions,
    /// Timers and jitter.
    pub clock: Arc<dyn Clock>,
}

impl ObsStackOptions {
    /// A stack `id` in the OBS at `url`, put on program, with the default backoff.
    pub fn new(id: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            url: url.into(),
            password: None,
            program: true,
            retry: RetryOptions::default(),
            clock: Arc::new(SystemClock),
        }
    }
}

/// Converging rounds in a row before a stack's scene that never settles counts as failing.
const MAXIMUM_ROUNDS: u32 = 8;

/// Scenes or the stack's items changed, so the stack's scene may need converging again.
const STACK_EVENTS: [&str; 9] = [
    "SceneCreated",
    "SceneRemoved",
    "SceneNameChanged",
    "SceneItemCreated",
    "SceneItemRemoved",
    "SceneItemListReindexed",
    "SceneItemEnableStateChanged",
    "CurrentSceneCollectionChanged",
    "CurrentProgramSceneChanged",
];

/// Converges one stack's scene, `vignette/<id>`, to the layers it is given with [`ObsStack::set`].
/// It connects once first given something, converges again whenever OBS's scenes change, and
/// reconnects with backoff when OBS goes away. Dropping it, or [`ObsStack::shutdown`], disconnects;
/// OBS keeps the scene.
pub struct ObsStack {
    scene: String,
    desired: watch::Sender<Option<StackDesired>>,
    status: watch::Receiver<StackStatus>,
    cancel: CancellationToken,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl ObsStack {
    /// Starts a stack. Call inside a Tokio runtime.
    pub fn start(options: ObsStackOptions) -> Self {
        let scene = registry_scene_name(&options.id);
        let (desired, desired_rx) = watch::channel(None);
        let idle =
            StackStatus { phase: StackPhase::Idle, revision: Revision::default(), connection: None, error: None };
        let (status_tx, status) = watch::channel(idle);
        let cancel = CancellationToken::new();
        let converger = Converger {
            program_pending: options.program,
            scene: scene.clone(),
            options,
            desired: desired_rx,
            status: status_tx,
            client: None,
            attempt: 0,
        };
        let task = tokio::spawn(converger.run(cancel.clone()));
        Self { scene, desired, status, cancel, task: Some(task) }
    }

    /// The stack's scene, `vignette/<id>`: what goes on program.
    pub fn scene(&self) -> &str {
        &self.scene
    }

    /// Gives the stack what to show.
    pub fn set(&self, desired: StackDesired) {
        self.desired.send_replace(Some(desired));
    }

    /// The current status.
    pub fn status(&self) -> StackStatus {
        self.status.borrow().clone()
    }

    /// Watches the status.
    pub fn watch_status(&self) -> watch::Receiver<StackStatus> {
        self.status.clone()
    }

    /// Disconnects and waits until the stack has stopped.
    pub async fn shutdown(mut self) {
        self.cancel.cancel();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for ObsStack {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// The stack's task: one converging loop.
struct Converger {
    options: ObsStackOptions,
    scene: String,
    desired: watch::Receiver<Option<StackDesired>>,
    status: watch::Sender<StackStatus>,
    client: Option<(ObsClient, broadcast::Receiver<ObsEvent>)>,
    attempt: u32,
    program_pending: bool,
}

/// Why waiting ended.
enum Wake {
    Changed,
    Closed(String),
    Stop,
}

impl Converger {
    async fn run(mut self, cancel: CancellationToken) {
        // Nothing to converge until something is given.
        let mut dirty = false;
        loop {
            if dirty && self.desired.borrow().is_some() {
                let result = tokio::select! {
                    () = cancel.cancelled() => break,
                    result = self.converge() => result,
                };
                if let Err(error) = result {
                    if self.retry(error, &cancel).await {
                        break;
                    }
                    dirty = true;
                    continue;
                }
            }
            match self.wait(&cancel).await {
                Wake::Changed => dirty = true,
                Wake::Closed(error) => {
                    if self.retry(error, &cancel).await {
                        break;
                    }
                    dirty = true;
                }
                Wake::Stop => break,
            }
        }
        if let Some((client, _)) = self.client.take() {
            client.disconnect();
        }
        self.report(|status| status.phase = StackPhase::Disposed);
    }

    /// Waits for something to look again for: new layers, OBS's scenes changing, or the close.
    async fn wait(&mut self, cancel: &CancellationToken) -> Wake {
        loop {
            let event = async {
                match &mut self.client {
                    Some((_, events)) => Some(events.recv().await),
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = cancel.cancelled() => return Wake::Stop,
                changed = self.desired.changed() => {
                    return if changed.is_ok() { Wake::Changed } else { Wake::Stop };
                }
                Some(event) = event => match event {
                    Ok(ObsEvent::Event { event_type, .. }) if STACK_EVENTS.contains(&event_type.as_str()) => {
                        return Wake::Changed;
                    }
                    Ok(ObsEvent::Event { .. }) => {}
                    // Missed events: look again.
                    Err(broadcast::error::RecvError::Lagged(_)) => return Wake::Changed,
                    Ok(ObsEvent::Closed { code, reason }) => {
                        let message = if reason.is_empty() {
                            format!("The OBS connection closed (code {}).", code.unwrap_or(1006))
                        } else {
                            reason
                        };
                        return Wake::Closed(message);
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        return Wake::Closed("The OBS connection closed.".into());
                    }
                },
            }
        }
    }

    /// Drops the connection, reports the failure and waits with backoff, or until new layers
    /// arrive. Says whether the stack was stopped meanwhile.
    async fn retry(&mut self, error: String, cancel: &CancellationToken) -> bool {
        if let Some((client, _)) = self.client.take() {
            client.disconnect();
        }
        let delay = backoff(&self.options.retry, self.attempt, self.options.clock.random());
        self.attempt += 1;
        self.report(|status| {
            status.phase = StackPhase::Error;
            status.error = Some(error.clone());
            status.connection = Some(Connection { phase: ConnectionPhase::RetryWait, error: Some(error.clone()) });
        });
        let sleep = self.options.clock.sleep(delay);
        tokio::select! {
            () = cancel.cancelled() => return true,
            () = sleep => {}
            changed = self.desired.changed() => {
                if changed.is_err() {
                    return true;
                }
            }
        }
        self.report(|status| status.phase = StackPhase::Connecting);
        false
    }

    /// Rounds until one changes nothing; more changing rounds in a row than the most mean the
    /// scene never settles, a failure.
    async fn converge(&mut self) -> Result<(), String> {
        let mut rounds = 0;
        loop {
            let (changed, revision) = self.round().await.map_err(|error| error.to_string())?;
            if !changed {
                self.attempt = 0;
                self.report(|status| {
                    status.phase = StackPhase::Settled;
                    status.revision.settled = Some(revision);
                    status.error = None;
                });
                return Ok(());
            }
            rounds += 1;
            if rounds > MAXIMUM_ROUNDS {
                return Err(format!("The stack scene '{}' did not settle.", self.scene));
            }
        }
    }

    /// Observes, plans and executes once; says whether it changed anything, and for which
    /// revision it planned.
    async fn round(&mut self) -> Result<(bool, i64), ObsError> {
        let client = self.connect().await?;
        let desired = self.desired.borrow_and_update().clone().unwrap_or_default();
        let observed = observe(&client, &self.scene).await?;
        let plan = plan_stack(StackPlannerInput {
            scene: &self.scene,
            layers: &desired.layers,
            observed: &observed,
            program: self.program_pending,
            keep: desired.keep.as_ref(),
        });
        if plan.is_empty() {
            // The program is set once, so an operator's later switch stands.
            if observed.program.as_deref() == Some(self.scene.as_str()) {
                self.program_pending = false;
            }
            return Ok((false, desired.revision));
        }
        self.report(|status| status.phase = StackPhase::Synchronising);
        for request in plan {
            client.call_raw(request.request_type, request.request_data).await?;
        }
        Ok((true, desired.revision))
    }

    async fn connect(&mut self) -> Result<ObsClient, ObsError> {
        if let Some((client, _)) = &self.client {
            return Ok(client.clone());
        }
        self.report(|status| {
            status.phase = StackPhase::Connecting;
            status.connection = Some(Connection { phase: ConnectionPhase::Connecting, error: None });
        });
        let (client, _) = ObsClient::connect(&self.options.url, self.options.password.as_deref()).await?;
        self.client = Some((client.clone(), client.events()));
        self.report(|status| status.connection = Some(Connection { phase: ConnectionPhase::Open, error: None }));
        Ok(client)
    }

    fn report(&self, change: impl FnOnce(&mut StackStatus)) {
        self.status.send_modify(|status| {
            change(status);
            status.revision.desired = self.desired.borrow().as_ref().map(|desired| desired.revision);
        });
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SceneList {
    scenes: Vec<SceneEntry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SceneEntry {
    scene_name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProgramScene {
    #[serde(default)]
    current_program_scene_name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SceneItemList {
    scene_items: Vec<ObservedStackItem>,
}

/// Reads what the stack planner needs: every scene, the program scene, and the stack's items.
async fn observe(client: &ObsClient, scene: &str) -> Result<ObservedStack, ObsError> {
    let list: SceneList = call(client, "GetSceneList", JsonObject::new()).await?;
    let program: ProgramScene = call(client, "GetCurrentProgramScene", JsonObject::new()).await?;
    let scenes: Vec<String> = list.scenes.into_iter().map(|entry| entry.scene_name).collect();
    let program = program.current_program_scene_name.filter(|name| !name.is_empty());
    if !scenes.iter().any(|name| name == scene) {
        return Ok(ObservedStack { scenes, items: None, program });
    }
    let items: SceneItemList = call(client, "GetSceneItemList", crate::object! { "sceneName" => scene }).await?;
    Ok(ObservedStack { scenes, items: Some(items.scene_items), program })
}

async fn call<T: serde::de::DeserializeOwned>(
    client: &ObsClient,
    request_type: &str,
    data: JsonObject,
) -> Result<T, ObsError> {
    let response = client.call_raw(request_type, data).await?;
    serde_json::from_value(serde_json::Value::Object(response))
        .map_err(|error| ObsError::Malformed { request_type: request_type.to_owned(), message: error.to_string() })
}

#[cfg(test)]
mod tests {
    use super::*;

    const STACK: &str = "vignette/program";

    fn grid() -> StackLayer {
        StackLayer { show: "grid".into(), scenes: vec!["main".into(), "takeover".into()], active: "main".into() }
    }

    fn overlay() -> StackLayer {
        StackLayer { show: "overlay".into(), scenes: vec!["main".into()], active: "main".into() }
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn every_scene() -> Vec<String> {
        names(&[
            "vignette/grid",
            "vignette/grid/main",
            "vignette/grid/takeover",
            "vignette/overlay",
            "vignette/overlay/main",
        ])
    }

    fn with_stack(mut scenes: Vec<String>) -> Vec<String> {
        scenes.push(STACK.into());
        scenes
    }

    fn item(id: i64, source_name: &str, enabled: bool) -> ObservedStackItem {
        ObservedStackItem {
            scene_item_id: id,
            scene_item_index: id - 1,
            source_name: source_name.into(),
            scene_item_enabled: enabled,
        }
    }

    fn observed(scenes: Vec<String>, items: Option<Vec<ObservedStackItem>>, program: Option<&str>) -> ObservedStack {
        ObservedStack { scenes, items, program: program.map(str::to_owned) }
    }

    /// One line per request: what it names (an item's source or ID, else a scene), then whether
    /// it shows the item and where it moves it, when it says.
    fn plan(
        layers: &[StackLayer],
        observed: &ObservedStack,
        program: bool,
        keep: Option<&HashSet<String>>,
    ) -> Vec<String> {
        let requests = plan_stack(StackPlannerInput { scene: STACK, layers, observed, program, keep });
        requests
            .iter()
            .map(|request| {
                let data = &request.request_data;
                let named =
                    data.get("sourceName").or_else(|| data.get("sceneItemId")).or_else(|| data.get("sceneName"));
                let detail = named.map(|value| value.to_string().replace('"', "")).unwrap_or_default();
                let flags = data.get("sceneItemEnabled").map(|value| format!(" {value}")).unwrap_or_default();
                let index = data.get("sceneItemIndex").map(|value| format!(" @{value}")).unwrap_or_default();
                format!("{} {detail}{flags}{index}", request.request_type)
            })
            .collect()
    }

    #[test]
    fn creates_the_scene_with_every_layers_scenes_bottom_first_only_the_active_ones_shown() {
        assert_eq!(
            plan(&[grid(), overlay()], &observed(every_scene(), None, None), true, None),
            [
                "CreateScene vignette/program",
                "CreateSceneItem vignette/grid/main true",
                "CreateSceneItem vignette/grid/takeover false",
                "CreateSceneItem vignette/overlay/main true",
                "SetCurrentProgramScene vignette/program",
            ]
        );
    }

    #[test]
    fn waits_for_a_layers_scenes_until_its_runtime_has_made_them() {
        let scenes = names(&["vignette/grid", "vignette/grid/main", STACK]);
        assert_eq!(
            plan(&[grid(), overlay()], &observed(scenes, Some(vec![]), Some(STACK)), false, None),
            ["CreateSceneItem vignette/grid/main true"]
        );
    }

    #[test]
    fn is_empty_once_the_scene_holds_what_the_layers_show() {
        let items = vec![
            item(1, "vignette/grid/main", true),
            item(2, "vignette/grid/takeover", false),
            item(3, "vignette/overlay/main", true),
        ];
        let observed = observed(with_stack(every_scene()), Some(items), Some(STACK));
        assert!(plan(&[grid(), overlay()], &observed, false, None).is_empty());
    }

    #[test]
    fn shows_a_layers_new_active_scene_before_hiding_the_old_one() {
        let items = vec![
            item(1, "vignette/grid/main", true),
            item(2, "vignette/grid/takeover", false),
            item(3, "vignette/overlay/main", true),
        ];
        let layers = [StackLayer { active: "takeover".into(), ..grid() }, overlay()];
        let observed = observed(with_stack(every_scene()), Some(items), Some(STACK));
        assert_eq!(
            plan(&layers, &observed, false, None),
            ["SetSceneItemEnabled 2 true", "SetSceneItemEnabled 1 false"]
        );
    }

    #[test]
    fn removes_what_no_layer_places_and_repeats_before_reordering_in_a_later_step() {
        let items = vec![
            item(1, "vignette/overlay/main", true),
            item(2, "Operator camera", true),
            item(3, "vignette/grid/main", true),
            item(4, "vignette/grid/main", true),
            item(5, "vignette/grid/takeover", false),
        ];
        let observed = observed(with_stack(every_scene()), Some(items), Some(STACK));
        assert_eq!(plan(&[grid(), overlay()], &observed, false, None), ["RemoveSceneItem 2", "RemoveSceneItem 4"]);
    }

    #[test]
    fn orders_the_items_as_the_layers_are_once_nothing_is_created_or_removed() {
        let items = vec![
            item(1, "vignette/overlay/main", true),
            item(2, "vignette/grid/main", true),
            item(3, "vignette/grid/takeover", false),
        ];
        let observed = observed(with_stack(every_scene()), Some(items), Some(STACK));
        assert_eq!(
            plan(&[grid(), overlay()], &observed, false, None),
            ["SetSceneItemIndex 2 @0", "SetSceneItemIndex 3 @1", "SetSceneItemIndex 1 @2"]
        );
    }

    #[test]
    fn removes_every_other_shows_scenes_last_when_told_which_shows_stay() {
        let items = vec![item(1, "vignette/grid/main", true), item(2, "vignette/grid/takeover", false)];
        let scenes = names(&[
            "vignette/grid",
            "vignette/grid/main",
            "vignette/grid/takeover",
            "vignette/broadcast",
            "vignette/broadcast/main",
            "vignette/program/extra",
            "Operator's scene",
            STACK,
        ]);
        let keep: HashSet<String> = ["grid".to_owned()].into();
        let on_air = observed(scenes.clone(), Some(items.clone()), Some("vignette/broadcast/main"));
        assert_eq!(
            plan(&[grid()], &on_air, true, Some(&keep)),
            [
                "SetCurrentProgramScene vignette/program",
                "RemoveScene vignette/broadcast",
                "RemoveScene vignette/broadcast/main",
            ]
        );
        assert!(plan(&[grid()], &observed(scenes, Some(items), Some(STACK)), false, None).is_empty());
        // Nothing to put on program yet: what is on it stays until there is.
        let waiting =
            observed(names(&["vignette/broadcast", "vignette/broadcast/main"]), None, Some("vignette/broadcast/main"));
        assert_eq!(plan(&[grid()], &waiting, true, Some(&keep)), ["CreateScene vignette/program"]);
    }

    #[test]
    fn puts_the_scene_on_program_only_when_asked_and_something_is_in_it() {
        let observed = observed(with_stack(every_scene()), Some(vec![]), Some("Starting soon"));
        assert!(plan(&[], &observed, true, None).is_empty());
        assert_eq!(
            plan(&[overlay()], &observed, true, None),
            ["CreateSceneItem vignette/overlay/main true", "SetCurrentProgramScene vignette/program"]
        );
        assert_eq!(plan(&[overlay()], &observed, false, None), ["CreateSceneItem vignette/overlay/main true"]);
    }
}
