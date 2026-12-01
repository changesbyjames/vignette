//! The public runtime: build one with [`ObsRuntime::builder`], follow a stream, watch its status.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};

use crate::assets::AssetFetcher;
use crate::clock::{Clock, SystemClock};
use crate::engine::{Command, Engine, EngineConfig};
use crate::plugin::ObsSourcePlugin;
use crate::status::{Phase, TargetStatus};
use crate::stream::{MessageStream, StreamMessage};

/// Backoff for reconnects and "not ready" retries.
#[derive(Debug, Clone, Copy)]
pub struct RetryOptions {
    /// The first delay; doubles per attempt. Default 250 ms.
    pub initial_delay: Duration,
    /// The longest delay. Default 10 s.
    pub maximum_delay: Duration,
    /// Each delay is randomised by up to this fraction either way. Default 0.2.
    pub jitter_ratio: f64,
    /// "Not ready" answers retried before reconnecting. Default 5.
    pub maximum_not_ready: u32,
}

impl Default for RetryOptions {
    fn default() -> Self {
        Self {
            initial_delay: Duration::from_millis(250),
            maximum_delay: Duration::from_secs(10),
            jitter_ratio: 0.2,
            maximum_not_ready: 5,
        }
    }
}

/// Why building a runtime failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BuildError {
    /// `build` was called outside a Tokio runtime.
    #[error("ObsRuntime must be built inside a Tokio runtime")]
    NoRuntime,
}

/// Why waiting for a revision failed.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
pub struct SettleError(pub String);

/// Configures an [`ObsRuntime`].
pub struct ObsRuntimeBuilder {
    url: String,
    password: Option<String>,
    dir: Option<PathBuf>,
    plugins: Vec<Arc<dyn ObsSourcePlugin>>,
    builtins: bool,
    retry: RetryOptions,
    fetch: Option<AssetFetcher>,
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for ObsRuntimeBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObsRuntimeBuilder").field("url", &self.url).field("dir", &self.dir).finish_non_exhaustive()
    }
}

impl Default for ObsRuntimeBuilder {
    fn default() -> Self {
        Self {
            url: "ws://127.0.0.1:4455".into(),
            password: None,
            dir: None,
            plugins: Vec::new(),
            builtins: true,
            retry: RetryOptions::default(),
            fetch: None,
            clock: Arc::new(SystemClock),
        }
    }
}

impl ObsRuntimeBuilder {
    /// The obs-websocket URL. Default `ws://127.0.0.1:4455`.
    pub fn url(mut self, url: impl Into<String>) -> Self {
        self.url = url.into();
        self
    }

    /// The obs-websocket password.
    pub fn password(mut self, password: impl Into<String>) -> Self {
        self.password = Some(password.into());
        self
    }

    /// Where to keep the files OBS loads: downloaded assets in `assets/`, plugin files such as
    /// text pages in `sources/`. Default `vignette/obs` in the user's cache directory.
    pub fn dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.dir = Some(dir.into());
        self
    }

    /// Adds a source plugin; later plugins win per kind, including over the built-ins.
    pub fn plugin(mut self, plugin: impl ObsSourcePlugin) -> Self {
        self.plugins.push(Arc::new(plugin));
        self
    }

    /// Adds a shared source plugin.
    pub fn plugin_arc(mut self, plugin: Arc<dyn ObsSourcePlugin>) -> Self {
        self.plugins.push(plugin);
        self
    }

    /// Whether to register the built-in plugins. Default `true`.
    pub fn builtins(mut self, builtins: bool) -> Self {
        self.builtins = builtins;
        self
    }

    /// Backoff for reconnects and "not ready" retries.
    pub fn retry(mut self, retry: RetryOptions) -> Self {
        self.retry = retry;
        self
    }

    /// Downloads assets another way than from the setup's `serve.assets`.
    pub fn fetch_assets(mut self, fetch: AssetFetcher) -> Self {
        self.fetch = Some(fetch);
        self
    }

    /// Timers and jitter; tests pass a manual clock.
    pub fn clock(mut self, clock: impl Clock) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    /// Starts the runtime. It connects to OBS when the first snapshot is ready to apply.
    pub fn build(self) -> Result<ObsRuntime, BuildError> {
        let handle = tokio::runtime::Handle::try_current().map_err(|_| BuildError::NoRuntime)?;
        let mut plugins: Vec<Arc<dyn ObsSourcePlugin>> = Vec::new();
        #[cfg(feature = "builtins")]
        if self.builtins {
            plugins.extend(crate::sources::builtins());
        }
        plugins.extend(self.plugins);
        let (commands, receiver) = mpsc::unbounded_channel();
        let (status, status_receiver) = watch::channel(TargetStatus::default());
        let engine = Engine::new(
            EngineConfig {
                url: self.url,
                password: self.password,
                dir: self.dir.unwrap_or_else(crate::directory::default_directory),
                plugins,
                retry: self.retry,
                check_plugins: true,
                fetch: self.fetch,
                clock: self.clock,
            },
            commands.clone(),
            status,
        );
        handle.spawn(engine.run(receiver));
        Ok(ObsRuntime { commands, status: status_receiver, follows: Arc::new(AtomicU64::new(0)) })
    }
}

/// Converges OBS to a stream's snapshots. It connects when the first snapshot is ready to apply,
/// reads the scenes and inputs in `vignette/<show>`, executes a dependency-ordered plan, and
/// re-reads until the plan is empty. It never touches anything outside that namespace, and refuses
/// a stream for another show.
#[derive(Debug, Clone)]
pub struct ObsRuntime {
    commands: mpsc::UnboundedSender<Command>,
    status: watch::Receiver<TargetStatus>,
    follows: Arc<AtomicU64>,
}

/// Stops following a stream when dropped or [`Following::stop`]ped.
#[derive(Debug)]
pub struct Following {
    id: u64,
    commands: mpsc::UnboundedSender<Command>,
}

impl Following {
    /// Stops following.
    pub fn stop(self) {}
}

impl Drop for Following {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Unfollow { id: self.id });
    }
}

impl ObsRuntime {
    /// A builder with the defaults.
    pub fn builder() -> ObsRuntimeBuilder {
        ObsRuntimeBuilder::default()
    }

    /// Follows a stream, such as [`crate::stream::connect`]'s, until the returned guard drops.
    pub fn follow(&self, stream: MessageStream) -> Following {
        let id = self.follows.fetch_add(1, Ordering::Relaxed);
        let _ = self.commands.send(Command::Follow { id, stream });
        Following { id, commands: self.commands.clone() }
    }

    /// Applies one message, for hosts that read the stream themselves.
    pub fn apply(&self, message: StreamMessage) {
        let _ = self.commands.send(Command::Message(message));
    }

    /// The current status.
    pub fn status(&self) -> TargetStatus {
        self.status.borrow().clone()
    }

    /// Watches the status; it changes only when something observable changes.
    pub fn watch_status(&self) -> watch::Receiver<TargetStatus> {
        self.status.clone()
    }

    /// Resolves once `revision` is settled; fails when it fails or the runtime is disposed.
    pub async fn settled(&self, revision: i64) -> Result<(), SettleError> {
        let mut status = self.status.clone();
        let result = status
            .wait_for(|status| {
                status.revision.settled.is_some_and(|settled| settled >= revision)
                    || (status.phase == Phase::Error && status.revision.desired == Some(revision))
                    || status.phase == Phase::Disposed
            })
            .await
            .map_err(|_| SettleError("The runtime stopped.".into()))?;
        if result.revision.settled.is_some_and(|settled| settled >= revision) {
            return Ok(());
        }
        Err(SettleError(result.error.clone().unwrap_or_else(|| "The runtime was disposed.".into())))
    }

    /// Shuts down: disposes every handle while OBS is still connected, then disconnects.
    pub async fn shutdown(&self) {
        let (reply, done) = oneshot::channel();
        if self.commands.send(Command::Dispose { reply }).is_ok() {
            let _ = done.await;
        }
    }
}
