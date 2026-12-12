//! One side of a JSON-RPC 2.0 conversation over a stream of newline-delimited JSON, as process
//! plugins speak it with the runtimes (`vignette_obs::process_plugin`,
//! `vignette_native_process::plugin`): calls in either direction, each answered by ID.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, oneshot};
use tokio_util::sync::CancellationToken;

type Pending = HashMap<u64, oneshot::Sender<Result<Value, String>>>;
/// Where a peer writes.
pub type Writer = Box<dyn AsyncWrite + Send + Unpin>;

/// One side of a JSON-RPC conversation over a line stream.
pub struct Rpc {
    writer: Mutex<Option<Writer>>,
    pending: Mutex<Pending>,
    next_id: AtomicU64,
    /// Set once the other side is gone: calls fail at once instead of waiting for no answer.
    closed: CancellationToken,
    name: String,
}

impl Rpc {
    /// A peer writing to `writer`; `name` names the other side in errors and logs.
    pub fn new(writer: Writer, name: String) -> Self {
        Self {
            writer: Mutex::new(Some(writer)),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            closed: CancellationToken::new(),
            name,
        }
    }

    /// The other side's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Calls `method` and waits for its answer: the result, or the error's message.
    pub async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        {
            let mut pending = self.pending.lock().await;
            if self.closed.is_cancelled() {
                return Err(format!("'{}' is gone.", self.name));
            }
            pending.insert(id, sender);
        }
        let request = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        if let Err(error) = self.write(&request).await {
            self.pending.lock().await.remove(&id);
            return Err(error);
        }
        receiver.await.map_err(|_| format!("'{}' exited.", self.name))?
    }

    /// Sends a notification: a call without an answer.
    pub async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        self.write(&json!({ "jsonrpc": "2.0", "method": method, "params": params })).await
    }

    /// Answers the call `id`.
    pub async fn respond(&self, id: Value, result: Result<Value, String>) {
        let message = match result {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(message) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32000, "message": message } }),
        };
        let _ = self.write(&message).await;
    }

    async fn write(&self, message: &Value) -> Result<(), String> {
        let mut line = message.to_string();
        line.push('\n');
        // A plugin that stopped reading can fill its pipe. Closing must still acquire the writer.
        tokio::select! {
            biased;
            () = self.closed.cancelled() => Err(format!("'{}' is gone.", self.name)),
            result = async {
                let mut slot = self.writer.lock().await;
                let writer = slot.as_mut().ok_or_else(|| format!("'{}' is gone.", self.name))?;
                writer.write_all(line.as_bytes()).await.map_err(|error| error.to_string())?;
                writer.flush().await.map_err(|error| error.to_string())
            } => result,
        }
    }

    /// Settles the pending call a response answers.
    pub async fn settle(&self, message: &Value) {
        let Some(id) = message["id"].as_u64() else { return };
        let Some(waiter) = self.pending.lock().await.remove(&id) else { return };
        let outcome = match message.get("error") {
            Some(error) if !error.is_null() => Err(error["message"].as_str().unwrap_or("The call failed.").to_owned()),
            _ => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
        };
        let _ = waiter.send(outcome);
    }

    /// Closes the stream to the other side, which tells a plugin process to shut down.
    pub async fn close(&self) {
        self.fail_pending("The connection was closed.").await;
        // On Unix shutdown() on ChildStdin is a no-op. Drop the pipe to deliver EOF.
        let writer = self.writer.lock().await.take();
        if let Some(mut writer) = writer {
            let _ = writer.shutdown().await;
        }
    }

    /// The other side is gone: every pending call fails with `reason`, and later calls at once.
    pub async fn fail_pending(&self, reason: &str) {
        self.closed.cancel();
        for (_, waiter) in self.pending.lock().await.drain() {
            let _ = waiter.send(Err(reason.to_owned()));
        }
    }
}

/// Reads JSON-RPC lines until the stream ends: responses settle calls, the rest go to `handle`.
pub async fn read_lines<R, F, Fut>(rpc: Arc<Rpc>, reader: R, handle: F)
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
