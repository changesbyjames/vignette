//! The program's outputs: one video and AAC encode through FFmpeg's libraries, feeding any number
//! of outputs. Each output is its own muxer on its own thread, with its own queue: it joins at a
//! keyframe (one is forced when it opens), opens again after a failure (a stream reconnects, a
//! recording starts a new file), and when it falls behind drops to the next keyframe, without
//! holding up the others.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use ffmpeg_next as ffmpeg;
use indexmap::IndexMap;
use tokio::sync::watch;
use vignette_native_process::protocol::{OutputConfig, OutputKind, OutputState, OutputStats};
use vignette_target::status::{Connection, ConnectionPhase};

use crate::audio::{BLOCK_FRAMES, SAMPLE_RATE};
use crate::compositor::Nv12Frame;
use crate::stats::Stats;

/// Video timestamps are in 1/90000 s.
pub(crate) const VIDEO_TIME_BASE: i32 = 90_000;
/// How long a failed output, or a failed encoder, waits before opening again.
const RETRY_DELAY: Duration = Duration::from_secs(2);
/// Encoded packets an output may have queued: several seconds of video and audio.
const QUEUE: usize = 512;

/// How the encoders are set up.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EncoderSettings {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) frame_rate: f64,
    /// Bits per second.
    pub(crate) video_bitrate: usize,
    /// Bits per second.
    pub(crate) audio_bitrate: usize,
    pub(crate) keyframe_seconds: f64,
    /// An FFmpeg encoder name, or `hevc` for HEVC selection. Defaults to H.264.
    pub(crate) encoder: Option<String>,
}

/// What the compositor and the mixer send the encoder.
#[derive(Debug)]
pub(crate) enum Media {
    /// A frame, at `pts` in 1/90000 s from the pipeline's start.
    Video { pts: i64, frame: Nv12Frame },
    /// A block of [`BLOCK_FRAMES`] stereo frames, at `pts` samples from the pipeline's start.
    Audio { pts: i64, samples: Vec<[f32; 2]> },
}

// ---- Output states ------------------------------------------------------------------------------

/// Every output's state, published by ID in the configuration's order; the first stream output's is
/// also the target status's connection. Outlives pipelines.
pub(crate) struct Board {
    /// Each output's state, under the token of the output that owns the entry, so a closed
    /// output's late reports do not overwrite the next one's.
    entries: Mutex<IndexMap<String, (u64, OutputState)>>,
    states: watch::Sender<IndexMap<String, OutputState>>,
    connection: watch::Sender<Option<Connection>>,
    /// The first stream output's ID.
    primary: Mutex<Option<String>>,
}

impl Board {
    pub(crate) fn new(connection: watch::Sender<Option<Connection>>) -> Arc<Self> {
        Arc::new(Self {
            entries: Mutex::new(IndexMap::new()),
            states: watch::Sender::new(IndexMap::new()),
            connection,
            primary: Mutex::new(None),
        })
    }

    /// Every output's state, as it changes.
    pub(crate) fn watch(&self) -> watch::Receiver<IndexMap<String, OutputState>> {
        self.states.subscribe()
    }

    /// The outputs now configured, in order: an output new to the board starts `connecting`.
    fn arrange(&self, outputs: &[(String, u64, bool)]) {
        let mut entries = self.entries.lock().expect("output states");
        let mut arranged = IndexMap::new();
        for (id, token, _) in outputs {
            let state = match entries.swap_remove(id) {
                Some((known, state)) if known == *token => state,
                _ => connecting(None),
            };
            arranged.insert(id.clone(), (*token, state));
        }
        *entries = arranged;
        let primary = outputs.iter().find(|(_, _, stream)| *stream).map(|(id, _, _)| id.clone());
        self.publish(&entries, primary.as_deref());
    }

    /// Sets an output's state, if it still owns its entry.
    fn set(&self, id: &str, token: u64, state: OutputState) {
        let mut entries = self.entries.lock().expect("output states");
        match entries.get_mut(id) {
            Some((owner, current)) if *owner == token => {
                if *current == state {
                    return;
                }
                *current = state;
            }
            _ => return,
        }
        let primary = self.primary.lock().expect("primary").clone();
        self.publish(&entries, primary.as_deref());
    }

    fn publish(&self, entries: &IndexMap<String, (u64, OutputState)>, primary: Option<&str>) {
        *self.primary.lock().expect("primary") = primary.map(str::to_owned);
        let states: IndexMap<String, OutputState> =
            entries.iter().map(|(id, (_, state))| (id.clone(), state.clone())).collect();
        let connection = primary
            .and_then(|id| states.get(id))
            .map(|state| Connection { phase: state.phase, error: state.error.clone() });
        self.connection.send_if_modified(|current| {
            let changed = *current != connection;
            *current = connection;
            changed
        });
        self.states.send_if_modified(|current| {
            let changed = *current != states;
            *current = states;
            changed
        });
    }
}

fn connecting(file: Option<PathBuf>) -> OutputState {
    OutputState { phase: ConnectionPhase::Connecting, error: None, file }
}

// ---- The outputs --------------------------------------------------------------------------------

/// One encoded packet, in its encoder's time base (video 1/90000 s, audio 1/48000 s), from the
/// encoders of `generation`.
struct Encoded {
    video: bool,
    key: bool,
    generation: u64,
    packet: ffmpeg::Packet,
}

/// What an output muxes: the open encoders' codecs and parameters.
struct CodecSetup {
    generation: u64,
    parts: Mutex<CodecParts>,
}

struct CodecParts {
    video_codec: ffmpeg::Codec,
    video: ffmpeg::codec::Parameters,
    audio_codec: ffmpeg::Codec,
    audio: ffmpeg::codec::Parameters,
}

/// What the encoder and every output share.
struct Hub {
    /// The open encoders' setup; none until they open, or after they fail.
    setup: Mutex<Option<Arc<CodecSetup>>>,
    /// Set to have the encoder make the next frame a keyframe.
    keyframe: AtomicBool,
    board: Arc<Board>,
}

impl Hub {
    fn setup(&self) -> Option<Arc<CodecSetup>> {
        self.setup.lock().expect("codec setup").clone()
    }
}

/// One output: its configuration, its queue, and its traffic.
struct Sink {
    config: OutputConfig,
    token: u64,
    sender: Mutex<Option<SyncSender<Arc<Encoded>>>>,
    queued: AtomicUsize,
    peak: AtomicUsize,
    bytes: AtomicU64,
    reported: AtomicU64,
    dropped: AtomicU64,
    /// Dropping packets until the next keyframe, after its queue filled.
    dropping: AtomicBool,
}

static TOKENS: AtomicU64 = AtomicU64::new(1);

/// The encoder's audience: the outputs, and what they share with it.
pub(crate) struct Outputs {
    hub: Arc<Hub>,
    sinks: Mutex<Vec<Arc<Sink>>>,
    /// Every output's thread, closed or not, joined by [`Outputs::close`].
    threads: Mutex<Vec<JoinHandle<()>>>,
    active: AtomicBool,
    /// The FFmpeg video encoder that opened.
    encoder: Mutex<Option<String>>,
}

impl Outputs {
    pub(crate) fn new(board: Arc<Board>) -> Arc<Self> {
        Arc::new(Self {
            hub: Arc::new(Hub { setup: Mutex::new(None), keyframe: AtomicBool::new(false), board }),
            sinks: Mutex::new(Vec::new()),
            threads: Mutex::new(Vec::new()),
            active: AtomicBool::new(false),
            encoder: Mutex::new(None),
        })
    }

    /// Whether any output wants the program: without one, nothing is read back or encoded.
    pub(crate) fn active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    /// The FFmpeg video encoder in use, once one opened.
    pub(crate) fn encoder(&self) -> Option<String> {
        self.encoder.lock().expect("encoder").clone()
    }

    /// Converges to `configs`: an output whose configuration is unchanged keeps going, the others
    /// finish, and new ones open. A repeated ID is ignored after its first.
    pub(crate) fn set(&self, configs: &[OutputConfig]) {
        let mut sinks = self.sinks.lock().expect("outputs");
        let mut kept: Vec<Arc<Sink>> = Vec::new();
        let mut opened = false;
        for config in configs {
            if kept.iter().any(|sink| sink.config.id == config.id) {
                tracing::warn!("output '{}' is configured twice; the first is used", config.id);
                continue;
            }
            if let Some(index) = sinks.iter().position(|sink| sink.config == *config) {
                kept.push(sinks.remove(index));
                continue;
            }
            kept.push(self.open(config.clone()));
            opened = true;
        }
        // What is left is no longer configured: its queue closes, and it finishes.
        for sink in sinks.drain(..) {
            sink.sender.lock().expect("sender").take();
        }
        let arranged: Vec<(String, u64, bool)> = kept
            .iter()
            .map(|sink| (sink.config.id.clone(), sink.token, matches!(sink.config.kind, OutputKind::Stream { .. })))
            .collect();
        self.hub.board.arrange(&arranged);
        self.active.store(!kept.is_empty(), Ordering::Relaxed);
        if opened {
            self.hub.keyframe.store(true, Ordering::Relaxed);
        }
        *sinks = kept;
    }

    fn open(&self, config: OutputConfig) -> Arc<Sink> {
        let (sender, receiver) = std::sync::mpsc::sync_channel(QUEUE);
        let sink = Arc::new(Sink {
            config,
            token: TOKENS.fetch_add(1, Ordering::Relaxed),
            sender: Mutex::new(Some(sender)),
            queued: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            bytes: AtomicU64::new(0),
            reported: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            dropping: AtomicBool::new(false),
        });
        let (running, hub) = (Arc::clone(&sink), Arc::clone(&self.hub));
        let thread = std::thread::Builder::new()
            .name(format!("vignette-output-{}", sink.config.id))
            .spawn(move || run_sink(&running, &receiver, &hub))
            .expect("spawn an output thread");
        self.threads.lock().expect("output threads").push(thread);
        sink
    }

    /// Sends a packet to every output; one whose queue is full drops it, and everything after it
    /// until the next keyframe, which it asks for.
    fn broadcast(&self, encoded: &Arc<Encoded>) {
        let keyframe = encoded.video && encoded.key;
        for sink in self.sinks.lock().expect("outputs").iter() {
            if sink.dropping.load(Ordering::Relaxed) && !keyframe {
                sink.dropped.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            let sender = sink.sender.lock().expect("sender");
            let Some(sender) = sender.as_ref() else { continue };
            // Counted before sending, so the output's thread never sees it below zero.
            let queued = sink.queued.fetch_add(1, Ordering::Relaxed) + 1;
            match sender.try_send(Arc::clone(encoded)) {
                Ok(()) => {
                    sink.peak.fetch_max(queued, Ordering::Relaxed);
                    sink.dropping.store(false, Ordering::Relaxed);
                }
                Err(TrySendError::Full(_)) => {
                    sink.queued.fetch_sub(1, Ordering::Relaxed);
                    sink.peak.store(QUEUE, Ordering::Relaxed);
                    sink.dropped.fetch_add(1, Ordering::Relaxed);
                    if !sink.dropping.swap(true, Ordering::Relaxed) {
                        tracing::warn!("output '{}' is behind: dropping to the next keyframe", sink.config.id);
                        self.hub.keyframe.store(true, Ordering::Relaxed);
                    }
                }
                Err(TrySendError::Disconnected(_)) => {
                    sink.queued.fetch_sub(1, Ordering::Relaxed);
                }
            }
        }
    }

    /// Each output's traffic since the last call, `seconds` ago, in the configuration's order.
    pub(crate) fn stats(&self, seconds: f64) -> IndexMap<String, OutputStats> {
        let seconds = seconds.max(1e-3);
        self.sinks
            .lock()
            .expect("outputs")
            .iter()
            .map(|sink| {
                let bytes = sink.bytes.load(Ordering::Relaxed);
                let since = bytes.saturating_sub(sink.reported.swap(bytes, Ordering::Relaxed));
                let peak = sink.peak.swap(sink.queued.load(Ordering::Relaxed), Ordering::Relaxed);
                let stats = OutputStats {
                    bytes,
                    bitrate: (since as f64 * 8.0 / seconds).round(),
                    congestion: ((peak as f64 / QUEUE as f64).min(1.0) * 1000.0).round() / 1000.0,
                    dropped: sink.dropped.swap(0, Ordering::Relaxed),
                };
                (sink.config.id.clone(), stats)
            })
            .collect()
    }

    /// Closes every output, finishing streams and files, and waits for them; their states become
    /// `closed`.
    pub(crate) fn close(&self) {
        let sinks: Vec<Arc<Sink>> = self.sinks.lock().expect("outputs").drain(..).collect();
        for sink in &sinks {
            sink.sender.lock().expect("sender").take();
        }
        self.active.store(false, Ordering::Relaxed);
        for thread in self.threads.lock().expect("output threads").drain(..) {
            let _ = thread.join();
        }
        for sink in &sinks {
            self.hub.board.set(
                &sink.config.id,
                sink.token,
                OutputState { phase: ConnectionPhase::Closed, error: None, file: None },
            );
        }
    }

    /// The encoders opened, as `setup`, with the encoder `name`.
    fn ready(&self, setup: CodecSetup, name: Option<String>) {
        *self.hub.setup.lock().expect("codec setup") = Some(Arc::new(setup));
        *self.encoder.lock().expect("encoder") = name;
        self.hub.keyframe.store(true, Ordering::Relaxed);
    }

    /// The encoders failed: every output waits for them to open again.
    fn failed(&self, error: &str) {
        self.hub.setup.lock().expect("codec setup").take();
        for sink in self.sinks.lock().expect("outputs").iter() {
            self.hub.board.set(
                &sink.config.id,
                sink.token,
                OutputState { phase: ConnectionPhase::RetryWait, error: Some(error.to_owned()), file: None },
            );
        }
    }
}

// ---- The encoder --------------------------------------------------------------------------------

/// Starts the encoder thread. It ends, flushing the encoders into the outputs, when every sender
/// of `media` is dropped; then [`Outputs::close`] finishes the outputs.
pub(crate) fn spawn(
    settings: EncoderSettings,
    media: Receiver<Media>,
    outputs: Arc<Outputs>,
    stats: Arc<Stats>,
) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("vignette-encoder".into())
        .spawn(move || encode(&settings, &media, &outputs, &stats))
        .expect("spawn the encoder thread")
}

fn encode(settings: &EncoderSettings, media: &Receiver<Media>, outputs: &Outputs, stats: &Stats) {
    if let Err(error) = ffmpeg::init() {
        tracing::error!("FFmpeg: {error}");
        outputs.failed(&error.to_string());
        while media.recv().is_ok() {}
        return;
    }
    ffmpeg::format::network::init();
    // The encoder that opened, kept for every later opening.
    let mut name = settings.encoder.clone();
    let mut encoders: Option<Encoders> = None;
    let mut generation = 0u64;
    let mut retry_at: Option<Instant> = None;
    while let Ok(item) = media.recv() {
        // Nothing to encode for: the encoders stay as they are, and frames go by.
        if !outputs.active() {
            continue;
        }
        if encoders.is_none() {
            if retry_at.is_some_and(|at| Instant::now() < at) {
                continue;
            }
            match Encoders::open(settings, &mut name) {
                Ok(opened) => {
                    generation += 1;
                    outputs.ready(opened.setup(generation), name.clone());
                    encoders = Some(opened);
                    retry_at = None;
                }
                Err(error) => {
                    tracing::warn!("opening the encoders: {error}");
                    outputs.failed(&error.to_string());
                    retry_at = Some(Instant::now() + RETRY_DELAY);
                    continue;
                }
            }
        }
        let Some(open) = encoders.as_mut() else { continue };
        let video = matches!(item, Media::Video { .. });
        let result = open.encode(item, &outputs.hub.keyframe, stats, |packet, key| {
            outputs.broadcast(&Arc::new(Encoded { video, key, generation, packet }));
        });
        if let Err(error) = result {
            tracing::warn!("encoding: {error}; opening the encoders again");
            outputs.failed(&error.to_string());
            encoders = None;
            retry_at = Some(Instant::now() + RETRY_DELAY);
        }
    }
    if let Some(open) = encoders {
        open.finish(|packet, key, video| {
            outputs.broadcast(&Arc::new(Encoded { video, key, generation, packet }));
        });
    }
}

/// The open video and audio encoders.
struct Encoders {
    video_codec: ffmpeg::Codec,
    video: ffmpeg::encoder::Video,
    /// The picture format the video encoder takes.
    format: ffmpeg::format::Pixel,
    audio_codec: ffmpeg::Codec,
    audio: ffmpeg::encoder::Audio,
    width: u32,
    height: u32,
}

impl Encoders {
    /// Opens both, with global headers, so every container can carry their parameters.
    fn open(settings: &EncoderSettings, name: &mut Option<String>) -> Result<Self, ffmpeg::Error> {
        let (width, height) = (settings.width, settings.height);
        let VideoEncoder { codec: video_codec, encoder: video, format } =
            open_video_encoder(name, settings, width, height, settings.frame_rate, true)?;
        let audio_codec = ffmpeg::encoder::find(ffmpeg::codec::Id::AAC).ok_or(ffmpeg::Error::EncoderNotFound)?;
        let mut audio = ffmpeg::codec::context::Context::new_with_codec(audio_codec).encoder().audio()?;
        audio.set_rate(SAMPLE_RATE as i32);
        audio.set_format(ffmpeg::format::Sample::F32(ffmpeg::format::sample::Type::Planar));
        audio.set_channel_layout(ffmpeg::ChannelLayout::STEREO);
        audio.set_bit_rate(settings.audio_bitrate);
        audio.set_time_base((1, SAMPLE_RATE as i32));
        audio.set_flags(ffmpeg::codec::Flags::GLOBAL_HEADER);
        let audio = audio.open_as(audio_codec)?;
        Ok(Self { video_codec, video, format, audio_codec, audio, width, height })
    }

    fn setup(&self, generation: u64) -> CodecSetup {
        CodecSetup {
            generation,
            parts: Mutex::new(CodecParts {
                video_codec: self.video_codec,
                video: ffmpeg::codec::Parameters::from(&self.video),
                audio_codec: self.audio_codec,
                audio: ffmpeg::codec::Parameters::from(&self.audio),
            }),
        }
    }

    /// Copy the mapped GPU rows straight into the frame libavcodec will retain, without
    /// packing them into a second pair of temporary planes.
    fn read_picture(&self, frame: &Nv12Frame) -> Option<ffmpeg::frame::Video> {
        let mapped = frame.map()?;
        let (y, uv, stride) = mapped.planes();
        let width = self.width as usize;
        let mut picture = ffmpeg::frame::Video::new(self.format, self.width, self.height);
        copy_plane(&mut picture, 0, y, stride, width);
        if self.format == ffmpeg::format::Pixel::NV12 {
            copy_plane(&mut picture, 1, uv, stride, width);
        } else {
            split_chroma(&mut picture, uv, stride, width / 2);
        }
        Some(picture)
    }

    /// Encodes one frame or block, handing each packet out, with whether it is a keyframe.
    fn encode(
        &mut self,
        media: Media,
        keyframe: &AtomicBool,
        stats: &Stats,
        mut send: impl FnMut(ffmpeg::Packet, bool),
    ) -> Result<(), ffmpeg::Error> {
        match media {
            Media::Video { pts, frame } => {
                let started = Instant::now();
                let picture = self.read_picture(&frame);
                stats.readback.record(started.elapsed());
                let Some(mut picture) = picture else {
                    stats.video_dropped.fetch_add(1, Ordering::Relaxed);
                    return Ok(());
                };
                let started = Instant::now();
                picture.set_pts(Some(pts));
                if keyframe.swap(false, Ordering::Relaxed) {
                    picture.set_kind(ffmpeg::picture::Type::I);
                }
                self.video.send_frame(&picture)?;
                drain(&mut self.video, &mut send);
                stats.encode.record(started.elapsed());
                stats.encoded.fetch_add(1, Ordering::Relaxed);
            }
            Media::Audio { pts, samples } => {
                let mut block = ffmpeg::frame::Audio::new(
                    ffmpeg::format::Sample::F32(ffmpeg::format::sample::Type::Planar),
                    BLOCK_FRAMES,
                    ffmpeg::ChannelLayout::STEREO,
                );
                block.set_rate(SAMPLE_RATE);
                for side in 0..2 {
                    let plane = block.plane_mut::<f32>(side);
                    for (sample, frame) in plane.iter_mut().zip(&samples) {
                        *sample = frame[side];
                    }
                }
                block.set_pts(Some(pts));
                self.audio.send_frame(&block)?;
                drain(&mut self.audio, &mut send);
            }
        }
        Ok(())
    }

    /// Flushes both encoders, handing out what they held, with whether each is video.
    fn finish(mut self, mut send: impl FnMut(ffmpeg::Packet, bool, bool)) {
        if self.video.send_eof().is_ok() {
            drain(&mut self.video, &mut |packet, key| send(packet, key, true));
        }
        if self.audio.send_eof().is_ok() {
            drain(&mut self.audio, &mut |packet, key| send(packet, key, false));
        }
    }
}

/// Every packet the encoder has ready.
fn drain(encoder: &mut ffmpeg::encoder::Encoder, send: &mut impl FnMut(ffmpeg::Packet, bool)) {
    let mut packet = ffmpeg::Packet::empty();
    while encoder.receive_packet(&mut packet).is_ok() {
        let key = packet.is_key();
        send(std::mem::replace(&mut packet, ffmpeg::Packet::empty()), key);
    }
}

// ---- One output ---------------------------------------------------------------------------------

/// Runs one output until its queue closes: open, write from a keyframe on, and after a failure
/// wait and open again.
fn run_sink(sink: &Sink, packets: &Receiver<Arc<Encoded>>, hub: &Hub) {
    let (id, token) = (sink.config.id.as_str(), sink.token);
    let receive = |timeout: Duration| -> Result<Arc<Encoded>, RecvTimeoutError> {
        let packet = packets.recv_timeout(timeout)?;
        sink.queued.fetch_sub(1, Ordering::Relaxed);
        Ok(packet)
    };
    // The packet waking us for setup (or a new generation) may be the first keyframe.
    let mut first = None;
    loop {
        hub.board.set(id, token, connecting(None));
        // The encoders open when the first output wants them.
        let setup = loop {
            if let Some(setup) = hub.setup() {
                break setup;
            }
            match receive(Duration::from_millis(100)) {
                Ok(packet) => {
                    first = Some(packet);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        };
        let failure = match Muxer::open(&sink.config.kind, &setup) {
            Ok(mut muxer) => {
                hub.board.set(id, token, connecting(muxer.file.clone()));
                hub.keyframe.store(true, Ordering::Relaxed);
                let mut open = false;
                let ended = loop {
                    match first.take().map_or_else(|| receive(Duration::from_millis(250)), Ok) {
                        Ok(packet) if packet.generation < setup.generation => continue,
                        Ok(packet) if packet.generation > setup.generation => {
                            // Reopen with the new parameters before writing this packet.
                            first = Some(packet);
                            break Some(None);
                        }
                        Ok(packet) => match muxer.write(&packet) {
                            Ok(0) => {}
                            Ok(written) => {
                                sink.bytes.fetch_add(written as u64, Ordering::Relaxed);
                                if !open {
                                    open = true;
                                    let state = OutputState {
                                        phase: ConnectionPhase::Open,
                                        error: None,
                                        file: muxer.file.clone(),
                                    };
                                    hub.board.set(id, token, state);
                                }
                            }
                            Err(error) => break Some(Some(error.to_string())),
                        },
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break None,
                    }
                };
                match ended {
                    // Closed: finish, and stop.
                    None => {
                        if let Err(error) = muxer.finish() {
                            tracing::warn!("finishing output '{id}': {error}");
                        }
                        return;
                    }
                    Some(None) => {
                        let _ = muxer.finish();
                        continue;
                    }
                    Some(Some(failure)) => {
                        let _ = muxer.finish();
                        failure
                    }
                }
            }
            Err(error) => error,
        };
        tracing::warn!("output '{id}': {failure}");
        hub.board.set(id, token, OutputState { phase: ConnectionPhase::RetryWait, error: Some(failure), file: None });
        // Drop what arrives while waiting; the output resumes live.
        first = None;
        let until = Instant::now() + RETRY_DELAY;
        while let Some(left) = until.checked_duration_since(Instant::now()) {
            match receive(left) {
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

/// One open container: a stream's connection, or a recording's file.
struct Muxer {
    output: ffmpeg::format::context::Output,
    video_index: usize,
    audio_index: usize,
    /// The first keyframe written, in 1/90000 s: what this muxer's timestamps start from.
    origin: Option<i64>,
    file: Option<PathBuf>,
}

impl Muxer {
    fn open(kind: &OutputKind, setup: &CodecSetup) -> Result<Self, String> {
        let (url, file) = match kind {
            OutputKind::Stream { url } => (url.clone(), None),
            OutputKind::Record { directory } => {
                std::fs::create_dir_all(directory).map_err(|error| format!("{}: {error}", directory.display()))?;
                let path = directory.join(recording_name(SystemTime::now()));
                (path.to_string_lossy().into_owned(), Some(path))
            }
        };
        let format = container(&url);
        let mut output = open_output(&url, format).map_err(|error| format!("{url}: {error}"))?;
        let (video_index, audio_index) = {
            let parts = setup.parts.lock().expect("codec parts");
            let video_index = {
                let mut stream = output.add_stream(parts.video_codec).map_err(|error| error.to_string())?;
                stream.set_parameters(parts.video.clone());
                stream.set_time_base((1, VIDEO_TIME_BASE));
                stream.index()
            };
            let audio_index = {
                let mut stream = output.add_stream(parts.audio_codec).map_err(|error| error.to_string())?;
                stream.set_parameters(parts.audio.clone());
                stream.set_time_base((1, SAMPLE_RATE as i32));
                stream.index()
            };
            (video_index, audio_index)
        };
        let mut header = ffmpeg::Dictionary::new();
        match format {
            Some("rtsp") => header.set("rtsp_transport", "tcp"),
            None if url.ends_with(".mp4") || url.ends_with(".mov") => {
                // Fragmented, so a file cut short by a crash still plays.
                header.set("movflags", "+frag_keyframe+empty_moov+default_base_moof");
            }
            _ => {}
        }
        output.write_header_with(header).map_err(|error| format!("{url}: {error}"))?;
        Ok(Self { output, video_index, audio_index, origin: None, file })
    }

    /// Writes a packet, from the first keyframe on, with timestamps from that keyframe; the bytes
    /// written, 0 for a packet skipped.
    fn write(&mut self, encoded: &Encoded) -> Result<usize, ffmpeg::Error> {
        let Some(pts) = encoded.packet.pts() else { return Ok(0) };
        let origin = match self.origin {
            Some(origin) => origin,
            None if encoded.video && encoded.key => *self.origin.insert(pts),
            None => return Ok(0),
        };
        let (index, time_base, offset) = if encoded.video {
            (self.video_index, VIDEO_TIME_BASE, origin)
        } else {
            let samples = (origin as f64 / f64::from(VIDEO_TIME_BASE) * f64::from(SAMPLE_RATE)).round() as i64;
            (self.audio_index, SAMPLE_RATE as i32, samples)
        };
        if pts < offset {
            return Ok(0);
        }
        let mut packet = encoded.packet.clone();
        packet.set_pts(Some(pts - offset));
        packet.set_dts(encoded.packet.dts().map(|dts| (dts - offset).max(0)));
        packet.set_stream(index);
        if let Some(stream) = self.output.stream(index) {
            packet.rescale_ts((1, time_base), stream.time_base());
        }
        let size = packet.size();
        packet.write_interleaved(&mut self.output)?;
        Ok(size.max(1))
    }

    fn finish(mut self) -> Result<(), ffmpeg::Error> {
        self.output.write_trailer()
    }
}

/// A recording's file name: when it started, in UTC, as `2026-12-02T10-15-30Z.mp4`.
fn recording_name(time: SystemTime) -> String {
    let seconds = time.duration_since(SystemTime::UNIX_EPOCH).map_or(0, |since| since.as_secs());
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    let (year, month, day) = civil_date(i64::try_from(days).unwrap_or(0));
    format!("{year:04}-{month:02}-{day:02}T{:02}-{:02}-{:02}Z.mp4", rest / 3600, rest % 3600 / 60, rest % 60)
}

/// The proleptic Gregorian date `days` after 1970-01-01 (Howard Hinnant's `civil_from_days`).
fn civil_date(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_index + 2) / 5 + 1) as u32;
    let month = if month_index < 10 { month_index + 3 } else { month_index - 9 } as u32;
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// The container FFmpeg should write for a URL, when its scheme decides it.
fn container(url: &str) -> Option<&'static str> {
    let scheme = url.split_once("://").map(|(scheme, _)| scheme.to_ascii_lowercase());
    match scheme.as_deref() {
        Some("rtsp" | "rtsps") => Some("rtsp"),
        Some("rtmp" | "rtmps") => Some("flv"),
        Some("srt" | "udp" | "tcp") => Some("mpegts"),
        _ => None,
    }
}

/// The H.264 encoders tried, in order, when none is named: the platform's hardware encoders,
/// then a software one. (The bundled FFmpeg is LGPL, without libx264; name it to use a build
/// that has it.)
pub const ENCODERS: &[&str] = if cfg!(target_os = "macos") {
    &["h264_videotoolbox", "libopenh264", "libx264"]
} else if cfg!(target_os = "windows") {
    &["h264_nvenc", "h264_qsv", "h264_amf", "h264_mf", "libopenh264", "libx264"]
} else {
    &["h264_nvenc", "h264_qsv", "h264_amf", "libopenh264", "libx264"]
};

/// Keep the selected codec through hardware fallback. In particular, an HEVC sink may
/// already advertise an H.265 track while waiting for the first packet.
const HEVC_ENCODERS: &[&str] = if cfg!(target_os = "macos") {
    &["hevc_videotoolbox", "libx265"]
} else if cfg!(target_os = "windows") {
    &["hevc_nvenc", "hevc_qsv", "hevc_amf", "hevc_mf", "libx265"]
} else {
    &["hevc_nvenc", "hevc_qsv", "hevc_amf", "libx265"]
};

/// An open video encoder and the picture format it takes.
struct VideoEncoder {
    codec: ffmpeg::Codec,
    encoder: ffmpeg::encoder::Video,
    format: ffmpeg::format::Pixel,
}

/// Open a named encoder or select one for the requested codec. Remember the concrete name.
fn open_video_encoder(
    name: &mut Option<String>,
    settings: &EncoderSettings,
    width: u32,
    height: u32,
    frame_rate: f64,
    global_header: bool,
) -> Result<VideoEncoder, ffmpeg::Error> {
    let candidates = match name.as_deref() {
        None | Some("h264") => ENCODERS,
        Some("hevc") => HEVC_ENCODERS,
        Some(explicit) => return open_named_encoder(explicit, settings, width, height, frame_rate, global_header),
    };
    let mut last = ffmpeg::Error::EncoderNotFound;
    for candidate in candidates {
        match open_named_encoder(candidate, settings, width, height, frame_rate, global_header) {
            Ok(encoder) => {
                tracing::info!("encoding video with {candidate}");
                *name = Some((*candidate).to_owned());
                return Ok(encoder);
            }
            Err(error) => {
                tracing::debug!("video encoder {candidate}: {error}");
                last = error;
            }
        }
    }
    Err(last)
}

fn open_named_encoder(
    name: &str,
    settings: &EncoderSettings,
    width: u32,
    height: u32,
    frame_rate: f64,
    global_header: bool,
) -> Result<VideoEncoder, ffmpeg::Error> {
    use ffmpeg::format::Pixel;

    let codec = ffmpeg::encoder::find_by_name(name).ok_or(ffmpeg::Error::EncoderNotFound)?;
    // The canvas is NV12; encoders that do not take it get planar 4:2:0.
    let takes_nv12 = codec.video()?.formats().is_none_or(|mut formats| formats.any(|format| format == Pixel::NV12));
    let format = if takes_nv12 { Pixel::NV12 } else { Pixel::YUV420P };
    let mut video = ffmpeg::codec::context::Context::new_with_codec(codec).encoder().video()?;
    video.set_width(width);
    video.set_height(height);
    video.set_format(format);
    video.set_time_base((1, VIDEO_TIME_BASE));
    video.set_frame_rate(Some(frame_rate_rational(frame_rate)));
    video.set_bit_rate(settings.video_bitrate);
    // VideoToolbox takes a maximum as a hard one-second data-rate limit and stays well under it:
    // capped at the target it delivered about 70% of it (6 Mb/s gave 4.2), while uncapped it holds
    // the average (6.02) with one-second peaks within 5%. The other encoders' constant-bitrate
    // modes expect the maximum to be the target.
    if !matches!(name, "h264_videotoolbox" | "hevc_videotoolbox") {
        video.set_max_bit_rate(settings.video_bitrate);
    }
    video.set_gop((frame_rate * settings.keyframe_seconds).round().max(1.0) as u32);
    video.set_max_b_frames(0);
    video.set_colorspace(ffmpeg::color::Space::BT709);
    video.set_color_range(ffmpeg::color::Range::MPEG);
    if global_header {
        video.set_flags(ffmpeg::codec::Flags::GLOBAL_HEADER);
    }
    // Live settings: constant bitrate, low latency, no lookahead.
    let mut options = ffmpeg::Dictionary::new();
    let profile = if codec.id() == ffmpeg::codec::Id::HEVC { "main" } else { "high" };
    match name {
        "libx265" => {
            options.set("preset", "ultrafast");
            options.set("tune", "zerolatency");
            options.set("forced-idr", "1");
        }
        "libx264" => {
            options.set("preset", "veryfast");
            options.set("tune", "zerolatency");
            options.set("forced-idr", "1");
        }
        "h264_videotoolbox" | "hevc_videotoolbox" => {
            options.set("realtime", "1");
            options.set("profile", profile);
        }
        "h264_nvenc" | "hevc_nvenc" => {
            options.set("preset", "p4");
            options.set("tune", "ll");
            options.set("rc", "cbr");
            options.set("profile", profile);
            options.set("forced-idr", "1");
        }
        "h264_qsv" | "hevc_qsv" => {
            options.set("preset", "veryfast");
            options.set("profile", profile);
        }
        "h264_amf" | "hevc_amf" => {
            options.set("usage", "lowlatency");
            options.set("rc", "cbr");
            options.set("profile", profile);
        }
        "h264_mf" | "hevc_mf" => {
            options.set("rate_control", "cbr");
            options.set("scenario", "live_streaming");
        }
        "libopenh264" => options.set("rc_mode", "bitrate"),
        _ => {}
    }
    let encoder = video.open_as_with(codec, options)?;
    Ok(VideoEncoder { codec, encoder, format })
}

/// A rational close to `rate`, for FFmpeg's frame rate: 30 is 30/1, 29.97 is 30000/1001.
fn frame_rate_rational(rate: f64) -> ffmpeg::Rational {
    if (rate - rate.round()).abs() < 1e-6 {
        ffmpeg::Rational::new(rate.round() as i32, 1)
    } else {
        ffmpeg::Rational::new((rate * 1001.0).round() as i32, 1001)
    }
}

/// An output context for `url`, opening it for writing unless the muxer does its own I/O, as RTSP
/// does. (`ffmpeg-next`'s `output_as` always opens it, which fails for `rtsp://`.)
#[allow(unsafe_code)]
fn open_output(url: &str, format: Option<&str>) -> Result<ffmpeg::format::context::Output, ffmpeg::Error> {
    use std::ffi::CString;
    use std::ptr;

    use ffmpeg::ffi;

    let url = CString::new(url).map_err(|_| ffmpeg::Error::InvalidData)?;
    let format = format.map(CString::new).transpose().map_err(|_| ffmpeg::Error::InvalidData)?;
    // SAFETY: the strings outlive the calls; the context is freed on every failure path, and
    // otherwise owned by the returned `Output`, whose destructor closes its I/O (null is allowed).
    unsafe {
        let mut context = ptr::null_mut();
        let result = ffi::avformat_alloc_output_context2(
            &mut context,
            ptr::null(),
            format.as_ref().map_or(ptr::null(), |format| format.as_ptr()),
            url.as_ptr(),
        );
        if result < 0 {
            return Err(ffmpeg::Error::from(result));
        }
        if (*(*context).oformat).flags & ffi::AVFMT_NOFILE == 0 {
            let result = ffi::avio_open(&mut (*context).pb, url.as_ptr(), ffi::AVIO_FLAG_WRITE);
            if result < 0 {
                ffi::avformat_free_context(context);
                return Err(ffmpeg::Error::from(result));
            }
        }
        Ok(ffmpeg::format::context::Output::wrap(context))
    }
}

/// Splits NV12's interleaved chroma (`width` U, V pairs per row) into planar U and V.
fn split_chroma(picture: &mut ffmpeg::frame::Video, uv: &[u8], input_stride: usize, width: usize) {
    let (u_stride, v_stride) = (picture.stride(1), picture.stride(2));
    for (row, pairs) in uv.chunks_exact(input_stride).enumerate() {
        let u = &mut picture.data_mut(1)[row * u_stride..row * u_stride + width];
        for (sample, pair) in u.iter_mut().zip(pairs.chunks_exact(2)) {
            *sample = pair[0];
        }
        let v = &mut picture.data_mut(2)[row * v_stride..row * v_stride + width];
        for (sample, pair) in v.iter_mut().zip(pairs.chunks_exact(2)) {
            *sample = pair[1];
        }
    }
}

/// GPU and encoder strides are independent. Common sizes like 3840 have no padding.
fn copy_plane(picture: &mut ffmpeg::frame::Video, plane: usize, source: &[u8], input_stride: usize, width: usize) {
    let stride = picture.stride(plane);
    let data = picture.data_mut(plane);
    if width == input_stride && width == stride {
        data[..source.len()].copy_from_slice(source);
        return;
    }
    for (to, from) in data.chunks_exact_mut(stride).zip(source.chunks_exact(input_stride)) {
        to[..width].copy_from_slice(&from[..width]);
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        /// NV12's interleaved chroma splits into planar U and V, sample for sample, whatever
        /// FFmpeg's strides.
        #[test]
        fn chroma_splits_into_planes(half_width in 1usize..200, half_height in 1usize..120, padding in 0usize..256, seed in any::<u64>()) {
            let (width, height) = (half_width * 2, half_height * 2);
            let stride = width + padding;
            let uv: Vec<u8> = (0..stride * half_height).map(|index| (index as u64).wrapping_mul(seed | 1).rotate_left(7) as u8).collect();
            let mut picture = ffmpeg::frame::Video::new(ffmpeg::format::Pixel::YUV420P, width as u32, height as u32);
            split_chroma(&mut picture, &uv, stride, half_width);
            for row in 0..half_height {
                for column in 0..half_width {
                    prop_assert_eq!(picture.data(1)[row * picture.stride(1) + column], uv[row * stride + column * 2]);
                    prop_assert_eq!(picture.data(2)[row * picture.stride(2) + column], uv[row * stride + column * 2 + 1]);
                }
            }
        }

        /// The frame rate's rational is the rate: exact for whole rates, NTSC's /1001 for the rest.
        #[test]
        fn frame_rates_become_close_rationals(rate in 1.0f64..240.0) {
            let rational = frame_rate_rational(rate);
            prop_assert!(rational.denominator() > 0);
            let value = f64::from(rational.numerator()) / f64::from(rational.denominator());
            prop_assert!((value - rate).abs() < 0.001, "{value} for {rate}");
        }
    }

    #[test]
    fn recordings_are_named_by_their_start() {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_796_206_530);
        assert_eq!(recording_name(at), "2026-12-02T10-15-30Z.mp4");
        assert_eq!(recording_name(SystemTime::UNIX_EPOCH), "1970-01-01T00-00-00Z.mp4");
        assert_eq!(civil_date(11_016), (2000, 2, 29));
    }

    #[test]
    fn ntsc_rates_are_exact() {
        assert_eq!(frame_rate_rational(30_000.0 / 1001.0), ffmpeg::Rational::new(30_000, 1001));
        assert_eq!(frame_rate_rational(60.0), ffmpeg::Rational::new(60, 1));
    }
}
