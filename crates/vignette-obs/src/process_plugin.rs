//! Source plugins in another process, speaking newline-delimited JSON-RPC 2.0 on stdio. This is
//! how the runtime loads plugins written in other languages; `@strangecyan/vignette`'s plugin host
//! (`node …/plugin-host.js <module>`) serves any JavaScript `ObsSourcePlugin` module this way.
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
//! - `port { handle }` → a free local TCP port.
//!
//! And one notification: `input { handle, input }`, when a handle's input changes on its own.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, oneshot};

use crate::json::JsonObject;
use crate::plugin::{BoxFuture, ObsHandle, ObsInput, ObsSourcePlugin, PluginContext, PluginError, Updated};
use crate::stream::{ShowEvent, Source};

type Pending = HashMap<u64, oneshot::Sender<Result<Value, String>>>;

/// One plugin process and its conversation.
struct Connection {
    stdin: Mutex<ChildStdin>,
    pending: Mutex<Pending>,
    next_id: AtomicU64,
    contexts: std::sync::Mutex<HashMap<String, PluginContext>>,
    inputs: std::sync::Mutex<HashMap<String, ObsInput>>,
    child: Mutex<Child>,
    name: String,
}

impl Connection {
    async fn call(&self, method: &str, params: Value) -> Result<Value, PluginError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        self.pending.lock().await.insert(id, sender);
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.write(&message).await?;
        receiver
            .await
            .map_err(|_| PluginError::new(format!("The plugin process '{}' exited.", self.name)))?
            .map_err(PluginError::new)
    }

    async fn write(&self, message: &Value) -> Result<(), PluginError> {
        let mut line = message.to_string();
        line.push('\n');
        let mut stdin = self.stdin.lock().await;
        stdin.write_all(line.as_bytes()).await.map_err(|error| PluginError::new(error.to_string()))?;
        stdin.flush().await.map_err(|error| PluginError::new(error.to_string()))
    }

    fn context(&self, handle: &str) -> Option<PluginContext> {
        self.contexts.lock().expect("contexts").get(handle).cloned()
    }

    /// Answers one request from the plugin process.
    async fn serve(self: Arc<Self>, id: Value, method: String, params: Value) {
        let handle = params["handle"].as_str().unwrap_or_default().to_owned();
        let result = match self.context(&handle) {
            None => Err(format!("No handle '{handle}'.")),
            Some(context) => Self::answer(&context, &method, &params).await,
        };
        let message = match result {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(message) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32000, "message": message } }),
        };
        let _ = self.write(&message).await;
    }

    async fn answer(context: &PluginContext, method: &str, params: &Value) -> Result<Value, String> {
        let text = |key: &str| params[key].as_str().unwrap_or_default().to_owned();
        match method {
            "resolveAsset" => context
                .resolve_asset(&text("name"))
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
            "port" => context.port().await.map(Value::from).map_err(|error| error.to_string()),
            other => Err(format!("Unknown method '{other}'.")),
        }
    }
}

/// Reads the process's messages until it exits; then fails every pending call.
async fn read(connection: Arc<Connection>, stdout: tokio::process::ChildStdout) {
    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            tracing::warn!(plugin = %connection.name, %line, "plugin process wrote a line that is not JSON-RPC");
            continue;
        };
        if let Some(method) = message["method"].as_str() {
            if message.get("id").is_some_and(|id| !id.is_null()) {
                tokio::spawn(Arc::clone(&connection).serve(
                    message["id"].clone(),
                    method.to_owned(),
                    message["params"].clone(),
                ));
            } else if method == "input"
                && let (Some(handle), Ok(input)) =
                    (message["params"]["handle"].as_str(), parse_input(&message["params"]["input"]))
            {
                connection.inputs.lock().expect("inputs").insert(handle.to_owned(), input);
            }
            continue;
        }
        let Some(id) = message["id"].as_u64() else { continue };
        let Some(waiter) = connection.pending.lock().await.remove(&id) else { continue };
        let outcome = match message.get("error") {
            Some(error) if !error.is_null() => {
                Err(error["message"].as_str().unwrap_or("The plugin process failed.").to_owned())
            }
            _ => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
        };
        let _ = waiter.send(outcome);
    }
    let exited = format!("The plugin process '{}' exited.", connection.name);
    for (_, waiter) in connection.pending.lock().await.drain() {
        let _ = waiter.send(Err(exited.clone()));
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

/// One source kind a plugin process renders.
pub struct ProcessPlugin {
    kind: String,
    connection: Arc<Connection>,
}

impl std::fmt::Debug for ProcessPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProcessPlugin").field("kind", &self.kind).field("process", &self.connection.name).finish()
    }
}

/// How a plugin spec runs.
fn command_for(spec: &str, cwd: &Path) -> Result<Command, PluginError> {
    let path = cwd.join(spec);
    let javascript = [".js", ".mjs", ".cjs"].iter().any(|extension| spec.ends_with(extension))
        || !(path.is_file() || Path::new(spec).is_absolute());
    if !javascript {
        return Ok(Command::new(path));
    }
    let host = plugin_host(cwd)?;
    let node = std::env::var_os("VIGNETTE_NODE").unwrap_or_else(|| "node".into());
    let mut command = Command::new(node);
    command.arg(host).arg(spec);
    Ok(command)
}

/// The JavaScript plugin host: `VIGNETTE_PLUGIN_HOST`, or `@strangecyan/vignette/obs/plugin-host`
/// resolved from `cwd` by Node.
fn plugin_host(cwd: &Path) -> Result<PathBuf, PluginError> {
    if let Some(path) = std::env::var_os("VIGNETTE_PLUGIN_HOST") {
        return Ok(PathBuf::from(path));
    }
    let node = std::env::var_os("VIGNETTE_NODE").unwrap_or_else(|| "node".into());
    let output = std::process::Command::new(node)
        .current_dir(cwd)
        .args([
            "--input-type=module",
            "-e",
            "process.stdout.write(import.meta.resolve('@strangecyan/vignette/obs/plugin-host'))",
        ])
        .output()
        .map_err(|error| PluginError::new(format!("Node is needed to run JavaScript plugins: {error}")))?;
    if !output.status.success() {
        return Err(PluginError::new(format!(
            "Cannot find @strangecyan/vignette/obs/plugin-host from {}: {}",
            cwd.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let resolved = String::from_utf8_lossy(&output.stdout).into_owned();
    url::Url::parse(&resolved)
        .ok()
        .and_then(|url| url.to_file_path().ok())
        .ok_or_else(|| PluginError::new(format!("The plugin host resolved to '{resolved}', not a file.")))
}

impl ProcessPlugin {
    /// Starts the plugin process for `spec` (a JavaScript module, run through the plugin host, or
    /// an executable), and returns one plugin per source kind it renders.
    pub async fn spawn(spec: &str, cwd: &Path) -> Result<Vec<Arc<dyn ObsSourcePlugin>>, PluginError> {
        let mut command = command_for(spec, cwd)?;
        command
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        let mut child =
            command.spawn().map_err(|error| PluginError::new(format!("Cannot start plugin '{spec}': {error}")))?;
        let stdin = child.stdin.take().ok_or_else(|| PluginError::new("The plugin process has no stdin."))?;
        let stdout = child.stdout.take().ok_or_else(|| PluginError::new("The plugin process has no stdout."))?;
        let connection = Arc::new(Connection {
            stdin: Mutex::new(stdin),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            contexts: std::sync::Mutex::new(HashMap::new()),
            inputs: std::sync::Mutex::new(HashMap::new()),
            child: Mutex::new(child),
            name: spec.to_owned(),
        });
        tokio::spawn(read(Arc::clone(&connection), stdout));
        let initialized = connection.call("initialize", json!({})).await?;
        let kinds: Vec<String> = serde_json::from_value(initialized["kinds"].clone())
            .map_err(|_| PluginError::new(format!("Plugin '{spec}' named no source kinds.")))?;
        if kinds.is_empty() {
            return Err(PluginError::new(format!("Source module '{spec}' exports no OBS source plugins.")));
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

static HANDLES: AtomicU64 = AtomicU64::new(1);

impl ObsSourcePlugin for ProcessPlugin {
    fn kind(&self) -> &str {
        &self.kind
    }

    fn load(&self) -> BoxFuture<'_, Result<(), PluginError>> {
        Box::pin(async move { self.connection.call("load", json!({ "kind": self.kind })).await.map(|_| ()) })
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
            let result = match self.connection.call("create", params).await {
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
            let result = self.connection.call("update", json!({ "handle": self.handle, "source": source })).await?;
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
            let _ = self.connection.call("event", json!({ "handle": self.handle, "event": event })).await;
        })
    }

    fn dispose(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let _ = self.connection.call("dispose", json!({ "handle": self.handle })).await;
            self.connection.contexts.lock().expect("contexts").remove(&self.handle);
            self.connection.inputs.lock().expect("inputs").remove(&self.handle);
        })
    }
}
