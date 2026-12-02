//! An experimental native runtime for [Vignette](https://github.com/changesbyjames/vignette)
//! shows: what OBS does for a show, in one process. It follows a show's stream, renders each source
//! through its plugin, composites the active scene with wgpu, mixes its sound, and encodes and
//! publishes the result through FFmpeg, to RTSP or anything else FFmpeg writes.
//!
//! ```no_run
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! use vignette_native::{NativeRuntime, OutputOptions};
//!
//! let runtime = NativeRuntime::builder().output(OutputOptions::new("rtsp://127.0.0.1:8554/show")).build()?;
//! runtime.follow(vignette_target::stream::connect("http://localhost:4173/stream", Default::default())?);
//! # Ok(()) }
//! ```
//!
//! Nothing directs it but the stream. Source kinds are [`SourcePlugin`]s; the built-ins are
//! plugins too.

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
pub mod sources;
mod state;
mod stats;
mod video;
#[cfg(feature = "web")]
pub mod web;

use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::watch;
use vignette_target::TargetStatus;
use vignette_target::assets::AssetStore;
use vignette_target::kernel::{Kernel, KernelOptions};
use vignette_target::stream::MessageStream;

pub use audio::{AudioOutput, BLOCK_FRAMES, SAMPLE_RATE};
pub use gpu::{Gpu, GpuError};
pub use output::OutputOptions;
pub use plugin::{PluginError, SourceContext, SourceHandle, SourcePlugin, Updated};
pub use video::{CpuFrame, PixelFormat, VideoFrame, VideoOutput, YuvFrame, YuvMatrix};

use medium::{Config, NativeMedium};

/// Builds a [`NativeRuntime`].
#[derive(Default)]
pub struct NativeRuntimeBuilder {
    plugins: Vec<Arc<dyn SourcePlugin>>,
    builtins: bool,
    dir: Option<PathBuf>,
    output: Option<OutputOptions>,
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

    /// Publishes the program here. Without an output the runtime still composites (for the
    /// preview) but encodes nothing.
    pub fn output(mut self, output: OutputOptions) -> Self {
        self.output = Some(output);
        self
    }

    /// Shows the program in this preview window ([`preview::Preview::new`]).
    pub fn preview(mut self, preview: preview::PreviewSink) -> Self {
        self.preview = Some(preview);
        self
    }

    /// Writes the pipeline's statistics (frame rate, late and dropped frames, drawing, readback and
    /// encoding times) to stderr as a JSON line every `interval`.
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
        let assets = Arc::new(AssetStore::new(dir.join("assets")));
        let medium = NativeMedium::new(Config {
            plugins,
            gpu,
            dir,
            assets: Arc::clone(&assets),
            output: self.output,
            preview: self.preview,
            stats: self.stats,
            #[cfg(feature = "web")]
            web: self.web,
        });
        let kernel = Kernel::start(Arc::new(medium), KernelOptions { assets, fetch: None, kinds: None });
        Ok(NativeRuntime { kernel, following: std::sync::Mutex::new(None) })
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

/// The running runtime.
pub struct NativeRuntime {
    kernel: Kernel<NativeMedium>,
    following: std::sync::Mutex<Option<u64>>,
}

impl NativeRuntime {
    /// A builder with the built-in plugins.
    pub fn builder() -> NativeRuntimeBuilder {
        NativeRuntimeBuilder { builtins: true, ..Default::default() }
    }

    /// Follows `stream`, in place of any stream followed before.
    pub fn follow(&self, stream: MessageStream) {
        let id = self.kernel.follow(stream);
        if let Some(previous) = self.following.lock().expect("following").replace(id) {
            self.kernel.unfollow(previous);
        }
    }

    /// The runtime's status, as it changes.
    pub fn watch_status(&self) -> watch::Receiver<TargetStatus> {
        self.kernel.status()
    }

    /// Disposes every source, then finishes the output.
    pub async fn shutdown(self) {
        self.kernel.dispose().await;
    }
}
