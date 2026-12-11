//! The OBS runtime as the kernel's medium ([`vignette_target::kernel`]): handles come from OBS
//! source plugins (each loaded once, created once OBS is observed, and checked against OBS's input
//! kinds), and rendering hands the snapshot and the live sources' inputs to the OBS actor, which
//! connects, observes, plans and executes until OBS shows it, as the TypeScript runtime's
//! `obs/machine.ts` does. The actor is one task; its async work runs in tasks that report back as
//! [`Command`]s, and a result for a state already left is ignored by its token.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use indexmap::IndexMap;
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use vignette_target::kernel::{KernelHandle, Medium, Updated as KernelUpdated};

use crate::assets::AssetStore;
use crate::clock::Clock;
use crate::execute::execute;
use crate::json::JsonObject;
use crate::model::ObservedState;
use crate::naming::{managed_scene_name, managed_source_name, registry_scene_name};
use crate::obs::protocol::{GetSceneItemId, GetSceneItemTransform};
use crate::obs::{NOT_READY, ObsClient, ObsError, ObsEvent, SESSION_INVALIDATED};
use crate::observe::observe;
use crate::plan::{PlannerInput, needs_crop_to_bounds, plan};
use crate::plugin::{
    BoxFuture, ContextHost, ObsHandle, ObsInput, ObsSourcePlugin, PluginContext, PluginError, Readiness, Updated,
};
use crate::runtime::RetryOptions;
use crate::status::{Connection, ConnectionPhase};
use crate::stream::{Canvas, Serve, SetupMessage, ShowEvent, Snapshot, Source};

/// What the OBS actor reacts to.
pub(crate) enum Command {
    ObsApply { snapshot: Arc<Snapshot>, inputs: HashMap<String, ObsInput>, reply: oneshot::Sender<Result<(), String>> },
    Setup,
    Connected { token: u64, result: Result<ObsClient, ObsError> },
    Obs { token: u64, event: ObsEvent },
    Observed { token: u64, result: Result<ObservedState, ObsError> },
    Executed { token: u64, result: Result<(), ObsError> },
    Timer { token: u64 },
    Dispose { reply: oneshot::Sender<()> },
}

/// How the OBS medium is configured.
pub(crate) struct ObsConfig {
    pub url: String,
    pub password: Option<String>,
    pub dir: PathBuf,
    pub plugins: Vec<Arc<dyn ObsSourcePlugin>>,
    pub retry: RetryOptions,
    pub clock: Arc<dyn Clock>,
    pub assets: Arc<AssetStore>,
}

/// Whether plugin creates may run: once OBS is observed (its input kinds known), or never.
#[derive(Clone, Default)]
struct Gate {
    kinds: Option<Arc<HashSet<String>>>,
    terminal: Option<String>,
}

/// What plugin contexts reach, shared with every context.
struct Host {
    gate: watch::Sender<Gate>,
    assets: Arc<AssetStore>,
    serve: RwLock<Serve>,
    show: RwLock<Option<String>>,
    client: RwLock<Option<ObsClient>>,
    /// Counts connections, so what was learnt about one OBS is not used with the next.
    connects: AtomicU64,
    clock: Arc<dyn Clock>,
    dir: PathBuf,
}

impl ContextHost for Host {
    fn input_kinds(&self) -> Arc<HashSet<String>> {
        self.gate.borrow().kinds.clone().unwrap_or_default()
    }

    fn resolve_asset(&self, name: &str) -> BoxFuture<'_, Result<PathBuf, PluginError>> {
        let resolved = self.assets.resolve(name).map_err(PluginError::new);
        Box::pin(async move { resolved })
    }

    fn frame_url(&self, frame: &str, source_id: &str, build: Option<&str>) -> Result<String, PluginError> {
        crate::plugin::frame_url(&self.serve.read().expect("serve"), frame, source_id, build).map_err(PluginError::new)
    }

    fn source_file(&self, source_id: &str, extension: &str) -> BoxFuture<'_, Result<PathBuf, PluginError>> {
        let show = self.show.read().expect("show").clone();
        let source_id = source_id.to_owned();
        let extension = extension.to_owned();
        Box::pin(async move {
            let show = show.ok_or_else(|| PluginError::new("The target has no show yet."))?;
            // The input name is unique per show and source; its digest is a safe file name.
            let digest = hex::encode(Sha256::digest(managed_source_name(&show, &source_id)));
            let sources = self.dir.join("sources");
            tokio::fs::create_dir_all(&sources).await.map_err(|error| PluginError::new(error.to_string()))?;
            Ok(sources.join(format!("{}{extension}", &digest[..32])))
        })
    }

    fn request(
        &self,
        source_id: &str,
        request_type: &str,
        mut request_data: JsonObject,
    ) -> BoxFuture<'_, Result<JsonObject, PluginError>> {
        let client = self.client.read().expect("client").clone();
        let show = self.show.read().expect("show").clone();
        let source_id = source_id.to_owned();
        let request_type = request_type.to_owned();
        Box::pin(async move {
            let (Some(client), Some(show)) = (client, show) else {
                return Err(PluginError::new("OBS is not connected."));
            };
            request_data.insert("inputName".into(), managed_source_name(&show, &source_id).into());
            client.call_raw(&request_type, request_data).await.map_err(|error| PluginError::new(error.to_string()))
        })
    }

    fn serve(&self) -> Serve {
        self.serve.read().expect("serve").clone()
    }

    fn show(&self) -> Option<String> {
        self.show.read().expect("show").clone()
    }
}

/// A source's plugin, loaded once before its first create; a failed load is retried.
#[derive(Clone)]
struct Slot {
    plugin: Arc<dyn ObsSourcePlugin>,
    loaded: Arc<Mutex<bool>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ConnState {
    Disconnected,
    Connecting,
    Connected,
    RetryWait,
    Terminal,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ConvState {
    Idle,
    Observing,
    Executing,
    Settled,
    Failed,
    PausedNotReady,
    PausedCollection,
}

/// The snapshot OBS should show, with the inputs of its live handles.
struct ObsDesired {
    generation: u64,
    snapshot: Arc<Snapshot>,
    inputs: HashMap<String, ObsInput>,
}

/// Which desired generation convergence last finished for, settled or failed.
struct Outcome {
    generation: u64,
}

/// The OBS connection and convergence, as one actor.
struct Obs {
    config: ObsConfig,
    commands: mpsc::UnboundedSender<Command>,
    connection_status: watch::Sender<Option<Connection>>,
    host: Arc<Host>,
    cancel: CancellationToken,
    next_token: u64,
    conn: ConnState,
    conn_token: u64,
    conn_cancel: CancellationToken,
    client: Option<ObsClient>,
    conn_error: Option<String>,
    attempt: u32,
    connection: Option<Connection>,
    conv: ConvState,
    conv_token: u64,
    conv_cancel: CancellationToken,
    observed: Option<ObservedState>,
    obs_desired: Option<ObsDesired>,
    generation: u64,
    outcome: Option<Outcome>,
    waiters: Vec<(u64, oneshot::Sender<Result<(), String>>)>,
    settled_active_scene: Option<String>,
    not_ready: u32,
    show: Option<String>,
    noted_cover: bool,
    // Page reloads.
    connects: u64,
    setups: u64,
    reloaded: HashMap<String, String>,
}

impl Obs {
    fn token(&mut self) -> u64 {
        self.next_token += 1;
        self.next_token
    }

    fn send(commands: &mpsc::UnboundedSender<Command>, command: Command) {
        let _ = commands.send(command);
    }

    async fn run(mut self, mut commands: mpsc::UnboundedReceiver<Command>) {
        while let Some(command) = commands.recv().await {
            match command {
                Command::Dispose { reply } => {
                    self.dispose();
                    let _ = reply.send(());
                    return;
                }
                Command::ObsApply { snapshot, inputs, reply } => self.obs_apply(snapshot, inputs, reply),
                // Every setup, including the one a reconnecting stream replays, may follow a server
                // outage: frame pages reload once per setup.
                Command::Setup => self.setups += 1,
                Command::Connected { token, result } => self.connected(token, result),
                Command::Obs { token, event } => {
                    if token == self.conn_token && self.conn == ConnState::Connected {
                        self.obs_event(event);
                    }
                }
                Command::Observed { token, result } => self.observed(token, result),
                Command::Executed { token, result } => self.executed(token, result),
                Command::Timer { token } => self.timer(token),
            }
            self.step();
            self.connection_status.send_if_modified(|current| {
                let changed = *current != self.connection;
                current.clone_from(&self.connection);
                changed
            });
        }
    }

    /// The transitions that need no event: connecting, and convergence.
    fn step(&mut self) {
        loop {
            let before = (self.conn, self.conv);
            self.obs_step();
            if before == (self.conn, self.conv) {
                return;
            }
        }
    }

    // ---- OBS ------------------------------------------------------------------------------------

    /// The kernel hands a snapshot to OBS; the reply comes once convergence settles for it.
    fn obs_apply(
        &mut self,
        snapshot: Arc<Snapshot>,
        inputs: HashMap<String, ObsInput>,
        reply: oneshot::Sender<Result<(), String>>,
    ) {
        if let Some(show) = &self.show
            && *show != snapshot.id
        {
            let _ = reply.send(Err(format!(
                "The stream is for show '{}', but this OBS target manages '{show}'; refusing to touch OBS.",
                snapshot.id
            )));
            return;
        }
        if self.conn == ConnState::Terminal {
            let _ = reply.send(Err(self.conn_error.clone().unwrap_or_else(|| "OBS invalidated the session.".into())));
            return;
        }
        if self.show.is_none() {
            self.show = Some(snapshot.id.clone());
            *self.host.show.write().expect("show") = Some(snapshot.id.clone());
        }
        self.note_cover(&snapshot);
        self.generation += 1;
        let generation = self.generation;
        self.obs_desired = Some(ObsDesired { generation, snapshot, inputs });
        self.waiters.push((generation, reply));
    }

    /// Warns once when an OBS without `cropToBounds` must draw a whole-source `fit="cover"`.
    fn note_cover(&mut self, snapshot: &Snapshot) {
        if self.noted_cover || self.observed.as_ref().is_none_or(|observed| observed.crop_to_bounds) {
            return;
        }
        if needs_crop_to_bounds(snapshot) {
            self.noted_cover = true;
            tracing::warn!(
                "this OBS is older than 30.2 (obs-websocket 5.5.0) and cannot crop a scene item to its bounds, so fit=\"cover\" layers are cropped by each source's declared size"
            );
        }
    }

    fn obs_step(&mut self) {
        if self.conn == ConnState::Disconnected && self.obs_desired.is_some() {
            self.start_connect();
        }
        match self.conv {
            ConvState::Idle if self.conn == ConnState::Connected && self.obs_desired.is_some() => {
                self.enter_observing()
            }
            ConvState::Settled | ConvState::Failed if self.stale() => self.enter_planning(),
            _ => {}
        }
    }

    fn stale(&self) -> bool {
        self.outcome.as_ref().map(|outcome| outcome.generation)
            != self.obs_desired.as_ref().map(|desired| desired.generation)
    }

    fn set_connection(&mut self, phase: ConnectionPhase) {
        let error = match phase {
            ConnectionPhase::RetryWait | ConnectionPhase::Closed => self.conn_error.clone(),
            _ => None,
        };
        self.connection = Some(Connection { phase, error });
    }

    fn start_connect(&mut self) {
        self.conn = ConnState::Connecting;
        self.set_connection(ConnectionPhase::Connecting);
        self.conn_cancel.cancel();
        self.conn_cancel = self.cancel.child_token();
        self.conn_token = self.token();
        let token = self.conn_token;
        let url = self.config.url.clone();
        let password = self.config.password.clone();
        let commands = self.commands.clone();
        let cancel = self.conn_cancel.clone();
        tokio::spawn(async move {
            let result = tokio::select! {
                () = cancel.cancelled() => return,
                result = ObsClient::connect(&url, password.as_deref()) => result.map(|(client, _)| client),
            };
            Self::send(&commands, Command::Connected { token, result });
        });
    }

    fn connected(&mut self, token: u64, result: Result<ObsClient, ObsError>) {
        if token != self.conn_token || self.conn != ConnState::Connecting {
            if let Ok(client) = result {
                client.disconnect();
            }
            return;
        }
        match result {
            Ok(client) => {
                self.conn = ConnState::Connected;
                self.attempt = 0;
                self.conn_error = None;
                self.connects += 1;
                self.host.connects.fetch_add(1, Ordering::Relaxed);
                self.set_connection(ConnectionPhase::Open);
                *self.host.client.write().expect("client") = Some(client.clone());
                let mut events = client.events();
                let commands = self.commands.clone();
                let cancel = self.conn_cancel.clone();
                tokio::spawn(async move {
                    loop {
                        let event = tokio::select! {
                            () = cancel.cancelled() => return,
                            event = events.recv() => event,
                        };
                        match event {
                            Ok(event) => Self::send(&commands, Command::Obs { token, event }),
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                        }
                    }
                });
                self.client = Some(client);
            }
            Err(error) => {
                self.conn_error = Some(error.to_string());
                self.enter_retry_wait();
            }
        }
    }

    fn obs_event(&mut self, event: ObsEvent) {
        match event {
            ObsEvent::Closed { code, reason } => {
                let message = if reason.is_empty() {
                    format!("The OBS connection closed (code {}).", code.unwrap_or(1006))
                } else {
                    reason
                };
                self.conn_error = Some(message);
                self.leave_convergence(ConvState::Idle);
                if code == Some(SESSION_INVALIDATED) {
                    self.enter_terminal();
                } else {
                    self.enter_retry_wait();
                }
            }
            ObsEvent::Event { event_type, .. } => match event_type.as_str() {
                "CurrentSceneCollectionChanging" => self.leave_convergence(ConvState::PausedCollection),
                "CurrentSceneCollectionChanged" => {
                    if self.conv == ConvState::PausedCollection {
                        self.conv = ConvState::Idle;
                    }
                }
                "SceneCreated"
                | "SceneRemoved"
                | "SceneNameChanged"
                | "InputCreated"
                | "InputRemoved"
                | "InputNameChanged"
                | "InputSettingsChanged"
                | "SceneItemCreated"
                | "SceneItemRemoved"
                | "SceneItemListReindexed"
                | "SceneItemEnableStateChanged"
                | "SceneItemTransformChanged" => {
                    if matches!(self.conv, ConvState::Observing | ConvState::Settled | ConvState::Failed) {
                        self.enter_observing();
                    }
                }
                _ => {}
            },
        }
    }

    fn enter_retry_wait(&mut self) {
        self.conn = ConnState::RetryWait;
        self.set_connection(ConnectionPhase::RetryWait);
        self.drop_client();
        self.conn_cancel.cancel();
        self.conn_cancel = self.cancel.child_token();
        self.conn_token = self.token();
        let delay = self.backoff(self.attempt);
        self.spawn_timer(self.conn_token, delay, self.conn_cancel.clone());
    }

    fn enter_terminal(&mut self) {
        self.conn = ConnState::Terminal;
        self.set_connection(ConnectionPhase::Closed);
        self.drop_client();
        self.conn_cancel.cancel();
        let message = self.conn_error.clone().unwrap_or_else(|| "OBS invalidated the session.".into());
        self.host.gate.send_modify(|gate| gate.terminal = Some(message.clone()));
        for (_, waiter) in self.waiters.drain(..) {
            let _ = waiter.send(Err(message.clone()));
        }
    }

    fn drop_client(&mut self) {
        if let Some(client) = self.client.take() {
            client.disconnect();
        }
        *self.host.client.write().expect("client") = None;
    }

    /// Capped exponential backoff for `attempt`, randomised by the jitter ratio.
    fn backoff(&self, attempt: u32) -> std::time::Duration {
        let retry = &self.config.retry;
        let initial = retry.initial_delay.as_millis().max(1) as f64;
        let maximum = (retry.maximum_delay.as_millis() as f64).max(initial);
        let jitter = retry.jitter_ratio.clamp(0.0, 1.0);
        let base = (initial * 2f64.powi(attempt.min(30) as i32)).min(maximum);
        let random = self.config.clock.random();
        let delay = (base * (1.0 + (random * 2.0 - 1.0) * jitter)).round().max(0.0);
        std::time::Duration::from_millis(delay as u64)
    }

    fn spawn_timer(&self, token: u64, delay: std::time::Duration, cancel: CancellationToken) {
        let commands = self.commands.clone();
        let sleep = self.config.clock.sleep(delay);
        tokio::spawn(async move {
            tokio::select! {
                () = cancel.cancelled() => {}
                () = sleep => Self::send(&commands, Command::Timer { token }),
            }
        });
    }

    fn timer(&mut self, token: u64) {
        if token == self.conn_token && self.conn == ConnState::RetryWait {
            self.attempt += 1;
            self.start_connect();
        } else if token == self.conv_token && self.conv == ConvState::PausedNotReady {
            self.enter_observing();
        }
    }

    /// Cancels the convergence task and moves to `next`.
    fn leave_convergence(&mut self, next: ConvState) {
        self.conv_cancel.cancel();
        self.conv_cancel = self.cancel.child_token();
        self.conv_token = self.token();
        self.conv = next;
    }

    fn enter_observing(&mut self) {
        let (Some(client), Some(show)) = (self.client.clone(), self.show.clone()) else {
            self.leave_convergence(ConvState::Idle);
            return;
        };
        self.leave_convergence(ConvState::Observing);
        let token = self.conv_token;
        let cancel = self.conv_cancel.clone();
        let commands = self.commands.clone();
        tokio::spawn(async move {
            let result = tokio::select! {
                () = cancel.cancelled() => return,
                result = observe(&client, &show) => result,
            };
            Self::send(&commands, Command::Observed { token, result });
        });
    }

    fn observed(&mut self, token: u64, result: Result<ObservedState, ObsError>) {
        if token != self.conv_token || self.conv != ConvState::Observing {
            return;
        }
        match result {
            Ok(observed) => {
                let kinds: HashSet<String> = observed.input_kinds.iter().cloned().collect();
                self.host.gate.send_modify(|gate| gate.kinds = Some(Arc::new(kinds)));
                self.observed = Some(observed);
                if let Some(desired) = &self.obs_desired {
                    let snapshot = Arc::clone(&desired.snapshot);
                    self.note_cover(&snapshot);
                }
                self.enter_planning();
            }
            Err(error) => self.failed_request(error),
        }
    }

    /// A "not ready" answer pauses and retries; anything else needs a new connection.
    fn failed_request(&mut self, error: ObsError) {
        let not_ready = error.code() == Some(NOT_READY);
        if not_ready && self.not_ready < self.config.retry.maximum_not_ready {
            self.not_ready += 1;
            self.leave_convergence(ConvState::PausedNotReady);
            let delay = self.backoff(self.not_ready - 1);
            self.spawn_timer(self.conv_token, delay, self.conv_cancel.clone());
            return;
        }
        self.not_ready = 0;
        // Lost: reconnect.
        self.conn_error = Some(error.to_string());
        self.leave_convergence(ConvState::Idle);
        self.enter_retry_wait();
    }

    fn enter_planning(&mut self) {
        let (Some(desired), Some(observed)) = (&self.obs_desired, &self.observed) else {
            self.leave_convergence(ConvState::Idle);
            return;
        };
        let result = plan(PlannerInput {
            desired: &desired.snapshot,
            observed,
            inputs: &desired.inputs,
            settled_active_scene: self.settled_active_scene.as_deref(),
        });
        let generation = desired.generation;
        match result {
            Err(problems) => {
                self.leave_convergence(ConvState::Failed);
                self.finish(generation, Some(problems.join(" ")));
            }
            Ok(plan) if plan.operations.is_empty() => {
                self.settled_active_scene = desired.snapshot.active_scene.clone();
                self.not_ready = 0;
                self.leave_convergence(ConvState::Settled);
                self.finish(generation, None);
            }
            Ok(plan) => {
                self.leave_convergence(ConvState::Executing);
                let token = self.conv_token;
                let cancel = self.conv_cancel.clone();
                let commands = self.commands.clone();
                let Some(client) = self.client.clone() else { return };
                tokio::spawn(async move {
                    let result = execute(&client, &plan, &cancel).await;
                    if cancel.is_cancelled() {
                        return;
                    }
                    let result = result.map(|_| ()).map_err(|error| match error.cause {
                        ObsError::Request { request_type, code, comment } => ObsError::Request {
                            request_type,
                            code,
                            comment: Some(format!(
                                "{} (at operation '{}')",
                                comment.unwrap_or_default(),
                                error.operation_key
                            )),
                        },
                        other => other,
                    });
                    Self::send(&commands, Command::Executed { token, result });
                });
            }
        }
    }

    fn executed(&mut self, token: u64, result: Result<(), ObsError>) {
        if token != self.conv_token || self.conv != ConvState::Executing {
            return;
        }
        match result {
            // Executed or interrupted: re-read OBS, then plan again until nothing is left to do.
            Ok(()) => self.enter_observing(),
            Err(error) => self.failed_request(error),
        }
    }

    /// Records how convergence towards `generation` ended, answers its waiters, and reloads pages
    /// a fresh live convergence placed.
    fn finish(&mut self, generation: u64, error: Option<String>) {
        let reply = error.clone();
        self.outcome = Some(Outcome { generation });
        let mut waiting = Vec::new();
        for (wanted, waiter) in self.waiters.drain(..) {
            if wanted == generation {
                let _ = waiter.send(match &reply {
                    None => Ok(()),
                    Some(problems) => Err(problems.clone()),
                });
            } else {
                waiting.push((wanted, waiter));
            }
        }
        self.waiters = waiting;
        if reply.is_none() && self.conn == ConnState::Connected {
            self.reload_pages();
        }
    }

    /// Reloads pages OBS may show stale: frame pages once per connect and per setup, text pages
    /// once per connect. A page loaded while the show's server was down stays an error page, and
    /// a text page misses changes pushed while OBS was unreachable.
    fn reload_pages(&mut self) {
        let (Some(desired), Some(show), Some(client)) = (&self.obs_desired, &self.show, &self.client) else { return };
        for source in &desired.snapshot.sources {
            let generation = match source.kind.as_str() {
                "frame" => format!("{}.{}", self.connects, self.setups),
                "text" => self.connects.to_string(),
                _ => continue,
            };
            if !desired.inputs.contains_key(&source.id) || self.reloaded.get(&source.id) == Some(&generation) {
                continue;
            }
            self.reloaded.insert(source.id.clone(), generation);
            let client = client.clone();
            let input_name = managed_source_name(show, &source.id);
            tokio::spawn(async move {
                let data = crate::object! { "inputName" => input_name, "propertyName" => "refreshnocache" };
                let _ = client.call_raw("PressInputPropertiesButton", data).await;
            });
        }
    }

    /// Shuts down once every handle is disposed: disconnects and answers the waiters.
    fn dispose(&mut self) {
        self.cancel.cancel();
        self.drop_client();
        for (_, waiter) in self.waiters.drain(..) {
            let _ = waiter.send(Err("The runtime was disposed.".into()));
        }
    }
}

/// The kernel's medium: creates through the plugins, renders through the OBS actor.
pub(crate) struct ObsMedium {
    slots: IndexMap<String, Slot>,
    host: Arc<Host>,
    canvas: RwLock<Option<Canvas>>,
    cancel: CancellationToken,
    actor: mpsc::UnboundedSender<Command>,
    connection: watch::Receiver<Option<Connection>>,
}

impl ObsMedium {
    /// Starts the OBS actor on the current Tokio runtime.
    pub(crate) fn start(config: ObsConfig) -> Self {
        let (gate, _) = watch::channel(Gate::default());
        let host = Arc::new(Host {
            gate,
            assets: Arc::clone(&config.assets),
            serve: RwLock::new(Serve::default()),
            show: RwLock::new(None),
            client: RwLock::new(None),
            connects: AtomicU64::new(0),
            clock: Arc::clone(&config.clock),
            dir: config.dir.clone(),
        });
        let slots = config
            .plugins
            .iter()
            .map(|plugin| {
                (plugin.kind().to_owned(), Slot { plugin: Arc::clone(plugin), loaded: Arc::new(Mutex::new(false)) })
            })
            .collect();
        let cancel = CancellationToken::new();
        let (commands, receiver) = mpsc::unbounded_channel();
        let (connection_status, connection) = watch::channel(None);
        let obs = Obs {
            config,
            commands: commands.clone(),
            connection_status,
            host: Arc::clone(&host),
            cancel: cancel.child_token(),
            next_token: 0,
            conn: ConnState::Disconnected,
            conn_token: 0,
            conn_cancel: CancellationToken::new(),
            client: None,
            conn_error: None,
            attempt: 0,
            connection: None,
            conv: ConvState::Idle,
            conv_token: 0,
            conv_cancel: CancellationToken::new(),
            observed: None,
            obs_desired: None,
            generation: 0,
            outcome: None,
            waiters: Vec::new(),
            settled_active_scene: None,
            not_ready: 0,
            show: None,
            noted_cover: false,
            connects: 0,
            setups: 0,
            reloaded: HashMap::new(),
        };
        tokio::spawn(obs.run(receiver));
        Self { slots, host, canvas: RwLock::new(None), cancel, actor: commands, connection }
    }

    /// The kinds a plugin renders.
    pub(crate) fn kinds(&self) -> HashSet<String> {
        self.slots.keys().cloned().collect()
    }

    fn context(&self) -> Option<PluginContext> {
        let canvas = self.canvas.read().expect("canvas").clone()?;
        Some(PluginContext {
            canvas,
            cancel: self.cancel.child_token(),
            host: Arc::clone(&self.host) as Arc<dyn ContextHost>,
        })
    }
}

impl Medium for ObsMedium {
    type Handle = ObsSourceHandle;
    type Presentation = ObsInput;

    fn setup(&self, setup: &SetupMessage, replay: bool) {
        let _ = self.actor.send(Command::Setup);
        if !replay {
            *self.host.serve.write().expect("serve") = setup.serve.clone();
            *self.canvas.write().expect("canvas") = Some(setup.canvas.clone());
        }
    }

    fn create(&self, source: Source) -> BoxFuture<'static, Result<ObsSourceHandle, String>> {
        let slot = self.slots.get(source.kind.as_str()).cloned();
        let context = self.context();
        let gate = self.host.gate.subscribe();
        let host = Arc::clone(&self.host);
        Box::pin(async move {
            let id = source.id.clone();
            let handle = create(slot, source, context, gate).await?;
            Ok(ObsSourceHandle { handle, id, host, drawn: Arc::new(std::sync::Mutex::new(None)) })
        })
    }

    fn present(&self, handle: &ObsSourceHandle) -> ObsInput {
        handle.handle.input()
    }

    fn render(
        &self,
        snapshot: Arc<Snapshot>,
        inputs: HashMap<String, ObsInput>,
    ) -> BoxFuture<'static, Result<(), String>> {
        let (reply, outcome) = oneshot::channel();
        let sent = self.actor.send(Command::ObsApply { snapshot, inputs, reply }).is_ok();
        Box::pin(async move {
            if !sent {
                return Err("The runtime was disposed.".into());
            }
            outcome.await.unwrap_or_else(|_| Err("The runtime was disposed.".into()))
        })
    }

    fn connection(&self) -> Option<watch::Receiver<Option<Connection>>> {
        Some(self.connection.clone())
    }

    fn dispose(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.cancel.cancel();
            let plugins: Vec<Arc<dyn ObsSourcePlugin>> =
                self.slots.values().map(|slot| Arc::clone(&slot.plugin)).collect();
            futures_util::future::join_all(plugins.iter().map(|plugin| plugin.shutdown())).await;
            let (reply, done) = oneshot::channel();
            if self.actor.send(Command::Dispose { reply }).is_ok() {
                let _ = done.await;
            }
        })
    }
}

/// A plugin's handle, as the kernel drives it.
pub(crate) struct ObsSourceHandle {
    handle: Box<dyn ObsHandle>,
    id: String,
    host: Arc<Host>,
    /// What OBS last said about drawing the input, told at once to the next watcher (OBS can only
    /// be asked asynchronously), so a source that has drawn does not read as loading meanwhile.
    /// Forgotten when the input changes.
    drawn: Arc<std::sync::Mutex<Option<bool>>>,
}

impl KernelHandle for ObsSourceHandle {
    fn update(&mut self, source: Source) -> BoxFuture<'_, Result<KernelUpdated, String>> {
        *self.drawn.lock().expect("drawn") = None;
        Box::pin(async move {
            match self.handle.update(source).await {
                Ok(Updated::Applied) => Ok(KernelUpdated::Applied),
                Ok(Updated::Recreate) => Ok(KernelUpdated::Recreate),
                Err(error) => Err(error.to_string()),
            }
        })
    }

    fn event(&mut self, event: ShowEvent) -> BoxFuture<'_, ()> {
        self.handle.event(event)
    }

    /// The plugin's own signal; else, for a `drawn` input, OBS polled; else ready when live.
    fn ready(&mut self) -> Option<watch::Receiver<bool>> {
        if let Some(ready) = self.handle.ready() {
            return Some(ready);
        }
        (self.handle.readiness() == Readiness::Drawn)
            .then(|| watch_drawn(Arc::clone(&self.host), self.id.clone(), Arc::clone(&self.drawn)))
    }

    fn dispose(self) -> BoxFuture<'static, ()> {
        self.handle.dispose()
    }
}

/// How often an input not yet drawn is asked for its size.
const DRAWN_POLL: Duration = Duration::from_millis(50);
/// How often a drawn input is asked again, in case it stops drawing.
const DRAWN_RECHECK: Duration = Duration::from_secs(1);

/// Polls whether OBS has drawn a source's input, until the receiver is dropped: the size of its
/// item in the show's registry scene, which is 0 until an asynchronous video input decodes its
/// first frame. OBS sends no event for it (neither `SceneItemTransformChanged` nor
/// `MediaInputPlaybackStarted` fires), and `GetMediaInputStatus` says playing from the moment the
/// input is created. The registry item is disabled, which does not stop the input loading. A
/// request that fails (OBS is disconnected, or the input is not created yet) reads as not drawn,
/// and is asked again.
fn watch_drawn(host: Arc<Host>, id: String, drawn: Arc<std::sync::Mutex<Option<bool>>>) -> watch::Receiver<bool> {
    let known = drawn.lock().expect("drawn").unwrap_or(false);
    let (sender, receiver) = watch::channel(known);
    tokio::spawn(async move {
        // The input's registry item, by the connection it was found on.
        let mut item = None;
        loop {
            let now = is_drawn(&host, &id, &mut item).await;
            *drawn.lock().expect("drawn") = Some(now);
            sender.send_if_modified(|current| std::mem::replace(current, now) != now);
            let delay = if now { DRAWN_RECHECK } else { DRAWN_POLL };
            tokio::select! {
                () = sender.closed() => return,
                () = host.clock.sleep(delay) => {}
            }
        }
    });
    receiver
}

/// Whether OBS reports a picture size for the source's input.
async fn is_drawn(host: &Host, id: &str, item: &mut Option<(u64, f64)>) -> bool {
    let client = host.client.read().expect("client").clone();
    let show = host.show.read().expect("show").clone();
    let (Some(client), Some(show)) = (client, show) else { return false };
    let connection = host.connects.load(Ordering::Relaxed);
    let scene_name = registry_scene_name(&show);
    let scene_item_id = match *item {
        // A restarted OBS numbers its registry items afresh.
        Some((found, scene_item_id)) if found == connection => scene_item_id,
        _ => {
            let request = GetSceneItemId {
                scene_name: Some(scene_name.clone()),
                source_name: managed_source_name(&show, id),
                ..GetSceneItemId::default()
            };
            let Some(scene_item_id) = client.call(&request).await.ok().and_then(|found| found.scene_item_id) else {
                return false;
            };
            *item = Some((connection, scene_item_id));
            scene_item_id
        }
    };
    let request =
        GetSceneItemTransform { scene_name: Some(scene_name), scene_item_id, ..GetSceneItemTransform::default() };
    match client.call(&request).await {
        Ok(response) => response.scene_item_transform.is_some_and(|transform| {
            let size = |key: &str| transform.get(key).and_then(serde_json::Value::as_f64).unwrap_or(0.0);
            size("sourceWidth") > 0.0 && size("sourceHeight") > 0.0
        }),
        Err(_) => {
            // The item may be gone with a re-created input; look it up again.
            *item = None;
            false
        }
    }
}

/// Loads the plugin once, waits until OBS is observed, creates the handle, and checks OBS has its
/// input kind: one OBS lacks fails this source, not the show.
async fn create(
    slot: Option<Slot>,
    source: Source,
    context: Option<PluginContext>,
    mut gate: watch::Receiver<Gate>,
) -> Result<Box<dyn ObsHandle>, String> {
    let slot = slot.ok_or_else(|| format!("no plugin for kind \"{}\"", source.kind.as_str()))?;
    let context = context.ok_or_else(|| "The target has no setup yet.".to_owned())?;
    {
        let mut loaded = slot.loaded.lock().await;
        if !*loaded {
            slot.plugin.load().await.map_err(|error| error.to_string())?;
            *loaded = true;
        }
    }
    let terminal = {
        let ready = gate
            .wait_for(|gate| gate.kinds.is_some() || gate.terminal.is_some())
            .await
            .map_err(|error| error.to_string())?;
        ready.terminal.clone()
    };
    if let Some(terminal) = terminal {
        return Err(terminal);
    }
    supported(&slot, source, context).await
}

async fn supported(slot: &Slot, source: Source, context: PluginContext) -> Result<Box<dyn ObsHandle>, String> {
    let id = source.id.clone();
    let kinds = context.input_kinds();
    let handle = slot.plugin.create(source, context).await.map_err(|error| error.to_string())?;
    let kind = handle.input().kind;
    if kinds.contains(&kind) {
        return Ok(handle);
    }
    handle.dispose().await;
    Err(format!("OBS has no input kind '{kind}' for source '{id}'."))
}

/// The OBS scene name of a show scene, for tests and tools.
#[allow(dead_code)]
pub(crate) fn scene_name(show: &str, scene: &str) -> String {
    managed_scene_name(show, scene)
}
