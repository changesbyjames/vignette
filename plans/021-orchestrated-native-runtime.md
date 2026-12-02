# Plan 021 — The native runtime, orchestrated: control protocol, drivers, plugins, stats

Status: DONE

## Why

An application that runs OBS today (conservation.tv's agent) should be able to choose the native
runtime instead, per output, with the rest of its machinery unchanged. Its agent does more with OBS
than render a show: it sets the encoding from its own settings, streams to a local relay, records
alongside, restarts streaming when it stops, restarts OBS when it dies, and reports frame rate,
skipped frames, congestion, reconnects and recording size. It also plays its own source kind
(`ctv-stream`) through a plugin. The native runtime does none of this from outside: its encoding
comes from the show's canvas, its one output is fixed at start, its statistics go to stderr as text,
and its plugins must be linked in.

## Decisions

1. **The driver sets the encoding and the outputs, and can change them while the runtime runs.**
   `ProgramConfig { encoding, outputs }`:
   - `encoding` (optional): frame size, frame rate, video and audio bitrates, keyframe interval,
     encoder. Without it, the canvas decides, as today. The canvas is scaled to the frame size.
   - `outputs`: each `{ id, kind: "stream", url }` or `{ id, kind: "record", directory }`.
   One encode feeds every output: the encoder runs once, and each output is its own muxer on its
   own thread, joining at a keyframe (one is forced when an output opens), reconnecting (stream) or
   starting a new file (record) after a failure, and dropping to the next keyframe when it falls
   behind. Recordings are fragmented MP4, so a file cut short by a crash still plays. Changing the
   outputs adds and removes muxers; changing the encoding restarts the encoder (a reconnect); the
   sources are untouched either way. `NativeRuntime::configure` is the API; the CLI's `--output`
   is one stream output.
2. **Statistics are data.** Every interval, a `StatsReport`: frames composited and skipped (late),
   frames dropped before encoding, encoding time, audio blocks, and per output its phase, bytes,
   bitrate and congestion (its queue's fill), and per source the frames it presented.
   `NativeRuntime::stats()` is a watch; `--stats` keeps writing it to stderr.
3. **A control protocol** (`vignette-native - --control`): newline-delimited JSON on stdio, both
   ways, versioned (`protocol: 1`).
   - In: `configure` (a `ProgramConfig`, and the statistics interval), `stream` (a stream message).
   - Out: `hello` (protocol, version, GPU adapter), `status` (the `TargetStatus` line), `outputs`
     (each output's state, when it changes), `stats` (a `StatsReport`).
   - Closing stdin shuts down, as today.
4. **Two drivers speak it**, with the same behaviour:
   - `vignette-native-process` (Rust, a light default workspace member: no FFmpeg, CEF or wgpu):
     `NativeProcess::spawn` → `configure`, `follow`/`apply`, watches of status, outputs, stats and
     the process, `settled`, `dispose`.
   - `@strangecyan/vignette/native` (TypeScript): `nativeTarget(options)`, a `Target` with
     `configure`, `outputs`, `stats` and `process`.
   Both supervise: when the runtime exits unasked or stops reporting (no line within three
   statistics intervals), they start it again after a backoff and replay the configuration, the
   setup and the latest update, so sources come back without the application doing anything. A
   restart count and the last exit are part of the process state. The binary comes from the
   options, then `VIGNETTE_NATIVE_BINARY`; there are no npm platform packages (an archive is
   hundreds of MB).
5. **Process plugins for the native runtime.** The OBS runtime's plugin protocol, unchanged on the
   wire, with `initialize { target: "native" }`: `create` and `update` answer an input
   `{ kind, props }` naming a native input: a built-in source kind (`color`, `image`, `video`,
   `audio`, `browser`, `frame`, `text`) with its props, or `live` (`{ url, video }`, a stream
   played and reconnected as it ends) or `file` (`{ path, loop, video }`). The runtime renders the
   source as that input. Runtimes set `VIGNETTE_PLUGIN_TARGET` (`obs` or `native`) in a plugin's
   environment, so one executable can serve both: `vignette_obs::process_plugin::serve` for OBS,
   `vignette_native_process::plugin::serve` for native. The JSON-RPC peer moves to
   `vignette_target::rpc`, shared by both. Plugins inherit the runtime's environment, which both
   drivers can extend (`env`), for an application's settings such as where its relay listens.
6. **Distribution**: the native workflow publishes each platform's archive and its `.sha256` to a
   GitHub release on a `native-v<version>` tag, for applications to pin as they pin OBS.

## Phases

1. Encoding, outputs and statistics in `vignette-native`; `configure` while running.
2. The control protocol, and `vignette-native-process`'s driver.
3. Native process plugins; `vignette_target::rpc`; `VIGNETTE_PLUGIN_TARGET`.
4. `@strangecyan/vignette/native`; `env` for `obsTarget` too.
5. Release assets; docs.

The application side (conservation.tv: an output's `render: obs | native`, the agent's renderer
split, its `ctv-stream` plugin as a Rust executable for both runtimes) is planned and built in its
own repository against this.

## Result

- Phases 1 and 2: `NativeRuntime::configure`; one encoder feeds any number of outputs, each its own
  muxer and queue. Checked against MediaMTX: a 1920×1080 canvas scaled to 1280×720 published over
  RTMP and recorded at once, a recording added and the stream removed while running, every output
  `closed` at shutdown; `StatsReport`s each second (frame, encoder, per-output bitrate and
  congestion, per-source frame rate). `NativeProcess` settles a show, and after a SIGKILL (or a
  SIGSTOP, as a stall: killed after 10 s of silence) starts the runtime again and replays it to
  `settled` with the same sources live, then disposes cleanly.
- Phase 3: a scratch plugin serving a `stream` kind to both runtimes from one executable played an
  RTMP input through `live` at the canvas's frame rate, in its item's place.
- Phase 4: `nativeTarget` behaves as `NativeProcess` does (settle, restart and replay after a kill,
  outputs closed by a new configuration, dispose). `obsTarget` takes `env` too. Both OBS conformance
  runs conform.
- Phase 5: the native workflow already attaches each platform's archive and `.sha256` to a
  published release; the README gives the executable's path inside each, for pinning.

## Follow-ups

- Tests for the drivers against a fake runtime executable (they were checked by hand here).
- A process plugin's own `input` notification (its input changing unasked) is not taken by the
  native runtime: the plugin answers `update` instead.
