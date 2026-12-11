//! The `vignette-obs` command line, as a library: [`main_with`] runs it with extra source plugins
//! linked in, so a Rust project can build its own `vignette-obs` with its plugins compiled in.
//!
//! `vignette-obs <stream-url>` follows a show's stream and converges a local OBS to it, as
//! `vignette obs` does, with the same flags. `vignette-obs - --stack <id>` converges a stack's
//! scene instead ([`vignette_obs::stack`]): each stdin line is a `StackDesired`, as
//! `@strangecyan/vignette/obs`'s `obsStack` writes them. SIGINT or SIGTERM shuts down gracefully (every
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
    /// Never set the program scene: for a show something else puts on air, such as a stack's
    /// layer.
    #[arg(long = "no-program")]
    no_program: bool,
    /// Converge the scene of the stack `<id>`, `vignette/<id>`, instead of following a stream:
    /// the stream must be `-`, and each stdin line gives the stack's layers as JSON,
    /// `{"revision", "layers": [{"show", "scenes", "active"}], "keep"}`. With `--no-program`, the
    /// stack's scene never goes on program.
    #[arg(long, value_name = "ID")]
    stack: Option<String>,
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
    match args.stack.clone() {
        Some(id) => run_stack(args, id).await,
        None => run_stream(args, plugins).await,
    }
}

/// Converges a stack's scene to the layers each stdin line gives, until stdin closes.
async fn run_stack(args: Args, id: String) -> Result<(), Box<dyn std::error::Error>> {
    use tokio::io::AsyncBufReadExt;
    use vignette_obs::stack::{ObsStack, ObsStackOptions, StackDesired};

    if args.stream != "-" {
        return Err("--stack reads its layers from stdin: give '-' as the stream.".into());
    }
    let mut options = ObsStackOptions::new(id, &args.obs_url);
    options.password = args.password.clone();
    options.program = !args.no_program;
    let stack = ObsStack::start(options);
    let reporter =
        tokio::spawn(report_stack(stack.watch_status(), stack.scene().to_owned(), args.status_json, !args.quiet));
    let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    let reading = async {
        while let Ok(Some(line)) = lines.next_line().await {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<StackDesired>(&line) {
                Ok(desired) => stack.set(desired),
                Err(error) => eprintln!("Ignoring a malformed stack line: {error}"),
            }
        }
    };
    tokio::select! {
        () = shutdown_signal() => {}
        () = reading => {}
    }
    tokio::spawn(async {
        shutdown_signal().await;
        std::process::exit(130);
    });
    stack.shutdown().await;
    // The stack's task has ended, closing its status: the reporter writes the last and returns.
    let _ = reporter.await;
    Ok(())
}

/// Writes the stack's status lines, as [`report`] does a runtime's.
async fn report_stack(
    mut status: tokio::sync::watch::Receiver<vignette_obs::stack::StackStatus>,
    scene: String,
    json: bool,
    human: bool,
) {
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
        let line = current.describe(&scene);
        if human && line != last_line {
            eprintln!("{line}");
            last_line = line;
        }
        if status.changed().await.is_err() {
            return;
        }
    }
}

async fn run_stream(args: Args, plugins: Vec<Arc<dyn ObsSourcePlugin>>) -> Result<(), Box<dyn std::error::Error>> {
    let mut builder = ObsRuntime::builder().url(&args.obs_url).program(!args.no_program);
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
        let (stream, closed) = vignette_obs::stream::stdin();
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
