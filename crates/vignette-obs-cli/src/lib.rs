//! The `vignette-obs` command line, as a library: [`main_with`] runs it with extra source plugins
//! linked in, so a Rust project can build its own `vignette-obs` with its plugins compiled in.
//!
//! `vignette-obs <stream-url>` follows a show's stream and converges a local OBS to it, as
//! `vignette obs` does, with the same flags. SIGINT or SIGTERM shuts down gracefully (every
//! source's handle is disposed while OBS is still connected); a second signal exits at once.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::Parser;
use vignette_obs::process_plugin::ProcessPlugin;
use vignette_obs::{ObsRuntime, ObsSourcePlugin};

/// Converge the local OBS to a stream (SSE or WebSocket URL).
#[derive(Parser, Debug)]
#[command(name = "vignette-obs", version)]
struct Args {
    /// The stream's URL: server-sent events over `http(s):`, or a `ws(s):` WebSocket. `-` reads
    /// JSON stream messages, one per line, from stdin, and shuts down when stdin closes: how
    /// `@strangecyan/vignette/obs` runs this binary.
    stream: String,
    /// obs-websocket URL.
    #[arg(long = "obs-url", default_value = "ws://127.0.0.1:4455")]
    obs_url: String,
    /// obs-websocket password.
    #[arg(long)]
    password: Option<String>,
    /// Load an OBS source plugin: a plugin executable speaking the plugin protocol. Repeatable.
    #[arg(long = "source")]
    sources: Vec<String>,
    /// Keep the files OBS loads here, such as downloaded assets (default: vignette/obs in the
    /// user's cache directory).
    #[arg(long)]
    dir: Option<PathBuf>,
    /// Also write each status change to stdout as one JSON line, for tools.
    #[arg(long = "status-json")]
    status_json: bool,
    /// Write no status line to stderr (warnings and errors still go there).
    #[arg(long)]
    quiet: bool,
}

/// Runs the command line with `plugins` registered after the built-ins (so they win per kind) and
/// before any `--source` plugins.
pub fn main_with(plugins: Vec<Arc<dyn ObsSourcePlugin>>) -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(cli(plugins))
}

async fn cli(plugins: Vec<Arc<dyn ObsSourcePlugin>>) -> ExitCode {
    let args = Args::parse();
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_env("VIGNETTE_LOG").unwrap_or_else(|_| "warn".into()))
        .init();
    match run(args, plugins).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

async fn run(args: Args, plugins: Vec<Arc<dyn ObsSourcePlugin>>) -> Result<(), Box<dyn std::error::Error>> {
    let mut builder = ObsRuntime::builder().url(&args.obs_url);
    for plugin in plugins {
        builder = builder.plugin_arc(plugin);
    }
    if let Some(password) = &args.password {
        builder = builder.password(password);
    }
    if let Some(dir) = &args.dir {
        builder = builder.dir(dir);
    }
    let cwd = std::env::current_dir()?;
    for spec in &args.sources {
        for plugin in ProcessPlugin::spawn(spec, &cwd).await? {
            builder = builder.plugin_arc(plugin);
        }
    }
    let runtime = builder.build()?;
    let reporter = tokio::spawn(report(runtime.watch_status(), args.status_json, !args.quiet));
    let mut stdin_closed: Option<tokio::sync::oneshot::Receiver<()>> = None;
    let stream = if args.stream == "-" {
        let (stream, closed) = stdin_stream();
        stdin_closed = Some(closed);
        stream
    } else {
        vignette_obs::stream::connect(&args.stream, Default::default())?
    };
    let following = runtime.follow(stream);

    match stdin_closed {
        // The host closing stdin is the shutdown signal, on every platform; signals still work.
        Some(closed) => {
            tokio::select! {
                () = shutdown_signal() => {}
                _ = closed => {}
            }
        }
        None => shutdown_signal().await,
    }
    // A second signal exits at once.
    tokio::spawn(async {
        shutdown_signal().await;
        std::process::exit(130);
    });
    drop(following);
    runtime.shutdown().await;
    reporter.abort();
    Ok(())
}

/// Stream messages from stdin, one JSON message per line, and a receiver that fires when stdin
/// closes. A malformed line ends the stream with its error, as a malformed SSE record does.
fn stdin_stream() -> (vignette_obs::stream::MessageStream, tokio::sync::oneshot::Receiver<()>) {
    use tokio::io::AsyncBufReadExt;
    let (sender, receiver) = tokio::sync::mpsc::channel(64);
    let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if line.trim().is_empty() {
                continue;
            }
            let message = vignette_obs::stream::decode_message(&line);
            let malformed = message.is_err();
            if sender.send(message).await.is_err() || malformed {
                break;
            }
        }
        // Keep reading after a malformed line ends the stream, so closing stdin still shuts down.
        while let Ok(Some(_)) = lines.next_line().await {}
        let _ = closed_tx.send(());
    });
    (vignette_obs::stream::MessageStream::from_receiver(receiver), closed_rx)
}

/// Writes the human status line to stderr and, with `--status-json`, the JSON line to stdout,
/// each only when it changed.
async fn report(mut status: tokio::sync::watch::Receiver<vignette_obs::TargetStatus>, json: bool, human: bool) {
    use std::io::Write as _;
    let mut last_line = String::new();
    let mut last_json = String::new();
    loop {
        let current = status.borrow_and_update().clone();
        if json {
            let line = current.to_json_line();
            if line != last_json {
                let mut stdout = std::io::stdout().lock();
                let _ = writeln!(stdout, "{line}");
                let _ = stdout.flush();
                last_json = line;
            }
        }
        let line = current.describe();
        if human && line != last_line {
            eprintln!("{line}");
            last_line = line;
        }
        if status.changed().await.is_err() {
            return;
        }
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
