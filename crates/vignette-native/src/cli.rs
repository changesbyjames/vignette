//! The `vignette-native` command line, as a library: [`main_with`] runs it with extra source plugins
//! linked in, so a crate with plugins builds its own `vignette-native`.
//!
//! `vignette-native <stream-url> --output rtsp://…` follows a show's stream, composites, mixes,
//! encodes and publishes it. SIGINT or SIGTERM (Ctrl+C or the console closing on Windows), or
//! stdin closing with `-`, disposes every source and finishes the output; a second signal exits
//! at once.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use crate::{Gpu, NativeRuntime, OutputOptions, SourcePlugin};
use clap::Parser;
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
    /// FFmpeg's H.264 encoder, such as `h264_nvenc` (default: h264_videotoolbox on macOS;
    /// elsewhere the first of NVENC, Quick Sync, AMF, Media Foundation (Windows) and OpenH264
    /// that opens).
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
    /// Do not start Chromium: `browser`, `frame` and `text` sources fail.
    #[arg(long = "no-web")]
    no_web: bool,
    /// Show the program in a window. Closing it closes only the preview.
    #[arg(long)]
    preview: bool,
    /// Write the pipeline's statistics (frame rate, late and dropped frames, drawing, readback and
    /// encoding times) to stderr as a JSON line every this many seconds.
    #[arg(long, value_name = "SECONDS")]
    stats: Option<f64>,
}

/// Runs the command line with `plugins` registered after the built-ins, so they win per kind.
/// Chromium, when there is one, runs on the calling thread: call this from `main`.
pub fn main_with(plugins: Vec<Arc<dyn SourcePlugin>>) -> ExitCode {
    let args = Args::parse();
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_env("VIGNETTE_LOG").unwrap_or_else(|_| "warn".into()))
        .init();
    let gpu = match Gpu::new() {
        Ok(gpu) => gpu,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    let dir = args.dir.clone().unwrap_or_else(crate::default_dir);

    // Chromium runs on the main thread; everything else on a worker.
    #[cfg(feature = "web")]
    let (web, chromium) = if args.no_web {
        (None, None)
    } else {
        match crate::web::start(gpu.clone(), &dir) {
            Ok((host, chromium)) => (Some(host), Some(chromium)),
            Err(error) => {
                tracing::warn!("{error}; browser, frame and text sources will fail");
                (None, None)
            }
        }
    };
    #[cfg(feature = "web")]
    let web_started = chromium.is_some();
    #[cfg(not(feature = "web"))]
    let web_started = false;
    // The preview opens after Chromium starts; Chromium's pump then delivers its events.
    let (mut preview, preview_sink) = if args.preview {
        match crate::preview::Preview::new(&gpu, "Vignette Native", !web_started) {
            Ok((preview, sink)) => (Some(preview), Some(sink)),
            Err(error) => {
                tracing::warn!("no preview: {error}");
                (None, None)
            }
        }
    } else {
        (None, None)
    };
    #[cfg(feature = "web")]
    let stop_web = web.clone();
    let worker = std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(error) => {
                eprintln!("{error}");
                return ExitCode::FAILURE;
            }
        };
        #[cfg(feature = "web")]
        let result = runtime.block_on(run(args, plugins, gpu, dir, preview_sink, web));
        #[cfg(not(feature = "web"))]
        let result = runtime.block_on(run(args, plugins, gpu, dir, preview_sink));
        #[cfg(feature = "web")]
        if let Some(web) = stop_web {
            web.shutdown();
        }
        match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        }
    });
    // The main thread: Chromium and the preview window, until the worker is done (and Chromium,
    // which the worker shuts down, has closed its pages).
    #[cfg(feature = "web")]
    let mut chromium = chromium;
    loop {
        #[cfg(feature = "web")]
        let web_running = chromium.as_mut().is_some_and(crate::web::Chromium::step);
        #[cfg(not(feature = "web"))]
        let web_running = false;
        if let Some(window) = preview.as_mut()
            && !window.pump()
        {
            preview = None;
        }
        // Nothing left for the main thread, or the worker is done and Chromium has closed.
        if !web_running && (preview.is_none() || worker.is_finished()) {
            break;
        }
        std::thread::sleep(MAIN_INTERVAL);
    }
    #[cfg(feature = "web")]
    if let Some(chromium) = chromium {
        chromium.finish();
    }
    worker.join().unwrap_or(ExitCode::FAILURE)
}

/// How often the main thread pumps Chromium and the preview.
const MAIN_INTERVAL: std::time::Duration = std::time::Duration::from_millis(4);

async fn run(
    args: Args,
    plugins: Vec<Arc<dyn SourcePlugin>>,
    gpu: Gpu,
    dir: PathBuf,
    preview: Option<crate::preview::PreviewSink>,
    #[cfg(feature = "web")] web: Option<crate::web::WebHost>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut builder = NativeRuntime::builder().gpu(gpu).dir(dir);
    if let Some(seconds) = args.stats.filter(|seconds| seconds.is_finite() && *seconds > 0.0) {
        builder = builder.stats(std::time::Duration::from_secs_f64(seconds));
    }
    if let Some(preview) = preview {
        builder = builder.preview(preview);
    }
    for plugin in plugins {
        builder = builder.plugin_arc(plugin);
    }
    #[cfg(feature = "web")]
    if let Some(web) = web {
        builder = builder.web(web);
    }
    if let Some(url) = &args.output {
        let mut output = OutputOptions::new(url);
        output.video_bitrate = args.video_bitrate * 1000;
        output.audio_bitrate = args.audio_bitrate * 1000;
        output.encoder.clone_from(&args.encoder);
        builder = builder.output(output);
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

#[cfg(unix)]
async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut terminate = signal(SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate.recv() => {}
    }
}

/// Ctrl+C, or the console closing (Ctrl+Break, the window closed, logoff, shutdown).
#[cfg(windows)]
async fn shutdown_signal() {
    use tokio::signal::windows;
    let (Ok(mut close), Ok(mut brk), Ok(mut shutdown)) =
        (windows::ctrl_close(), windows::ctrl_break(), windows::ctrl_shutdown())
    else {
        let _ = tokio::signal::ctrl_c().await;
        return;
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = close.recv() => {}
        _ = brk.recv() => {}
        _ = shutdown.recv() => {}
    }
}
