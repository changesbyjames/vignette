//! The plugin interface: a [`SourcePlugin`] renders one source kind, as a [`SourceHandle`] per
//! source that presents pictures to its [`VideoOutput`] and pushes sound to its [`AudioOutput`].

use std::path::{Path, PathBuf};
use std::sync::Arc;

use vignette_target::BoxFuture;
use vignette_target::assets::AssetStore;
use vignette_target::stream::{Canvas, Serve, ShowEvent, Source};

use crate::audio::AudioOutput;
use crate::gpu::Gpu;
use crate::video::VideoOutput;

/// Why a plugin could not create or update a source: reported in the status's `sourceErrors`.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
pub struct PluginError(pub String);

impl PluginError {
    /// An error with this message.
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

/// What a handle did with new props: the kernel's ([`vignette_target::kernel::Updated`]).
pub use vignette_target::kernel::Updated;

/// Renders one source kind.
pub trait SourcePlugin: Send + Sync {
    /// The source kind, as in snapshots (`color`, `video`, …).
    fn kind(&self) -> &str;

    /// Creates the handle for one source. Resolving means the source is ready to be shown; its
    /// pictures and sound may follow later.
    fn create(
        &self,
        source: Source,
        context: SourceContext,
    ) -> BoxFuture<'_, Result<Box<dyn SourceHandle>, PluginError>>;

    /// Runs once when the runtime shuts down, after every handle was disposed.
    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

/// When a source counts as ready inside a `<Pending>` boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    /// As soon as its handle exists: a source with no picture.
    Live,
    /// Once its first frame reaches the compositor.
    Drawn,
}

/// One source, rendered.
pub trait SourceHandle: Send {
    /// Takes changed props or size. The default re-creates the handle.
    fn update(&mut self, _source: Source) -> BoxFuture<'_, Result<Updated, PluginError>> {
        Box::pin(async { Ok(Updated::Recreate) })
    }

    /// A one-shot show event aimed at this source (or at every source), such as `media:restart`.
    fn event(&mut self, _event: &ShowEvent) {}

    /// Whether the source is now shown: placed by a visible item, or listed as audible, in the
    /// active scene. Called after creation and on every change.
    fn shown(&mut self, _shown: bool) {}

    /// When the source is ready inside a `<Pending>`: [`Readiness::Live`] by default, for a
    /// source with no picture; a source that presents frames says [`Readiness::Drawn`].
    fn readiness(&self) -> Readiness {
        Readiness::Live
    }

    /// Releases the handle's resources.
    fn dispose(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
}

/// What a show's setup gives every source.
#[derive(Debug)]
pub(crate) struct Host {
    pub(crate) show: String,
    pub(crate) canvas: Canvas,
    pub(crate) serve: Serve,
    pub(crate) dir: PathBuf,
    pub(crate) assets: Arc<AssetStore>,
    pub(crate) gpu: Gpu,
    #[cfg(feature = "web")]
    pub(crate) web: Option<crate::web::WebHost>,
}

/// A source's view of the runtime, given to its plugin's `create`. Cloning is cheap; handles keep
/// one.
#[derive(Debug, Clone)]
pub struct SourceContext {
    pub(crate) id: String,
    pub(crate) video: VideoOutput,
    pub(crate) audio: AudioOutput,
    pub(crate) host: Arc<Host>,
}

impl SourceContext {
    /// The source's ID.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The show's canvas.
    pub fn canvas(&self) -> &Canvas {
        &self.host.canvas
    }

    /// The show's ID.
    pub fn show(&self) -> &str {
        &self.host.show
    }

    /// Where the source's pictures go.
    pub fn video(&self) -> &VideoOutput {
        &self.video
    }

    /// Where the source's sound goes.
    pub fn audio(&self) -> &AudioOutput {
        &self.audio
    }

    /// The runtime's GPU device, for plugins that present textures.
    pub fn gpu(&self) -> &Gpu {
        &self.host.gpu
    }

    /// Where the show is served.
    pub fn serve(&self) -> &Serve {
        &self.host.serve
    }

    /// The file of one of the show's assets, by name, downloaded before any source is created.
    pub fn resolve_asset(&self, name: &str) -> Result<PathBuf, PluginError> {
        self.host.assets.resolve(name).map_err(PluginError)
    }

    /// The page URL of a frame source.
    pub fn frame_url(&self, frame: &str, build: Option<&str>) -> Result<String, PluginError> {
        vignette_target::serve::frame_url(&self.host.serve, frame, &self.id, build).map_err(PluginError)
    }

    /// A stable path for a file the source writes, such as a page; `extension` includes the dot.
    pub fn source_file(&self, extension: &str) -> PathBuf {
        self.host.dir.join("sources").join(sanitize(&self.host.show)).join(format!("{}{extension}", sanitize(&self.id)))
    }

    /// Chromium, when the runtime runs it.
    #[cfg(feature = "web")]
    pub fn web(&self) -> Option<&crate::web::WebHost> {
        self.host.web.as_ref()
    }

    /// The runtime's working directory.
    pub fn dir(&self) -> &Path {
        &self.host.dir
    }
}

fn sanitize(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect()
}

/// A source's props, deserialized.
pub fn props<T: serde::de::DeserializeOwned>(source: &Source) -> Result<T, PluginError> {
    serde_json::from_value(serde_json::Value::Object(source.props.clone()))
        .map_err(|error| PluginError::new(format!("invalid {} props: {error}", source.kind.as_str())))
}
