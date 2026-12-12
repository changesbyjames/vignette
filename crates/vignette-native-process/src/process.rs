//! The native runtime as a supervised child process: [`NativeProcess::spawn`] starts
//! `vignette-native - --control`, sends it the program's configuration and the show's stream, and
//! publishes what it reports. When the runtime exits unasked, or stops reporting, it is started
//! again after a backoff and given the configuration, the layers, and each layer's setup and latest
//! update again, so its sources come back without the program doing anything.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot, watch};
use vignette_target::TargetStatus;
use vignette_target::status::Phase;
use vignette_target::stream::{MessageStream, StreamMessage};

use crate::protocol::{Hello, Inbound, Outbound, OutputState, PROTOCOL, ProgramConfig, StatsReport};

/// How to run the runtime.
#[derive(Debug, Clone)]
pub struct NativeProcessOptions {
    /// The `vignette-native` executable (inside its app bundle on macOS).
    pub binary: PathBuf,
    /// Where it keeps downloaded assets and the files sources write (`--dir`).
    pub dir: Option<PathBuf>,
    /// Source plugin executables (`--source`).
    pub sources: Vec<PathBuf>,
    /// More arguments, such as `--no-web`.
    pub args: Vec<String>,
    /// Environment variables for the runtime, which its plugins inherit.
    pub env: Vec<(String, String)>,
    /// When to start it again.
    pub restart: RestartPolicy,
    /// How long it may take to dispose its sources and exit before it is killed.
    pub exit_grace: Duration,
}

impl NativeProcessOptions {
    /// Defaults for `binary`.
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            dir: None,
            sources: Vec::new(),
            args: Vec::new(),
            env: Vec::new(),
            restart: RestartPolicy::default(),
            exit_grace: Duration::from_secs(10),
        }
    }

    /// Defaults for the binary `VIGNETTE_NATIVE_BINARY` names, if it names one.
    pub fn from_env() -> Option<Self> {
        std::env::var_os("VIGNETTE_NATIVE_BINARY").filter(|value| !value.is_empty()).map(Self::new)
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.binary);
        command.args(["-", "--control", "--quiet"]);
        if let Some(dir) = &self.dir {
            command.arg("--dir").arg(dir);
        }
        for source in &self.sources {
            command.arg("--source").arg(source);
        }
        command.args(&self.args);
        command.envs(self.env.iter().map(|(key, value)| (key, value)));
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).kill_on_drop(true);
        command
    }
}

/// When the runtime is started again: after it exits unasked, or reports nothing for `stall`
/// while statistics are on, after a delay doubling from `initial` to `maximum`. A run that lasted
/// `healthy` resets the delay.
#[derive(Debug, Clone, Copy)]
pub struct RestartPolicy {
    /// Whether to start it again at all.
    pub enabled: bool,
    /// The first delay. Default 1 s.
    pub initial: Duration,
    /// The longest delay. Default 30 s.
    pub maximum: Duration,
    /// A run this long resets the delay. Default 60 s.
    pub healthy: Duration,
    /// With statistics on, silence this long means the runtime is stuck: by default three
    /// statistics intervals, and at least 10 s.
    pub stall: Option<Duration>,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            initial: Duration::from_secs(1),
            maximum: Duration::from_secs(30),
            healthy: Duration::from_secs(60),
            stall: None,
        }
    }
}

/// Where the process is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProcessPhase {
    /// Starting, until it says hello.
    Starting,
    /// Running.
    Running,
    /// Exited or stopped reporting; starting again after a delay.
    Restarting,
    /// Could not be started, and is not started again (restarts are off).
    Failed,
    /// Disposed.
    Stopped,
}

/// The process's state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessState {
    /// Where it is.
    pub phase: ProcessPhase,
    /// Its process ID while it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// How often it was started again.
    pub restarts: u32,
    /// What the running runtime said of itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hello: Option<Hello>,
    /// Why it last ended unasked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_exit: Option<String>,
}

impl Default for ProcessState {
    fn default() -> Self {
        Self { phase: ProcessPhase::Starting, pid: None, restarts: 0, hello: None, last_exit: None }
    }
}

enum Request {
    Configure { config: ProgramConfig, stats_seconds: Option<f64> },
    Stream(StreamMessage, Option<String>),
    Layers(Vec<String>),
    Dispose(oneshot::Sender<()>),
}

/// What the process publishes.
struct Watches {
    status: watch::Sender<TargetStatus>,
    layers: watch::Sender<IndexMap<String, TargetStatus>>,
    outputs: watch::Sender<IndexMap<String, OutputState>>,
    stats: watch::Sender<Option<StatsReport>>,
    process: watch::Sender<ProcessState>,
}

/// The native runtime, running as a child process. Cheap to clone; every clone drives the same
/// process. Dropping every clone kills it; [`dispose`](Self::dispose) shuts it down cleanly.
#[derive(Clone)]
pub struct NativeProcess {
    requests: mpsc::UnboundedSender<Request>,
    watches: Arc<Watches>,
}

impl std::fmt::Debug for NativeProcess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeProcess").field("process", &*self.watches.process.borrow()).finish_non_exhaustive()
    }
}

impl NativeProcess {
    /// Starts the runtime, on the current Tokio runtime. It renders nothing until it is given a
    /// stream ([`follow`](Self::follow), [`apply`](Self::apply)), and encodes nothing until it is
    /// configured with outputs.
    pub fn spawn(options: NativeProcessOptions) -> Self {
        let (requests, receiver) = mpsc::unbounded_channel();
        let watches = Arc::new(Watches {
            status: watch::Sender::new(TargetStatus::default()),
            layers: watch::Sender::new(IndexMap::new()),
            outputs: watch::Sender::new(IndexMap::new()),
            stats: watch::Sender::new(None),
            process: watch::Sender::new(ProcessState::default()),
        });
        tokio::spawn(supervise(options, receiver, Arc::clone(&watches)));
        Self { requests, watches }
    }

    /// Encodes and publishes as `config` says from now on, reporting statistics every
    /// `stats_seconds` (none for no statistics, and no stall detection).
    pub fn configure(&self, config: ProgramConfig, stats_seconds: Option<f64>) {
        let _ = self.requests.send(Request::Configure { config, stats_seconds });
    }

    /// Sends one stream message to the plain layer.
    pub fn apply(&self, message: StreamMessage) {
        let _ = self.requests.send(Request::Stream(message, None));
    }

    /// Sends one stream message to layer `id`.
    pub fn apply_layer(&self, id: &str, message: StreamMessage) {
        let layer = (!id.is_empty()).then(|| id.to_owned());
        let _ = self.requests.send(Request::Stream(message, layer));
    }

    /// Stacks these layers into the program, bottom first, each a show with a stream of its own
    /// ([`apply_layer`](Self::apply_layer)); the runtime starts with one, `""`. A new ID starts a
    /// layer, a missing one stops.
    pub fn set_layers(&self, ids: Vec<String>) {
        let _ = self.requests.send(Request::Layers(ids));
    }

    /// Every layer's status but the plain layer's ([`status`](Self::status)), by layer ID, bottom
    /// first.
    pub fn layer_statuses(&self) -> watch::Receiver<IndexMap<String, TargetStatus>> {
        self.watches.layers.subscribe()
    }

    /// Sends every message of `stream` until it ends or the returned handle is aborted. A
    /// malformed message ends it, with its error as the status's.
    pub fn follow(&self, stream: MessageStream) -> tokio::task::JoinHandle<()> {
        self.follow_layer("", stream)
    }

    /// Sends every message of `stream` to layer `id`, as [`follow`](Self::follow) does to the plain
    /// layer.
    pub fn follow_layer(&self, id: &str, mut stream: MessageStream) -> tokio::task::JoinHandle<()> {
        let requests = self.requests.clone();
        let watches = Arc::clone(&self.watches);
        let layer = (!id.is_empty()).then(|| id.to_owned());
        tokio::spawn(async move {
            while let Some(message) = stream.next().await {
                match message {
                    Ok(message) => {
                        if requests.send(Request::Stream(message, layer.clone())).is_err() {
                            return;
                        }
                    }
                    Err(error) => {
                        let fail = |status: &mut TargetStatus| {
                            status.phase = Phase::Error;
                            status.error = Some(error.to_string());
                        };
                        match &layer {
                            None => watches.status.send_modify(fail),
                            Some(id) => watches.layers.send_modify(|layers| {
                                if let Some(status) = layers.get_mut(id) {
                                    fail(status);
                                }
                            }),
                        }
                        return;
                    }
                }
            }
        })
    }

    /// The runtime's target status, as it changes. While it restarts, the last status with the
    /// `error` phase and why.
    pub fn status(&self) -> watch::Receiver<TargetStatus> {
        self.watches.status.subscribe()
    }

    /// Every output's state, by ID in the configuration's order.
    pub fn outputs(&self) -> watch::Receiver<IndexMap<String, OutputState>> {
        self.watches.outputs.subscribe()
    }

    /// The latest statistics.
    pub fn stats(&self) -> watch::Receiver<Option<StatsReport>> {
        self.watches.stats.subscribe()
    }

    /// The process's state.
    pub fn process(&self) -> watch::Receiver<ProcessState> {
        self.watches.process.subscribe()
    }

    /// Resolves once `revision` (default: the latest desired one) is settled; fails when the
    /// runtime reports an error first, or stops.
    pub async fn settled(&self, revision: Option<i64>) -> Result<(), String> {
        let mut status = self.status();
        loop {
            {
                let current = status.borrow_and_update();
                let wanted = revision.or(current.revision.desired);
                if let (Some(wanted), Some(settled)) = (wanted, current.revision.settled)
                    && settled >= wanted
                {
                    return Ok(());
                }
                match current.phase {
                    Phase::Error => return Err(current.error.clone().unwrap_or_else(|| "failed".into())),
                    Phase::Disposed => return Err("the runtime stopped".into()),
                    _ => {}
                }
            }
            if status.changed().await.is_err() {
                return Err("the runtime stopped".into());
            }
        }
    }

    /// Shuts the runtime down: it disposes every source and finishes its outputs, then exits (or
    /// is killed after the grace period).
    pub async fn dispose(&self) {
        let (done, finished) = oneshot::channel();
        if self.requests.send(Request::Dispose(done)).is_ok() {
            let _ = finished.await;
        }
    }
}

/// One layer's stream, as far as a new process needs it: the setup and the latest update.
#[derive(Default)]
struct LayerReplay {
    setup: Option<StreamMessage>,
    update: Option<StreamMessage>,
}

/// What is replayed to a new process: the configuration, the layers, and each layer's setup and
/// latest update.
#[derive(Default)]
struct Replay {
    configure: Option<Inbound>,
    /// The layers set, if any were; a runtime starts with the plain one.
    layers: Option<Vec<String>>,
    streams: IndexMap<String, LayerReplay>,
}

impl Replay {
    fn record(&mut self, message: &StreamMessage, layer: Option<&str>) {
        let id = layer.unwrap_or_default();
        if !self.layers.as_ref().map_or(id.is_empty(), |layers| layers.iter().any(|known| known == id)) {
            return;
        }
        let replay = self.streams.entry(id.to_owned()).or_default();
        match message {
            StreamMessage::SetupMessage(_) => {
                replay.setup = Some(message.clone());
                replay.update = None;
            }
            StreamMessage::UpdateMessage(_) => replay.update = Some(message.clone()),
            StreamMessage::EventMessage(_) => {}
        }
    }

    fn set_layers(&mut self, layers: Vec<String>) {
        self.streams.retain(|id, _| layers.contains(id));
        self.layers = Some(layers);
    }

    /// Whether any layer has an update to converge to.
    fn converging(&self) -> bool {
        self.streams.values().any(|replay| replay.update.is_some())
    }

    fn lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = self.configure.iter().map(Inbound::to_line).collect();
        if let Some(layers) = &self.layers {
            lines.push(Inbound::Layers { layers: layers.clone() }.to_line());
        }
        for (id, replay) in &self.streams {
            for message in [&replay.setup, &replay.update].into_iter().flatten() {
                let layer = (!id.is_empty()).then(|| id.clone());
                lines.push(Inbound::Stream { message: message.clone(), layer }.to_line());
            }
        }
        lines
    }

    fn stats_seconds(&self) -> Option<f64> {
        match &self.configure {
            Some(Inbound::Configure { stats_seconds, .. }) => *stats_seconds,
            _ => None,
        }
    }
}

/// How one run ended.
enum Ended {
    /// Disposed: stop, then answer the disposal, if one asked.
    Disposed(Option<oneshot::Sender<()>>),
    /// Exited or was stopped unasked, for this reason: start again.
    Failed(String),
}

async fn supervise(
    options: NativeProcessOptions,
    mut requests: mpsc::UnboundedReceiver<Request>,
    watches: Arc<Watches>,
) {
    let mut replay = Replay::default();
    let mut restarts = 0u32;
    let mut attempt = 0u32;
    loop {
        watches.process.send_modify(|process| {
            process.phase = ProcessPhase::Starting;
            process.pid = None;
            process.hello = None;
        });
        if restarts > 0 {
            // Started again with the replay on its way: converging, until it reports.
            watches.status.send_modify(|status| {
                status.phase = if replay.converging() { Phase::Synchronising } else { Phase::Idle };
            });
        }
        let started = Instant::now();
        let ended = match options.command().spawn() {
            Ok(child) => run(&options, child, &mut requests, &mut replay, &watches).await,
            Err(error) => Ended::Failed(format!("could not start {}: {error}", options.binary.display())),
        };
        let reason = match ended {
            Ended::Disposed(done) => {
                watches.process.send_modify(|process| {
                    process.phase = ProcessPhase::Stopped;
                    process.pid = None;
                });
                watches.status.send_modify(|status| status.phase = Phase::Disposed);
                if let Some(done) = done {
                    let _ = done.send(());
                }
                return;
            }
            Ended::Failed(reason) => reason,
        };
        // Nothing the runtime reported holds any more: its outputs are down, and it has settled
        // nothing yet.
        watches.stats.send_replace(None);
        watches.outputs.send_modify(|outputs| {
            for state in outputs.values_mut() {
                state.phase = vignette_target::status::ConnectionPhase::RetryWait;
                state.error = Some(format!("the native runtime {reason}"));
            }
        });
        tracing::warn!("the native runtime {reason}");
        if !options.restart.enabled {
            watches.process.send_modify(|process| {
                process.phase = ProcessPhase::Failed;
                process.pid = None;
                process.last_exit = Some(reason.clone());
            });
            watches.status.send_modify(|status| {
                status.phase = Phase::Error;
                status.error = Some(format!("The native runtime {reason}."));
            });
            // Answer a disposal, and nothing else.
            while let Some(request) = requests.recv().await {
                if let Request::Dispose(done) = request {
                    let _ = done.send(());
                    return;
                }
            }
            return;
        }
        if started.elapsed() >= options.restart.healthy {
            attempt = 0;
        }
        attempt += 1;
        restarts += 1;
        let delay =
            options.restart.initial.saturating_mul(2u32.saturating_pow(attempt - 1)).min(options.restart.maximum);
        watches.process.send_modify(|process| {
            process.phase = ProcessPhase::Restarting;
            process.pid = None;
            process.restarts = restarts;
            process.last_exit = Some(reason.clone());
        });
        let desired = watches.status.borrow().revision.desired;
        watches.status.send_replace(TargetStatus {
            phase: Phase::Error,
            error: Some(format!("The native runtime {reason}; starting it again.")),
            revision: vignette_target::status::Revision { desired, settled: None },
            ..TargetStatus::default()
        });
        // Wait, keeping what arrives for the replay; a disposal ends it here.
        let until = tokio::time::Instant::now() + delay;
        loop {
            tokio::select! {
                () = tokio::time::sleep_until(until) => break,
                request = requests.recv() => match request {
                    None => return,
                    Some(Request::Dispose(done)) => {
                        watches.process.send_modify(|process| process.phase = ProcessPhase::Stopped);
                        watches.status.send_modify(|status| status.phase = Phase::Disposed);
                        let _ = done.send(());
                        return;
                    }
                    Some(Request::Configure { config, stats_seconds }) => {
                        replay.configure = Some(Inbound::Configure { config, stats_seconds });
                    }
                    Some(Request::Stream(message, layer)) => replay.record(&message, layer.as_deref()),
                    Some(Request::Layers(layers)) => {
                        set_layers(&watches, &layers);
                        replay.set_layers(layers);
                    }
                },
            }
        }
    }
}

/// One run of the process: replays, then relays requests and reports until it ends.
async fn run(
    options: &NativeProcessOptions,
    mut child: Child,
    requests: &mut mpsc::UnboundedReceiver<Request>,
    replay: &mut Replay,
    watches: &Watches,
) -> Ended {
    let pid = child.id();
    watches.process.send_modify(|process| process.pid = pid);
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill().await;
        return Ended::Failed("started without pipes".into());
    };
    let mut lines = BufReader::new(stdout).lines();
    for line in replay.lines() {
        if write(&mut stdin, &line).await.is_err() {
            return ended(&mut child, "closed its input".into()).await;
        }
    }
    let mut heard = Instant::now();
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            request = requests.recv() => {
                let line = match request {
                    // Every handle is gone: the process goes with them.
                    None => {
                        let _ = child.kill().await;
                        return Ended::Disposed(None);
                    }
                    Some(Request::Dispose(done)) => {
                        drop(stdin);
                        // Read on, so its last status arrives, until it exits or the grace ends.
                        let exit = async {
                            while let Ok(Some(line)) = lines.next_line().await {
                                receive(&line, watches);
                            }
                            child.wait().await
                        };
                        if tokio::time::timeout(options.exit_grace, exit).await.is_err() {
                            tracing::warn!("the native runtime did not exit in time: killing it");
                            let _ = child.kill().await;
                        }
                        return Ended::Disposed(Some(done));
                    }
                    Some(Request::Configure { config, stats_seconds }) => {
                        let message = Inbound::Configure { config, stats_seconds };
                        let line = message.to_line();
                        replay.configure = Some(message);
                        line
                    }
                    Some(Request::Stream(message, layer)) => {
                        replay.record(&message, layer.as_deref());
                        Inbound::Stream { message, layer }.to_line()
                    }
                    Some(Request::Layers(layers)) => {
                        set_layers(watches, &layers);
                        replay.set_layers(layers.clone());
                        Inbound::Layers { layers }.to_line()
                    }
                };
                if write(&mut stdin, &line).await.is_err() {
                    return ended(&mut child, "closed its input".into()).await;
                }
            }
            line = lines.next_line() => match line {
                Ok(Some(line)) => {
                    heard = Instant::now();
                    receive(&line, watches);
                }
                Ok(None) | Err(_) => return ended(&mut child, "closed its output".into()).await,
            },
            _ = ticker.tick() => {
                let stall = options.restart.stall.or_else(|| {
                    replay.stats_seconds().filter(|seconds| seconds.is_finite() && *seconds > 0.0)
                        .map(|seconds| Duration::from_secs_f64(seconds * 3.0).max(Duration::from_secs(10)))
                });
                if options.restart.enabled
                    && let Some(stall) = stall
                    && heard.elapsed() > stall
                {
                    let _ = child.kill().await;
                    return Ended::Failed(format!("reported nothing for {} s", stall.as_secs()));
                }
            }
        }
    }
}

/// The process ended its side unasked: why, once it has exited.
async fn ended(child: &mut Child, what: String) -> Ended {
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
    let exit = match status {
        Ok(Ok(status)) => status.to_string(),
        _ => {
            let _ = child.kill().await;
            "did not exit; killed".to_owned()
        }
    };
    Ended::Failed(format!("{what} ({exit})"))
}

async fn write(stdin: &mut ChildStdin, line: &str) -> std::io::Result<()> {
    stdin.write_all(line.as_bytes()).await?;
    stdin.write_all(b"\n").await?;
    stdin.flush().await
}

/// Publishes one line the runtime wrote.
fn receive(line: &str, watches: &Watches) {
    let message: Outbound = match serde_json::from_str(line) {
        Ok(message) => message,
        Err(error) => {
            tracing::debug!("a line from the native runtime that is not a message ({error}): {line}");
            return;
        }
    };
    match message {
        Outbound::Hello(hello) => {
            if hello.protocol != PROTOCOL {
                tracing::warn!(
                    "the native runtime speaks protocol {}, this driver {PROTOCOL}: messages may be misread",
                    hello.protocol
                );
            }
            watches.process.send_modify(|process| {
                process.phase = ProcessPhase::Running;
                process.hello = Some(hello);
            });
        }
        Outbound::Status { status, layer: None } => {
            watches.status.send_replace(status);
        }
        Outbound::Status { status, layer: Some(id) } => {
            watches.layers.send_modify(|layers| {
                // A layer dropped meanwhile stays dropped.
                if let Some(current) = layers.get_mut(&id) {
                    *current = status;
                }
            });
        }
        Outbound::Outputs { outputs } => {
            watches.outputs.send_replace(outputs);
        }
        Outbound::Stats { stats } => {
            watches.stats.send_replace(Some(stats));
        }
    }
}

/// Keeps a status for each named layer but the plain one, in their order: new ones idle.
fn set_layers(watches: &Watches, layers: &[String]) {
    watches.layers.send_modify(|statuses| {
        let mut next = IndexMap::new();
        for id in layers.iter().filter(|id| !id.is_empty()) {
            let status = statuses.shift_remove(id).unwrap_or_default();
            next.insert(id.clone(), status);
        }
        *statuses = next;
    });
}
