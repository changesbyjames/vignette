//! An experimental native runtime for [Vignette](https://github.com/changesbyjames/vignette)
//! shows: what OBS does for a show, in one process. It follows a show's stream, renders each source
//! through its plugin, composites the active scene with wgpu, mixes its sound, and encodes and
//! publishes the result through FFmpeg, to RTSP or anything else FFmpeg writes.
//!
//! ```no_run
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! use vignette_native::{NativeRuntime, OutputConfig, OutputKind, ProgramConfig};
//!
//! let program = ProgramConfig {
//!     encoding: None,
//!     outputs: vec![OutputConfig { id: "show".into(), kind: OutputKind::Stream { url: "rtsp://127.0.0.1:8554/show".into() } }],
//! };
//! let runtime = NativeRuntime::builder().program(program).build()?;
//! runtime.follow(vignette_target::stream::connect("http://localhost:4173/stream", Default::default())?);
//! # Ok(()) }
//! ```
//!
//! Nothing directs it but the stream. Source kinds are [`SourcePlugin`]s; the built-ins are
//! plugins too.
//!
//! It can also stack several shows into one program ([`NativeRuntime::set_layers`]): each layer
//! follows its own stream with its own sources, and the program draws every layer's active scene
//! over the last, in the bottom layer's canvas, with each show's mix its own bus.

mod audio;
pub mod cli;
mod compositor;
mod gpu;
pub mod media;
mod medium;
mod output;
mod pipeline;
pub mod plugin;
pub mod preview;
pub mod process_plugin;
pub mod sources;
mod state;
mod stats;
mod video;
#[cfg(feature = "web")]
pub mod web;

use std::path::PathBuf;
use std::sync::Arc;

use indexmap::IndexMap;
use tokio::sync::watch;
use vignette_target::TargetStatus;
use vignette_target::kernel::{Kernel, KernelOptions};
use vignette_target::stream::MessageStream;

pub use audio::{AudioOutput, BLOCK_FRAMES, SAMPLE_RATE};
pub use gpu::{Gpu, GpuError};
pub use plugin::{PluginError, Readiness, SourceContext, SourceHandle, SourcePlugin, Updated};
pub use video::{CpuFrame, PixelFormat, VideoFrame, VideoOutput, YuvFrame, YuvMatrix};
pub use vignette_native_process::protocol::{
    Encoding, FrameInfo, OutputConfig, OutputKind, OutputState, OutputStats, ProgramConfig, SourceStats, StatsReport,
};

use medium::{Config, NativeMedium, Program};

/// Builds a [`NativeRuntime`].
#[derive(Default)]
pub struct NativeRuntimeBuilder {
    plugins: Vec<Arc<dyn SourcePlugin>>,
    builtins: bool,
    dir: Option<PathBuf>,
    program: ProgramConfig,
    gpu: Option<Gpu>,
    preview: Option<preview::PreviewSink>,
    stats: Option<std::time::Duration>,
    #[cfg(feature = "web")]
    web: Option<web::WebHost>,
}

impl NativeRuntimeBuilder {
    /// Registers a plugin; a later plugin for the same kind wins, so plugins can replace built-ins.
    pub fn plugin(mut self, plugin: impl SourcePlugin + 'static) -> Self {
        self.plugins.push(Arc::new(plugin));
        self
    }

    /// Registers a shared plugin.
    pub fn plugin_arc(mut self, plugin: Arc<dyn SourcePlugin>) -> Self {
        self.plugins.push(plugin);
        self
    }

    /// Leaves out the built-in plugins.
    pub fn without_builtins(mut self) -> Self {
        self.builtins = false;
        self
    }

    /// Where to keep downloaded assets and the files sources write (default: `vignette/native` in
    /// the user's cache directory).
    pub fn dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.dir = Some(dir.into());
        self
    }

    /// How to encode the program and where it goes, until [`NativeRuntime::configure`] says
    /// otherwise. Without outputs the runtime still composites (for the preview) but encodes
    /// nothing.
    pub fn program(mut self, program: ProgramConfig) -> Self {
        self.program = program;
        self
    }

    /// Shows the program in this preview window ([`preview::Preview::new`]).
    pub fn preview(mut self, preview: preview::PreviewSink) -> Self {
        self.preview = Some(preview);
        self
    }

    /// Reports statistics ([`NativeRuntime::watch_stats`]) every `interval`.
    pub fn stats(mut self, interval: std::time::Duration) -> Self {
        self.stats = Some(interval);
        self
    }

    /// Renders with this device instead of opening the default one.
    pub fn gpu(mut self, gpu: Gpu) -> Self {
        self.gpu = Some(gpu);
        self
    }

    /// Renders `browser`, `frame` and `text` sources with this Chromium ([`web::start`]).
    #[cfg(feature = "web")]
    pub fn web(mut self, web: web::WebHost) -> Self {
        self.web = Some(web);
        self
    }

    /// Starts the runtime's engine on the current Tokio runtime. It does nothing until it
    /// [follows](NativeRuntime::follow) a stream.
    pub fn build(self) -> Result<NativeRuntime, GpuError> {
        let gpu = match self.gpu {
            Some(gpu) => gpu,
            None => Gpu::new()?,
        };
        let mut plugins = if self.builtins { sources::builtins() } else { Vec::new() };
        plugins.extend(self.plugins);
        let dir = self.dir.unwrap_or_else(default_dir);
        let program = Program::new(Config {
            plugins,
            gpu,
            dir,
            program: self.program,
            preview: self.preview,
            stats: self.stats,
            #[cfg(feature = "web")]
            web: self.web,
        });
        let runtime = NativeRuntime {
            program,
            layers: std::sync::Mutex::new(IndexMap::new()),
            order: watch::Sender::new(Vec::new()),
        };
        runtime.set_layers(vec![String::new()]);
        Ok(runtime)
    }
}

/// Where the runtime keeps files by default: `vignette/native` in the user's cache directory:
/// `%LOCALAPPDATA%` on Windows; elsewhere `$XDG_CACHE_HOME`, else `~/Library/Caches` on macOS and
/// `~/.cache` on Linux.
pub fn default_dir() -> PathBuf {
    let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from);
    let cache =
        if cfg!(target_os = "windows") {
            var("LOCALAPPDATA")
        } else {
            var("XDG_CACHE_HOME").or_else(|| {
                var("HOME").map(|home| {
                    if cfg!(target_os = "macos") { home.join("Library/Caches") } else { home.join(".cache") }
                })
            })
        };
    cache.unwrap_or_else(std::env::temp_dir).join("vignette").join("native")
}

/// One layer of the program, as [`NativeRuntime::watch_layers`] reports it.
#[derive(Debug, Clone)]
pub struct LayerWatch {
    /// The layer's ID; `""` for the plain layer.
    pub id: String,
    /// Its status, as it changes.
    pub status: watch::Receiver<TargetStatus>,
}

/// One layer: a show's kernel, and the stream it follows.
struct Layer {
    medium: Arc<NativeMedium>,
    kernel: Arc<Kernel<NativeMedium>>,
    following: Option<u64>,
}

/// The running runtime.
pub struct NativeRuntime {
    program: Arc<Program>,
    layers: std::sync::Mutex<IndexMap<String, Layer>>,
    order: watch::Sender<Vec<LayerWatch>>,
}

impl NativeRuntime {
    /// A builder with the built-in plugins.
    pub fn builder() -> NativeRuntimeBuilder {
        NativeRuntimeBuilder { builtins: true, ..Default::default() }
    }

    /// Follows `stream` in the plain layer, `""`, the one a runtime starts with, in place of any
    /// stream it followed before.
    pub fn follow(&self, stream: MessageStream) {
        self.follow_layer("", stream);
    }

    /// Follows `stream` in layer `id`, in place of any stream it followed before; false when there
    /// is no such layer.
    pub fn follow_layer(&self, id: &str, stream: MessageStream) -> bool {
        let mut layers = self.layers.lock().expect("layers");
        let Some(layer) = layers.get_mut(id) else { return false };
        let following = layer.kernel.follow(stream);
        if let Some(previous) = layer.following.replace(following) {
            layer.kernel.unfollow(previous);
        }
        true
    }

    /// Stacks these layers, bottom first, each a show of its own: a new ID starts a layer, which
    /// renders nothing until it follows a stream ([`Self::follow_layer`]); a missing one stops,
    /// disposing its sources. The program is drawn in the bottom layer's canvas; a layer of
    /// another shape is fitted inside, centred. A runtime starts with one layer, `""`.
    pub fn set_layers(&self, ids: Vec<String>) {
        let mut unique = Vec::new();
        for id in ids {
            if !unique.contains(&id) {
                unique.push(id);
            }
        }
        let mut layers = self.layers.lock().expect("layers");
        let mut next = IndexMap::new();
        for id in &unique {
            let layer = layers.shift_remove(id).unwrap_or_else(|| {
                let medium = Arc::new(self.program.layer(id));
                let assets = Program::assets_of(&medium);
                let kernel = Kernel::start(Arc::clone(&medium), KernelOptions { assets, fetch: None, kinds: None });
                Layer { medium, kernel: Arc::new(kernel), following: None }
            });
            next.insert(id.clone(), layer);
        }
        // What is left is dropped: each disposes its sources, then leaves the program.
        for (_, gone) in layers.drain(..) {
            self.program.detach(&gone.medium);
            tokio::spawn(async move { gone.kernel.dispose().await });
        }
        let watches =
            next.iter().map(|(id, layer)| LayerWatch { id: id.clone(), status: layer.kernel.status() }).collect();
        *layers = next;
        drop(layers);
        self.program.set_order(unique);
        self.order.send_replace(watches);
    }

    /// The layers, bottom first, with their statuses, as they change. It closes once the runtime
    /// is shut down.
    pub fn watch_layers(&self) -> watch::Receiver<Vec<LayerWatch>> {
        self.order.subscribe()
    }

    /// The plain layer's status, as it changes ([`Self::watch_layer_status`] of `""`).
    pub fn watch_status(&self) -> watch::Receiver<TargetStatus> {
        self.watch_layer_status("").unwrap_or_else(|| watch::channel(TargetStatus::default()).1)
    }

    /// Layer `id`'s status, as it changes; none when there is no such layer.
    pub fn watch_layer_status(&self, id: &str) -> Option<watch::Receiver<TargetStatus>> {
        self.layers.lock().expect("layers").get(id).map(|layer| layer.kernel.status())
    }

    /// Encodes and publishes as `program` says from now on: outputs no longer named finish, new
    /// ones open, unchanged ones carry on. Another encoding restarts the encoder, and every output
    /// with it. The sources are untouched either way.
    pub fn configure(&self, program: ProgramConfig) {
        self.program.configure(program);
    }

    /// Every output's state, by ID in the configuration's order, as it changes.
    pub fn watch_outputs(&self) -> watch::Receiver<indexmap::IndexMap<String, OutputState>> {
        self.program.watch_outputs()
    }

    /// The latest statistics, replaced every interval while one is set ([`Self::report_every`],
    /// [`NativeRuntimeBuilder::stats`]).
    pub fn watch_stats(&self) -> watch::Receiver<Option<StatsReport>> {
        self.program.watch_stats()
    }

    /// Reports statistics every `interval`; none stops reporting.
    pub fn report_every(&self, interval: Option<std::time::Duration>) {
        self.program.report_every(interval);
    }

    /// The source kinds it renders.
    pub fn kinds(&self) -> Vec<String> {
        self.program.kinds()
    }

    /// The GPU it renders with.
    pub fn gpu(&self) -> &Gpu {
        self.program.gpu()
    }

    /// Disposes every layer's sources, then finishes the outputs.
    pub async fn shutdown(self) {
        self.program.close();
        let layers: Vec<Layer> = self.layers.lock().expect("layers").drain(..).map(|(_, layer)| layer).collect();
        futures_util::future::join_all(layers.iter().map(|layer| layer.kernel.dispose())).await;
        self.program.shutdown().await;
    }
}
