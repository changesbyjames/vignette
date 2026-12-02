//! The engine: one Tokio task that follows the stream, keeps a handle per source through its
//! plugin, and hands each applied revision to the pipeline.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{FutureExt as _, StreamExt as _};
use indexmap::IndexMap;
use tokio::sync::{mpsc, oneshot, watch};
use vignette_target::BoxFuture;
use vignette_target::assets::{AssetStore, serve_fetcher};
use vignette_target::status::{AssetProgress, Connection, Phase, SourceStatus, TargetStatus};
use vignette_target::stream::{AudioMonitor, MessageStream, SetupMessage, ShowEvent, Snapshot, Source, StreamMessage};

use crate::audio::AudioOutput;
use crate::gpu::Gpu;
use crate::output::OutputOptions;
use crate::pipeline::Pipeline;
use crate::plugin::{Host, PluginError, SourceContext, SourceHandle, SourcePlugin, Updated};
use crate::preview::PreviewSink;
use crate::state::{AudioInput, RenderItem, RenderState, Shared};
use crate::video::VideoOutput;

/// How long a revision waits for a composited frame to show it.
const RENDER_WAIT: Duration = Duration::from_secs(5);

pub(crate) enum Command {
    Follow(MessageStream),
    Shutdown(oneshot::Sender<()>),
}

pub(crate) struct Config {
    pub(crate) plugins: Vec<Arc<dyn SourcePlugin>>,
    pub(crate) gpu: Gpu,
    pub(crate) dir: PathBuf,
    pub(crate) output: Option<OutputOptions>,
    pub(crate) preview: Option<PreviewSink>,
    pub(crate) stats: Option<Duration>,
    #[cfg(feature = "web")]
    pub(crate) web: Option<crate::web::WebHost>,
}

struct Entry {
    source: Source,
    handle: Option<Box<dyn SourceHandle>>,
    context: SourceContext,
    shown: Option<bool>,
}

enum Outcome {
    Created(Result<Box<dyn SourceHandle>, PluginError>),
    Updated(Box<dyn SourceHandle>, Result<Updated, PluginError>),
}

pub(crate) struct Engine {
    plugins: HashMap<String, Arc<dyn SourcePlugin>>,
    gpu: Gpu,
    dir: PathBuf,
    output: Option<OutputOptions>,
    preview: Option<PreviewSink>,
    stats: Option<Duration>,
    #[cfg(feature = "web")]
    web: Option<crate::web::WebHost>,
    status: watch::Sender<TargetStatus>,
    connection: watch::Sender<Option<Connection>>,
    shared: Arc<Shared>,
    assets: Arc<AssetStore>,
    pipeline: Option<Pipeline>,
    host: Option<Arc<Host>>,
    setup: Option<SetupMessage>,
    entries: IndexMap<String, Entry>,
    /// Messages read ahead while coalescing updates.
    pending: VecDeque<StreamMessage>,
    /// Events read ahead while coalescing updates: they follow an update, so they are routed once
    /// it is applied (a source it creates would otherwise miss them).
    deferred: Vec<ShowEvent>,
}

impl Engine {
    pub(crate) fn new(config: Config, status: watch::Sender<TargetStatus>) -> Self {
        let plugins = config.plugins.into_iter().map(|plugin| (plugin.kind().to_owned(), plugin)).collect();
        let connection = watch::Sender::new(None);
        {
            let mut receiver = connection.subscribe();
            let status = status.clone();
            tokio::spawn(async move {
                while receiver.changed().await.is_ok() {
                    let connection = receiver.borrow_and_update().clone();
                    status.send_modify(|status| status.connection = connection);
                }
            });
        }
        Self {
            plugins,
            gpu: config.gpu,
            assets: Arc::new(AssetStore::new(config.dir.join("assets"))),
            dir: config.dir,
            output: config.output,
            preview: config.preview,
            stats: config.stats,
            #[cfg(feature = "web")]
            web: config.web,
            status,
            connection,
            shared: Shared::new(),
            pipeline: None,
            host: None,
            setup: None,
            entries: IndexMap::new(),
            pending: VecDeque::new(),
            deferred: Vec::new(),
        }
    }

    pub(crate) async fn run(mut self, mut commands: mpsc::Receiver<Command>) {
        let mut stream: Option<MessageStream> = None;
        loop {
            let message = match self.pending.pop_front() {
                Some(message) => Some(Ok(message)),
                None => {
                    tokio::select! {
                        command = commands.recv() => match command {
                            Some(Command::Follow(next)) => {
                                stream = Some(next);
                                continue;
                            }
                            Some(Command::Shutdown(done)) => {
                                self.shutdown().await;
                                let _ = done.send(());
                                return;
                            }
                            None => {
                                self.shutdown().await;
                                return;
                            }
                        },
                        message = next(&mut stream) => message,
                    }
                }
            };
            match message {
                Some(Ok(StreamMessage::SetupMessage(setup))) => self.setup(setup).await,
                Some(Ok(StreamMessage::UpdateMessage(update))) => {
                    let snapshot = self.latest(update.snapshot, &mut stream);
                    self.apply(snapshot).await;
                    for event in std::mem::take(&mut self.deferred) {
                        self.route(&event);
                    }
                }
                Some(Ok(StreamMessage::EventMessage(event))) => self.route(&event.event),
                Some(Err(error)) => {
                    tracing::warn!("stream: {error}");
                    self.status.send_modify(|status| status.error = Some(error.to_string()));
                }
                None => stream = None,
            }
        }
    }

    /// The newest snapshot among `snapshot` and the updates already waiting behind it; events in
    /// between are deferred until it is applied, and anything else is kept for after it.
    fn latest(&mut self, mut snapshot: Snapshot, stream: &mut Option<MessageStream>) -> Snapshot {
        let Some(reader) = stream.as_mut() else { return snapshot };
        while self.pending.is_empty() {
            match reader.next().now_or_never() {
                Some(Some(Ok(StreamMessage::UpdateMessage(update)))) => snapshot = update.snapshot,
                Some(Some(Ok(StreamMessage::EventMessage(event)))) => self.deferred.push(event.event),
                Some(Some(Ok(other))) => self.pending.push_back(other),
                Some(Some(Err(error))) => {
                    tracing::warn!("stream: {error}");
                    break;
                }
                Some(None) | None => break,
            }
        }
        snapshot
    }

    async fn setup(&mut self, setup: SetupMessage) {
        let same_show = self.setup.as_ref().is_some_and(|current| current.id == setup.id);
        let same_canvas = self.setup.as_ref().is_some_and(|current| {
            serde_json::to_value(&current.canvas).ok() == serde_json::to_value(&setup.canvas).ok()
        });
        if !same_show {
            self.dispose_all().await;
        }
        if !(same_show && same_canvas) || self.pipeline.is_none() {
            if let Some(pipeline) = self.pipeline.take() {
                tokio::task::block_in_place(|| pipeline.stop());
            }
            self.shared.publish(RenderState::default());
            self.pipeline = Some(Pipeline::start(
                &self.gpu,
                &self.shared,
                &setup.canvas,
                self.output.clone(),
                self.preview.clone(),
                self.connection.clone(),
                self.stats,
            ));
        }

        let entries = setup.assets.entries.clone();
        if !entries.is_empty() {
            let total = entries.len();
            self.status.send_modify(|status| {
                status.phase = Phase::DownloadingAssets;
                status.assets = Some(AssetProgress { done: 0, total, failed: Vec::new() });
            });
            let progress_status = self.status.clone();
            let result = self
                .assets
                .ensure(&entries, serve_fetcher(setup.serve.assets.clone()), move |name, error| {
                    progress_status.send_modify(|status| {
                        if let Some(assets) = status.assets.as_mut() {
                            assets.done += 1;
                            if error.is_some() {
                                assets.failed.push(name.to_owned());
                            }
                        }
                    });
                })
                .await;
            let assets = Arc::clone(&self.assets);
            tokio::spawn(async move { assets.evict(&entries).await });
            if let Err(error) = result {
                self.status.send_modify(|status| {
                    status.phase = Phase::Error;
                    status.error = Some(error);
                });
            }
        }

        self.host = Some(Arc::new(Host {
            show: setup.id.clone(),
            canvas: setup.canvas.clone(),
            serve: setup.serve.clone(),
            dir: self.dir.clone(),
            assets: Arc::clone(&self.assets),
            gpu: self.gpu.clone(),
            #[cfg(feature = "web")]
            web: self.web.clone(),
        }));
        self.setup = Some(setup);
        self.status.send_modify(|status| {
            if status.phase == Phase::DownloadingAssets || status.phase == Phase::Idle {
                status.phase = if status.revision.desired.is_some() { Phase::Synchronising } else { Phase::Idle };
            }
        });
    }

    #[allow(clippy::too_many_lines)]
    async fn apply(&mut self, snapshot: Snapshot) {
        let Some(host) = self.host.clone() else {
            tracing::warn!("an update arrived before the setup; ignoring revision {}", snapshot.revision);
            return;
        };
        if snapshot.id != host.show {
            self.status.send_modify(|status| {
                status.phase = Phase::Error;
                status.error = Some(format!(
                    "SHOW_MISMATCH: the stream's update is for show \"{}\", not \"{}\".",
                    snapshot.id, host.show
                ));
            });
            return;
        }
        let revision = snapshot.revision;
        self.status.send_modify(|status| {
            status.revision.desired = Some(revision);
            status.phase = Phase::Synchronising;
            status.error = None;
        });

        // Sources gone, or now of another kind, are disposed.
        let wanted: HashMap<&str, &Source> =
            snapshot.sources.iter().map(|source| (source.id.as_str(), source)).collect();
        let stale: Vec<String> = self
            .entries
            .iter()
            .filter(|(id, entry)| {
                wanted.get(id.as_str()).is_none_or(|source| source.kind.as_str() != entry.source.kind.as_str())
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            if let Some(entry) = self.entries.shift_remove(&id) {
                entry.context.video().clear();
                if let Some(handle) = entry.handle {
                    tokio::spawn(handle.dispose());
                }
            }
            self.status.send_modify(|status| {
                status.sources.shift_remove(&id);
                status.source_errors.shift_remove(&id);
            });
        }

        // New sources are created, changed ones updated, all at once.
        let mut work: Vec<BoxFuture<'static, (String, Source, Outcome)>> = Vec::new();
        for source in &snapshot.sources {
            let id = source.id.clone();
            match self.entries.get_mut(&id) {
                None => {
                    let context = SourceContext {
                        id: id.clone(),
                        video: VideoOutput::default(),
                        audio: AudioOutput::default(),
                        host: Arc::clone(&host),
                    };
                    self.entries.insert(
                        id.clone(),
                        Entry { source: source.clone(), handle: None, context: context.clone(), shown: None },
                    );
                    work.push(create(self.plugins.get(source.kind.as_str()).cloned(), source.clone(), context));
                }
                Some(entry) => {
                    let changed = entry.source.props != source.props
                        || entry.source.size.width != source.size.width
                        || entry.source.size.height != source.size.height;
                    if !changed && entry.handle.is_some() {
                        entry.source = source.clone();
                        continue;
                    }
                    match entry.handle.take() {
                        Some(mut handle) => {
                            let source = source.clone();
                            work.push(Box::pin(async move {
                                let result = handle.update(source.clone()).await;
                                (source.id.clone(), source, Outcome::Updated(handle, result))
                            }));
                        }
                        None => work.push(create(
                            self.plugins.get(source.kind.as_str()).cloned(),
                            source.clone(),
                            entry.context.clone(),
                        )),
                    }
                }
            }
            self.status.send_modify(|status| {
                status.sources.entry(id).or_insert(SourceStatus::Preparing);
            });
        }

        let mut recreate = Vec::new();
        for (id, source, outcome) in futures_util::future::join_all(work).await {
            let Some(entry) = self.entries.get_mut(&id) else { continue };
            entry.source = source.clone();
            let result = match outcome {
                Outcome::Created(Ok(handle)) | Outcome::Updated(handle, Ok(Updated::Applied)) => {
                    entry.handle = Some(handle);
                    Ok(())
                }
                Outcome::Updated(handle, Ok(Updated::Recreate)) => {
                    tokio::spawn(handle.dispose());
                    entry.context.video().clear();
                    entry.context.audio().clear();
                    entry.shown = None;
                    recreate.push(create(
                        self.plugins.get(source.kind.as_str()).cloned(),
                        source,
                        entry.context.clone(),
                    ));
                    continue;
                }
                Outcome::Updated(handle, Err(error)) => {
                    entry.handle = Some(handle);
                    Err(error)
                }
                Outcome::Created(Err(error)) => Err(error),
            };
            self.record(&id, result);
        }
        for (id, source, outcome) in futures_util::future::join_all(recreate).await {
            let Some(entry) = self.entries.get_mut(&id) else { continue };
            entry.source = source;
            let result = match outcome {
                Outcome::Created(Ok(handle)) => {
                    entry.handle = Some(handle);
                    Ok(())
                }
                Outcome::Created(Err(error)) => Err(error),
                Outcome::Updated(handle, _) => {
                    entry.handle = Some(handle);
                    Ok(())
                }
            };
            self.record(&id, result);
        }

        let (state, shown) = self.render_state(&snapshot);
        self.shared.publish(state);
        for (id, entry) in &mut self.entries {
            let now = shown.contains(id.as_str());
            if entry.shown != Some(now)
                && let Some(handle) = entry.handle.as_mut()
            {
                handle.shown(now);
                entry.shown = Some(now);
            }
        }

        if self.pipeline.is_some() {
            let mut rendered = self.shared.rendered.subscribe();
            let shown = tokio::time::timeout(RENDER_WAIT, rendered.wait_for(|rendered| *rendered >= revision)).await;
            if shown.is_err() {
                tracing::warn!("revision {revision} was not composited within {RENDER_WAIT:?}");
            }
        }
        self.status.send_modify(|status| {
            status.revision.settled = Some(revision);
            if status.revision.desired == Some(revision) && status.phase == Phase::Synchronising {
                status.phase = Phase::Settled;
            }
        });
    }

    fn record(&self, id: &str, result: Result<(), PluginError>) {
        self.status.send_modify(|status| match result {
            Ok(()) => {
                status.sources.insert(id.to_owned(), SourceStatus::Live);
                status.source_errors.shift_remove(id);
            }
            Err(error) => {
                tracing::warn!("source '{id}': {error}");
                status.sources.insert(id.to_owned(), SourceStatus::Error);
                status.source_errors.insert(id.to_owned(), error.0);
            }
        });
    }

    /// The active scene (the snapshot's, or its first) as items and channels, and which sources it
    /// shows (and so hears).
    fn render_state(&self, snapshot: &Snapshot) -> (RenderState, HashSet<String>) {
        let active =
            snapshot.active_scene.as_deref().or_else(|| snapshot.scenes.first().map(|scene| scene.id.as_str()));
        let scene = snapshot.scenes.iter().find(|scene| Some(scene.id.as_str()) == active);
        let mut state = RenderState { revision: snapshot.revision, mix: snapshot.mix.clone(), ..Default::default() };
        let mut shown = HashSet::new();
        if let Some(scene) = scene {
            for item in &scene.items {
                let Some(entry) = self.entries.get(&item.source_id) else { continue };
                if item.visible {
                    shown.insert(item.source_id.clone());
                }
                if entry.handle.is_some() {
                    state.items.push(RenderItem {
                        item: item.clone(),
                        source_size: entry.source.size.clone(),
                        video: Arc::clone(&entry.context.video().slot),
                    });
                }
            }
            shown.extend(scene.audio.iter().cloned());
        }
        // Heard: what the scene shows (a visible item, or an entry in `audio`, which lists the
        // sources it places no item for).
        for (id, entry) in &self.entries {
            let ring = Arc::clone(&entry.context.audio().ring);
            match &entry.source.audio {
                Some(channel)
                    if shown.contains(id.as_str())
                        && channel.monitor != AudioMonitor::MonitorOnly
                        && channel.tracks.iter().any(|track| track.get() == 1) =>
                {
                    state.audio.push(AudioInput { source_id: id.clone(), channel: channel.clone(), ring });
                }
                _ => state.silent.push(ring),
            }
        }
        (state, shown)
    }

    fn route(&mut self, event: &ShowEvent) {
        let target = event.extra.get("sourceId").and_then(serde_json::Value::as_str);
        for (id, entry) in &mut self.entries {
            if target.is_none_or(|wanted| wanted == id)
                && let Some(handle) = entry.handle.as_mut()
            {
                handle.event(event);
            }
        }
    }

    async fn dispose_all(&mut self) {
        let handles: Vec<Box<dyn SourceHandle>> =
            self.entries.drain(..).filter_map(|(_, entry)| entry.handle).collect();
        futures_util::future::join_all(handles.into_iter().map(SourceHandle::dispose)).await;
        self.shared.publish(RenderState::default());
        self.status.send_modify(|status| {
            status.sources.clear();
            status.source_errors.clear();
        });
    }

    async fn shutdown(&mut self) {
        self.dispose_all().await;
        if let Some(pipeline) = self.pipeline.take() {
            tokio::task::block_in_place(|| pipeline.stop());
        }
        self.status.send_modify(|status| status.phase = Phase::Disposed);
    }
}

/// Creates a source's handle through its kind's plugin.
fn create(
    plugin: Option<Arc<dyn SourcePlugin>>,
    source: Source,
    context: SourceContext,
) -> BoxFuture<'static, (String, Source, Outcome)> {
    Box::pin(async move {
        let id = source.id.clone();
        let result = match plugin {
            Some(plugin) => plugin.create(source.clone(), context).await,
            None => Err(PluginError::new(format!(
                "UNKNOWN_SOURCE_KIND: no plugin renders \"{}\" sources.",
                source.kind.as_str()
            ))),
        };
        (id, source, Outcome::Created(result))
    })
}

async fn next(
    stream: &mut Option<MessageStream>,
) -> Option<Result<StreamMessage, vignette_target::stream::StreamError>> {
    match stream {
        Some(stream) => stream.next().await,
        None => std::future::pending().await,
    }
}
