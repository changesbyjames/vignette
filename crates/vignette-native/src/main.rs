//! `vignette-native <stream-url> --output rtsp://…`: follow a show's stream, composite, mix, encode
//! and publish it. SIGINT or SIGTERM (or stdin closing, with `-`) disposes every source and
//! finishes the output; a second signal exits at once.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use vignette_native::{NativeRuntime, OutputOptions};
use vignette_target::TargetStatus;

/// Composite, mix, encode and publish a Vignette show's stream.
#[derive(Parser, Debug)]
#[command(name = "vignette-native", version)]
struct Args {
    /// The stream's URL: server-sent events over `http(s):`, or a `ws(s):` WebSocket. `-` reads
    /// JSON stream messages, one per line, from stdin, and shuts down when stdin closes.
    stream: String,
    /// Where to publish: `rtsp://host:8554/path` (to an RTSP server such as MediaMTX),
    /// `rtmp://…`, `srt://…`, or a file such as `show.mp4`. Without it nothing is encoded.
    #[arg(long, short)]
    output: Option<String>,
    /// Video bitrate in kb/s.
    #[arg(long = "video-bitrate", default_value_t = 6000)]
    video_bitrate: usize,
    /// Audio bitrate in kb/s.
    #[arg(long = "audio-bitrate", default_value_t = 160)]
    audio_bitrate: usize,
    /// FFmpeg's H.264 encoder (default: h264_videotoolbox on macOS, else libx264).
    #[arg(long)]
    encoder: Option<String>,
    /// Keep downloaded assets and the files sources write here (default: vignette/native in the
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

fn main() -> ExitCode {
    let args = Args::parse();
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_env("VIGNETTE_LOG").unwrap_or_else(|_| "warn".into()))
        .init();
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run(args)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

async fn run(args: Args) -> Result<(), Box<dyn std::error::Error>> {
    let mut builder = NativeRuntime::builder();
    if let Some(url) = &args.output {
        let mut output = OutputOptions::new(url);
        output.video_bitrate = args.video_bitrate * 1000;
        output.audio_bitrate = args.audio_bitrate * 1000;
        output.encoder.clone_from(&args.encoder);
        builder = builder.output(output);
    }
    if let Some(dir) = &args.dir {
        builder = builder.dir(dir);
    }
    let runtime = builder.build()?;
    let reporter = tokio::spawn(report(runtime.watch_status(), args.status_json, !args.quiet));
    let mut stdin_closed = None;
    let stream = if args.stream == "-" {
        let (stream, closed) = vignette_target::stream::stdin();
        stdin_closed = Some(closed);
        stream
    } else {
        vignette_target::stream::connect(&args.stream, Default::default())?
    };
    runtime.follow(stream);
    match stdin_closed {
        Some(closed) => {
            tokio::select! {
                () = shutdown_signal() => {}
                _ = closed => {}
            }
        }
        None => shutdown_signal().await,
    }
    tokio::spawn(async {
        shutdown_signal().await;
        std::process::exit(130);
    });
    runtime.shutdown().await;
    reporter.abort();
    Ok(())
}

/// Writes the human status line to stderr and, with `--status-json`, the JSON line to stdout,
/// each only when it changed.
async fn report(mut status: tokio::sync::watch::Receiver<TargetStatus>, json: bool, human: bool) {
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
        let line = current.describe_as("native");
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
    use tokio::signal::unix::{SignalKind, signal};
    let mut terminate = signal(SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate.recv() => {}
    }
}
