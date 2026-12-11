//! The native runtime as the kernel's medium ([`vignette_target::kernel`]), one per layer of the
//! program: sources' handles come from the plugins, each source keeps its video and audio outputs
//! across handles (fenced, so a replaced handle's late frames are dropped), and rendering hands the
//! layer's active scene to the compositor and the mixer, then waits for a composited frame to show
//! it. Every layer shares the [`Program`]: the plugins and one pipeline.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use indexmap::IndexMap;
use tokio::sync::watch;
use vignette_native_process::protocol::{OutputState, ProgramConfig, SourceStats, StatsReport};
use vignette_target::BoxFuture;
use vignette_target::assets::AssetStore;
use vignette_target::kernel::{self, KernelHandle, Medium, Updated};
use vignette_target::status::Connection;
use vignette_target::stream::{Canvas, SetupMessage, ShowEvent, Snapshot, Source};

use crate::audio::AudioOutput;
use crate::gpu::Gpu;
use crate::output::Board;
use crate::pipeline::Pipeline;
use crate::plugin::{Host, Readiness, SourceContext, SourceHandle, SourcePlugin};
use crate::preview::PreviewSink;
use crate::state::{AudioInput, LayerRender, RenderItem, Shared};
use crate::stats::{Reporting, SourceCounter};
use crate::video::VideoOutput;

/// How long a render waits for a composited frame to show it.
const RENDER_WAIT: Duration = Duration::from_secs(5);

pub(crate) struct Config {
    pub(crate) plugins: Vec<Arc<dyn SourcePlugin>>,
    pub(crate) gpu: Gpu,
    pub(crate) dir: PathBuf,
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

/// One layer's sources' outputs, by source ID.
type LayerOutputs = Arc<Mutex<HashMap<String, SourceOutputs>>>;

/// What every layer shares: the plugins, the GPU, Chromium, and the pipeline that composites,
/// mixes, encodes and publishes the program, in the bottom layer's canvas.
pub(crate) struct Program {
    plugins: HashMap<String, Arc<dyn SourcePlugin>>,
    config: Config,
    shared: Arc<Shared>,
    connection: watch::Sender<Option<Connection>>,
    /// The pipeline, and the canvas it renders.
    pipeline: Mutex<Option<(Pipeline, Canvas)>>,
    /// How the program is encoded and where it goes.
    program: Mutex<ProgramConfig>,
    board: Arc<Board>,
    reporting: Arc<Reporting>,
    /// Each layer's canvas, once its show is set up.
    canvases: Mutex<HashMap<String, Canvas>>,
    /// The layers, bottom first.
    order: Mutex<Vec<String>>,
    /// Each layer's sources' outputs, for the statistics.
    layers: Arc<Mutex<HashMap<String, LayerOutputs>>>,
    /// Shutting down: the pipeline is not started again as layers go.
    closing: AtomicBool,
    /// Stacking named layers: the pipeline keeps the canvas it started with.
    stacked: AtomicBool,
}

impl Program {
    pub(crate) fn new(config: Config) -> Arc<Self> {
        let plugins = config.plugins.iter().map(|plugin| (plugin.kind().to_owned(), Arc::clone(plugin))).collect();
        let connection = watch::Sender::new(None);
        let layers: Arc<Mutex<HashMap<String, LayerOutputs>>> = Arc::default();
        let interval = config.stats.map_or(0, |interval| u64::try_from(interval.as_millis()).unwrap_or(u64::MAX));
        let reporting = Arc::new(Reporting {
            interval_ms: AtomicU64::new(interval),
            reports: watch::Sender::new(None),
            sources: source_counter(Arc::clone(&layers)),
        });
        Arc::new(Self {
            plugins,
            program: Mutex::new(config.program.clone()),
            config,
            shared: Shared::new(),
            board: Board::new(connection.clone()),
            connection,
            pipeline: Mutex::new(None),
            reporting,
            canvases: Mutex::default(),
            order: Mutex::new(vec![String::new()]),
            layers,
            closing: AtomicBool::new(false),
            stacked: AtomicBool::new(false),
        })
    }

    /// A layer's medium, rendering into this program.
    pub(crate) fn layer(self: &Arc<Self>, id: &str) -> NativeMedium {
        let outputs = LayerOutputs::default();
        self.layers.lock().expect("layers").insert(id.to_owned(), Arc::clone(&outputs));
        NativeMedium {
            program: Arc::clone(self),
            layer: id.to_owned(),
            assets: Arc::new(AssetStore::new(self.config.dir.join("assets"))),
            host: RwLock::new(None),
            outputs,
            attached: AtomicBool::new(true),
        }
    }

    /// Takes a layer out of the program at once, ahead of its disposal: from now on it renders
    /// nothing into the program, so a new layer under the same ID is its own.
    pub(crate) fn detach(&self, medium: &NativeMedium) {
        if medium.attached.swap(false, Ordering::SeqCst) {
            self.shared.remove(&medium.layer);
            self.canvases.lock().expect("canvases").remove(&medium.layer);
            self.layers.lock().expect("layers").remove(&medium.layer);
            self.converge_pipeline();
        }
    }

    /// The assets a layer's kernel stages: its medium's own store, as each show has its manifest.
    pub(crate) fn assets_of(medium: &NativeMedium) -> Arc<AssetStore> {
        Arc::clone(&medium.assets)
    }

    /// Stacks the layers in `order`, bottom first; the pipeline follows the bottom layer's canvas.
    pub(crate) fn set_order(&self, order: Vec<String>) {
        if order != [String::new()] {
            self.stacked.store(true, Ordering::SeqCst);
        }
        *self.order.lock().expect("order") = order.clone();
        self.shared.set_order(order);
        self.converge_pipeline();
    }

    /// The canvas of the bottom layer with a show: what the pipeline renders.
    fn program_canvas(&self) -> Option<Canvas> {
        let canvases = self.canvases.lock().expect("canvases");
        self.order.lock().expect("order").iter().find_map(|id| canvases.get(id).cloned())
    }

    /// Starts the pipeline for the program's canvas, or again for another canvas; the same canvas
    /// keeps it (and the outputs' connections). A stack's pipeline keeps the canvas it started
    /// with, the bottom layer's then, so moving or dropping layers never interrupts the outputs;
    /// every layer is fitted into it.
    fn converge_pipeline(&self) {
        if self.closing.load(Ordering::SeqCst) || (self.stacked.load(Ordering::SeqCst) && self.running()) {
            return;
        }
        let Some(canvas) = self.program_canvas() else { return };
        let same = self
            .pipeline
            .lock()
            .expect("pipeline")
            .as_ref()
            .is_some_and(|(_, running)| serde_json::to_value(running).ok() == serde_json::to_value(&canvas).ok());
        if !same {
            self.stop_pipeline();
            self.start_pipeline(&canvas);
        }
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
        let canvas = self.pipeline.lock().expect("pipeline").as_ref().map(|(_, canvas)| canvas.clone());
        let Some(canvas) = canvas else { return };
        if encoding_changed {
            self.stop_pipeline();
            self.start_pipeline(&canvas);
        } else if let Some((pipeline, _)) = self.pipeline.lock().expect("pipeline").as_ref() {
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

    fn start_pipeline(&self, canvas: &Canvas) {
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
        *self.pipeline.lock().expect("pipeline") = Some((pipeline, canvas.clone()));
        self.shared.set_layout(Some([canvas.width, canvas.height]));
    }

    fn stop_pipeline(&self) {
        let running = self.pipeline.lock().expect("pipeline").take();
        if let Some((pipeline, _)) = running {
            tokio::task::block_in_place(|| pipeline.stop());
        }
    }

    fn running(&self) -> bool {
        self.pipeline.lock().expect("pipeline").is_some()
    }

    /// Keeps the pipeline as it is while the layers are disposed for good.
    pub(crate) fn close(&self) {
        self.closing.store(true, Ordering::SeqCst);
    }

    /// Stops the pipeline (finishing the outputs) and the plugins, once every layer is disposed.
    pub(crate) async fn shutdown(&self) {
        self.stop_pipeline();
        self.shared.set_order(Vec::new());
        for plugin in &self.config.plugins {
            plugin.shutdown().await;
        }
    }
}

/// One layer of the program as the kernel's medium: its show's sources and their outputs.
pub(crate) struct NativeMedium {
    program: Arc<Program>,
    layer: String,
    assets: Arc<AssetStore>,
    host: RwLock<Option<Arc<Host>>>,
    outputs: LayerOutputs,
    /// Whether it is still in the program; a dropped layer is detached before it is disposed.
    attached: AtomicBool,
}

impl NativeMedium {
    fn attached(&self) -> bool {
        self.attached.load(Ordering::SeqCst)
    }

    fn outputs(&self, id: &str) -> SourceOutputs {
        let gpu = &self.program.config.gpu;
        self.outputs
            .lock()
            .expect("outputs")
            .entry(id.to_owned())
            .or_insert_with(|| SourceOutputs { video: VideoOutput::new(gpu.clone()), audio: AudioOutput::default() })
            .clone()
    }

    fn canvas(&self) -> Option<[f64; 2]> {
        self.host.read().expect("host").as_ref().map(|host| [host.canvas.width, host.canvas.height])
    }

    /// The active scene's items whose sources are live, and every live source's channel: heard
    /// when shown, drained silently when not.
    fn render_state(&self, snapshot: &Snapshot, live: &HashSet<&str>) -> LayerRender {
        let active =
            snapshot.active_scene.as_deref().or_else(|| snapshot.scenes.first().map(|scene| scene.id.as_str()));
        let scene = snapshot.scenes.iter().find(|scene| Some(scene.id.as_str()) == active);
        let sources: HashMap<&str, &Source> =
            snapshot.sources.iter().map(|source| (source.id.as_str(), source)).collect();
        let mut state = LayerRender { canvas: self.canvas(), mix: snapshot.mix.clone(), ..Default::default() };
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
        let program = &self.program;
        if self.attached() {
            program.canvases.lock().expect("canvases").insert(self.layer.clone(), setup.canvas.clone());
        }
        *self.host.write().expect("host") = Some(Arc::new(Host {
            show: setup.id.clone(),
            canvas: setup.canvas.clone(),
            serve: setup.serve.clone(),
            dir: program.config.dir.clone(),
            assets: Arc::clone(&self.assets),
            gpu: program.config.gpu.clone(),
            #[cfg(feature = "web")]
            web: program.config.web.clone(),
        }));
        if !self.attached() {
            return;
        }
        // A new show starts empty; the same canvas keeps the pipeline, another starts over.
        program.shared.publish(&self.layer, LayerRender { canvas: self.canvas(), ..LayerRender::default() });
        program.converge_pipeline();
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
        let plugin = self.program.plugins.get(source.kind.as_str()).cloned();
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
        let attached = self.attached();
        let revision = if attached { self.program.shared.publish(&self.layer, state) } else { 0 };
        let running = attached && self.program.running();
        let mut rendered = self.program.shared.rendered.subscribe();
        let shown_revision = snapshot.revision;
        Box::pin(async move {
            if running {
                let shown =
                    tokio::time::timeout(RENDER_WAIT, rendered.wait_for(|rendered| *rendered >= revision)).await;
                if shown.is_err() {
                    tracing::warn!("revision {shown_revision} was not composited within {RENDER_WAIT:?}");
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
        Some(self.program.connection.subscribe())
    }

    /// The layer leaves the program; the pipeline and the plugins stay for the others.
    fn dispose(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move { self.program.detach(self) })
    }
}

/// Counts each source's presented frames, as frames a second over an interval: by source ID for
/// the plain layer, `<layer>/<source>` for a stack's.
fn source_counter(layers: Arc<Mutex<HashMap<String, LayerOutputs>>>) -> SourceCounter {
    Arc::new(move |seconds| {
        let seconds = seconds.max(1e-3);
        let layers: Vec<(String, LayerOutputs)> =
            layers.lock().expect("layers").iter().map(|(id, outputs)| (id.clone(), Arc::clone(outputs))).collect();
        let mut counted: Vec<(String, SourceStats)> = Vec::new();
        for (layer, outputs) in layers {
            for (id, outputs) in outputs.lock().expect("outputs").iter() {
                let frames = outputs.video.slot.presented.swap(0, Ordering::Relaxed);
                let key = if layer.is_empty() { id.clone() } else { format!("{layer}/{id}") };
                counted.push((key, SourceStats { fps: crate::stats::round(frames as f64 / seconds) }));
            }
        }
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
