# Devlog: an experimental native runtime

Running log of [plan 019](../../plans/019-native-runtime.md). Newest entries at the bottom.

## 1. The engine, the compositor and the output

- **`vignette-target`** now holds what every Rust target needs: the stream types and readers
  (including the stdin reader `vignette-obs -` uses), `TargetStatus`, the asset store, and the frame
  URL. `vignette-obs` re-exports them, so its API is unchanged; codegen writes to the new crate.
- **gpui was set aside for wgpu** (plan decision 1): gpui renders to a window's layer on the
  display's clock and keeps its renderer private, while a compositor needs offscreen frames on its
  own clock, imported textures and a pixel-format pass. `cef`'s `accelerated_osr` feature imports
  Chromium's shared textures straight into wgpu 30, which settled it.
- **`crates/vignette-native`** (not a default workspace member: it links FFmpeg and will download
  CEF):
  - The engine is one Tokio task. Per revision it disposes sources that are gone or changed kind,
    then creates and updates the rest concurrently, publishes the active scene as a render state,
    and settles once a composited frame shows it. Updates that arrive while one applies are
    coalesced to the newest. Status is `TargetStatus`; `connection` is the output's.
  - The compositor draws each item as one textured quad, as the DOM target lays it out: the frame,
    the clip and the destination intersected, rotated about the frame's centre, the source cropped
    and scaled into the destination, at the item's opacity, premultiplied, bottom item first. Two
    more passes convert the canvas to NV12 (BT.709, limited range), which is read back.
  - The mixer runs on its own clock in 1024-frame blocks (one AAC frame) at 48 kHz: each audible
    channel through its filters (gain, compressor, limiter, noise gate, a three-band EQ; noise
    suppression passes through), volume, mono, balance, mute and sync offset; then the show mix's
    volume and limiter. Audible means listed in the active scene's `audio`, on track 1 and not
    monitor-only.
  - The output encodes H.264 (VideoToolbox, no B-frames, a keyframe every 2 s) and AAC with FFmpeg's
    libraries and muxes to the output URL, reopening it after a failure. `ffmpeg-next`'s `output_as`
    always opens the URL for writing, which fails for RTSP (the muxer does its own I/O), so the
    runtime allocates the context itself.
  - Plugins are in-process: `SourcePlugin::create` returns a `SourceHandle` (`update`, `event`,
    `shown`, `dispose`) that presents frames (CPU pixels or wgpu textures) to its `VideoOutput` and
    pushes PCM to its `AudioOutput`. `color` and `image` are the first built-ins.
- **Checked** by feeding the conformance fixtures' stream messages to `vignette-native -` (a small
  feeder serves the case's assets): the `layout` case's four revisions render contain, cover,
  stretch, rotation, fading and hiding as the DOM target does. Published to MediaMTX over RTSP and
  pulled back: H.264 1920×1080 and AAC 48 kHz. FFmpeg 8.1's own RTSP listener cannot be used as a
  test server: its default listen timeout of -1 is multiplied into an out-of-range value.

## 2. Video and audio

- `video` and `audio` decode with FFmpeg on a thread per source, into a queue ordered by due time:
  each frame's timestamp on the wall clock from the start, sound 70 ms early to cover the mixer's
  prebuffer and block. Reading runs 400 ms ahead of the clock on every stream, because files
  interleave their streams in chunks: pacing on decode order delivered sound late, and it clicked.
  `loop` rewinds seamlessly (the mixer keeps what it buffered); `restartOnShow` and `media:restart`
  rewind and drop it. At the end without `loop` the last picture holds.
- Decoded audio is converted to `f32` by the plugin and resampled linearly by `AudioOutput`:
  `swr_convert_frame` rejects frames whose channel layout is unspecified (a mono WAV's), which
  silenced every such source.
- A source's ring stopped playing whenever it drained exactly at a block boundary, then waited for a
  fresh prebuffer: one silent block every few hundred milliseconds. It now stops only on a real
  underrun.
- A scene's `audio` lists only the sources it places no item for; a placed source is heard through
  its visible item, as in OBS. The heard set is the shown set.
- Checked against generated media (a test pattern with a 440 Hz tone, an 880 Hz bed) through the
  `media-audio` case's revisions: the picture plays and loops, and the program audio has no
  discontinuity but the restart event and loop seams.

## 3. Chromium

- CEF (`cef` 158, tauri-apps' bindings) runs on the main thread with an external message pump; the
  engine and plugins reach it through `WebHost`, whose commands (open, navigate, resize, run a
  script, close) the main thread carries out between pumps. Pages render offscreen with shared
  textures: each paint's IOSurface is copied into a wgpu texture (`cef`'s `accelerated_osr`) and
  presented as the source's picture, premultiplied, with a transparent background. Page audio
  arrives through CEF's audio handler, planar, into the source's channel.
- On macOS CEF needs an app bundle: `vignette-native-bundle` assembles `vignette-native.app` from
  the executable, `vignette-native-helper` (the subprocess executable, in five helper apps) and
  CEF's framework, as a background app. Unbundled, the runtime warns and `browser`, `frame` and
  `text` fail as source errors. Building needs Ninja (`cef-dll-sys` builds CEF's C++ wrapper with
  it) and downloads CEF (~500 MB) unless `CEF_PATH` names a copy.
- `browser` loads its URL, `frame` its frame page (which follows the stream for its params), and
  `text` the text page, now shared through `vignette-target` and unchanged byte for byte (the OBS
  conformance harness still holds). The page re-reads its file with `fetch`, which Chromium refuses
  for `file:` URLs (obs-browser serves local files over its own scheme), so an update hands the page
  the new file's elements by script instead. `shutdownWhenHidden` closes the page while its source
  is hidden.
- **The kitchen sink renders as OBS renders it**: the clock and label frames, the cards and their
  highlight, the rotated swatches, the logo, the scene switch and the Nunito headline, at 60 fps.
  Only the shared MoQ broadcast is missing: there is no native `moq` plugin yet.

## 4. Plugins: MoQ as the worked example

- The FFmpeg player is now public (`vignette_native::media::Player`), the building block a plugin
  plays anything with: a file (looping, restarting, holding its last picture) or a live URL that
  reconnects whenever it ends or fails.
- The command line is a library too: `vignette_native::cli::main_with(plugins)`, as
  `vignette_obs_cli::main_with` is. `vignette-native-bundle <executable>` bundles any such build.
- The MoQ relay (the supervised `moq` CLI serving a broadcast as local RTMP) moved from the OBS
  plugin into `packages/moq/relay` (`vignette-moq-relay`), unchanged down to its stderr line; the
  OBS plugin and the new native one share it.
- **`packages/moq/native-plugin`** (`vignette-moq-native`) is the native `moq` plugin: a relay on a
  free port and a live `Player` on its RTMP. `disableWhenHidden` drops the player while hidden,
  which ends the relay's subscription. `vignette-native-moq` is the runtime with it linked in.
- With it the kitchen sink is complete: the shared broadcast plays in both scenes, about 8 s after
  start (the relay's connection and FFmpeg's probe of the stream), as it does in OBS.

## 5. The preview window

- `--preview` opens a window showing the program as composited, letterboxed; closing it closes only
  the preview. The compositor presents each frame to the window's wgpu surface from its own thread
  (no vsync wait, so the window never paces the program), in a non-sRGB format so the canvas's
  gamma-encoded values show as they are.
- The window is a plain AppKit `NSWindow` (objc2), not winit. With winit, CEF's pump delivered
  AppKit's events, so winit never saw the application launch and never opened its window; creating
  winit's event loop before CEF instead gave CEF an application object it stalled with. With
  Chromium running, CEF's pump delivers the window's events; without it, `Preview::pump` does.
- Chromium's `run` is now `step` and `finish`, so the main thread interleaves CEF and the preview.

## 6. Result

- The kitchen-sink show, followed from its server's stream by `vignette-native-moq` (release build),
  published over RTSP to MediaMTX and recorded from the pulled stream: 2,701 frames in 45 s at 60
  fps (none dropped), H.264 1080p and AAC. The runtime process used about a third of one core (M4);
  Chromium's helpers about 1%.
- Side by side with OBS's recording of the same show (`recordings/`, not committed): the same layout
  to the pixel, both scenes, the frames and their params, the text, the rotated swatches, the logo
  and the MoQ broadcast. The visible difference is the system font in the frames (Arial in Windows
  OBS, Helvetica here).
- What it took: about 4,600 lines of Rust in `vignette-native`, plus the shared pieces moved to
  `vignette-target` and `vignette-moq-relay`. Follow-ups are in the plan.

## 7. Testing the limits

Property tests, fuzzing, randomized race tests and scaling benchmarks found eleven bugs (fixed) and
three scaling problems (fixed): see [the limits report](2026-12-02-native-runtime-limits.md).
