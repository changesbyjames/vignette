//! Source plugins as separate processes, the runtime's side: [`ProcessPlugin::spawn`] starts a
//! plugin executable (one serving [`vignette_native_process::plugin::serve`]) and returns a
//! [`SourcePlugin`] for each kind it renders. Each source is rendered as the input its plugin
//! names: a built-in source kind with props, `live` or `file` ([`crate::sources::inputs`]), with
//! the source's ID, size and audio channel. The input's own handle takes props changes where it
//! can; a change of input kind re-creates the source.

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use vignette_native_process::plugin::NativeInput;
use vignette_target::BoxFuture;
use vignette_target::rpc::{Rpc, read_lines};
use vignette_target::stream::{ShowEvent, Source, SourceKind};

use crate::plugin::{PluginError, Readiness, SourceContext, SourceHandle, SourcePlugin, Updated};

/// How long a plugin process may take to dispose its handles and exit once told to.
const EXIT_GRACE: Duration = Duration::from_secs(5);

static HANDLES: AtomicU64 = AtomicU64::new(1);

/// The runtime's view of one plugin process.
struct Connection {
    rpc: Arc<Rpc>,
    /// Each live handle's context, for the plugin's requests about it.
    contexts: std::sync::Mutex<HashMap<String, SourceContext>>,
    /// What sources can be rendered as.
    inputs: HashMap<String, Arc<dyn SourcePlugin>>,
    child: Mutex<Child>,
}

impl Connection {
    /// Answers one request from the plugin process.
    async fn receive(self: Arc<Self>, message: Value) {
        let Some(id) = message.get("id").filter(|id| !id.is_null()).cloned() else { return };
        let method = message["method"].as_str().unwrap_or_default();
        let params = &message["params"];
        let handle = params["handle"].as_str().unwrap_or_default();
        let context = self.contexts.lock().expect("contexts").get(handle).cloned();
        let result = match (context, method) {
            (None, _) => Err(format!("No handle '{handle}'.")),
            (Some(context), "resolveAsset") => context
                .resolve_asset(params["name"].as_str().unwrap_or_default())
                .map(|path| Value::String(path.to_string_lossy().into_owned()))
                .map_err(|error| error.to_string()),
            (Some(_), other) => Err(format!("Unknown method '{other}'.")),
        };
        self.rpc.respond(id, result).await;
    }

    /// The input's handle for `source`, rendered as `input`.
    async fn render(
        &self,
        input: &NativeInput,
        source: &Source,
        context: SourceContext,
    ) -> Result<Box<dyn SourceHandle>, PluginError> {
        let plugin = self.inputs.get(&input.kind).ok_or_else(|| {
            PluginError::new(format!("the plugin named an input the runtime has not: \"{}\"", input.kind))
        })?;
        plugin.create(as_input(source, input)?, context).await
    }
}

/// `source` as its input: the input's kind and props, the source's ID, size and audio.
fn as_input(source: &Source, input: &NativeInput) -> Result<Source, PluginError> {
    let kind = SourceKind::try_from(input.kind.as_str())
        .map_err(|error| PluginError::new(format!("the plugin's input kind \"{}\": {error}", input.kind)))?;
    Ok(Source { kind, props: input.props.clone(), ..source.clone() })
}

fn parse_input(value: &Value) -> Result<NativeInput, PluginError> {
    serde_json::from_value(value.clone())
        .map_err(|error| PluginError::new(format!("The plugin returned an invalid input: {error}")))
}

/// One source kind a plugin process renders.
pub struct ProcessPlugin {
    kind: String,
    connection: Arc<Connection>,
}

impl std::fmt::Debug for ProcessPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProcessPlugin").field("kind", &self.kind).field("process", &self.connection.rpc.name()).finish()
    }
}

impl ProcessPlugin {
    /// Starts the plugin executable at `path` and returns one plugin per source kind it renders.
    /// It runs with `VIGNETTE_PLUGIN_TARGET=native` and the runtime's environment.
    pub async fn spawn(path: &Path) -> Result<Vec<Arc<dyn SourcePlugin>>, PluginError> {
        let name = path.display().to_string();
        let mut child = Command::new(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .env("VIGNETTE_PLUGIN_TARGET", "native")
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| PluginError::new(format!("Cannot start plugin '{name}': {error}")))?;
        let stdin = child.stdin.take().ok_or_else(|| PluginError::new("The plugin process has no stdin."))?;
        let stdout = child.stdout.take().ok_or_else(|| PluginError::new("The plugin process has no stdout."))?;
        let rpc = Arc::new(Rpc::new(Box::new(stdin), name.clone()));
        let inputs = crate::sources::inputs().into_iter().map(|plugin| (plugin.kind().to_owned(), plugin)).collect();
        let connection = Arc::new(Connection {
            rpc: Arc::clone(&rpc),
            contexts: std::sync::Mutex::new(HashMap::new()),
            inputs,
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
            reader.rpc.fail_pending(&format!("The plugin process '{}' exited.", reader.rpc.name())).await;
        });
        let initialized = rpc.call("initialize", json!({ "target": "native" })).await?;
        let kinds: Vec<String> = serde_json::from_value(initialized["kinds"].clone())
            .map_err(|_| PluginError::new(format!("Plugin '{name}' named no source kinds.")))?;
        if kinds.is_empty() {
            return Err(PluginError::new(format!("Plugin '{name}' renders no source kinds.")));
        }
        let mut plugins: Vec<Arc<dyn SourcePlugin>> = Vec::new();
        for kind in kinds {
            rpc.call("load", json!({ "kind": kind }))
                .await
                .map_err(|error| PluginError::new(format!("{kind}: {error}")))?;
            plugins.push(Arc::new(ProcessPlugin { kind, connection: Arc::clone(&connection) }));
        }
        Ok(plugins)
    }
}

impl From<String> for PluginError {
    fn from(message: String) -> Self {
        Self(message)
    }
}

impl SourcePlugin for ProcessPlugin {
    fn kind(&self) -> &str {
        &self.kind
    }

    fn create(
        &self,
        source: Source,
        context: SourceContext,
    ) -> BoxFuture<'_, Result<Box<dyn SourceHandle>, PluginError>> {
        Box::pin(async move {
            let handle = format!("h{}", HANDLES.fetch_add(1, Ordering::Relaxed));
            let host = context.canvas().clone();
            let params = json!({
                "kind": self.kind,
                "handle": handle,
                "source": source,
                "context": { "canvas": host, "serve": context.serve(), "show": context.show() },
            });
            self.connection.contexts.lock().expect("contexts").insert(handle.clone(), context.clone());
            let created = async {
                let result = self.connection.rpc.call("create", params).await?;
                let input = parse_input(&result["input"])?;
                let inner = self.connection.render(&input, &source, context.clone()).await?;
                Ok::<_, PluginError>((input, inner))
            }
            .await;
            match created {
                Ok((input, inner)) => Ok(Box::new(ProcessHandle {
                    handle,
                    connection: Arc::clone(&self.connection),
                    input,
                    inner: Some(inner),
                }) as Box<dyn SourceHandle>),
                Err(error) => {
                    let _ = self.connection.rpc.call("dispose", json!({ "handle": handle })).await;
                    self.connection.contexts.lock().expect("contexts").remove(&handle);
                    Err(error)
                }
            }
        })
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
}

struct ProcessHandle {
    handle: String,
    connection: Arc<Connection>,
    input: NativeInput,
    /// The input's handle; taken when disposed.
    inner: Option<Box<dyn SourceHandle>>,
}

impl SourceHandle for ProcessHandle {
    fn update(&mut self, source: Source) -> BoxFuture<'_, Result<Updated, PluginError>> {
        Box::pin(async move {
            let result = self.connection.rpc.call("update", json!({ "handle": self.handle, "source": source })).await?;
            if result["recreate"] == Value::Bool(true) {
                return Ok(Updated::Recreate);
            }
            let input = parse_input(&result["input"])?;
            if input.kind != self.input.kind {
                return Ok(Updated::Recreate);
            }
            let Some(inner) = self.inner.as_mut() else { return Ok(Updated::Recreate) };
            let updated = inner.update(as_input(&source, &input)?).await?;
            self.input = input;
            Ok(updated)
        })
    }

    fn event(&mut self, event: &ShowEvent) {
        if let Some(inner) = self.inner.as_mut() {
            inner.event(event);
        }
        let (rpc, handle, event) = (Arc::clone(&self.connection.rpc), self.handle.clone(), event.clone());
        tokio::spawn(async move {
            let _ = rpc.call("event", json!({ "handle": handle, "event": event })).await;
        });
    }

    fn shown(&mut self, shown: bool) {
        if let Some(inner) = self.inner.as_mut() {
            inner.shown(shown);
        }
    }

    /// As the input it renders as.
    fn readiness(&self) -> Readiness {
        self.inner.as_ref().map_or(Readiness::Live, |inner| inner.readiness())
    }

    fn dispose(mut self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            if let Some(inner) = self.inner.take() {
                inner.dispose().await;
            }
            let _ = self.connection.rpc.call("dispose", json!({ "handle": self.handle })).await;
            self.connection.contexts.lock().expect("contexts").remove(&self.handle);
        })
    }
}
