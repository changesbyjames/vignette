//! Source plugins: how one source kind becomes an OBS input. Built-ins implement these traits, a
//! Rust project embedding the runtime registers its own, and process plugins
//! ([`crate::process_plugin`]) bridge plugins written in other languages.

use std::collections::HashSet;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::json::JsonObject;
use crate::stream::{Canvas, ShowEvent, Source};

/// A boxed, sendable future, so plugin traits stay object-safe.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What a plugin asks OBS to create for its source.
#[derive(Debug, Clone, PartialEq)]
pub struct ObsInput {
    /// An OBS input kind, e.g. `browser_source`; see [`PluginContext::input_kinds`].
    pub kind: String,
    /// The input's settings; the runtime converges them with `SetInputSettings`.
    pub settings: JsonObject,
    /// The input plays sound, so the runtime converges the source's audio channel on it. A source
    /// without a channel has its input muted.
    pub audio: bool,
}

/// Why a plugin failed; the source shows as `error` with this message.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
pub struct PluginError(pub String);

impl PluginError {
    /// A plugin error with a message.
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl From<String> for PluginError {
    fn from(message: String) -> Self {
        Self(message)
    }
}

impl From<&str> for PluginError {
    fn from(message: &str) -> Self {
        Self(message.to_owned())
    }
}

/// What [`ObsHandle::update`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Updated {
    /// The handle took the new source.
    Applied,
    /// The handle cannot take changes: the runtime creates a new one and disposes this one.
    Recreate,
}

/// One live source: the input it becomes, and the lifetime members the runtime calls.
pub trait ObsHandle: Send + Sync {
    /// The input its source becomes. Read when a revision is applied, after `update`.
    fn input(&self) -> ObsInput;

    /// The same source ID arrived with changed props or size. The default re-creates the handle,
    /// so a plugin that only maps props to an input needs nothing else.
    fn update(&mut self, _source: Source) -> BoxFuture<'_, Result<Updated, PluginError>> {
        Box::pin(async { Ok(Updated::Recreate) })
    }

    /// A show event addressed to this source, or to no source in particular.
    fn event(&mut self, _event: ShowEvent) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    /// The source is gone, or the runtime is shutting down.
    fn dispose(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
}

/// Renders one source kind in OBS. `create` runs when a source ID first appears, once OBS has been
/// observed; the source shows as `preparing` meanwhile.
pub trait ObsSourcePlugin: Send + Sync + 'static {
    /// The source kind it renders, e.g. `color`.
    fn kind(&self) -> &str;

    /// Runs once before the plugin's first `create`.
    fn load(&self) -> BoxFuture<'_, Result<(), PluginError>> {
        Box::pin(async { Ok(()) })
    }

    /// Creates the handle of a new source.
    fn create(&self, source: Source, context: PluginContext) -> BoxFuture<'_, Result<Box<dyn ObsHandle>, PluginError>>;

    /// Runs once when the runtime shuts down, after every handle was disposed.
    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

/// The runtime services a plugin context reaches; implemented by the runtime.
pub(crate) trait ContextHost: Send + Sync {
    fn input_kinds(&self) -> Arc<HashSet<String>>;
    fn resolve_asset(&self, name: &str) -> BoxFuture<'_, Result<PathBuf, PluginError>>;
    fn frame_url(&self, frame: &str, source_id: &str, build: Option<&str>) -> Result<String, PluginError>;
    fn source_file(&self, source_id: &str, extension: &str) -> BoxFuture<'_, Result<PathBuf, PluginError>>;
    fn request(
        &self,
        source_id: &str,
        request_type: &str,
        request_data: JsonObject,
    ) -> BoxFuture<'_, Result<JsonObject, PluginError>>;
    fn serve(&self) -> crate::stream::Serve;
    fn show(&self) -> Option<String>;
}

/// What a plugin receives with each `create`.
#[derive(Clone)]
pub struct PluginContext {
    pub(crate) canvas: Canvas,
    pub(crate) cancel: CancellationToken,
    pub(crate) host: Arc<dyn ContextHost>,
}

impl std::fmt::Debug for PluginContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginContext").field("canvas", &self.canvas).finish_non_exhaustive()
    }
}

impl PluginContext {
    /// The show's canvas.
    pub fn canvas(&self) -> &Canvas {
        &self.canvas
    }

    /// Cancelled when the runtime shuts down.
    pub fn cancel(&self) -> &CancellationToken {
        &self.cancel
    }

    /// Input kinds the connected OBS advertises.
    pub fn input_kinds(&self) -> Arc<HashSet<String>> {
        self.host.input_kinds()
    }

    /// The local file of a downloaded asset, by its name in the show.
    pub async fn resolve_asset(&self, name: &str) -> Result<PathBuf, PluginError> {
        self.host.resolve_asset(name).await
    }

    /// The page URL of a frame source: `serve.frames?frame=…&source=…&stream=…`, and `&v=<build>`
    /// when the source carries the frame bundle's build hash.
    pub fn frame_url(&self, frame: &str, source_id: &str, build: Option<&str>) -> Result<String, PluginError> {
        self.host.frame_url(frame, source_id, build)
    }

    /// Where the show is served, from its setup.
    pub fn serve(&self) -> crate::stream::Serve {
        self.host.serve()
    }

    /// The show this runtime manages, once known.
    pub fn show(&self) -> Option<String> {
        self.host.show()
    }

    /// A free local TCP port, for plugins that spawn processes OBS reads from.
    pub async fn port(&self) -> Result<u16, PluginError> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|error| PluginError::new(error.to_string()))?;
        listener.local_addr().map(|address| address.port()).map_err(|error| PluginError::new(error.to_string()))
    }

    /// A path for a file OBS loads for a source: the same on every run and never deleted, so the
    /// scene collection OBS saved still finds it. `extension` includes the dot.
    pub async fn source_file(&self, source_id: &str, extension: &str) -> Result<PathBuf, PluginError> {
        self.host.source_file(source_id, extension).await
    }

    /// Sends one obs-websocket request about a source's managed input, with its `inputName`
    /// filled in. Fails while OBS is disconnected.
    pub async fn request(
        &self,
        source_id: &str,
        request_type: &str,
        request_data: JsonObject,
    ) -> Result<JsonObject, PluginError> {
        self.host.request(source_id, request_type, request_data).await
    }
}

/// `serve.frames?frame=…&source=…&stream=…`, and `&v=<build>`, as `frameUrl` in
/// `target/plugins.ts` builds it.
pub fn frame_url(
    serve: &crate::stream::Serve,
    frame: &str,
    source_id: &str,
    build: Option<&str>,
) -> Result<String, String> {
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

/// Reads a source's props as a plugin's typed props.
pub fn props<T: serde::de::DeserializeOwned>(source: &Source) -> Result<T, PluginError> {
    serde_json::from_value(Value::Object(source.props.clone()))
        .map_err(|error| PluginError::new(format!("Source '{}' has invalid props: {error}", source.id)))
}
