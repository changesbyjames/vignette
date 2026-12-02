//! Source plugins for the native runtime, as separate processes: the plugin's side. A plugin
//! renders a source kind by naming a [`NativeInput`] for each source, which the runtime renders:
//! one of its built-in source kinds with props, or a stream or file it plays. Its executable's
//! `main` runs [`serve`]; the runtime starts it with `--source <executable>`.
//!
//! The protocol is the OBS runtime's process plugin protocol (`vignette_obs::process_plugin`),
//! newline-delimited JSON-RPC 2.0 on stdio, with native inputs in place of OBS inputs:
//!
//! - `initialize { target: "native" }` → `{ kinds }`;
//! - `load { kind }`; `create { kind, handle, source, context: { canvas, serve, show } }` →
//!   `{ input: { kind, props } }`; `update { handle, source }` → `{ input }` or
//!   `{ recreate: true }`; `event { handle, event }`; `dispose { handle }`;
//! - and, from the plugin, `resolveAsset { handle, name }` → the asset's local path.
//!
//! Runtimes set `VIGNETTE_PLUGIN_TARGET` (`obs` or `native`) in a plugin's environment, so one
//! executable can serve both ([`target`]).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use vignette_target::BoxFuture;
use vignette_target::kernel::Updated;
use vignette_target::rpc::{Rpc, read_lines};
use vignette_target::stream::{Canvas, Serve, ShowEvent, Source};

/// The runtime that started this process, from `VIGNETTE_PLUGIN_TARGET`: `obs` or `native`.
pub fn target() -> Option<String> {
    std::env::var("VIGNETTE_PLUGIN_TARGET").ok().filter(|target| !target.is_empty())
}

/// What the runtime renders a plugin's source as.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NativeInput {
    /// A built-in source kind (`color`, `image`, `video`, `audio`, `browser`, `frame`, `text`),
    /// `live` or `file`.
    pub kind: String,
    /// Its props: as the built-in kind's in a show; for `live`, `{ url, video }`; for `file`,
    /// `{ path, loop, video }`.
    #[serde(default)]
    pub props: Map<String, Value>,
}

impl NativeInput {
    /// A built-in source kind with its props, as a show would place it.
    pub fn builtin(kind: impl Into<String>, props: Value) -> Self {
        Self { kind: kind.into(), props: props.as_object().cloned().unwrap_or_default() }
    }

    /// A stream FFmpeg reads, such as `rtmp://…` or `srt://…`, played live: opened again whenever
    /// it ends or fails. `video: false` plays only its sound.
    pub fn live(url: impl Into<String>, video: bool) -> Self {
        Self::builtin("live", json!({ "url": url.into(), "video": video }))
    }

    /// A local media file, played once or looping. `video: false` plays only its sound.
    pub fn file(path: impl Into<PathBuf>, looping: bool, video: bool) -> Self {
        Self::builtin("file", json!({ "path": path.into(), "loop": looping, "video": video }))
    }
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

/// One live source: the input it is rendered as, and the lifetime members the runtime calls.
pub trait NativeHandle: Send + Sync {
    /// The input its source is rendered as. Read after `create` and after each `update`.
    fn input(&self) -> NativeInput;

    /// The same source ID arrived with changed props or size. The default re-creates the handle.
    fn update(&mut self, _source: Source) -> BoxFuture<'_, Result<Updated, PluginError>> {
        Box::pin(async { Ok(Updated::Recreate) })
    }

    /// A show event addressed to this source, or to every source. The runtime also passes it to
    /// the input (a `file` input restarts on `media:restart`).
    fn event(&mut self, _event: ShowEvent) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    /// The source is gone, or the runtime is shutting down.
    fn dispose(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
}

/// Renders one source kind in the native runtime.
pub trait NativeSourcePlugin: Send + Sync + 'static {
    /// The source kind it renders.
    fn kind(&self) -> &str;

    /// Runs once before the plugin's first `create`.
    fn load(&self) -> BoxFuture<'_, Result<(), PluginError>> {
        Box::pin(async { Ok(()) })
    }

    /// Creates the handle of a new source.
    fn create(
        &self,
        source: Source,
        context: PluginContext,
    ) -> BoxFuture<'_, Result<Box<dyn NativeHandle>, PluginError>>;
}

/// What a plugin receives with each `create`.
#[derive(Clone)]
pub struct PluginContext {
    canvas: Canvas,
    serve: Serve,
    show: Option<String>,
    cancel: CancellationToken,
    rpc: Arc<Rpc>,
    handle: String,
}

impl std::fmt::Debug for PluginContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginContext").field("canvas", &self.canvas).field("show", &self.show).finish_non_exhaustive()
    }
}

impl PluginContext {
    /// The show's canvas.
    pub fn canvas(&self) -> &Canvas {
        &self.canvas
    }

    /// Where the show is served, from its setup.
    pub fn serve(&self) -> &Serve {
        &self.serve
    }

    /// The show's ID.
    pub fn show(&self) -> Option<&str> {
        self.show.as_deref()
    }

    /// Cancelled when the runtime shuts down.
    pub fn cancel(&self) -> &CancellationToken {
        &self.cancel
    }

    /// The local file of one of the show's assets, by its name in the show.
    pub async fn resolve_asset(&self, name: &str) -> Result<PathBuf, PluginError> {
        let value = self.rpc.call("resolveAsset", json!({ "handle": self.handle, "name": name })).await?;
        value.as_str().map(PathBuf::from).ok_or_else(|| PluginError::new("'resolveAsset' returned no path."))
    }

    /// The page URL of a frame source.
    pub fn frame_url(&self, frame: &str, source_id: &str, build: Option<&str>) -> Result<String, PluginError> {
        vignette_target::serve::frame_url(&self.serve, frame, source_id, build).map_err(PluginError)
    }
}

/// What `create` tells the plugin about the runtime.
#[derive(Deserialize)]
struct RemoteContext {
    canvas: Canvas,
    #[serde(default)]
    serve: Serve,
    show: Option<String>,
}

type HandleSlot = Arc<Mutex<Option<Box<dyn NativeHandle>>>>;

struct Server {
    rpc: Arc<Rpc>,
    plugins: HashMap<String, Arc<dyn NativeSourcePlugin>>,
    handles: std::sync::Mutex<HashMap<String, HandleSlot>>,
    cancel: CancellationToken,
}

impl Server {
    fn slot(&self, handle: &str) -> Result<HandleSlot, String> {
        self.handles.lock().expect("handles").get(handle).cloned().ok_or_else(|| format!("No handle '{handle}'."))
    }

    fn plugin(&self, kind: &str) -> Result<Arc<dyn NativeSourcePlugin>, String> {
        self.plugins.get(kind).cloned().ok_or_else(|| format!("No plugin for kind \"{kind}\"."))
    }

    async fn receive(self: Arc<Self>, message: Value) {
        let Some(id) = message.get("id").filter(|id| !id.is_null()).cloned() else { return };
        let method = message["method"].as_str().unwrap_or_default().to_owned();
        let result = self.answer(&method, message["params"].clone()).await;
        self.rpc.respond(id, result).await;
    }

    async fn answer(&self, method: &str, params: Value) -> Result<Value, String> {
        let handle = params["handle"].as_str().unwrap_or_default().to_owned();
        match method {
            "initialize" => Ok(json!({ "kinds": self.plugins.keys().collect::<Vec<_>>() })),
            "load" => {
                let plugin = self.plugin(params["kind"].as_str().unwrap_or_default())?;
                plugin.load().await.map(|()| Value::Null).map_err(|error| error.to_string())
            }
            "create" => self.create(handle, params).await,
            "update" => {
                let source: Source =
                    serde_json::from_value(params["source"].clone()).map_err(|error| error.to_string())?;
                let slot = self.slot(&handle)?;
                let mut guard = slot.lock().await;
                let live = guard.as_mut().ok_or_else(|| format!("No handle '{handle}'."))?;
                match live.update(source).await.map_err(|error| error.to_string())? {
                    Updated::Recreate => Ok(json!({ "recreate": true })),
                    Updated::Applied => Ok(json!({ "input": live.input() })),
                }
            }
            "event" => {
                let event: ShowEvent =
                    serde_json::from_value(params["event"].clone()).map_err(|error| error.to_string())?;
                let slot = self.slot(&handle)?;
                if let Some(live) = slot.lock().await.as_mut() {
                    live.event(event).await;
                }
                Ok(Value::Null)
            }
            "dispose" => {
                let slot = self.handles.lock().expect("handles").remove(&handle);
                if let Some(slot) = slot
                    && let Some(live) = slot.lock().await.take()
                {
                    live.dispose().await;
                }
                Ok(Value::Null)
            }
            other => Err(format!("Unknown method '{other}'.")),
        }
    }

    async fn create(&self, handle: String, params: Value) -> Result<Value, String> {
        let plugin = self.plugin(params["kind"].as_str().unwrap_or_default())?;
        let source: Source = serde_json::from_value(params["source"].clone()).map_err(|error| error.to_string())?;
        let remote: RemoteContext =
            serde_json::from_value(params["context"].clone()).map_err(|error| error.to_string())?;
        let context = PluginContext {
            canvas: remote.canvas,
            serve: remote.serve,
            show: remote.show,
            cancel: self.cancel.child_token(),
            rpc: Arc::clone(&self.rpc),
            handle: handle.clone(),
        };
        let live = plugin.create(source, context).await.map_err(|error| error.to_string())?;
        let input = live.input();
        self.handles.lock().expect("handles").insert(handle, Arc::new(Mutex::new(Some(live))));
        Ok(json!({ "input": input }))
    }

    async fn dispose_all(&self) {
        self.cancel.cancel();
        let slots: Vec<HandleSlot> = self.handles.lock().expect("handles").drain().map(|(_, slot)| slot).collect();
        for slot in slots {
            if let Some(live) = slot.lock().await.take() {
                live.dispose().await;
            }
        }
    }
}

/// Runs a plugin process for the native runtime: serves `plugins` on stdin and stdout until the
/// runtime closes stdin, then disposes every handle. Call it from the executable's `main`, inside
/// a Tokio runtime. Log to stderr only; stdout carries the protocol.
pub async fn serve(plugins: Vec<Arc<dyn NativeSourcePlugin>>) {
    let rpc = Arc::new(Rpc::new(Box::new(tokio::io::stdout()), "runtime".into()));
    let server = Arc::new(Server {
        rpc: Arc::clone(&rpc),
        plugins: plugins.into_iter().map(|plugin| (plugin.kind().to_owned(), plugin)).collect(),
        handles: std::sync::Mutex::new(HashMap::new()),
        cancel: CancellationToken::new(),
    });
    let handler = Arc::clone(&server);
    read_lines(Arc::clone(&rpc), tokio::io::stdin(), move |message| {
        let server = Arc::clone(&handler);
        async move {
            tokio::spawn(server.receive(message));
        }
    })
    .await;
    rpc.fail_pending("The runtime closed the connection.").await;
    server.dispose_all().await;
}
