//! The runtime's core: one task that owns the target kernel (handles, the asset stage, status) and
//! the OBS lifecycle (connection and convergence), as the TypeScript runtime's XState machines do
//! (`target/kernel-machine.ts`, `obs/machine.ts`, `obs/target.ts`). Async work runs in spawned
//! tasks that report back as [`Command`]s; leaving a state cancels its task, and a result that
//! arrives for a state already left is ignored by its token.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use indexmap::IndexMap;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::assets::{AssetFetcher, AssetStore};
use crate::clock::Clock;
use crate::execute::execute;
use crate::json::JsonObject;
use crate::model::ObservedState;
use crate::naming::{managed_scene_name, managed_source_name};
use crate::obs::{NOT_READY, ObsClient, ObsError, ObsEvent, SESSION_INVALIDATED};
use crate::observe::observe;
use crate::plan::{PlannerInput, needs_crop_to_bounds, plan};
use crate::plugin::{
    BoxFuture, ContextHost, ObsHandle, ObsInput, ObsSourcePlugin, PluginContext, PluginError, Updated,
};
use crate::runtime::RetryOptions;
use crate::status::{AssetProgress, Connection, ConnectionPhase, Phase, Revision, SourceStatus, TargetStatus};
use crate::stream::{MessageStream, Serve, SetupMessage, ShowEvent, Snapshot, Source, StreamMessage};

/// A plugin handle, shared by the engine and the tasks that update, route events to and dispose it.
pub(crate) type HandleCell = Arc<Mutex<Option<Box<dyn ObsHandle>>>>;

/// Everything the engine reacts to.
pub(crate) enum Command {
    Follow { id: u64, stream: MessageStream },
    Unfollow { id: u64 },
    Message(StreamMessage),
    StreamFailed(String),
    AssetProgress { stage: u64, name: String, error: Option<String> },
    AssetsDone { stage: u64, error: Option<String> },
    HandleCreated { id: String, kind: String, token: u64, handle: Box<dyn ObsHandle>, source: Source },
    HandleFailed { id: String, kind: String, token: u64, error: String },
    ApplyDone { token: u64, failed: Vec<(String, String)>, error: Option<String> },
    ObsApply { snapshot: Arc<Snapshot>, inputs: HashMap<String, ObsInput>, reply: oneshot::Sender<Result<(), String>> },
    Connected { token: u64, result: Result<ObsClient, ObsError> },
    Obs { token: u64, event: ObsEvent },
    Observed { token: u64, result: Result<ObservedState, ObsError> },
    Executed { token: u64, result: Result<(), ObsError> },
    Timer { token: u64 },
    Dispose { reply: oneshot::Sender<()> },
}

/// What the engine is configured with.
pub(crate) struct EngineConfig {
    pub url: String,
    pub password: Option<String>,
    pub dir: PathBuf,
    pub plugins: Vec<Arc<dyn ObsSourcePlugin>>,
    pub retry: RetryOptions,
    pub check_plugins: bool,
    pub fetch: Option<AssetFetcher>,
    pub clock: Arc<dyn Clock>,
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
    dir: PathBuf,
}

impl ContextHost for Host {
    fn input_kinds(&self) -> Arc<HashSet<String>> {
        self.gate.borrow().kinds.clone().unwrap_or_default()
    }

    fn resolve_asset(&self, name: &str) -> Result<PathBuf, PluginError> {
        self.assets.resolve(name).map_err(PluginError::new)
    }

    fn frame_url(&self, frame: &str, source_id: &str, build: Option<&str>) -> Result<String, PluginError> {
        frame_url(&self.serve.read().expect("serve"), frame, source_id, build).map_err(PluginError::new)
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

/// `serve.frames?frame=…&source=…&stream=…`, and `&v=<build>`, as `frameUrl` in
/// `target/plugins.ts` builds it.
pub(crate) fn frame_url(serve: &Serve, frame: &str, source_id: &str, build: Option<&str>) -> Result<String, String> {
    let (Some(frames), Some(stream)) = (&serve.frames, &serve.stream) else {
        return Err(format!("MISSING_SERVE: frame \"{frame}\" needs serve.frames and serve.stream in the setup."));
    };
    let mut own = url::Url::parse(stream).map_err(|error| error.to_string())?;
    set_param(&mut own, "source", source_id);
    let mut url = url::Url::parse(frames).map_err(|error| error.to_string())?;
    set_param(&mut url, "frame", frame);
    set_param(&mut url, "source", source_id);
    set_param(&mut url, "stream", own.as_str());
    if let Some(build) = build {
        set_param(&mut url, "v", build);
    }
    Ok(url.to_string())
}

/// `URLSearchParams.set`: replaces every value of `key` with one, in place of the first.
fn set_param(url: &mut url::Url, key: &str, value: &str) {
    let pairs: Vec<(String, String)> = url.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
    let mut replaced = false;
    let mut next: Vec<(String, String)> = Vec::new();
    for (k, v) in pairs {
        if k == key {
            if !replaced {
                next.push((k, value.to_owned()));
                replaced = true;
            }
        } else {
            next.push((k, v));
        }
    }
    if !replaced {
        next.push((key.to_owned(), value.to_owned()));
    }
    url.query_pairs_mut().clear().extend_pairs(next);
}

/// A source's plugin, loaded once before its first create; a failed load is retried.
#[derive(Clone)]
struct Slot {
    plugin: Arc<dyn ObsSourcePlugin>,
    loaded: Arc<Mutex<bool>>,
}

/// One source's handle, by source ID.
struct Entry {
    status: SourceStatus,
    error: Option<String>,
    /// The latest source for this ID.
    source: Source,
    handle: Option<HandleCell>,
    /// The source the handle reflects; the next apply updates the handle when it differs.
    current: Option<Source>,
    /// The pending create's token and cancellation.
    creator: Option<(u64, CancellationToken)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum KernelState {
    Idle,
    DownloadingAssets,
    Ready,
    Error,
    Disposed,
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

pub(crate) struct Engine {
    config: EngineConfig,
    commands: mpsc::UnboundedSender<Command>,
    status: watch::Sender<TargetStatus>,
    host: Arc<Host>,
    cancel: CancellationToken,
    slots: IndexMap<String, Slot>,
    next_token: u64,

    // The kernel.
    kernel: KernelState,
    applying: Option<u64>,
    setup: Option<SetupMessage>,
    snapshot: Option<Arc<Snapshot>>,
    pending: Option<Arc<Snapshot>>,
    desired: Option<i64>,
    settled: Option<i64>,
    failed: Option<i64>,
    assets: Option<AssetProgress>,
    asset_stage: Option<(u64, CancellationToken)>,
    handles: IndexMap<String, Entry>,
    error: Option<String>,
    follows: HashMap<u64, CancellationToken>,

    // The OBS connection and convergence.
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

impl Engine {
    pub(crate) fn new(
        config: EngineConfig,
        commands: mpsc::UnboundedSender<Command>,
        status: watch::Sender<TargetStatus>,
    ) -> Self {
        let assets = Arc::new(AssetStore::new(config.dir.join("assets")));
        let (gate, _) = watch::channel(Gate::default());
        let host = Arc::new(Host {
            gate,
            assets,
            serve: RwLock::new(Serve::default()),
            show: RwLock::new(None),
            client: RwLock::new(None),
            dir: config.dir.clone(),
        });
        let slots = config
            .plugins
            .iter()
            .map(|plugin| {
                (plugin.kind().to_owned(), Slot { plugin: Arc::clone(plugin), loaded: Arc::new(Mutex::new(false)) })
            })
            .collect();
        Self {
            config,
            commands,
            status,
            host,
            cancel: CancellationToken::new(),
            slots,
            next_token: 0,
            kernel: KernelState::Idle,
            applying: None,
            setup: None,
            snapshot: None,
            pending: None,
            desired: None,
            settled: None,
            failed: None,
            assets: None,
            asset_stage: None,
            handles: IndexMap::new(),
            error: None,
            follows: HashMap::new(),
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
        }
    }

    fn token(&mut self) -> u64 {
        self.next_token += 1;
        self.next_token
    }

    fn send(commands: &mpsc::UnboundedSender<Command>, command: Command) {
        let _ = commands.send(command);
    }

    /// Runs until disposed.
    pub(crate) async fn run(mut self, mut commands: mpsc::UnboundedReceiver<Command>) {
        while let Some(command) = commands.recv().await {
            if let Command::Dispose { reply } = command {
                self.dispose().await;
                let _ = reply.send(());
                return;
            }
            self.handle(command);
            self.step();
            self.publish();
        }
    }

    fn handle(&mut self, command: Command) {
        match command {
            Command::Follow { id, stream } => self.follow(id, stream),
            Command::Unfollow { id } => {
                if let Some(cancel) = self.follows.remove(&id) {
                    cancel.cancel();
                }
            }
            Command::Message(message) => self.message(message),
            Command::StreamFailed(error) => {
                self.leave_kernel_state();
                self.kernel = KernelState::Error;
                self.error = Some(error);
            }
            Command::AssetProgress { stage, name, error } => {
                if self.kernel != KernelState::DownloadingAssets
                    || self.asset_stage.as_ref().map(|(token, _)| *token) != Some(stage)
                {
                    return;
                }
                let progress = self.assets.get_or_insert_with(AssetProgress::default);
                match error {
                    None => progress.done += 1,
                    Some(_) => progress.failed.push(name),
                }
            }
            Command::AssetsDone { stage, error } => {
                if self.kernel != KernelState::DownloadingAssets
                    || self.asset_stage.as_ref().map(|(token, _)| *token) != Some(stage)
                {
                    return;
                }
                self.asset_stage = None;
                match error {
                    Some(error) => {
                        self.kernel = KernelState::Error;
                        self.error = Some(error);
                    }
                    None => self.kernel = KernelState::Ready,
                }
            }
            Command::HandleCreated { id, kind, token, handle, source } => {
                self.handle_created(id, kind, token, handle, source)
            }
            Command::HandleFailed { id, kind, token, error } => {
                let Some(entry) = self.handles.get_mut(&id) else { return };
                if entry.source.kind.as_str() != kind || entry.creator.as_ref().map(|(t, _)| *t) != Some(token) {
                    return;
                }
                entry.creator = None;
                entry.status = SourceStatus::Error;
                entry.error = Some(error);
                entry.handle = None;
                entry.current = None;
            }
            Command::ApplyDone { token, failed, error } => self.apply_done(token, failed, error),
            Command::ObsApply { snapshot, inputs, reply } => self.obs_apply(snapshot, inputs, reply),
            Command::Connected { token, result } => self.connected(token, result),
            Command::Obs { token, event } => {
                if token == self.conn_token && self.conn == ConnState::Connected {
                    self.obs_event(event);
                }
            }
            Command::Observed { token, result } => self.observed(token, result),
            Command::Executed { token, result } => self.executed(token, result),
            Command::Timer { token } => self.timer(token),
            Command::Dispose { .. } => {}
        }
    }

    /// The transitions that need no event: a pending apply, connecting, and convergence.
    fn step(&mut self) {
        loop {
            let before = (self.kernel, self.applying, self.conn, self.conv, self.pending.is_some());
            self.kernel_step();
            self.obs_step();
            if before == (self.kernel, self.applying, self.conn, self.conv, self.pending.is_some()) {
                return;
            }
        }
    }

    fn publish(&mut self) {
        let mut sources = IndexMap::new();
        let mut source_errors = IndexMap::new();
        for (id, entry) in &self.handles {
            sources.insert(id.clone(), entry.status);
            if let Some(error) = &entry.error {
                source_errors.insert(id.clone(), error.clone());
            }
        }
        let phase = match self.kernel {
            KernelState::Idle => Phase::Idle,
            KernelState::DownloadingAssets => Phase::DownloadingAssets,
            KernelState::Error => Phase::Error,
            KernelState::Disposed => Phase::Disposed,
            KernelState::Ready if self.applying.is_some() => Phase::Synchronising,
            KernelState::Ready if self.error.is_some() => Phase::Error,
            KernelState::Ready if self.settled.is_some() && self.settled == self.desired => Phase::Settled,
            KernelState::Ready => Phase::Synchronising,
        };
        let status = TargetStatus {
            phase,
            revision: Revision { desired: self.desired, settled: self.settled },
            assets: self.assets.clone(),
            sources,
            source_errors,
            error: self.error.clone(),
            connection: self.connection.clone(),
        };
        self.status.send_if_modified(|current| {
            if *current == status {
                return false;
            }
            *current = status;
            true
        });
    }

    // ---- The kernel ----------------------------------------------------------------------------

    fn follow(&mut self, id: u64, mut stream: MessageStream) {
        use futures_util::StreamExt;
        let cancel = self.cancel.child_token();
        self.follows.insert(id, cancel.clone());
        let commands = self.commands.clone();
        tokio::spawn(async move {
            loop {
                let next = tokio::select! {
                    () = cancel.cancelled() => return,
                    next = stream.next() => next,
                };
                match next {
                    Some(Ok(message)) => Self::send(&commands, Command::Message(message)),
                    Some(Err(error)) => {
                        Self::send(&commands, Command::StreamFailed(error.to_string()));
                        return;
                    }
                    None => return,
                }
            }
        });
    }

    fn message(&mut self, message: StreamMessage) {
        match message {
            StreamMessage::SetupMessage(setup) => self.setup(setup),
            StreamMessage::UpdateMessage(update) => {
                self.desired = Some(update.snapshot.revision);
                self.pending = Some(Arc::new(update.snapshot));
            }
            StreamMessage::EventMessage(event) => self.route(event.event),
        }
    }

    fn setup(&mut self, setup: SetupMessage) {
        // Every setup, including the one a reconnecting stream replays, may follow a server outage.
        self.setups += 1;
        let same = self
            .setup
            .as_ref()
            .is_some_and(|current| serde_json::to_value(current).ok() == serde_json::to_value(&setup).ok());
        if self.kernel == KernelState::Ready && same {
            // A reconnect replays the setup already applied: keep the handles, and let the
            // replayed update converge. Revisions restart, as a restarted composer counts from 1.
            self.desired = None;
            self.settled = None;
            self.failed = None;
            return;
        }
        // A new stream: drop everything from the old one and start over.
        self.leave_kernel_state();
        for (_, entry) in self.handles.drain(..) {
            if let Some((_, cancel)) = entry.creator {
                cancel.cancel();
            }
            if entry.status == SourceStatus::Live
                && let Some(cell) = entry.handle
            {
                tokio::spawn(dispose_cell(cell));
            }
        }
        let store = Arc::clone(&self.host.assets);
        let keep = setup.assets.entries.clone();
        tokio::spawn(async move { store.evict(&keep).await });
        *self.host.serve.write().expect("serve") = setup.serve.clone();
        self.snapshot = None;
        self.pending = None;
        self.assets = None;
        self.desired = None;
        self.settled = None;
        self.failed = None;
        self.error = None;
        let entries = setup.assets.entries.clone();
        let base = setup.serve.assets.clone();
        self.setup = Some(setup);
        if entries.is_empty() {
            self.kernel = KernelState::Ready;
            return;
        }
        self.kernel = KernelState::DownloadingAssets;
        self.assets = Some(AssetProgress { done: 0, total: entries.len(), failed: Vec::new() });
        let stage = self.token();
        let cancel = self.cancel.child_token();
        self.asset_stage = Some((stage, cancel.clone()));
        let fetch = self.fetcher(base);
        let store = Arc::clone(&self.host.assets);
        let commands = self.commands.clone();
        tokio::spawn(async move {
            let progress_commands = commands.clone();
            let progress = move |name: &str, error: Option<String>| {
                Self::send(&progress_commands, Command::AssetProgress { stage, name: name.to_owned(), error });
            };
            let result = tokio::select! {
                () = cancel.cancelled() => return,
                result = store.ensure(&entries, fetch, progress) => result,
            };
            Self::send(&commands, Command::AssetsDone { stage, error: result.err() });
        });
    }

    fn fetcher(&self, base: Option<String>) -> AssetFetcher {
        if let Some(fetch) = &self.config.fetch {
            return Arc::clone(fetch);
        }
        #[cfg(feature = "sse")]
        {
            crate::assets::serve_fetcher(base)
        }
        #[cfg(not(feature = "sse"))]
        {
            let _ = base;
            Arc::new(|_| Box::pin(async { Err("This runtime was built without an HTTP client.".to_owned()) }))
        }
    }

    /// Stops the asset stage and an apply in flight, as leaving a kernel state does.
    fn leave_kernel_state(&mut self) {
        if let Some((_, cancel)) = self.asset_stage.take() {
            cancel.cancel();
        }
        self.applying = None;
    }

    fn route(&mut self, event: ShowEvent) {
        let source_id = event.extra.get("sourceId").and_then(Value::as_str).map(str::to_owned);
        let cells: Vec<HandleCell> = self
            .handles
            .iter()
            .filter(|(id, entry)| {
                entry.status == SourceStatus::Live && source_id.as_ref().is_none_or(|wanted| wanted == *id)
            })
            .filter_map(|(_, entry)| entry.handle.clone())
            .collect();
        tokio::spawn(async move {
            for cell in cells {
                if let Some(handle) = cell.lock().await.as_mut() {
                    handle.event(event.clone()).await;
                }
            }
        });
    }

    fn handle_created(&mut self, id: String, kind: String, token: u64, handle: Box<dyn ObsHandle>, source: Source) {
        let current = self.handles.get(&id).filter(|entry| {
            entry.source.kind.as_str() == kind && entry.creator.as_ref().map(|(t, _)| *t) == Some(token)
        });
        if current.is_none() {
            // A creator that was replaced or abandoned: its handle has no source any more.
            tokio::spawn(handle.dispose());
            return;
        }
        let entry = self.handles.get_mut(&id).expect("entry checked above");
        entry.creator = None;
        entry.status = SourceStatus::Live;
        entry.error = None;
        entry.handle = Some(Arc::new(Mutex::new(Some(handle))));
        entry.current = Some(source);
        // Re-render so the medium swaps the placeholder for the handle.
        if self.pending.is_none() {
            self.pending = self.snapshot.clone();
        }
    }

    fn kernel_step(&mut self) {
        if self.kernel != KernelState::Ready || self.applying.is_some() {
            return;
        }
        let Some(pending) = self.pending.clone() else { return };
        if let Some(error) = self.unrenderable(&pending) {
            // A revision using a kind the runtime cannot render fails before anything is touched.
            self.pending = None;
            self.error = Some(error);
            self.failed = Some(pending.revision);
            return;
        }
        self.start_apply(pending);
    }

    fn unrenderable(&self, snapshot: &Snapshot) -> Option<String> {
        if !self.config.check_plugins {
            return None;
        }
        let mut absent: Vec<&str> = snapshot
            .sources
            .iter()
            .map(|source| source.kind.as_str())
            .filter(|kind| !self.slots.contains_key(*kind))
            .collect();
        absent.sort_unstable();
        absent.dedup();
        if absent.is_empty() {
            return None;
        }
        Some(
            absent
                .iter()
                .map(|kind| format!("missing source plugin for kind \"{kind}\""))
                .collect::<Vec<_>>()
                .join("; "),
        )
    }

    /// Diffs handles against the snapshot (by ID and kind), starts creates, and applies the rest.
    fn start_apply(&mut self, snapshot: Arc<Snapshot>) {
        let mut previous = std::mem::take(&mut self.handles);
        let mut handles = IndexMap::new();
        let mut creates: Vec<Source> = Vec::new();
        let mut updates: Vec<(String, HandleCell, Source)> = Vec::new();
        let mut retired: Vec<Entry> = Vec::new();
        for source in &snapshot.sources {
            match previous.shift_remove(&source.id) {
                Some(entry) if entry.source.kind != source.kind => {
                    // A handle belongs to one kind's plugin: a new kind under an old ID is a new source.
                    retired.push(entry);
                    creates.push(source.clone());
                    handles.insert(source.id.clone(), preparing(source.clone()));
                }
                None => {
                    creates.push(source.clone());
                    handles.insert(source.id.clone(), preparing(source.clone()));
                }
                Some(entry) if entry.status == SourceStatus::Error && !same_source(&entry.source, source) => {
                    creates.push(source.clone());
                    handles.insert(source.id.clone(), preparing(source.clone()));
                }
                Some(mut entry) => {
                    if let Some(cell) = &entry.handle
                        && !same_source(entry.current.as_ref().unwrap_or(source), source)
                    {
                        updates.push((source.id.clone(), Arc::clone(cell), source.clone()));
                        entry.current = Some(source.clone());
                    }
                    entry.source = source.clone();
                    handles.insert(source.id.clone(), entry);
                }
            }
        }
        retired.extend(previous.into_values());
        let mut disposals = Vec::new();
        for entry in retired {
            if let Some((_, cancel)) = entry.creator {
                cancel.cancel();
            }
            if entry.status == SourceStatus::Live {
                disposals.extend(entry.handle);
            }
        }
        self.handles = handles;
        for source in creates {
            self.spawn_create(source);
        }
        let live: Vec<(String, HandleCell)> = self
            .handles
            .iter()
            .filter(|(_, entry)| entry.status == SourceStatus::Live)
            .filter_map(|(id, entry)| entry.handle.clone().map(|cell| (id.clone(), cell)))
            .collect();
        self.snapshot = Some(Arc::clone(&snapshot));
        self.pending = None;
        let token = self.token();
        self.applying = Some(token);
        let recreate: HashMap<String, Slot> = updates
            .iter()
            .filter_map(|(id, _, source)| self.slots.get(source.kind.as_str()).map(|slot| (id.clone(), slot.clone())))
            .collect();
        let context = self.context();
        let commands = self.commands.clone();
        tokio::spawn(apply(ApplyPlan { token, snapshot, disposals, updates, live, recreate, context }, commands));
    }

    fn context(&self) -> Option<PluginContext> {
        let canvas = self.setup.as_ref()?.canvas.clone();
        Some(PluginContext {
            canvas,
            cancel: self.cancel.child_token(),
            host: Arc::clone(&self.host) as Arc<dyn ContextHost>,
        })
    }

    fn spawn_create(&mut self, source: Source) {
        let token = self.token();
        let cancel = self.cancel.child_token();
        if let Some(entry) = self.handles.get_mut(&source.id) {
            entry.creator = Some((token, cancel.clone()));
        }
        let id = source.id.clone();
        let kind = source.kind.to_string();
        let commands = self.commands.clone();
        let slot = self.slots.get(&kind).cloned();
        let context = self.context();
        let gate = self.host.gate.subscribe();
        tokio::spawn(async move {
            let created = tokio::select! {
                () = cancel.cancelled() => return,
                created = create(slot, source.clone(), context, gate) => created,
            };
            match created {
                Ok(handle) if cancel.is_cancelled() => handle.dispose().await,
                Ok(handle) => Self::send(&commands, Command::HandleCreated { id, kind, token, handle, source }),
                Err(error) => Self::send(&commands, Command::HandleFailed { id, kind, token, error }),
            }
        });
    }

    fn apply_done(&mut self, token: u64, failed: Vec<(String, String)>, error: Option<String>) {
        if self.applying != Some(token) {
            return;
        }
        self.applying = None;
        for (id, message) in failed {
            if let Some(entry) = self.handles.get_mut(&id) {
                entry.status = SourceStatus::Error;
                entry.error = Some(message);
                entry.handle = None;
                entry.current = None;
            }
        }
        let revision = self.snapshot.as_ref().map(|snapshot| snapshot.revision).unwrap_or_default();
        if let Some(error) = error {
            self.error = Some(error);
            self.failed = Some(revision);
            return;
        }
        self.settled = Some(self.settled.map_or(revision, |settled| settled.max(revision)));
        // Re-rendering an older revision leaves a newer failure standing.
        if revision >= self.failed.unwrap_or(0) {
            self.error = None;
            self.failed = None;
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

    /// Shuts down: stops follows, the asset stage and creates, disposes every live handle while
    /// OBS is still connected, then disconnects.
    async fn dispose(&mut self) {
        let cells: Vec<HandleCell> = self
            .handles
            .values()
            .filter(|entry| entry.status == SourceStatus::Live)
            .filter_map(|entry| entry.handle.clone())
            .collect();
        self.kernel = KernelState::Disposed;
        self.cancel.cancel();
        futures_util::future::join_all(cells.into_iter().map(dispose_cell)).await;
        self.drop_client();
        for (_, waiter) in self.waiters.drain(..) {
            let _ = waiter.send(Err("The runtime was disposed.".into()));
        }
        self.publish();
    }
}

fn preparing(source: Source) -> Entry {
    Entry { status: SourceStatus::Preparing, error: None, source, handle: None, current: None, creator: None }
}

/// Sources are plain JSON with schema-ordered keys, so serialised equality is structural.
fn same_source(left: &Source, right: &Source) -> bool {
    left.kind == right.kind
        && Value::Object(left.props.clone()) == Value::Object(right.props.clone())
        && left.size.width == right.size.width
        && left.size.height == right.size.height
}

async fn dispose_cell(cell: HandleCell) {
    let handle = cell.lock().await.take();
    if let Some(handle) = handle {
        handle.dispose().await;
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

struct ApplyPlan {
    token: u64,
    snapshot: Arc<Snapshot>,
    disposals: Vec<HandleCell>,
    updates: Vec<(String, HandleCell, Source)>,
    live: Vec<(String, HandleCell)>,
    recreate: HashMap<String, Slot>,
    context: Option<PluginContext>,
}

/// Disposes gone handles, updates changed ones, then converges OBS; never fails, but reports.
async fn apply(plan: ApplyPlan, commands: mpsc::UnboundedSender<Command>) {
    futures_util::future::join_all(plan.disposals.into_iter().map(dispose_cell)).await;
    let mut failed: Vec<(String, String)> = Vec::new();
    for (id, cell, source) in plan.updates {
        let mut guard = cell.lock().await;
        let Some(handle) = guard.as_mut() else { continue };
        let outcome = match handle.update(source.clone()).await {
            Ok(Updated::Applied) => Ok(()),
            Ok(Updated::Recreate) => match (plan.recreate.get(&id), &plan.context) {
                (Some(slot), Some(context)) => match supported(slot, source, context.clone()).await {
                    Ok(replacement) => {
                        if let Some(previous) = guard.replace(replacement) {
                            previous.dispose().await;
                        }
                        Ok(())
                    }
                    Err(error) => Err(error),
                },
                _ => Err(format!("Source '{id}' cannot be re-created.")),
            },
            Err(error) => Err(error.to_string()),
        };
        if let Err(error) = outcome {
            if let Some(handle) = guard.take() {
                handle.dispose().await;
            }
            failed.push((id, error));
        }
    }
    let mut inputs = HashMap::new();
    for (id, cell) in &plan.live {
        if failed.iter().any(|(failed_id, _)| failed_id == id) {
            continue;
        }
        if let Some(handle) = cell.lock().await.as_ref() {
            inputs.insert(id.clone(), handle.input());
        }
    }
    let (reply, outcome) = oneshot::channel();
    let _ = commands.send(Command::ObsApply { snapshot: Arc::clone(&plan.snapshot), inputs, reply });
    let error = match outcome.await {
        Ok(Ok(())) => None,
        Ok(Err(error)) => Some(error),
        Err(_) => return,
    };
    let _ = commands.send(Command::ApplyDone { token: plan.token, failed, error });
}

/// The OBS scene name of a show scene, for tests and tools.
#[allow(dead_code)]
pub(crate) fn scene_name(show: &str, scene: &str) -> String {
    managed_scene_name(show, scene)
}
