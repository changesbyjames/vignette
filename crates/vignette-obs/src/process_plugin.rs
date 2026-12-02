//! Source plugins as separate processes, speaking newline-delimited JSON-RPC 2.0 on stdio. A
//! plugin is its own executable, so it ships and runs on its own, with no ABI shared with the
//! runtime: [`ProcessPlugin::spawn`] is the runtime's side, [`serve`] the plugin's (a plugin's
//! `main` is `serve(vec![Arc::new(MyPlugin)])`).
//!
//! # Protocol
//!
//! Requests the runtime sends:
//!
//! - `initialize {}` → `{ kinds: string[] }`: the source kinds the process renders.
//! - `load { kind }` → `null`: once before a kind's first create.
//! - `create { kind, handle, source, context: { canvas, inputKinds, serve, show } }` →
//!   `{ input: { kind, settings, audio } }`. `handle` is the runtime's name for the new handle.
//! - `update { handle, source }` → `{ input }`, or `{ recreate: true }` for a handle without update.
//! - `event { handle, event }` → `null`.
//! - `dispose { handle }` → `null`.
//!
//! Requests the process may send, each naming the `handle` whose context it uses:
//!
//! - `resolveAsset { handle, name }` → the asset's local path.
//! - `sourceFile { handle, sourceId, extension }` → a path for a file OBS loads.
//! - `request { handle, sourceId, requestType, requestData }` → the obs-websocket response data.
//!
//! And one notification: `input { handle, input }`, when a handle's input changes on its own.
//! The runtime closes the process's stdin when it shuts down; the process then disposes its
//! handles and exits.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, oneshot};
use tokio_util::sync::CancellationToken;

use crate::json::JsonObject;
use crate::plugin::{
    BoxFuture, ContextHost, ObsHandle, ObsInput, ObsSourcePlugin, PluginContext, PluginError, Updated, frame_url,
};
use crate::stream::{Canvas, Serve, ShowEvent, Source};

type Pending = HashMap<u64, oneshot::Sender<Result<Value, String>>>;
type Writer = Box<dyn AsyncWrite + Send + Unpin>;

/// One side of a JSON-RPC conversation over a line stream.
struct Rpc {
    writer: Mutex<Writer>,
    pending: Mutex<Pending>,
    next_id: AtomicU64,
    /// Set once the other side is gone: calls fail at once instead of waiting for no answer.
    closed: AtomicBool,
    name: String,
}

impl Rpc {
    fn new(writer: Writer, name: String) -> Self {
        Self {
            writer: Mutex::new(writer),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            closed: AtomicBool::new(false),
            name,
        }
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, PluginError> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(PluginError::new(format!("'{}' is gone.", self.name)));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        self.pending.lock().await.insert(id, sender);
        self.write(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })).await?;
        receiver
            .await
            .map_err(|_| PluginError::new(format!("The plugin process '{}' exited.", self.name)))?
            .map_err(PluginError::new)
    }

    async fn respond(&self, id: Value, result: Result<Value, String>) {
        let message = match result {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(message) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32000, "message": message } }),
        };
        let _ = self.write(&message).await;
    }

    async fn write(&self, message: &Value) -> Result<(), PluginError> {
        let mut line = message.to_string();
        line.push('\n');
        let mut writer = self.writer.lock().await;
        writer.write_all(line.as_bytes()).await.map_err(|error| PluginError::new(error.to_string()))?;
        writer.flush().await.map_err(|error| PluginError::new(error.to_string()))
    }

    /// Settles the pending call a response answers.
    async fn settle(&self, message: &Value) {
        let Some(id) = message["id"].as_u64() else { return };
        let Some(waiter) = self.pending.lock().await.remove(&id) else { return };
        let outcome = match message.get("error") {
            Some(error) if !error.is_null() => {
                Err(error["message"].as_str().unwrap_or("The plugin process failed.").to_owned())
            }
            _ => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
        };
        let _ = waiter.send(outcome);
    }

    /// Closes the stream to the other side, which tells a plugin process to shut down.
    async fn close(&self) {
        let _ = self.writer.lock().await.shutdown().await;
    }

    async fn fail_pending(&self, reason: &str) {
        self.closed.store(true, Ordering::Relaxed);
        for (_, waiter) in self.pending.lock().await.drain() {
            let _ = waiter.send(Err(reason.to_owned()));
        }
    }
}

/// Reads JSON-RPC lines until the stream ends: responses settle calls, the rest go to `handle`.
async fn read_lines<R, F, Fut>(rpc: Arc<Rpc>, reader: R, handle: F)
where
    R: tokio::io::AsyncRead + Unpin,
    F: Fn(Value) -> Fut,
    Fut: Future<Output = ()>,
{
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            tracing::warn!(peer = %rpc.name, %line, "a line that is not JSON-RPC");
            continue;
        };
        if message.get("method").is_some() {
            handle(message).await;
        } else {
            rpc.settle(&message).await;
        }
    }
}

#[derive(Deserialize)]
struct InputMessage {
    kind: String,
    settings: JsonObject,
    #[serde(default)]
    audio: bool,
}

fn parse_input(value: &Value) -> Result<ObsInput, PluginError> {
    let input: InputMessage = serde_json::from_value(value.clone())
        .map_err(|error| PluginError::new(format!("The plugin returned an invalid input: {error}")))?;
    Ok(ObsInput { kind: input.kind, settings: input.settings, audio: input.audio })
}

fn input_json(input: &ObsInput) -> Value {
    json!({ "kind": input.kind, "settings": input.settings, "audio": input.audio })
}

// ---- The runtime's side -------------------------------------------------------------------------

/// The runtime's view of one plugin process.
struct Connection {
    rpc: Arc<Rpc>,
    contexts: std::sync::Mutex<HashMap<String, PluginContext>>,
    inputs: std::sync::Mutex<HashMap<String, ObsInput>>,
    child: Mutex<Child>,
}

impl Connection {
    fn context(&self, handle: &str) -> Option<PluginContext> {
        self.contexts.lock().expect("contexts").get(handle).cloned()
    }

    /// Answers one request from the plugin process, or records an `input` notification.
    async fn receive(self: Arc<Self>, message: Value) {
        let method = message["method"].as_str().unwrap_or_default().to_owned();
        let params = message["params"].clone();
        let handle = params["handle"].as_str().unwrap_or_default().to_owned();
        if message.get("id").is_none_or(Value::is_null) {
            if method == "input"
                && let Ok(input) = parse_input(&params["input"])
            {
                self.inputs.lock().expect("inputs").insert(handle, input);
            }
            return;
        }
        let id = message["id"].clone();
        let result = match self.context(&handle) {
            None => Err(format!("No handle '{handle}'.")),
            Some(context) => answer(&context, &method, &params).await,
        };
        self.rpc.respond(id, result).await;
    }
}

async fn answer(context: &PluginContext, method: &str, params: &Value) -> Result<Value, String> {
    let text = |key: &str| params[key].as_str().unwrap_or_default().to_owned();
    match method {
        "resolveAsset" => context
            .resolve_asset(&text("name"))
            .await
            .map(|path| Value::String(path.to_string_lossy().into_owned()))
            .map_err(|error| error.to_string()),
        "sourceFile" => context
            .source_file(&text("sourceId"), &text("extension"))
            .await
            .map(|path| Value::String(path.to_string_lossy().into_owned()))
            .map_err(|error| error.to_string()),
        "request" => {
            let data = params["requestData"].as_object().cloned().unwrap_or_default();
            context
                .request(&text("sourceId"), &text("requestType"), data)
                .await
                .map(Value::Object)
                .map_err(|error| error.to_string())
        }
        other => Err(format!("Unknown method '{other}'.")),
    }
}

/// One source kind a plugin process renders.
pub struct ProcessPlugin {
    kind: String,
    connection: Arc<Connection>,
}

impl std::fmt::Debug for ProcessPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProcessPlugin").field("kind", &self.kind).field("process", &self.connection.rpc.name).finish()
    }
}

impl ProcessPlugin {
    /// Starts the plugin executable at `path` (relative paths resolve against `cwd`) and returns
    /// one plugin per source kind it renders.
    pub async fn spawn(path: &str, cwd: &Path) -> Result<Vec<Arc<dyn ObsSourcePlugin>>, PluginError> {
        let executable: PathBuf = cwd.join(path);
        let mut child = Command::new(&executable)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| PluginError::new(format!("Cannot start plugin '{}': {error}", executable.display())))?;
        let stdin = child.stdin.take().ok_or_else(|| PluginError::new("The plugin process has no stdin."))?;
        let stdout = child.stdout.take().ok_or_else(|| PluginError::new("The plugin process has no stdout."))?;
        let rpc = Arc::new(Rpc::new(Box::new(stdin), path.to_owned()));
        let connection = Arc::new(Connection {
            rpc: Arc::clone(&rpc),
            contexts: std::sync::Mutex::new(HashMap::new()),
            inputs: std::sync::Mutex::new(HashMap::new()),
            child: Mutex::new(child),
        });
        let reader = Arc::clone(&connection);
        tokio::spawn(async move {
            let handler = Arc::clone(&reader);
            read_lines(Arc::clone(&reader.rpc), stdout, move |message| {
                let connection = Arc::clone(&handler);
                async move {
                    tokio::spawn(connection.receive(message));
                }
            })
            .await;
            reader.rpc.fail_pending(&format!("The plugin process '{}' exited.", reader.rpc.name)).await;
        });
        let initialized = rpc.call("initialize", json!({})).await?;
        let kinds: Vec<String> = serde_json::from_value(initialized["kinds"].clone())
            .map_err(|_| PluginError::new(format!("Plugin '{path}' named no source kinds.")))?;
        if kinds.is_empty() {
            return Err(PluginError::new(format!("Plugin '{path}' renders no source kinds.")));
        }
        Ok(kinds
            .into_iter()
            .map(|kind| {
                Arc::new(ProcessPlugin { kind, connection: Arc::clone(&connection) }) as Arc<dyn ObsSourcePlugin>
            })
            .collect())
    }

    /// Stops the plugin process.
    pub async fn kill(&self) {
        let _ = self.connection.child.lock().await.kill().await;
    }
}

/// How long a plugin process may take to dispose its handles and exit once told to.
const EXIT_GRACE: Duration = Duration::from_secs(5);

static HANDLES: AtomicU64 = AtomicU64::new(1);

impl ObsSourcePlugin for ProcessPlugin {
    fn kind(&self) -> &str {
        &self.kind
    }

    fn load(&self) -> BoxFuture<'_, Result<(), PluginError>> {
        Box::pin(async move { self.connection.rpc.call("load", json!({ "kind": self.kind })).await.map(|_| ()) })
    }

    /// Closes the process's stdin, so it disposes what is left and exits; kills it if it does not.
    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.connection.rpc.close().await;
            let mut child = self.connection.child.lock().await;
            if tokio::time::timeout(EXIT_GRACE, child.wait()).await.is_err() {
                let _ = child.kill().await;
            }
        })
    }

    fn create(&self, source: Source, context: PluginContext) -> BoxFuture<'_, Result<Box<dyn ObsHandle>, PluginError>> {
        Box::pin(async move {
            let handle = format!("h{}", HANDLES.fetch_add(1, Ordering::Relaxed));
            let mut input_kinds: Vec<String> = context.input_kinds().iter().cloned().collect();
            input_kinds.sort();
            let params = json!({
                "kind": self.kind,
                "handle": handle,
                "source": source,
                "context": {
                    "canvas": context.canvas(),
                    "inputKinds": input_kinds,
                    "serve": context.serve(),
                    "show": context.show(),
                },
            });
            self.connection.contexts.lock().expect("contexts").insert(handle.clone(), context);
            let result = match self.connection.rpc.call("create", params).await {
                Ok(result) => result,
                Err(error) => {
                    self.connection.contexts.lock().expect("contexts").remove(&handle);
                    return Err(error);
                }
            };
            let input = parse_input(&result["input"])?;
            self.connection.inputs.lock().expect("inputs").insert(handle.clone(), input);
            Ok(Box::new(ProcessHandle { handle, connection: Arc::clone(&self.connection) }) as Box<dyn ObsHandle>)
        })
    }
}

struct ProcessHandle {
    handle: String,
    connection: Arc<Connection>,
}

impl ObsHandle for ProcessHandle {
    fn input(&self) -> ObsInput {
        self.connection.inputs.lock().expect("inputs").get(&self.handle).cloned().unwrap_or(ObsInput {
            kind: String::new(),
            settings: JsonObject::new(),
            audio: false,
        })
    }

    fn update(&mut self, source: Source) -> BoxFuture<'_, Result<Updated, PluginError>> {
        Box::pin(async move {
            let result = self.connection.rpc.call("update", json!({ "handle": self.handle, "source": source })).await?;
            if result["recreate"] == Value::Bool(true) {
                return Ok(Updated::Recreate);
            }
            let input = parse_input(&result["input"])?;
            self.connection.inputs.lock().expect("inputs").insert(self.handle.clone(), input);
            Ok(Updated::Applied)
        })
    }

    fn event(&mut self, event: ShowEvent) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let _ = self.connection.rpc.call("event", json!({ "handle": self.handle, "event": event })).await;
        })
    }

    fn dispose(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let _ = self.connection.rpc.call("dispose", json!({ "handle": self.handle })).await;
            self.connection.contexts.lock().expect("contexts").remove(&self.handle);
            self.connection.inputs.lock().expect("inputs").remove(&self.handle);
        })
    }
}

// ---- The plugin's side --------------------------------------------------------------------------

/// What `create` tells a plugin process about the runtime.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoteContext {
    canvas: Canvas,
    input_kinds: Vec<String>,
    #[serde(default)]
    serve: Serve,
    show: Option<String>,
}

/// A plugin context whose services are calls back to the runtime.
struct RemoteHost {
    rpc: Arc<Rpc>,
    handle: String,
    input_kinds: Arc<HashSet<String>>,
    serve: Serve,
    show: Option<String>,
}

impl RemoteHost {
    async fn path(&self, method: &str, params: Value) -> Result<PathBuf, PluginError> {
        let value = self.rpc.call(method, params).await?;
        value.as_str().map(PathBuf::from).ok_or_else(|| PluginError::new(format!("'{method}' returned no path.")))
    }
}

impl ContextHost for RemoteHost {
    fn input_kinds(&self) -> Arc<HashSet<String>> {
        Arc::clone(&self.input_kinds)
    }

    fn resolve_asset(&self, name: &str) -> BoxFuture<'_, Result<PathBuf, PluginError>> {
        let params = json!({ "handle": self.handle, "name": name });
        Box::pin(async move { self.path("resolveAsset", params).await })
    }

    fn frame_url(&self, frame: &str, source_id: &str, build: Option<&str>) -> Result<String, PluginError> {
        frame_url(&self.serve, frame, source_id, build).map_err(PluginError::new)
    }

    fn source_file(&self, source_id: &str, extension: &str) -> BoxFuture<'_, Result<PathBuf, PluginError>> {
        let params = json!({ "handle": self.handle, "sourceId": source_id, "extension": extension });
        Box::pin(async move { self.path("sourceFile", params).await })
    }

    fn request(
        &self,
        source_id: &str,
        request_type: &str,
        request_data: JsonObject,
    ) -> BoxFuture<'_, Result<JsonObject, PluginError>> {
        let params = json!({
            "handle": self.handle,
            "sourceId": source_id,
            "requestType": request_type,
            "requestData": request_data,
        });
        Box::pin(async move {
            let value = self.rpc.call("request", params).await?;
            Ok(value.as_object().cloned().unwrap_or_default())
        })
    }

    fn serve(&self) -> Serve {
        self.serve.clone()
    }

    fn show(&self) -> Option<String> {
        self.show.clone()
    }
}

type HandleSlot = Arc<Mutex<Option<Box<dyn ObsHandle>>>>;

/// A plugin process's state: its plugins by kind, and live handles by the runtime's names.
struct Server {
    rpc: Arc<Rpc>,
    plugins: HashMap<String, Arc<dyn ObsSourcePlugin>>,
    handles: std::sync::Mutex<HashMap<String, HandleSlot>>,
    cancel: CancellationToken,
}

impl Server {
    fn slot(&self, handle: &str) -> Result<HandleSlot, String> {
        self.handles.lock().expect("handles").get(handle).cloned().ok_or_else(|| format!("No handle '{handle}'."))
    }

    fn plugin(&self, kind: &str) -> Result<Arc<dyn ObsSourcePlugin>, String> {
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
                    Updated::Applied => Ok(json!({ "input": input_json(&live.input()) })),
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
        let host = RemoteHost {
            rpc: Arc::clone(&self.rpc),
            handle: handle.clone(),
            input_kinds: Arc::new(remote.input_kinds.into_iter().collect()),
            serve: remote.serve,
            show: remote.show,
        };
        let context = PluginContext { canvas: remote.canvas, cancel: self.cancel.child_token(), host: Arc::new(host) };
        let live = plugin.create(source, context).await.map_err(|error| error.to_string())?;
        let input = input_json(&live.input());
        self.handles.lock().expect("handles").insert(handle, Arc::new(Mutex::new(Some(live))));
        Ok(json!({ "input": input }))
    }

    /// Disposes every live handle; the runtime has gone.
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

/// Runs a plugin process: serves `plugins` to the runtime on stdin and stdout until the runtime
/// closes stdin, then disposes every handle. Call it from the plugin executable's `main`, inside a
/// Tokio runtime. Log to stderr only; stdout carries the protocol.
pub async fn serve(plugins: Vec<Arc<dyn ObsSourcePlugin>>) {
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
    // The runtime is gone: nothing it was asked can be answered any more.
    rpc.fail_pending("The runtime closed the connection.").await;
    server.dispose_all().await;
}
