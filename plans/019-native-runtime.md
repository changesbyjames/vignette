# Plan 019 — An experimental native runtime

Status: DONE, as an experiment (see docs/devlog/2026-12-02-native-runtime.md)

## Objective

A runtime that does, for a Vignette show, what OBS does: composite the show's sources, mix their
audio, encode the result and publish it, here to RTSP. It is one process, follows a show's stream
like `vignette-obs`, and takes no direction from anything but the stream: no scene switching,
hotkeys or UI. It is headless, with an optional preview window. It implements only what Vignette
needs, without OBS's concepts, and source kinds are plugins.

The composer is unchanged: it runs the show in React and publishes the stream, and this runtime is
one more target of it, in the position `vignette-obs` and OBS hold together today.

## Decisions

1. **Compositing is wgpu, not gpui.** The brief suggested gpui as a starting point. gpui is a UI
   framework: its renderer draws to a window's `CAMetalLayer` on the display's clock, has no
   offscreen target, and keeps its scene and renderer crate-private. A compositor needs the
   opposite: offscreen rendering on its own frame clock, imported textures (Chromium's IOSurfaces,
   decoded video), a pixel-format conversion for the encoder, and a window only for preview. wgpu
   does all of that on Metal, Vulkan and DirectX, and `cef`'s `accelerated_osr` imports Chromium's
   shared textures into wgpu (30) directly. The preview is a native window with a wgpu surface.
2. **Web content is Chromium, through CEF** (`cef`, tauri-apps' bindings), with offscreen rendering
   and shared textures. (Servo was the first choice; the decision moved to Chromium.) `browser`, `frame` and `text` are all pages: `text` renders the same page the
   OBS runtime writes, so it looks as it does in OBS and in a browser, CSS and all. Chromium's audio
   comes back through CEF's audio handler into the mixer. Servo was considered and rejected: its
   `freetype-sys` cannot link beside gpui's, and its CSS coverage would show in real frames.
3. **Encoding and publishing are FFmpeg's libraries** (`ffmpeg-next`), in-process: H.264 through
   VideoToolbox on macOS (libx264 otherwise), AAC, and any output FFmpeg can mux. RTSP (`rtsp://`,
   announced and recorded to a server such as MediaMTX) is the target; `rtmp://`, `srt://` and files
   come for free, and a file is how the runtime is checked.
4. **macOS first**, then every platform `vignette-obs` ships for (macOS arm64 and x86_64, Linux
   x86_64 and arm64, Windows x86_64). Nothing is macOS-only by design except CEF's app bundle and
   the preview window's platform code (AppKit on macOS, winit elsewhere).
5. **Plugins are in-process Rust.** A plugin renders one source kind: `create`, `update`, `event`,
   `shown`, `dispose`, as `ObsSourcePlugin` does, but a handle produces pictures (CPU frames or
   wgpu textures) and audio (PCM) instead of naming an OBS input. Plugins are linked in, as with
   `vignette_obs_cli::main_with`. Process plugins, as `vignette-obs` has, cannot carry frames cheaply
   over stdio; shared memory would be the way, later.
6. **Targets share a crate.** The stream types and readers, `TargetStatus` and the asset store move
   from `vignette-obs` to a new `vignette-target` crate, which `vignette-obs` re-exports. The text
   page is shared from there too.
7. **Status and settling.** Status is `TargetStatus`, written as `vignette-obs --status-json` writes
   it, so the JavaScript layer and the conformance harness's status contract carry over. A revision
   is settled once every source in it is created or updated and a composited frame shows it.
8. **Rendering matches the DOM target.** Each item is its frame rotated about its centre, clipped to
   its frame and its clip, with the source placed at the placement's destination from its source
   crop, at the item's opacity, in scene order. Blending is in sRGB space, as browsers blend.
9. **Audio.** Every source's channel (volume, balance, mono, mute, sync offset and its filters) is
   mixed when the active scene lists the source in `audio` and the channel is on track 1, the
   stream's track as in OBS; then the show's mix (volume and limiter). 48 kHz stereo. Monitoring is
   not implemented.

## Shape

- `crates/vignette-target`: stream, status, assets, text page.
- `crates/vignette-native`: the library (engine, compositor, mixer, encoder, plugin API, built-ins,
  CEF) and the `vignette-native` binary. It is not a default workspace member: it needs FFmpeg's
  libraries and downloads CEF, so `pnpm rust:check` and `pnpm build` do not build it.

Threads: the main thread runs the platform loop (CEF's message loop, and the preview window); the
engine runs on Tokio; the compositor, the mixer and the encoder each have a thread, on a frame clock
at the canvas's frame rate.

## Phases

1. `vignette-target`; the engine, the compositor and the encoder, with `color` and `image`; RTSP
   and file output.
2. `video` and `audio` through FFmpeg decoding; the mixer and its filters.
3. Chromium: `browser`, `frame` and `text`, with their audio.
4. The preview window; the plugin interface's worked example; the kitchen-sink show end to end, with
   recordings.

## Follow-ups

- Linux and Windows (done in code and in the distribution build, below): wgpu, FFmpeg and CEF all
  run there; CEF's files sit beside the executable, shared textures import through Direct3D 12 or
  Vulkan, and the preview is a winit window.
- Zero-copy encoding: the canvas is read back as NV12 for FFmpeg; an IOSurface-backed
  `CVPixelBuffer` would hand VideoToolbox the GPU's frame directly.
- Video decoding converts on the GPU (done: 4:2:0 planes, converted in the shader with the stream's
  matrix); VideoToolbox's hardware decoding would cut the remaining CPU per source.
- Chromium plays no H.264 or AAC: the downloaded CEF builds leave proprietary codecs out, while
  OBS's include them. A CEF built with `proprietary_codecs` would match OBS (and bring codec
  licensing).
- Instanced drawing, if a show needs more than about 5,000 items at 30 fps.
- Noise suppression passes through; RNNoise would match OBS.
- A JavaScript target that runs the binary as `obsTarget` runs `vignette-obs`, and a conformance
  harness for this runtime (frames and audio, compared with tolerance, rather than OBS state).
- Process plugins, through shared memory for frames.

## Distribution

`scripts/native-dist.mjs` (`pnpm dist:native`) builds one platform's self-contained archive:
`vignette-native` and `vignette-native-moq`, CEF, and FFmpeg's LGPL shared libraries (pinned in
`crates/vignette-native/packaging/deps.json`: BtbN's builds on Linux and Windows, built from the source
tarball on macOS), signed on macOS (ad hoc, or Developer ID and notarized from secrets), checked to
start and to link nothing from the build machine. Linux builds run in a pinned Ubuntu 22.04 image.
`.github/workflows/native.yml` runs it for all five targets and attaches the archives to releases.
Without libx264 (GPL), the default H.264 encoder off macOS is the first hardware encoder that opens
(NVENC, Quick Sync, AMF, Media Foundation on Windows), else OpenH264.

## Testing and limits

Property tests, randomized engine race tests (also under ThreadSanitizer), GPU tests and fuzz
targets (`crates/vignette-target/fuzz`) cover the complicated parts; `scripts/native-bench.mjs`
measures scaling. Findings, fixes and limits:
[the limits report](../docs/devlog/2026-12-02-native-runtime-limits.md).

## Out of scope

Monitoring, multiple outputs, scene transitions (Vignette has none), and
any control besides the stream.
