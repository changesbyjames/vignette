//! The `moq` source kind for the Vignette OBS runtime: a stock media source (`ffmpeg_source`)
//! playing RTMP from a local [`moq`](https://github.com/moq-dev/moq) CLI that subscribes to the
//! broadcast and serves it, one relay per source on a free local port.
//!
//! The relay runs `moq` from `PATH`, or the executable named by `VIGNETTE_MOQ_CLI`. It ships as
//! its own plugin executable (`vignette-moq-obs`), which the runtime loads with `--source`; a Rust
//! host can also register [`MoqPlugin`] directly.

use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use vignette_obs::json::JsonObject;
use vignette_obs::plugin::props;
use vignette_obs::stream::Source;
use vignette_obs::{BoxFuture, ObsHandle, ObsInput, ObsSourcePlugin, PluginContext, PluginError, Updated};

/// How long `moq` may take to accept RTMP connections.
const LISTEN_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a relay may take to exit after SIGTERM before it is killed.
#[cfg(unix)]
const TERMINATE_GRACE: Duration = Duration::from_secs(2);
/// The first restart delay; it doubles up to [`MAX_RESTART_DELAY`] while runs keep ending soon.
const RESTART_DELAY: Duration = Duration::from_secs(1);
const MAX_RESTART_DELAY: Duration = Duration::from_secs(10);
/// A run at least this long resets the restart delay.
const STABLE_RUN: Duration = Duration::from_secs(10);
/// How much of a relay's log is kept for messages.
const LOG_TAIL: usize = 2_000;

/// The `moq` plugin.
#[derive(Debug, Default, Clone, Copy)]
pub struct MoqPlugin;

/// The props of a `moq` source, as `@strangecyan/vignette-moq`'s `Moq` defines them.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MoqProps {
    /// The relay.
    pub url: String,
    /// The broadcast's path on the relay.
    pub broadcast: String,
    /// Target end-to-end latency.
    pub latency_ms: u64,
    /// A rendition name, or `auto`.
    pub quality: String,
    /// Stop downloading while the source is off screen.
    pub disable_when_hidden: bool,
}

/// `moq --connect <relay> --broadcast <name> export [--video-name q] rtmp --listen <address> --max-age <latency>ms`.
pub fn relay_args(props: &MoqProps, address: &str) -> Vec<String> {
    let mut args: Vec<String> = ["--connect", &props.url, "--broadcast", &props.broadcast, "export"]
        .iter()
        .map(|arg| (*arg).to_owned())
        .collect();
    if props.quality != "auto" {
        args.extend(["--video-name".to_owned(), props.quality.clone()]);
    }
    args.extend(["rtmp".to_owned(), "--listen".to_owned(), address.to_owned()]);
    args.extend(["--max-age".to_owned(), format!("{}ms", props.latency_ms)]);
    args
}

/// The media source playing a relay's RTMP. `video: false` cannot drop the track: a media source
/// always shows it.
pub fn relay_input(props: &MoqProps, address: &str) -> ObsInput {
    let mut settings = JsonObject::new();
    settings.insert("input".into(), format!("rtmp://{address}/live/{}", encode_uri_component(&props.broadcast)).into());
    settings.insert("is_local_file".into(), false.into());
    // The relay may restart; reconnect quickly rather than after OBS's 10 s default.
    settings.insert("reconnect_delay_sec".into(), 1.into());
    // `moq` subscribes only while a player is connected, so this stops the download too.
    settings.insert("close_when_inactive".into(), props.disable_when_hidden.into());
    ObsInput { kind: "ffmpeg_source".into(), settings, audio: true }
}

/// JavaScript's `encodeURIComponent`.
fn encode_uri_component(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

impl ObsSourcePlugin for MoqPlugin {
    fn kind(&self) -> &str {
        "moq"
    }

    fn create(&self, source: Source, context: PluginContext) -> BoxFuture<'_, Result<Box<dyn ObsHandle>, PluginError>> {
        Box::pin(async move {
            let moq: MoqProps = props(&source)?;
            let address = format!("127.0.0.1:{}", context.port().await?);
            let relay = Relay::start(source.id.clone(), relay_args(&moq, &address), &address, context.cancel()).await?;
            Ok(Box::new(MoqHandle { source_id: source.id, props: moq, address, relay, context }) as Box<dyn ObsHandle>)
        })
    }
}

/// One source's relay. The relay restarts on the same port only when what it subscribes to
/// changes, so the OBS input keeps its settings and OBS reconnects by itself.
struct MoqHandle {
    source_id: String,
    props: MoqProps,
    address: String,
    relay: Relay,
    context: PluginContext,
}

impl ObsHandle for MoqHandle {
    fn input(&self) -> ObsInput {
        relay_input(&self.props, &self.address)
    }

    fn update(&mut self, source: Source) -> BoxFuture<'_, Result<Updated, PluginError>> {
        Box::pin(async move {
            let next: MoqProps = props(&source)?;
            let same = relay_args(&self.props, &self.address) == relay_args(&next, &self.address);
            self.props = next;
            if !same {
                self.relay.stop().await;
                self.relay = Relay::start(
                    self.source_id.clone(),
                    relay_args(&self.props, &self.address),
                    &self.address,
                    self.context.cancel(),
                )
                .await?;
            }
            Ok(Updated::Applied)
        })
    }

    fn dispose(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let mut handle = self;
            handle.relay.stop().await;
        })
    }
}

/// A supervised `moq` relay.
struct Relay {
    stop: CancellationToken,
    task: Option<JoinHandle<()>>,
}

/// A running `moq` and the tail of its log.
struct Running {
    child: Child,
    started: Instant,
    log: Arc<Mutex<String>>,
}

impl Running {
    fn tail(&self) -> String {
        self.log.lock().map(|log| log.trim().to_owned()).unwrap_or_default()
    }
}

impl Relay {
    /// Starts `moq` and returns once its RTMP listener accepts connections. Fails when `moq` is
    /// missing or exits first. Afterwards an unexpected exit restarts it, waiting 1 s and doubling
    /// up to 10 s while runs keep ending within 10 s, until [`Relay::stop`] or `cancel`.
    async fn start(
        source_id: String,
        args: Vec<String>,
        address: &str,
        cancel: &CancellationToken,
    ) -> Result<Self, PluginError> {
        let command = std::env::var("VIGNETTE_MOQ_CLI").unwrap_or_else(|_| "moq".into());
        let mut running = spawn(&command, &args)?;
        if let Err(error) = listening(&mut running, address).await {
            terminate(&mut running.child).await;
            return Err(error);
        }
        let stop = cancel.child_token();
        let task = tokio::spawn(supervise(source_id, command, args, running, stop.clone()));
        Ok(Self { stop, task: Some(task) })
    }

    async fn stop(&mut self) {
        self.stop.cancel();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

fn spawn(command: &str, args: &[String]) -> Result<Running, PluginError> {
    let mut child = Command::new(command)
        .args(args)
        // Plain log lines: they end up in error messages.
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                PluginError::new(format!(
                    "The '{command}' executable was not found. Install moq-cli (https://github.com/moq-dev/moq) or set VIGNETTE_MOQ_CLI."
                ))
            } else {
                PluginError::new(error.to_string())
            }
        })?;
    let log = Arc::new(Mutex::new(String::new()));
    if let Some(mut stderr) = child.stderr.take() {
        let log = Arc::clone(&log);
        tokio::spawn(async move {
            let mut buffer = [0u8; 1024];
            while let Ok(read) = stderr.read(&mut buffer).await {
                if read == 0 {
                    break;
                }
                if let Ok(mut log) = log.lock() {
                    log.push_str(&String::from_utf8_lossy(&buffer[..read]));
                    let excess = log.len().saturating_sub(LOG_TAIL);
                    if excess > 0 {
                        let cut = (excess..log.len()).find(|index| log.is_char_boundary(*index)).unwrap_or(log.len());
                        log.drain(..cut);
                    }
                }
            }
        });
    }
    Ok(Running { child, started: Instant::now(), log })
}

/// Resolves once `address` accepts a TCP connection; fails if `moq` exits first or takes too long.
async fn listening(running: &mut Running, address: &str) -> Result<(), PluginError> {
    let deadline = Instant::now() + LISTEN_TIMEOUT;
    loop {
        if let Ok(Some(status)) = running.child.try_wait() {
            return Err(PluginError::new(format!("moq exited with {status} before serving RTMP. {}", running.tail())));
        }
        if tokio::net::TcpStream::connect(address).await.is_ok() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(PluginError::new(format!("moq did not listen on {address} within 10 s. {}", running.tail())));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Restarts the relay whenever it exits, until `stop`; then terminates it.
async fn supervise(
    source_id: String,
    command: String,
    args: Vec<String>,
    mut running: Running,
    stop: CancellationToken,
) {
    let mut delay = RESTART_DELAY;
    loop {
        let status = tokio::select! {
            () = stop.cancelled() => {
                terminate(&mut running.child).await;
                return;
            }
            status = running.child.wait() => status,
        };
        if running.started.elapsed() >= STABLE_RUN {
            delay = RESTART_DELAY;
        }
        let reason = match status {
            Ok(status) => status.to_string(),
            Err(error) => error.to_string(),
        };
        eprintln!(
            "@strangecyan/vignette-moq: relay for source '{source_id}' exited ({reason}); restarting in {} s. {}",
            delay.as_secs(),
            running.tail()
        );
        tokio::select! {
            () = stop.cancelled() => return,
            () = tokio::time::sleep(delay) => {}
        }
        delay = (delay * 2).min(MAX_RESTART_DELAY);
        running = match spawn(&command, &args) {
            Ok(next) => next,
            Err(error) => {
                eprintln!("@strangecyan/vignette-moq: relay for source '{source_id}' could not restart: {error}");
                return;
            }
        };
    }
}

/// SIGTERM, then SIGKILL if `child` has not exited within 2 s. Windows has no SIGTERM: it is
/// killed at once.
async fn terminate(child: &mut Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        use nix::sys::signal::{Signal, kill};
        use nix::unistd::Pid;
        let _ = kill(Pid::from_raw(pid as i32), Signal::SIGTERM);
        if tokio::time::timeout(TERMINATE_GRACE, child.wait()).await.is_ok() {
            return;
        }
    }
    let _ = child.kill().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn props(quality: &str) -> MoqProps {
        MoqProps {
            url: "https://cdn.moq.dev/demo".into(),
            broadcast: "bbb.hang".into(),
            latency_ms: 250,
            quality: quality.into(),
            disable_when_hidden: false,
        }
    }

    #[test]
    fn relays_with_the_moq_cli_arguments_and_a_media_source() {
        assert_eq!(
            relay_args(&props("hd"), "127.0.0.1:4000").join(" "),
            "--connect https://cdn.moq.dev/demo --broadcast bbb.hang export --video-name hd rtmp --listen 127.0.0.1:4000 --max-age 250ms"
        );
        assert!(!relay_args(&props("auto"), "127.0.0.1:4000").contains(&"--video-name".to_owned()));
        let input = relay_input(&props("auto"), "127.0.0.1:4000");
        assert_eq!(input.kind, "ffmpeg_source");
        assert_eq!(input.settings["input"], "rtmp://127.0.0.1:4000/live/bbb.hang");
        assert_eq!(encode_uri_component("a b/c"), "a%20b%2Fc");
    }

    #[tokio::test]
    async fn says_when_the_moq_cli_is_missing() {
        let error = match spawn("/nonexistent/moq", &[]) {
            Ok(_) => panic!("a missing executable starts nothing"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("'/nonexistent/moq' executable was not found"), "{error}");
    }
}
