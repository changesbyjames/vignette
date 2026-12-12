//! The `vignette-native` command line, as a library: [`main_with`] runs it with extra source plugins
//! linked in, so a crate with plugins builds its own `vignette-native`.
//!
//! `vignette-native <stream-url> --output rtsp://…` follows a show's stream, composites, mixes,
//! encodes and publishes it. SIGINT or SIGTERM (Ctrl+C or the console closing on Windows), or
//! stdin closing with `-`, disposes every source and finishes the outputs; a second signal exits
//! at once.
//!
//! `vignette-native - --control` is driven by another program instead, over the control protocol
//! ([`vignette_native_process::protocol`]): configuration and stream messages on stdin; status,
//! output states and statistics on stdout.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use crate::{Encoding, Gpu, NativeRuntime, OutputConfig, OutputKind, ProgramConfig, SourcePlugin};
use clap::Parser;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use vignette_native_process::protocol::{self, GpuInfo, Hello, Inbound, Outbound};
use vignette_target::TargetStatus;

/// Composite, mix, encode and publish a Vignette show's stream.
#[derive(Parser, Debug)]
#[command(name = "vignette-native", version)]
struct Args {
    /// The stream's URL: server-sent events over `http(s):`, or a `ws(s):` WebSocket. `-` reads
    /// JSON stream messages, one per line, from stdin, and shuts down when stdin closes.
    stream: String,
    /// Where to publish: `rtsp://host:8554/path` (to an RTSP server such as MediaMTX),
    /// `rtmp://…`, `srt://…`, or a file such as `show.mp4`. Repeat it to publish to several.
    /// Without it (or `--record`) nothing is encoded.
    #[arg(long, short)]
    output: Vec<String>,
    /// Also record to a new fragmented MP4 file in this directory.
    #[arg(long, value_name = "DIRECTORY")]
    record: Option<PathBuf>,
    /// The frame size, `<width>x<height>`: the canvas is scaled to it (default: the canvas's).
    #[arg(long, value_parser = parse_size)]
    size: Option<(u32, u32)>,
    /// Frames a second (default: the canvas's, or 30).
    #[arg(long)]
    fps: Option<f64>,
    /// Seconds between keyframes.
    #[arg(long = "keyframe-seconds", default_value_t = 2.0)]
    keyframe_seconds: f64,
    /// Video bitrate in kb/s.
    #[arg(long = "video-bitrate", default_value_t = 6000)]
    video_bitrate: usize,
    /// Audio bitrate in kb/s.
    #[arg(long = "audio-bitrate", default_value_t = 160)]
    audio_bitrate: usize,
    /// Video encoder. Use h264 (default) or hevc for hardware-first FFmpeg selection,
    /// or a specific encoder such as h264_nvenc. All outputs share the chosen codec.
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
    /// A source plugin executable (`vignette_native_process::plugin::serve`), for the kinds it
    /// renders; repeat for more. Later plugins win per kind.
    #[arg(long = "source", value_name = "EXECUTABLE")]
    sources: Vec<PathBuf>,
    /// Do not start Chromium: `browser`, `frame` and `text` sources fail.
    #[arg(long = "no-web")]
    no_web: bool,
    /// Show the program in a window. Closing it closes only the preview.
    #[arg(long)]
    preview: bool,
    /// Write the pipeline's statistics (frame rate, late and dropped frames, drawing, readback and
    /// encoding times, each output's traffic and each source's frame rate) to stderr as a JSON
    /// line every this many seconds.
    #[arg(long, value_name = "SECONDS")]
    stats: Option<f64>,
    /// Be driven over the control protocol: stdin carries configuration and stream messages, and
    /// stdout status, output states and statistics, one JSON message per line. The stream must be
    /// `-`; the configuration comes from stdin, not from these options.
    #[arg(long)]
    control: bool,
}

/// `1920x1080` as (1920, 1080).
fn parse_size(text: &str) -> Result<(u32, u32), String> {
    let (width, height) = text.split_once(['x', 'X']).ok_or("expected <width>x<height>")?;
    let side = |value: &str| {
        value.trim().parse::<u32>().ok().filter(|side| *side >= 2).ok_or("a side is not a whole number of at least 2")
    };
    Ok((side(width)?, side(height)?))
}

impl Args {
    /// The program the options describe.
    fn program(&self) -> ProgramConfig {
        let mut outputs: Vec<OutputConfig> = self
            .output
            .iter()
            .enumerate()
            .map(|(index, url)| OutputConfig {
                id: if index == 0 { "output".to_owned() } else { format!("output-{}", index + 1) },
                kind: OutputKind::Stream { url: url.clone() },
            })
            .collect();
        if let Some(directory) = &self.record {
            outputs
                .push(OutputConfig { id: "record".into(), kind: OutputKind::Record { directory: directory.clone() } });
        }
        let encoding = Encoding {
            width: self.size.map(|(width, _)| width),
            height: self.size.map(|(_, height)| height),
            frame_rate: self.fps,
            video_kbps: u32::try_from(self.video_bitrate).unwrap_or(u32::MAX),
            audio_kbps: u32::try_from(self.audio_bitrate).unwrap_or(u32::MAX),
            keyframe_seconds: self.keyframe_seconds,
            encoder: self.encoder.clone(),
        };
        ProgramConfig { encoding: Some(encoding), outputs }
    }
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
        #[cfg(feature = "web")]
        if let Some(web) = &chromium {
            web.wait(preview.as_ref().map(|_| MAIN_INTERVAL));
            continue;
        }
        std::thread::sleep(MAIN_INTERVAL);
    }
    #[cfg(feature = "web")]
    if let Some(chromium) = chromium {
        chromium.finish();
    }
    worker.join().unwrap_or(ExitCode::FAILURE)
}

/// Keep polling the native preview even when Chromium has no work scheduled.
const MAIN_INTERVAL: std::time::Duration = std::time::Duration::from_millis(4);

async fn run(
    args: Args,
    plugins: Vec<Arc<dyn SourcePlugin>>,
    gpu: Gpu,
    dir: PathBuf,
    preview: Option<crate::preview::PreviewSink>,
    #[cfg(feature = "web")] web: Option<crate::web::WebHost>,
) -> Result<(), Box<dyn std::error::Error>> {
    if args.control && args.stream != "-" {
        return Err("--control reads the stream from stdin: give `-` as the stream".into());
    }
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
    for path in &args.sources {
        let spawned = crate::process_plugin::ProcessPlugin::spawn(path).await.map_err(|error| error.to_string())?;
        for plugin in spawned {
            builder = builder.plugin_arc(plugin);
        }
    }
    #[cfg(feature = "web")]
    if let Some(web) = web {
        builder = builder.web(web);
    }
    if !args.control {
        builder = builder.program(args.program());
    }
    let runtime = builder.build()?;
    if args.control {
        let runtime = Arc::new(runtime);
        let reporter = tokio::spawn(report_control(Arc::clone(&runtime), !args.quiet));
        let closed = follow_control(&runtime);
        tokio::select! {
            () = shutdown_signal() => {}
            () = closed => {}
        }
        exit_on_second_signal();
        // The reader's last configuration may still hold the runtime for a moment.
        let mut shared = runtime;
        let runtime = loop {
            match Arc::try_unwrap(shared) {
                Ok(runtime) => break runtime,
                Err(still) => {
                    shared = still;
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            }
        };
        runtime.shutdown().await;
        // The final status goes out as the runtime's watches close.
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), reporter).await;
        return Ok(());
    }
    let reporter = tokio::spawn(report(runtime.watch_status(), args.status_json, !args.quiet));
    let stats = tokio::spawn(print_stats(runtime.watch_stats()));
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
    exit_on_second_signal();
    runtime.shutdown().await;
    reporter.abort();
    stats.abort();
    Ok(())
}

/// After the first signal, a second exits at once.
fn exit_on_second_signal() {
    tokio::spawn(async {
        shutdown_signal().await;
        std::process::exit(130);
    });
}

/// Writes each statistics report to stderr as one JSON line.
async fn print_stats(mut stats: tokio::sync::watch::Receiver<Option<crate::StatsReport>>) {
    while stats.changed().await.is_ok() {
        let report = stats.borrow_and_update().clone();
        if let Some(report) = report {
            eprintln!("{}", serde_json::json!({ "stats": report }));
        }
    }
}

/// Reads the control protocol from stdin: configurations go to the runtime, layers stack the
/// program, stream messages go to their layer's stream. Resolves when stdin closes. A stream
/// message that is not valid ends its layer's stream with its error, as a malformed SSE record
/// does; a line that is not a message is logged and skipped.
fn follow_control(runtime: &Arc<NativeRuntime>) -> impl std::future::Future<Output = ()> + use<> {
    type Sender =
        tokio::sync::mpsc::Sender<Result<vignette_target::stream::StreamMessage, vignette_target::stream::StreamError>>;
    let follow = |runtime: &NativeRuntime, id: &str| -> Sender {
        let (sender, receiver) = tokio::sync::mpsc::channel(64);
        runtime.follow_layer(id, vignette_target::stream::MessageStream::from_receiver(receiver));
        sender
    };
    let mut streams: std::collections::HashMap<String, Sender> = std::collections::HashMap::new();
    streams.insert(String::new(), follow(runtime, ""));
    let runtime = Arc::clone(runtime);
    async move {
        let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if line.trim().is_empty() {
                continue;
            }
            let value: serde_json::Value = match serde_json::from_str(&line) {
                Ok(value) => value,
                Err(error) => {
                    tracing::warn!("a control line that is not JSON: {error}");
                    continue;
                }
            };
            match value.get("type").and_then(serde_json::Value::as_str) {
                Some("stream") => {
                    let layer = value.get("layer").and_then(serde_json::Value::as_str).unwrap_or_default();
                    let Some(sender) = streams.get(layer) else {
                        tracing::warn!("a stream message for layer {layer:?}, which is not one of the layers");
                        continue;
                    };
                    let message = value.get("message").cloned().unwrap_or_default();
                    let decoded = vignette_target::stream::decode_message_value(message);
                    if sender.send(decoded).await.is_err() {
                        tracing::warn!("the stream ended; a stream message was dropped");
                    }
                }
                Some("layers") => match serde_json::from_value::<Inbound>(value) {
                    Ok(Inbound::Layers { layers }) => {
                        let stacked = Arc::clone(&runtime);
                        let ids = layers.clone();
                        // Starting the pipeline again for another canvas joins threads: off the
                        // reader's task.
                        let _ = tokio::task::spawn_blocking(move || stacked.set_layers(ids)).await;
                        streams.retain(|id, _| layers.contains(id));
                        for id in layers {
                            streams.entry(id.clone()).or_insert_with(|| follow(&runtime, &id));
                        }
                    }
                    Ok(_) => {}
                    Err(error) => tracing::warn!("layers that are not valid: {error}"),
                },
                Some("configure") => match serde_json::from_value::<Inbound>(value) {
                    Ok(Inbound::Configure { config, stats_seconds }) => {
                        let interval = stats_seconds
                            .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
                            .map(std::time::Duration::from_secs_f64);
                        runtime.report_every(interval);
                        let configured = Arc::clone(&runtime);
                        // Restarting the encoder joins threads: off the reader's task.
                        let _ = tokio::task::spawn_blocking(move || configured.configure(config)).await;
                    }
                    Ok(_) => {}
                    Err(error) => tracing::warn!("a configuration that is not valid: {error}"),
                },
                other => tracing::warn!("an unknown control message: {other:?}"),
            }
        }
    }
}

/// Writes the control protocol to stdout: `hello`, then every layer's status, the output states
/// and the statistics whenever each changes; and the human status lines to stderr unless quiet.
async fn report_control(runtime: Arc<NativeRuntime>, human: bool) {
    let mut layers = runtime.watch_layers();
    let mut outputs = runtime.watch_outputs();
    let mut stats = runtime.watch_stats();
    let info = runtime.gpu().adapter.get_info();
    let hello = Outbound::Hello(Hello {
        protocol: protocol::PROTOCOL,
        version: env!("CARGO_PKG_VERSION").to_owned(),
        gpu: Some(GpuInfo { name: info.name.clone(), backend: info.backend.to_str().to_owned() }),
        kinds: runtime.kinds(),
    });
    drop(runtime);
    let mut stdout = tokio::io::stdout();
    let mut write = async |message: Outbound| {
        let mut line = message.to_line();
        line.push('\n');
        let _ = stdout.write_all(line.as_bytes()).await;
        let _ = stdout.flush().await;
    };
    write(hello).await;
    // Watch the current receivers directly. A queued status tagged only with a layer ID
    // could otherwise outlive that layer and describe its replacement.
    let mut watching: Vec<crate::LayerWatch> = Vec::new();
    let mut last_lines: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    layers.mark_changed();
    outputs.mark_changed();
    let mut layers_open = true;
    let (mut outputs_open, mut stats_open) = (true, true);
    // Until every watch closes, which the runtime's shutdown does after its last change.
    loop {
        tokio::select! {
            changed = layers.changed(), if layers_open => {
                if changed.is_err() {
                    layers_open = false;
                    continue;
                }
                let current = layers.borrow_and_update();
                // A remove and re-add can coalesce into one watch change with the same ID.
                watching.retain(|old| current.iter().any(|new| old.status.same_channel(&new.status)));
                last_lines.retain(|id, _| watching.iter().any(|layer| &layer.id == id));
                for layer in current.iter() {
                    if !watching.iter().any(|old| old.status.same_channel(&layer.status)) {
                        let mut layer = layer.clone();
                        layer.status.mark_changed();
                        watching.push(layer);
                    }
                }
            }
            (index, open) = next_status(&mut watching), if !watching.is_empty() => {
                if !open {
                    watching.swap_remove(index);
                    continue;
                }
                let id = watching[index].id.clone();
                let status = watching[index].status.borrow_and_update().clone();
                let label = if id.is_empty() { "native".to_owned() } else { format!("native/{id}") };
                let line = status.describe_as(&label);
                if human && last_lines.get(&id) != Some(&line) {
                    eprintln!("{line}");
                    last_lines.insert(id.clone(), line);
                }
                let layer = (!id.is_empty()).then_some(id);
                write(Outbound::Status { status, layer }).await;
            }
            changed = outputs.changed(), if outputs_open => {
                if changed.is_err() { outputs_open = false; continue; }
                let current = outputs.borrow_and_update().clone();
                write(Outbound::Outputs { outputs: current }).await;
            }
            changed = stats.changed(), if stats_open => {
                if changed.is_err() { stats_open = false; continue; }
                let current = stats.borrow_and_update().clone();
                if let Some(report) = current {
                    write(Outbound::Stats { stats: report }).await;
                }
            }
            else => break,
        }
    }
}

// changed() is cancel safe. Poll only until one receiver is ready so the other watches
// keep their unread changes, including each kernel's last (disposed) status.
async fn next_status(layers: &mut [crate::LayerWatch]) -> (usize, bool) {
    use futures_util::stream::{FuturesUnordered, StreamExt};
    let mut changes: FuturesUnordered<_> = layers
        .iter_mut()
        .enumerate()
        .map(|(index, layer)| async move { (index, layer.status.changed().await.is_ok()) })
        .collect();
    changes.next().await.expect("at least one layer")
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
