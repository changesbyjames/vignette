//! The native runtime as the kernel's medium ([`vignette_target::kernel`]): sources' handles come
//! from the plugins, each source keeps its video and audio outputs across handles (fenced, so a
//! replaced handle's late frames are dropped), and rendering hands the active scene to the
//! compositor and the mixer, then waits for a composited frame to show it.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use tokio::sync::watch;
use vignette_target::BoxFuture;
use vignette_target::assets::AssetStore;
use vignette_target::kernel::{self, KernelHandle, Medium, Updated};
use vignette_target::status::Connection;
use vignette_target::stream::{SetupMessage, ShowEvent, Snapshot, Source};

use crate::audio::AudioOutput;
use crate::gpu::Gpu;
use crate::output::OutputOptions;
use crate::pipeline::Pipeline;
use crate::plugin::{Host, SourceContext, SourceHandle, SourcePlugin};
use crate::preview::PreviewSink;
use crate::state::{AudioInput, RenderItem, RenderState, Shared};
use crate::video::VideoOutput;

/// How long a render waits for a composited frame to show it.
const RENDER_WAIT: Duration = Duration::from_secs(5);

pub(crate) struct Config {
    pub(crate) plugins: Vec<Arc<dyn SourcePlugin>>,
    pub(crate) gpu: Gpu,
    pub(crate) dir: PathBuf,
    pub(crate) assets: Arc<AssetStore>,
    pub(crate) output: Option<OutputOptions>,
    pub(crate) preview: Option<PreviewSink>,
    pub(crate) stats: Option<Duration>,
    #[cfg(feature = "web")]
    pub(crate) web: Option<crate::web::WebHost>,
}

/// One source's outputs, kept while the show has the source.
#[derive(Clone)]
struct Outputs {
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
    outputs: Mutex<HashMap<String, Outputs>>,
}

impl NativeMedium {
    pub(crate) fn new(config: Config) -> Self {
        let plugins = config.plugins.iter().map(|plugin| (plugin.kind().to_owned(), Arc::clone(plugin))).collect();
        Self {
            plugins,
            config,
            shared: Shared::new(),
            connection: watch::Sender::new(None),
            pipeline: Mutex::new(None),
            host: RwLock::new(None),
            outputs: Mutex::new(HashMap::new()),
        }
    }

    fn outputs(&self, id: &str) -> Outputs {
        let gpu = &self.config.gpu;
        self.outputs
            .lock()
            .expect("outputs")
            .entry(id.to_owned())
            .or_insert_with(|| Outputs { video: VideoOutput::new(gpu.clone()), audio: AudioOutput::default() })
            .clone()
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
            *self.pipeline.lock().expect("pipeline") = Some(Pipeline::start(
                &self.config.gpu,
                &self.shared,
                &setup.canvas,
                self.config.output.clone(),
                self.config.preview.clone(),
                self.connection.clone(),
                self.config.stats,
            ));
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
            plugin.create(source, context).await.map(NativeHandle).map_err(|error| error.0)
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
        })
    }
}

/// A plugin's handle, as the kernel drives it.
pub(crate) struct NativeHandle(Box<dyn SourceHandle>);

impl KernelHandle for NativeHandle {
    fn update(&mut self, source: Source) -> BoxFuture<'_, Result<Updated, String>> {
        Box::pin(async move { self.0.update(source).await.map_err(|error| error.0) })
    }

    fn event(&mut self, event: ShowEvent) -> BoxFuture<'_, ()> {
        self.0.event(&event);
        Box::pin(async {})
    }

    fn shown(&mut self, shown: bool) {
        self.0.shown(shown);
    }

    fn dispose(self) -> BoxFuture<'static, ()> {
        self.0.dispose()
    }
}
