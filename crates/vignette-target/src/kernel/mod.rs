//! The target kernel every Rust runtime renders through (plan 020): it follows streams, stages a
//! setup's assets, keeps one task per source, and renders each revision through a [`Medium`], as
//! the TypeScript kernel (`target/kernel-machine.ts`) does for JavaScript targets.
//!
//! - **One command loop** owns the state. Async work (asset stages, source tasks, renders) runs in
//!   tasks that report back as commands; a result for something already superseded is ignored by
//!   its token. The loop never awaits a plugin, so a slow create or a stalled download holds up
//!   nothing else, and shutdown is always prompt.
//! - **Each source is a task with an ordered mailbox**: the source it should be, events, whether it
//!   is shown, and disposal, handled in the order sent. An update is dispatched to the sources as
//!   soon as it arrives; an event for a source the update declares waits behind its create.
//! - **Rendering** is one at a time, newest revision wins. A render waits for updates to live
//!   sources, not for creates: it shows the sources live at that time, and renders again as creates
//!   finish. A revision is settled once the medium shows it. A source that leaves is disposed after
//!   the render without it, so what it feeds outlives the picture it was drawing.
//! - **`<Pending>` boundaries** are resolved before a snapshot is dispatched
//!   ([`pending::present_pending`]): the sources see the snapshot as presented, so held content
//!   keeps its handles, and the medium never sees a boundary. The readiness of each boundary's
//!   content is watched through its handles ([`KernelHandle::ready`]), and the snapshot is
//!   presented again whenever a boundary shows something else.

pub mod pending;
mod source;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use indexmap::IndexMap;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::BoxFuture;
use crate::assets::{AssetFetcher, AssetStore};
use crate::status::{AssetProgress, Connection, Phase, Revision, SourceStatus, TargetStatus};
use crate::stream::{AudioMonitor, MessageStream, SetupMessage, ShowEvent, Snapshot, Source, StreamMessage};

use pending::{PendingState, SourceReadiness, present_pending};
use source::{SourceCommand, SourceReport, SourceTask};

/// What a handle did with new props.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Updated {
    /// The handle took them.
    Applied,
    /// The handle cannot take them: the kernel creates a new one and disposes this one.
    Recreate,
}

/// One source, rendered by a runtime's plugin.
pub trait KernelHandle: Send + 'static {
    /// Takes changed props or size.
    fn update(&mut self, source: Source) -> BoxFuture<'_, Result<Updated, String>>;
    /// A show event aimed at this source, or at every source.
    fn event(&mut self, event: ShowEvent) -> BoxFuture<'_, ()>;
    /// Whether the active scene shows the source: places it in a visible item, or lists it as
    /// audible. Told after creation and on every change.
    fn shown(&mut self, _shown: bool) {}
    /// Whether the medium has drawn the source (its first frame), which is later than the handle
    /// existing: its current value, then each change. Asked only while a `<Pending>` boundary waits
    /// on the source; the receiver is dropped when it stops waiting. `None`, the default, is ready
    /// as soon as the handle is live.
    fn ready(&mut self) -> Option<watch::Receiver<bool>> {
        None
    }
    /// Releases the handle.
    fn dispose(self) -> BoxFuture<'static, ()>;
}

/// How a runtime renders: creating sources' handles and showing snapshots with them.
pub trait Medium: Send + Sync + 'static {
    /// A source's handle.
    type Handle: KernelHandle;
    /// What a render needs of a live handle (an OBS input; nothing, for a compositor that reads the
    /// source's outputs itself).
    type Presentation: Clone + Send + Sync + 'static;

    /// A setup: a new show's (`replay` false), before its assets are staged, or the current one
    /// again (`replay` true), as a reconnecting stream sends it, which may follow an outage of the
    /// show's server.
    fn setup(&self, setup: &SetupMessage, replay: bool);

    /// Whether to apply `snapshot` at all: an error fails the revision before any source is
    /// touched.
    fn admit(&self, _snapshot: &Snapshot) -> Result<(), String> {
        Ok(())
    }

    /// Creates a source's handle.
    fn create(&self, source: Source) -> BoxFuture<'static, Result<Self::Handle, String>>;

    /// What a render needs of a live handle.
    fn present(&self, handle: &Self::Handle) -> Self::Presentation;

    /// Shows `snapshot` with the live sources' presentations; resolves once it is shown.
    fn render(
        &self,
        snapshot: Arc<Snapshot>,
        live: HashMap<String, Self::Presentation>,
    ) -> BoxFuture<'static, Result<(), String>>;

    /// A source left the show: release what the medium keeps for it. Its handle may still be
    /// disposing.
    fn forget(&self, _id: &str) {}

    /// The medium's connection (OBS's websocket, an output), when it has one.
    fn connection(&self) -> Option<watch::Receiver<Option<Connection>>> {
        None
    }

    /// Shuts the medium down, once every handle is disposed.
    fn dispose(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

/// How the kernel is configured.
pub struct KernelOptions {
    /// Where a setup's assets are kept.
    pub assets: Arc<AssetStore>,
    /// How assets are downloaded (default: from the setup's `serve.assets`).
    pub fetch: Option<AssetFetcher>,
    /// The kinds a plugin renders. A revision with a kind outside them fails before anything is
    /// touched; without it, such a source fails on its own.
    pub kinds: Option<HashSet<String>>,
}

enum Command<P> {
    Follow {
        id: u64,
        stream: MessageStream,
    },
    Unfollow {
        id: u64,
    },
    Message(StreamMessage),
    StreamFailed(String),
    AssetProgress {
        stage: u64,
        name: String,
        error: Option<String>,
    },
    AssetsDone {
        stage: u64,
        error: Option<String>,
    },
    /// A source task finished handling the source it was sent for `revision`; `fresh` when it made
    /// a new handle.
    Reported {
        id: String,
        task: u64,
        revision: i64,
        outcome: Result<P, String>,
        fresh: bool,
    },
    /// A removed source's task disposed its handle.
    Disposed {
        task: u64,
    },
    /// A source's readiness watcher reported.
    Ready {
        id: String,
        task: u64,
        generation: u64,
        ready: bool,
    },
    Rendered {
        token: u64,
        revision: i64,
        result: Result<(), String>,
    },
    Connection(Option<Connection>),
    Dispose(oneshot::Sender<()>),
}

/// The running kernel. Cloning shares it; dropping every clone leaves it running, and
/// [`dispose`](Self::dispose) shuts it down.
pub struct Kernel<M: Medium> {
    commands: mpsc::UnboundedSender<Command<M::Presentation>>,
    status: watch::Receiver<TargetStatus>,
    follows: Arc<std::sync::atomic::AtomicU64>,
}

impl<M: Medium> Clone for Kernel<M> {
    fn clone(&self) -> Self {
        Self { commands: self.commands.clone(), status: self.status.clone(), follows: Arc::clone(&self.follows) }
    }
}

impl<M: Medium> std::fmt::Debug for Kernel<M> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Kernel").field("status", &*self.status.borrow()).finish_non_exhaustive()
    }
}

impl<M: Medium> Kernel<M> {
    /// Starts the kernel on the current Tokio runtime.
    pub fn start(medium: Arc<M>, options: KernelOptions) -> Self {
        let (commands, receiver) = mpsc::unbounded_channel();
        let (status, status_receiver) = watch::channel(TargetStatus::default());
        if let Some(mut connection) = medium.connection() {
            let commands = commands.clone();
            tokio::spawn(async move {
                loop {
                    let current = connection.borrow_and_update().clone();
                    if commands.send(Command::Connection(current)).is_err() || connection.changed().await.is_err() {
                        return;
                    }
                }
            });
        }
        let state = State::new(medium, options, commands.clone(), status);
        tokio::spawn(state.run(receiver));
        Self { commands, status: status_receiver, follows: Arc::new(std::sync::atomic::AtomicU64::new(0)) }
    }

    /// Follows `stream`, alongside any followed before, until [`unfollow`](Self::unfollow).
    pub fn follow(&self, stream: MessageStream) -> u64 {
        let id = self.follows.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let _ = self.commands.send(Command::Follow { id, stream });
        id
    }

    /// Stops following a stream.
    pub fn unfollow(&self, id: u64) {
        let _ = self.commands.send(Command::Unfollow { id });
    }

    /// Applies one message, for hosts that read the stream themselves.
    pub fn apply(&self, message: StreamMessage) {
        let _ = self.commands.send(Command::Message(message));
    }

    /// The status, as it changes.
    pub fn status(&self) -> watch::Receiver<TargetStatus> {
        self.status.clone()
    }

    /// Disposes every source, then the medium.
    pub async fn dispose(&self) {
        let (done, finished) = oneshot::channel();
        if self.commands.send(Command::Dispose(done)).is_ok() {
            let _ = finished.await;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stage {
    Idle,
    DownloadingAssets,
    Ready,
    Error,
    Disposed,
}

/// One source, as the kernel tracks it.
struct Entry<P> {
    /// The source the latest dispatched snapshot declares.
    source: Source,
    status: SourceStatus,
    error: Option<String>,
    presentation: Option<P>,
    /// Its task: which one (a kind change starts another), its mailbox, and what cancels a create
    /// in flight when the source goes.
    task: u64,
    mailbox: mpsc::UnboundedSender<SourceCommand>,
    cancel: CancellationToken,
    /// The revision of the newest source sent to the task.
    wanted: i64,
    /// The revision of an update sent to a live handle and not yet reported: renders wait for it.
    awaiting: Option<i64>,
    shown: Option<bool>,
}

/// A readiness watcher the kernel started: on which task, under which generation, and what it last
/// reported (`None` until its first report).
struct Watcher {
    task: u64,
    generation: u64,
    ready: Option<bool>,
}

/// A removed source's task, told to dispose its handle once a render no longer shows it.
struct Retired {
    task: u64,
    mailbox: mpsc::UnboundedSender<SourceCommand>,
}

/// The render in flight: it ends once the medium shows the snapshot and the sources that left
/// before it are disposed, as the TypeScript kernel's `apply` does.
struct Render {
    token: u64,
    revision: i64,
    /// Sources to dispose once the medium no longer shows them.
    retired: Vec<Retired>,
    /// The medium's result, once it has rendered.
    outcome: Option<Result<(), String>>,
    /// Tasks of retired sources still disposing.
    disposing: HashSet<u64>,
}

struct State<M: Medium> {
    medium: Arc<M>,
    options: KernelOptions,
    commands: mpsc::UnboundedSender<Command<M::Presentation>>,
    status: watch::Sender<TargetStatus>,
    cancel: CancellationToken,
    next_token: u64,
    stage: Stage,
    setup: Option<SetupMessage>,
    asset_stage: Option<(u64, CancellationToken)>,
    assets: Option<AssetProgress>,
    /// The latest snapshot of the stream the target can render, as the composer sent it. A later
    /// one using a kind with no plugin is refused on arrival and never replaces it.
    raw: Option<Arc<Snapshot>>,
    /// `raw` is to be presented again (`Some(force)`): `force` dispatches the result even when no
    /// boundary shows anything else.
    present_wanted: Option<bool>,
    /// What each `<Pending>` boundary of `raw` shows, the signature of that presentation, and the
    /// sources whose readiness decides it.
    boundaries: PendingState,
    signature: String,
    watched: HashSet<String>,
    /// The readiness watchers running, by source ID.
    watching: HashMap<String, Watcher>,
    /// A presentation was held back until new watchers report, and must be dispatched once they
    /// have, even if no boundary then shows anything else.
    owed: bool,
    /// The newest presented snapshot not dispatched yet (waiting for assets), and events behind it.
    pending: Option<Arc<Snapshot>>,
    held_events: Vec<ShowEvent>,
    /// The snapshot the sources were last sent: `raw` with its boundaries resolved.
    snapshot: Option<Arc<Snapshot>>,
    sources: IndexMap<String, Entry<M::Presentation>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    /// Removed sources whose handles are disposed after the next render, which no longer shows them.
    retired: Vec<Retired>,
    /// The render in flight, and whether the current snapshot needs another.
    rendering: Option<Render>,
    render_wanted: bool,
    desired: Option<i64>,
    settled: Option<i64>,
    failed: Option<i64>,
    error: Option<String>,
    connection: Option<Connection>,
    follows: HashMap<u64, CancellationToken>,
}

impl<M: Medium> State<M> {
    fn new(
        medium: Arc<M>,
        options: KernelOptions,
        commands: mpsc::UnboundedSender<Command<M::Presentation>>,
        status: watch::Sender<TargetStatus>,
    ) -> Self {
        Self {
            medium,
            options,
            commands,
            status,
            cancel: CancellationToken::new(),
            next_token: 0,
            stage: Stage::Idle,
            setup: None,
            asset_stage: None,
            assets: None,
            raw: None,
            present_wanted: None,
            boundaries: PendingState::new(),
            signature: String::new(),
            watched: HashSet::new(),
            watching: HashMap::new(),
            owed: false,
            pending: None,
            held_events: Vec::new(),
            snapshot: None,
            sources: IndexMap::new(),
            tasks: Vec::new(),
            retired: Vec::new(),
            rendering: None,
            render_wanted: false,
            desired: None,
            settled: None,
            failed: None,
            error: None,
            connection: None,
            follows: HashMap::new(),
        }
    }

    fn token(&mut self) -> u64 {
        self.next_token += 1;
        self.next_token
    }

    /// Handles every command waiting, then steps and publishes once: with thousands of sources
    /// reporting, building the status per command would cost the square of their number.
    async fn run(mut self, mut commands: mpsc::UnboundedReceiver<Command<M::Presentation>>) {
        while let Some(first) = commands.recv().await {
            let mut next = Some(first);
            while let Some(command) = next.take().or_else(|| commands.try_recv().ok()) {
                if let Command::Dispose(done) = command {
                    self.dispose().await;
                    let _ = done.send(());
                    return;
                }
                self.handle(command);
            }
            self.step();
            self.publish();
        }
    }

    fn handle(&mut self, command: Command<M::Presentation>) {
        match command {
            Command::Follow { id, stream } => self.follow(id, stream),
            Command::Unfollow { id } => {
                if let Some(cancel) = self.follows.remove(&id) {
                    cancel.cancel();
                }
            }
            Command::Message(StreamMessage::SetupMessage(setup)) => self.on_setup(setup),
            Command::Message(StreamMessage::UpdateMessage(update)) => self.on_update(update.snapshot),
            Command::Message(StreamMessage::EventMessage(event)) => {
                if self.waiting() {
                    self.held_events.push(event.event);
                } else {
                    self.route(event.event);
                }
            }
            Command::StreamFailed(error) => {
                self.stop_asset_stage();
                self.stage = Stage::Error;
                self.error = Some(error);
            }
            Command::AssetProgress { stage, name, error } => {
                if self.current_stage(stage) {
                    let progress = self.assets.get_or_insert_with(AssetProgress::default);
                    match error {
                        None => progress.done += 1,
                        Some(_) => progress.failed.push(name),
                    }
                }
            }
            Command::AssetsDone { stage, error } => {
                if self.current_stage(stage) {
                    self.asset_stage = None;
                    match error {
                        Some(error) => {
                            self.stage = Stage::Error;
                            self.error = Some(error);
                        }
                        None => self.stage = Stage::Ready,
                    }
                }
            }
            Command::Reported { id, task, revision, outcome, fresh } => {
                self.reported(&id, task, revision, outcome, fresh);
            }
            Command::Ready { id, task, generation, ready } => {
                if let Some(watcher) = self.watching.get_mut(&id)
                    && watcher.task == task
                    && watcher.generation == generation
                {
                    watcher.ready = Some(ready);
                    self.want_present(false);
                }
            }
            Command::Rendered { token, revision, result } => self.rendered(token, revision, result),
            Command::Disposed { task } => {
                if let Some(render) = self.rendering.as_mut() {
                    render.disposing.remove(&task);
                }
                self.finish_render();
            }
            Command::Connection(connection) => self.connection = connection,
            Command::Dispose(_) => {}
        }
    }

    fn current_stage(&self, stage: u64) -> bool {
        self.stage == Stage::DownloadingAssets && self.asset_stage.as_ref().is_some_and(|(token, _)| *token == stage)
    }

    /// Presents `raw` again when asked, dispatches a waiting snapshot once assets are staged, then
    /// renders when nothing is in the way.
    fn step(&mut self) {
        if let Some(force) = self.present_wanted.take() {
            self.present(force);
        }
        if self.stage != Stage::Ready {
            return;
        }
        if let Some(snapshot) = self.pending.take() {
            self.dispatch(snapshot);
            self.release_events();
        }
        self.maybe_render();
    }

    /// Whether a snapshot is still to be dispatched, so an event must wait behind it.
    fn waiting(&self) -> bool {
        self.pending.is_some() || self.owed || self.present_wanted == Some(true)
    }

    fn release_events(&mut self) {
        if self.waiting() {
            return;
        }
        for event in std::mem::take(&mut self.held_events) {
            self.route(event);
        }
    }

    // ---- Snapshots and `<Pending>` --------------------------------------------------------------

    /// A revision using a kind the target cannot render fails on arrival, before anything is
    /// touched: `raw` stays the last renderable revision, so the medium keeps showing it and a
    /// handle that arrives later is still drawn into it. A target that has failed keeps its failure.
    fn on_update(&mut self, snapshot: Snapshot) {
        self.desired = Some(snapshot.revision);
        if self.stage != Stage::Error
            && let Some(error) = self.unrenderable(&snapshot).or_else(|| self.medium.admit(&snapshot).err())
        {
            self.error = Some(error);
            self.failed = Some(snapshot.revision);
            return;
        }
        self.raw = Some(Arc::new(snapshot));
        self.want_present(true);
    }

    fn want_present(&mut self, force: bool) {
        self.present_wanted = Some(self.present_wanted.unwrap_or(false) || force);
    }

    /// Resolves the boundaries of `raw`, watches the readiness they wait on, and queues the result
    /// for dispatch when a boundary shows something else (or `force`).
    fn present(&mut self, force: bool) {
        let Some(raw) = self.raw.clone() else { return };
        let result = present_pending(&self.boundaries, &raw, |id| self.readiness(id));
        self.watch(&result.watched);
        let changed = force || self.owed || result.signature != self.signature;
        if self.watching.values().any(|watcher| watcher.ready.is_none()) {
            // A new watcher has not reported yet, and its source may well have drawn already:
            // presenting it as loading would flash the fallback. Its first report is on its way,
            // and presents again.
            self.owed = changed;
            if changed {
                self.pending = None;
            }
            return;
        }
        self.boundaries = result.state;
        self.signature = result.signature;
        self.watched = result.watched;
        self.owed = false;
        if changed {
            self.pending = Some(result.snapshot.map_or(raw, Arc::new));
        }
    }

    /// Starts and stops readiness watchers for a new set of watched sources. Only a live source is
    /// watched (any other is loading or failed); a source whose task changed gets a new watcher.
    fn watch(&mut self, watched: &HashSet<String>) {
        let mut watching = HashMap::new();
        for id in watched {
            let Some(entry) = self.sources.get(id).filter(|entry| entry.status == SourceStatus::Live) else { continue };
            match self.watching.remove(id) {
                Some(watcher) if watcher.task == entry.task => {
                    watching.insert(id.clone(), watcher);
                }
                _ => {
                    self.next_token += 1;
                    let generation = self.next_token;
                    let _ = entry.mailbox.send(SourceCommand::Watch(Some(generation)));
                    watching.insert(id.clone(), Watcher { task: entry.task, generation, ready: None });
                }
            }
        }
        for (id, watcher) in std::mem::replace(&mut self.watching, watching) {
            if let Some(entry) = self.sources.get(&id).filter(|entry| entry.task == watcher.task) {
                let _ = entry.mailbox.send(SourceCommand::Watch(None));
            }
        }
    }

    /// Whether the medium has drawn a source: a live handle is ready once its watcher says so.
    fn readiness(&self, id: &str) -> SourceReadiness {
        let Some(entry) = self.sources.get(id) else { return SourceReadiness::Loading };
        match entry.status {
            SourceStatus::Preparing => SourceReadiness::Loading,
            SourceStatus::Error => SourceReadiness::Failed,
            SourceStatus::Live => match self.watching.get(id) {
                Some(watcher) if watcher.task == entry.task && watcher.ready == Some(true) => SourceReadiness::Ready,
                _ => SourceReadiness::Loading,
            },
        }
    }

    // ---- Streams and setups ---------------------------------------------------------------------

    fn follow(&mut self, id: u64, mut stream: MessageStream) {
        use futures_util::StreamExt as _;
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
                    Some(Ok(message)) => {
                        let _ = commands.send(Command::Message(message));
                    }
                    Some(Err(error)) => {
                        let _ = commands.send(Command::StreamFailed(error.to_string()));
                        return;
                    }
                    None => return,
                }
            }
        });
    }

    fn on_setup(&mut self, setup: SetupMessage) {
        let same = self
            .setup
            .as_ref()
            .is_some_and(|current| serde_json::to_value(current).ok() == serde_json::to_value(&setup).ok());
        if same && self.stage == Stage::Ready {
            // A reconnect replays the setup applied: keep the sources; revisions restart, as a
            // restarted composer counts from 1.
            self.desired = None;
            self.settled = None;
            self.failed = None;
            self.medium.setup(&setup, true);
            return;
        }
        // A new show, or the same one after a failure: start over.
        self.stop_asset_stage();
        let gone: Vec<String> = self.sources.keys().cloned().collect();
        for id in gone {
            self.remove(&id);
        }
        // A new show's sources start from nothing: the old ones go at once.
        for retired in std::mem::take(&mut self.retired) {
            let _ = retired.mailbox.send(SourceCommand::Dispose);
        }
        if let Some(render) = self.rendering.take() {
            Self::dispose_retired(render.retired);
        }
        self.raw = None;
        self.present_wanted = None;
        self.boundaries = PendingState::new();
        self.signature.clear();
        self.watched.clear();
        self.watching.clear();
        self.owed = false;
        self.snapshot = None;
        self.pending = None;
        self.held_events.clear();
        self.rendering = None;
        self.render_wanted = false;
        self.desired = None;
        self.settled = None;
        self.failed = None;
        self.error = None;
        self.assets = None;
        self.medium.setup(&setup, false);
        let entries = setup.assets.entries.clone();
        let base = setup.serve.assets.clone();
        self.setup = Some(setup);
        // Files no setup lists any more go; the newest manifest's never do (`AssetStore::evict`).
        let store = Arc::clone(&self.options.assets);
        let keep = entries.clone();
        tokio::spawn(async move { store.evict(&keep).await });
        if entries.is_empty() {
            self.stage = Stage::Ready;
            return;
        }
        self.stage = Stage::DownloadingAssets;
        self.assets = Some(AssetProgress { done: 0, total: entries.len(), failed: Vec::new() });
        let stage = self.token();
        let cancel = self.cancel.child_token();
        self.asset_stage = Some((stage, cancel.clone()));
        let fetch = self.fetcher(base);
        let store = Arc::clone(&self.options.assets);
        let commands = self.commands.clone();
        tokio::spawn(async move {
            let progress_commands = commands.clone();
            let progress = move |name: &str, error: Option<String>| {
                let _ = progress_commands.send(Command::AssetProgress { stage, name: name.to_owned(), error });
            };
            let result = tokio::select! {
                () = cancel.cancelled() => return,
                result = store.ensure(&entries, fetch, progress) => result,
            };
            let _ = commands.send(Command::AssetsDone { stage, error: result.err() });
        });
    }

    fn fetcher(&self, base: Option<String>) -> AssetFetcher {
        if let Some(fetch) = &self.options.fetch {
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

    fn stop_asset_stage(&mut self) {
        if let Some((_, cancel)) = self.asset_stage.take() {
            cancel.cancel();
        }
    }

    // ---- Sources ------------------------------------------------------------------------------

    /// A kind the runtime has no plugin for fails the revision before anything is touched.
    fn unrenderable(&self, snapshot: &Snapshot) -> Option<String> {
        let kinds = self.options.kinds.as_ref()?;
        let mut absent: Vec<&str> =
            snapshot.sources.iter().map(|source| source.kind.as_str()).filter(|kind| !kinds.contains(*kind)).collect();
        absent.sort_unstable();
        absent.dedup();
        (!absent.is_empty()).then(|| {
            absent
                .iter()
                .map(|kind| format!("missing source plugin for kind \"{kind}\""))
                .collect::<Vec<_>>()
                .join("; ")
        })
    }

    /// Sends every source the snapshot declares what it should be, starts the new ones, removes
    /// the gone ones, and tells each whether it is shown.
    fn dispatch(&mut self, snapshot: Arc<Snapshot>) {
        let revision = snapshot.revision;
        let wanted: HashMap<&str, &Source> =
            snapshot.sources.iter().map(|source| (source.id.as_str(), source)).collect();
        let gone: Vec<String> = self
            .sources
            .iter()
            .filter(|(id, entry)| wanted.get(id.as_str()).is_none_or(|source| source.kind != entry.source.kind))
            .map(|(id, _)| id.clone())
            .collect();
        for id in &gone {
            self.remove(id);
        }
        for source in &snapshot.sources {
            match self.sources.get_mut(&source.id) {
                Some(entry) => {
                    let changed = !same_source(&entry.source, source);
                    entry.source = source.clone();
                    // A source in error is tried again only when it changes.
                    if changed {
                        if entry.status == SourceStatus::Live {
                            entry.awaiting = Some(revision);
                        } else {
                            entry.status = SourceStatus::Preparing;
                            entry.error = None;
                        }
                        entry.wanted = revision;
                        let _ = entry.mailbox.send(SourceCommand::Want { source: source.clone(), revision });
                    }
                }
                None => self.start_source(source.clone(), revision),
            }
        }
        let shown = shown(&snapshot);
        for (id, entry) in &mut self.sources {
            let now = shown.contains(id.as_str());
            if entry.shown != Some(now) {
                entry.shown = Some(now);
                let _ = entry.mailbox.send(SourceCommand::Shown(now));
            }
        }
        self.snapshot = Some(snapshot);
        self.render_wanted = true;
    }

    fn start_source(&mut self, source: Source, revision: i64) {
        let task = self.token();
        let (mailbox, receiver) = mpsc::unbounded_channel();
        let _ = mailbox.send(SourceCommand::Want { source: source.clone(), revision });
        let commands = self.commands.clone();
        let medium = Arc::clone(&self.medium);
        let id = source.id.clone();
        let cancel = self.cancel.child_token();
        self.tasks.retain(|handle| !handle.is_finished());
        let task_cancel = cancel.clone();
        let disposed = self.commands.clone();
        self.tasks.push(tokio::spawn(async move {
            SourceTask::new(medium, id.clone(), receiver, task_cancel)
                .run(move |report| {
                    let id = id.clone();
                    let _ = commands.send(match report {
                        SourceReport::Outcome { revision, outcome, fresh } => {
                            Command::Reported { id, task, revision, outcome, fresh }
                        }
                        SourceReport::Ready { generation, ready } => Command::Ready { id, task, generation, ready },
                    });
                })
                .await;
            let _ = disposed.send(Command::Disposed { task });
        }));
        self.sources.insert(
            source.id.clone(),
            Entry {
                source,
                status: SourceStatus::Preparing,
                error: None,
                presentation: None,
                task,
                mailbox,
                cancel,
                wanted: revision,
                awaiting: None,
                shown: None,
            },
        );
    }

    /// Forgets a source: a create in flight is abandoned at once, and a handle is disposed (in its
    /// task) after the next render, which no longer shows it.
    fn remove(&mut self, id: &str) {
        if let Some(entry) = self.sources.shift_remove(id) {
            entry.cancel.cancel();
            self.watching.remove(id);
            self.medium.forget(id);
            self.retired.push(Retired { task: entry.task, mailbox: entry.mailbox });
            self.render_wanted = true;
        }
    }

    /// Tells retired sources' tasks to dispose their handles.
    fn dispose_retired(retired: Vec<Retired>) {
        for retired in retired {
            let _ = retired.mailbox.send(SourceCommand::Dispose);
        }
    }

    fn reported(&mut self, id: &str, task: u64, revision: i64, outcome: Result<M::Presentation, String>, fresh: bool) {
        let Some(entry) = self.sources.get_mut(id).filter(|entry| entry.task == task) else { return };
        // A new handle's readiness starts over; its watcher reports it next.
        if fresh && let Some(watcher) = self.watching.get_mut(id) {
            watcher.ready = None;
        }
        if entry.awaiting.is_some_and(|awaiting| revision >= awaiting) {
            entry.awaiting = None;
        }
        match outcome {
            Ok(presentation) => {
                entry.status = SourceStatus::Live;
                entry.error = None;
                entry.presentation = Some(presentation);
                // Live now, with a newer source still to apply: that update holds renders, as an
                // update to a live source does.
                if revision < entry.wanted {
                    entry.awaiting = Some(entry.wanted);
                }
            }
            // A failure the task already has newer work for is not the source's state yet.
            Err(_) if revision < entry.wanted => {}
            Err(error) => {
                tracing::warn!("source '{id}': {error}");
                entry.status = SourceStatus::Error;
                entry.error = Some(error);
                entry.presentation = None;
            }
        }
        // A handle that came, went or changed changes what a render shows, and what a boundary
        // waits on.
        self.render_wanted = true;
        self.want_present(false);
    }

    fn route(&mut self, event: ShowEvent) {
        let target = event.extra.get("sourceId").and_then(Value::as_str).map(str::to_owned);
        for (id, entry) in &self.sources {
            if target.as_ref().is_none_or(|wanted| wanted == id) {
                let _ = entry.mailbox.send(SourceCommand::Event(event.clone()));
            }
        }
    }

    // ---- Rendering -----------------------------------------------------------------------------

    fn maybe_render(&mut self) {
        if !self.render_wanted || self.rendering.is_some() {
            return;
        }
        let Some(snapshot) = self.snapshot.clone() else {
            // Nothing to render: sources that left go at once.
            Self::dispose_retired(std::mem::take(&mut self.retired));
            return;
        };
        // Updates to live sources first; creates do not hold a render up.
        if self.sources.values().any(|entry| entry.awaiting.is_some()) {
            return;
        }
        self.render_wanted = false;
        let live: HashMap<String, M::Presentation> = self
            .sources
            .iter()
            .filter(|(_, entry)| entry.status == SourceStatus::Live)
            .filter_map(|(id, entry)| entry.presentation.clone().map(|presentation| (id.clone(), presentation)))
            .collect();
        let token = self.token();
        let revision = snapshot.revision;
        self.rendering = Some(Render {
            token,
            revision,
            retired: std::mem::take(&mut self.retired),
            outcome: None,
            disposing: HashSet::new(),
        });
        let render = self.medium.render(snapshot, live);
        let commands = self.commands.clone();
        let cancel = self.cancel.child_token();
        tokio::spawn(async move {
            let result = tokio::select! {
                () = cancel.cancelled() => return,
                result = render => result,
            };
            let _ = commands.send(Command::Rendered { token, revision, result });
        });
    }

    /// The medium rendered: the sources that left before the render are disposed now that it no
    /// longer shows them, and the render ends once they are.
    fn rendered(&mut self, token: u64, revision: i64, result: Result<(), String>) {
        let Some(render) =
            self.rendering.as_mut().filter(|render| render.token == token && render.revision == revision)
        else {
            return;
        };
        render.outcome = Some(result);
        for retired in std::mem::take(&mut render.retired) {
            render.disposing.insert(retired.task);
            let _ = retired.mailbox.send(SourceCommand::Dispose);
        }
        self.finish_render();
    }

    /// Settles or fails the render's revision once it rendered and its disposals finished.
    fn finish_render(&mut self) {
        if !self.rendering.as_ref().is_some_and(|render| render.outcome.is_some() && render.disposing.is_empty()) {
            return;
        }
        let Some(Render { revision, outcome: Some(result), .. }) = self.rendering.take() else { return };
        match result {
            Ok(()) => {
                self.settled = Some(self.settled.map_or(revision, |settled| settled.max(revision)));
                // Re-rendering an older revision leaves a newer failure standing.
                if revision >= self.failed.unwrap_or(0) {
                    self.error = None;
                    self.failed = None;
                }
            }
            Err(error) => {
                self.error = Some(error);
                self.failed = Some(revision);
            }
        }
    }

    // ---- Status and shutdown ------------------------------------------------------------------

    fn publish(&mut self) {
        let mut sources = IndexMap::new();
        let mut source_errors = IndexMap::new();
        for (id, entry) in &self.sources {
            sources.insert(id.clone(), entry.status);
            if let Some(error) = &entry.error {
                source_errors.insert(id.clone(), error.clone());
            }
        }
        let ready = self
            .watched
            .iter()
            .map(|id| (id.clone(), self.readiness(id) == SourceReadiness::Ready))
            .collect::<std::collections::BTreeMap<_, _>>()
            .into_iter()
            .collect();
        // As the TypeScript kernel and the OBS engine report it.
        let busy = self.rendering.is_some() || (self.render_wanted && self.snapshot.is_some());
        let phase = match self.stage {
            Stage::Idle => Phase::Idle,
            Stage::DownloadingAssets => Phase::DownloadingAssets,
            Stage::Error => Phase::Error,
            Stage::Disposed => Phase::Disposed,
            Stage::Ready if busy => Phase::Synchronising,
            Stage::Ready if self.error.is_some() => Phase::Error,
            Stage::Ready if self.settled.is_some() && self.settled == self.desired => Phase::Settled,
            Stage::Ready => Phase::Synchronising,
        };
        let status = TargetStatus {
            phase,
            revision: Revision { desired: self.desired, settled: self.settled },
            assets: self.assets.clone(),
            sources,
            ready,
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

    async fn dispose(&mut self) {
        self.stage = Stage::Disposed;
        for cancel in self.follows.values() {
            cancel.cancel();
        }
        self.stop_asset_stage();
        let ids: Vec<String> = self.sources.keys().cloned().collect();
        for id in ids {
            self.remove(&id);
        }
        Self::dispose_retired(std::mem::take(&mut self.retired));
        if let Some(render) = self.rendering.take() {
            Self::dispose_retired(render.retired);
        }
        // Every source task disposes its handle and ends.
        futures_util::future::join_all(std::mem::take(&mut self.tasks)).await;
        self.cancel.cancel();
        self.medium.dispose().await;
        self.publish();
    }
}

/// Sources are plain JSON with schema-ordered keys, so serialised equality is structural.
pub fn same_source(left: &Source, right: &Source) -> bool {
    left.kind == right.kind
        && Value::Object(left.props.clone()) == Value::Object(right.props.clone())
        && left.size.width == right.size.width
        && left.size.height == right.size.height
}

/// The sources the snapshot's active scene (or its first) shows: placed in a visible item, or
/// listed in its `audio`.
pub fn shown(snapshot: &Snapshot) -> HashSet<String> {
    let active = snapshot.active_scene.as_deref().or_else(|| snapshot.scenes.first().map(|scene| scene.id.as_str()));
    let Some(scene) = snapshot.scenes.iter().find(|scene| Some(scene.id.as_str()) == active) else {
        return HashSet::new();
    };
    scene
        .items
        .iter()
        .filter(|item| item.visible)
        .map(|item| item.source_id.clone())
        .chain(scene.audio.iter().cloned())
        .collect()
}

/// Whether a source's channel is heard in the program: shown, not monitor-only, and on track 1.
pub fn audible(source: &Source, shown: &HashSet<String>) -> bool {
    source.audio.as_ref().is_some_and(|channel| {
        shown.contains(&source.id)
            && channel.monitor != AudioMonitor::MonitorOnly
            && channel.tracks.iter().any(|track| track.get() == 1)
    })
}
