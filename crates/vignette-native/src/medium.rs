//! The native runtime as the kernel's medium ([`vignette_target::kernel`]): sources' handles come
//! from the plugins, each source keeps its video and audio outputs across handles (fenced, so a
//! replaced handle's late frames are dropped), and rendering hands the active scene to the
//! compositor and the mixer, then waits for a composited frame to show it.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use indexmap::IndexMap;
use tokio::sync::watch;
use vignette_native_process::protocol::{OutputState, ProgramConfig, SourceStats, StatsReport};
use vignette_target::BoxFuture;
use vignette_target::assets::AssetStore;
use vignette_target::kernel::{self, KernelHandle, Medium, Updated};
use vignette_target::status::Connection;
use vignette_target::stream::{SetupMessage, ShowEvent, Snapshot, Source};

use crate::audio::AudioOutput;
use crate::gpu::Gpu;
use crate::output::Board;
use crate::pipeline::Pipeline;
use crate::plugin::{Host, Readiness, SourceContext, SourceHandle, SourcePlugin};
use crate::preview::PreviewSink;
use crate::state::{AudioInput, RenderItem, RenderState, Shared};
use crate::stats::{Reporting, SourceCounter};
use crate::video::VideoOutput;

/// How long a render waits for a composited frame to show it.
const RENDER_WAIT: Duration = Duration::from_secs(5);

pub(crate) struct Config {
    pub(crate) plugins: Vec<Arc<dyn SourcePlugin>>,
    pub(crate) gpu: Gpu,
    pub(crate) dir: PathBuf,
    pub(crate) assets: Arc<AssetStore>,
    pub(crate) program: ProgramConfig,
    pub(crate) preview: Option<PreviewSink>,
    pub(crate) stats: Option<Duration>,
    #[cfg(feature = "web")]
    pub(crate) web: Option<crate::web::WebHost>,
}

/// One source's outputs, kept while the show has the source.
#[derive(Clone)]
struct SourceOutputs {
    video: VideoOutput,
    audio: AudioOutput,
}

pub(crate) struct NativeMedium {
    plugins: HashMap<String, Arc<dyn SourcePlugin>>,
    config: Config,
    shared: Arc<Shared>,
    connection: watch::Sender<Option<Connection>>,
    pipeline: Mutex<Option<Pipeline>>,
    host: RwLock<Option<Arc<Host>>>,
    outputs: Arc<Mutex<HashMap<String, SourceOutputs>>>,
    /// How the program is encoded and where it goes.
    program: Mutex<ProgramConfig>,
    board: Arc<Board>,
    reporting: Arc<Reporting>,
}

impl NativeMedium {
    pub(crate) fn new(config: Config) -> Self {
        let plugins = config.plugins.iter().map(|plugin| (plugin.kind().to_owned(), Arc::clone(plugin))).collect();
        let connection = watch::Sender::new(None);
        let outputs: Arc<Mutex<HashMap<String, SourceOutputs>>> = Arc::default();
        let interval = config.stats.map_or(0, |interval| u64::try_from(interval.as_millis()).unwrap_or(u64::MAX));
        let reporting = Arc::new(Reporting {
            interval_ms: AtomicU64::new(interval),
            reports: watch::Sender::new(None),
            sources: source_counter(Arc::clone(&outputs)),
        });
        Self {
            plugins,
            program: Mutex::new(config.program.clone()),
            config,
            shared: Shared::new(),
            board: Board::new(connection.clone()),
            connection,
            pipeline: Mutex::new(None),
            host: RwLock::new(None),
            outputs,
            reporting,
        }
    }

    fn outputs(&self, id: &str) -> SourceOutputs {
        let gpu = &self.config.gpu;
        self.outputs
            .lock()
            .expect("outputs")
            .entry(id.to_owned())
            .or_insert_with(|| SourceOutputs { video: VideoOutput::new(gpu.clone()), audio: AudioOutput::default() })
            .clone()
    }

    /// Encodes and publishes as `config` says from now on. Another encoding starts the pipeline
    /// again (the outputs reconnect); other outputs only open and close outputs.
    pub(crate) fn configure(&self, config: ProgramConfig) {
        let encoding_changed = {
            let mut program = self.program.lock().expect("program");
            let changed = program.encoding != config.encoding;
            *program = config.clone();
            changed
        };
        let running = self.pipeline.lock().expect("pipeline").is_some();
        if !running {
            return;
        }
        if encoding_changed {
            let canvas = self.host.read().expect("host").as_ref().map(|host| host.canvas.clone());
            if let Some(canvas) = canvas {
                self.stop_pipeline();
                self.start_pipeline(&canvas);
            }
        } else if let Some(pipeline) = self.pipeline.lock().expect("pipeline").as_ref() {
            pipeline.set_outputs(&config.outputs);
        }
    }

    /// The source kinds the plugins render, sorted.
    pub(crate) fn kinds(&self) -> Vec<String> {
        let mut kinds: Vec<String> = self.plugins.keys().cloned().collect();
        kinds.sort();
        kinds
    }

    pub(crate) fn gpu(&self) -> &Gpu {
        &self.config.gpu
    }

    /// Every output's state, as it changes.
    pub(crate) fn watch_outputs(&self) -> watch::Receiver<IndexMap<String, OutputState>> {
        self.board.watch()
    }

    /// The statistics, every interval while one is set.
    pub(crate) fn watch_stats(&self) -> watch::Receiver<Option<StatsReport>> {
        self.reporting.reports.subscribe()
    }

    /// Reports statistics every `interval`; none stops.
    pub(crate) fn report_every(&self, interval: Option<Duration>) {
        let millis = interval.map_or(0, |interval| u64::try_from(interval.as_millis()).unwrap_or(u64::MAX).max(1));
        self.reporting.interval_ms.store(millis, Ordering::Relaxed);
    }

    fn start_pipeline(&self, canvas: &vignette_target::stream::Canvas) {
        let program = self.program.lock().expect("program").clone();
        let pipeline = Pipeline::start(
            &self.config.gpu,
            &self.shared,
            canvas,
            program.encoding.as_ref(),
            &self.board,
            self.config.preview.clone(),
            &self.reporting,
        );
        pipeline.set_outputs(&program.outputs);
        *self.pipeline.lock().expect("pipeline") = Some(pipeline);
    }

    fn stop_pipeline(&self) {
        if let Some(pipeline) = self.pipeline.lock().expect("pipeline").take() {
            tokio::task::block_in_place(|| pipeline.stop());
        }
    }

    /// The active scene's items whose sources are live, and every live source's channel: heard
    /// when shown, drained silently when not.
    fn render_state(&self, snapshot: &Snapshot, live: &HashSet<&str>) -> RenderState {
        let active =
            snapshot.active_scene.as_deref().or_else(|| snapshot.scenes.first().map(|scene| scene.id.as_str()));
        let scene = snapshot.scenes.iter().find(|scene| Some(scene.id.as_str()) == active);
        let sources: HashMap<&str, &Source> =
            snapshot.sources.iter().map(|source| (source.id.as_str(), source)).collect();
        let mut state = RenderState { revision: snapshot.revision, mix: snapshot.mix.clone(), ..Default::default() };
        let outputs = self.outputs.lock().expect("outputs");
        for item in scene.into_iter().flat_map(|scene| &scene.items) {
            let (Some(source), Some(outputs)) = (sources.get(item.source_id.as_str()), outputs.get(&item.source_id))
            else {
                continue;
            };
            if live.contains(item.source_id.as_str()) {
                state.items.push(RenderItem {
                    item: item.clone(),
                    source_size: source.size.clone(),
                    video: Arc::clone(&outputs.video.slot),
                });
            }
        }
        let shown = kernel::shown(snapshot);
        for source in &snapshot.sources {
            let Some(outputs) = outputs.get(&source.id) else { continue };
            let ring = Arc::clone(&outputs.audio.ring);
            match &source.audio {
                Some(channel) if live.contains(source.id.as_str()) && kernel::audible(source, &shown) => {
                    state.audio.push(AudioInput { source_id: source.id.clone(), channel: channel.clone(), ring });
                }
                _ => state.silent.push(ring),
            }
        }
        state
    }
}

impl Medium for NativeMedium {
    type Handle = NativeHandle;
    type Presentation = ();

    fn setup(&self, setup: &SetupMessage, replay: bool) {
        if replay {
            return;
        }
        // The same canvas keeps the pipeline (and the output's connection); another starts over.
        let same_canvas =
            self.host.read().expect("host").as_ref().is_some_and(|host| {
                serde_json::to_value(&host.canvas).ok() == serde_json::to_value(&setup.canvas).ok()
            });
        self.shared.publish(RenderState::default());
        if !same_canvas || self.pipeline.lock().expect("pipeline").is_none() {
            self.stop_pipeline();
            self.start_pipeline(&setup.canvas);
        }
        *self.host.write().expect("host") = Some(Arc::new(Host {
            show: setup.id.clone(),
            canvas: setup.canvas.clone(),
            serve: setup.serve.clone(),
            dir: self.config.dir.clone(),
            assets: Arc::clone(&self.config.assets),
            gpu: self.config.gpu.clone(),
            #[cfg(feature = "web")]
            web: self.config.web.clone(),
        }));
    }

    fn admit(&self, snapshot: &Snapshot) -> Result<(), String> {
        match self.host.read().expect("host").as_ref() {
            Some(host) if host.show != snapshot.id => Err(format!(
                "SHOW_MISMATCH: the stream's update is for show \"{}\", not \"{}\".",
                snapshot.id, host.show
            )),
            _ => Ok(()),
        }
    }

    fn create(&self, source: Source) -> BoxFuture<'static, Result<NativeHandle, String>> {
        let plugin = self.plugins.get(source.kind.as_str()).cloned();
        let host = self.host.read().expect("host").clone();
        let outputs = self.outputs(&source.id);
        Box::pin(async move {
            let plugin = plugin.ok_or_else(|| {
                format!("UNKNOWN_SOURCE_KIND: no plugin renders \"{}\" sources.", source.kind.as_str())
            })?;
            let host = host.ok_or("the show has no setup yet")?;
            // Only this handle presents from here on: a replaced one's late frames are dropped.
            let context = SourceContext {
                id: source.id.clone(),
                video: outputs.video.renew(),
                audio: outputs.audio.renew(),
                host,
            };
            let handle = plugin.create(source, context).await.map_err(|error| error.0)?;
            Ok(NativeHandle { handle, video: outputs.video })
        })
    }

    fn present(&self, _handle: &NativeHandle) {}

    fn render(&self, snapshot: Arc<Snapshot>, live: HashMap<String, ()>) -> BoxFuture<'static, Result<(), String>> {
        let live: HashSet<&str> = live.keys().map(String::as_str).collect();
        let state = self.render_state(&snapshot, &live);
        let revision = state.revision;
        self.shared.publish(state);
        let running = self.pipeline.lock().expect("pipeline").is_some();
        let mut rendered = self.shared.rendered.subscribe();
        Box::pin(async move {
            if running {
                let shown =
                    tokio::time::timeout(RENDER_WAIT, rendered.wait_for(|rendered| *rendered >= revision)).await;
                if shown.is_err() {
                    tracing::warn!("revision {revision} was not composited within {RENDER_WAIT:?}");
                }
            }
            Ok(())
        })
    }

    fn forget(&self, id: &str) {
        if let Some(outputs) = self.outputs.lock().expect("outputs").remove(id) {
            // Ends the source's epoch: its handle, still disposing, presents nothing more.
            let _ = outputs.video.renew();
            let _ = outputs.audio.renew();
        }
    }

    fn connection(&self) -> Option<watch::Receiver<Option<Connection>>> {
        Some(self.connection.subscribe())
    }

    fn dispose(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.shared.publish(RenderState::default());
            self.stop_pipeline();
            for plugin in &self.config.plugins {
                plugin.shutdown().await;
            }
        })
    }
}

/// Counts each source's presented frames, as frames a second over an interval.
fn source_counter(outputs: Arc<Mutex<HashMap<String, SourceOutputs>>>) -> SourceCounter {
    Arc::new(move |seconds| {
        let seconds = seconds.max(1e-3);
        let outputs = outputs.lock().expect("outputs");
        let mut counted: Vec<(String, SourceStats)> = outputs
            .iter()
            .map(|(id, outputs)| {
                let frames = outputs.video.slot.presented.swap(0, Ordering::Relaxed);
                (id.clone(), SourceStats { fps: crate::stats::round(frames as f64 / seconds) })
            })
            .collect();
        counted.sort_by(|a, b| a.0.cmp(&b.0));
        counted.into_iter().collect()
    })
}

/// A plugin's handle, as the kernel drives it.
pub(crate) struct NativeHandle {
    handle: Box<dyn SourceHandle>,
    /// The source's picture, whose first frame makes a `drawn` source ready.
    video: VideoOutput,
}

impl KernelHandle for NativeHandle {
    fn update(&mut self, source: Source) -> BoxFuture<'_, Result<Updated, String>> {
        Box::pin(async move { self.handle.update(source).await.map_err(|error| error.0) })
    }

    fn event(&mut self, event: ShowEvent) -> BoxFuture<'_, ()> {
        self.handle.event(&event);
        Box::pin(async {})
    }

    fn shown(&mut self, shown: bool) {
        self.handle.shown(shown);
    }

    /// A source with a picture is ready once its first frame reaches the compositor.
    fn ready(&mut self) -> Option<watch::Receiver<bool>> {
        (self.handle.readiness() == Readiness::Drawn).then(|| self.video.slot.drawn())
    }

    fn dispose(self) -> BoxFuture<'static, ()> {
        self.handle.dispose()
    }
}
