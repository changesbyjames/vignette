# vignette-native

An experimental runtime that does for a [Vignette](https://github.com/changesbyjames/vignette) show
what OBS does, in one process: it follows the show's stream, renders each source through its plugin,
composites the active scene with wgpu, mixes the sound, and encodes (H.264 or HEVC and AAC through
FFmpeg's libraries) and publishes the program to RTMP, RTSP, SRT or a file, and records it. Nothing
directs what it shows but the stream; a program can drive how it encodes and where it publishes
(below). It is headless, with an optional preview window. It runs on macOS (arm64, x86_64), Linux
(x86_64, arm64) and Windows (x86_64).

```sh
vignette-native http://127.0.0.1:3000/stream --output rtsp://127.0.0.1:8554/show --preview
vignette-native http://127.0.0.1:3000/stream --size 1280x720 --fps 30 --output rtmp://… --record recordings/
```

## Driving it from a program

`vignette-native - --control` speaks the control protocol (`vignette_native_process::protocol`,
plan 021) on stdio, one JSON message per line:

- **In**: `{"type":"configure","encoding":{…},"outputs":[…],"statsSeconds":5}` and
  `{"type":"stream","message":<stream message>}`. `encoding` sets the frame size (the canvas is
  scaled to it), frame rate, bitrates, keyframe interval and encoder; without it the canvas decides.
  Each output is `{"id","kind":"stream","url"}` (reconnecting after a failure) or
  `{"id","kind":"record","directory"}` (a new fragmented MP4 each time it starts). One encode feeds
  them all; each muxes on its own thread, joins at a keyframe (forced when it opens), and drops to
  the next keyframe when it falls behind. A new configuration opens and closes outputs while the
  runtime runs; another encoding restarts the encoder. The sources are untouched either way.
- **Out**: `hello` (protocol, version, GPU, source kinds), `status` (the `TargetStatus` line),
  `outputs` (each output's phase, error and recording file), and `stats` every interval: frames
  composited, late and dropped, encoding and drawing times, each output's bytes, bitrate and
  congestion, and each source's frame rate.
- Closing stdin disposes every source, finishes the outputs, and exits.
- **Stacking** (protocol 2): `{"type":"layers","layers":["grid","overlay"]}` stacks several shows
  into the program, bottom first, each with its own stream: `{"type":"stream","layer":"grid",…}`; a
  message without `layer` is the plain layer's, `""`, the only one a runtime starts with. A new ID
  starts a layer, a missing one stops and disposes its sources. Each layer's `status` carries its
  `layer`. The program draws every layer's active scene over the ones below, in the canvas of the
  bottom layer when the pipeline starts (the frame keeps it, so moving and dropping layers never
  interrupts the outputs; set `encoding`'s size to decide it); a layer of another shape is fitted
  inside, centred. Each show's mix is its own bus, and statistics name a stack's sources
  `<layer>/<source>`.

Two drivers speak it and supervise the runtime: `nativeTarget` from `@strangecyan/vignette/native`
(TypeScript) and `NativeProcess` from `vignette-native-process` (Rust, without FFmpeg, Chromium or
wgpu). When the runtime exits unasked, or reports nothing for three statistics intervals, they start
it again after a backoff and replay the configuration, the layers, and each layer's setup and latest
update; meanwhile the status is `error`, saying so, and the outputs `retry-wait`.

**Process plugins**: `--source <executable>` runs a plugin speaking the OBS runtime's plugin
protocol with native inputs (`vignette_native_process::plugin::serve`): for each source it names an
input, a built-in kind with props, `live` (`{ url, video }`, a stream played and reopened as it
ends) or `file` (`{ path, loop, video }`), and the runtime renders the source as it. Plugins run
with `VIGNETTE_PLUGIN_TARGET=native` (`obs` under the OBS runtime) and the runtime's environment, so
one executable can serve both runtimes and read an application's settings.

Releases carry each platform's archive and its `.sha256`: the executable is
`vignette-native-<version>-<target>/vignette-native.app/Contents/MacOS/vignette-native` on macOS and
`vignette-native-<version>-<target>/vignette-native(.exe)` elsewhere, for an application to pin and
download as it does OBS.

## Distributions

`pnpm dist:native` (`node scripts/native-dist.mjs`) builds a self-contained distribution for this
machine: `vignette-native` and `vignette-native-moq` (with the `moq` source kind), Chromium (CEF)
and FFmpeg's LGPL shared libraries beside them, signed on macOS, and checked to start and to link
nothing from the build machine; archived as `dist/vignette-native-<version>-<target>.tar.gz` (`.zip`
on Windows) with its SHA-256. The [native workflow](../../.github/workflows/native.yml) builds all
five targets on their own runners and attaches the archives to a published release.

H.264 remains the default. With a compatible player and destination, pass `--encoder hevc` or set
`encoding.encoder` to `"hevc"` to try the platform's HEVC encoders in order, then libx265 if
installed. A specific FFmpeg encoder name still selects just that encoder. All outputs share the
codec, including recordings. The stats report the encoder that actually opened.

| Target                      | Build on                   | FFmpeg                   | Default H.264 encoder                                   |
| --------------------------- | -------------------------- | ------------------------ | ------------------------------------------------------- |
| `aarch64-apple-darwin`      | a Mac                      | 8.1.3, built from source | VideoToolbox                                            |
| `x86_64-apple-darwin`       | a Mac (`--target`; nasm)   | 8.1.3, built from source | VideoToolbox                                            |
| `x86_64-unknown-linux-gnu`  | Docker (`--docker`)        | BtbN's LGPL 8.1.3 build  | NVENC, Quick Sync, AMF, else OpenH264                   |
| `aarch64-unknown-linux-gnu` | Docker (`--docker`)        | BtbN's LGPL 8.1.3 build  | NVENC, Quick Sync, AMF, else OpenH264                   |
| `x86_64-pc-windows-msvc`    | Windows, in an MSVC prompt | BtbN's LGPL 8.1.3 build  | NVENC, Quick Sync, AMF, Media Foundation, else OpenH264 |

Every input is pinned: the toolchain (`rust-toolchain.toml`), crates (`Cargo.lock`), CEF (the `cef`
crate's version), FFmpeg ([`packaging/deps.json`](packaging/deps.json), by SHA-256), and on Linux
the build image ([`packaging/linux.Dockerfile`](packaging/linux.Dockerfile): Ubuntu 22.04 by digest,
so the binaries run on glibc 2.35 and later). Downloads are cached in `target/native-deps/<target>`.
Building needs CMake, Ninja and libclang besides Rust and Node. macOS builds are signed ad hoc, or
with Developer ID and notarized when `APPLE_SIGNING_IDENTITY` (and `APPLE_API_KEY`,
`APPLE_API_KEY_ID`, `APPLE_API_ISSUER`) are set; the workflow does that from the repository's
secrets of those names (`APPLE_CERTIFICATE`, base64 of the .p12, and `APPLE_CERTIFICATE_PASSWORD`;
`APPLE_API_KEY` base64 of the .p8).

Running needs a GPU (or a software Vulkan or GL driver, such as Mesa's lavapipe or llvmpipe, on a
server). On Linux, Chromium's libraries need their system dependencies (on Debian and Ubuntu:
`libnss3 libatk1.0-0 libatk-bridge2.0-0 libcups2 libdrm2 libxkbcommon0 libxcomposite1 libxdamage1 libxfixes3 libxrandr2 libgbm1 libpango-1.0-0 libcairo2 libasound2`);
without a display it renders pages through Chromium's headless platform. `vignette-native-moq` runs
the `moq` CLI (moq-cli) from `PATH` or `VIGNETTE_MOQ_CLI`.

## Building for development

It needs FFmpeg's libraries (`brew install ffmpeg`, or `FFMPEG_DIR` naming a build), Ninja
(`cef-dll-sys` builds CEF's C++ wrapper with it) and CMake, and downloads CEF (about 500 MB) unless
`CEF_PATH` names a copy. It is not a default workspace member, so `cargo build` at the root leaves
it out:

```sh
cargo build --release -p vignette-native --bins
target/release/vignette-native-bundle          # lays out target/release/vignette-native.app
target/release/vignette-native.app/Contents/MacOS/vignette-native <stream> --output <url>
```

`vignette-native-bundle [--out DIR] [EXECUTABLE...]` lays out a runnable runtime from executables
built beside it: on macOS an app bundle (CEF's framework and helper apps; the first executable names
it, the others sit beside it); on Windows and Linux a directory with `libcef` and its resources and
`vignette-native-helper` beside the executables (`target/release/bundle` by default). Run outside
such a layout, the runtime warns and `browser`, `frame` and `text` sources fail; `--no-web` skips
Chromium on purpose. On Linux the executables also need to find `libcef.so` and FFmpeg's libraries
(the distribution build links them with `$ORIGIN` as their run path).

## What it does

- **Sources** are plugins (`SourcePlugin`, a `SourceHandle` per source with `update`, `event`,
  `shown` and `dispose`) that present pictures (CPU frames or wgpu textures) to a `VideoOutput` and
  push PCM to an `AudioOutput`. Built in: `color`, `image`, `video` and `audio` (FFmpeg), `browser`,
  `frame` and `text` (Chromium, shared textures; `text` is the same page OBS shows). `media::Player`
  plays any file or live URL for a plugin. `packages/moq/native-plugin` is the worked example: `moq`
  through the shared relay.
- **Compositing** draws each item as the DOM target lays it out: frame, clip and destination
  intersected, rotated about the frame's centre, source crop scaled in, at the item's opacity,
  premultiplied, blended in sRGB space as browsers blend.
- **Mixing**: each source's channel (filters, volume, mono, balance, mute, sync offset) when the
  active scene shows it, then the show mix's volume and limiter. 48 kHz stereo.
- **Status** is `TargetStatus`, written by `--status-json` as `vignette-obs` writes it; a revision
  settles once a composited frame shows it; `connection` is the first stream output's.
- **The kernel** (`vignette_target::kernel`, shared with `vignette-obs`) follows the stream and
  drives the sources, one task each; this crate is its `NativeMedium`: handles from the plugins,
  each source's outputs kept across handles and fenced (a replaced handle's late frames are
  dropped), and rendering hands the active scene to the compositor and the mixer.
- **Frames** a source presents in memory go to the device's uploader thread, which uploads the
  newest per source into its ring of textures; the compositor only binds and draws.

A build with more plugins: `vignette_native::cli::main_with(vec![Arc::new(MyPlugin)])`, bundled with
`vignette-native-bundle <executable>`.

`--stats <seconds>` writes the statistics report as JSON lines on stderr: frame rate, late and
dropped frames, drawing, readback and encoding times, each output's traffic, each source's frame
rate. Video in 4:2:0 (H.264, HEVC and VP9 in practice) is uploaded as its planes and converted on
the GPU with the stream's matrix (BT.709 when untagged, as Chromium assumes). Chromium runs one
renderer process per site, so many text or frame pages share one.

The compositor hands the encoder up to three pending NV12 buffers. The encoder waits for that
frame's GPU work and copies the rows into FFmpeg's frame. When all three are in use, the compositor
skips conversion for that tick. Preview and audio continue and the next picture retains its
timestamp. In the statistics `drawMs` includes submission, `readbackMs` includes the encoder
thread's wait and copy, and `encodeMs` covers sending video and draining packets. These stages
overlap across frames.

Decoding is independent of the output codec. On macOS, H.264 inputs with at least 1920 × 1080 pixels
at probe time try FFmpeg's VideoToolbox device. Other inputs use the software decoder by default.
Set `VIGNETTE_HW_DECODE=off` to disable device decoding, or `auto` to try H.264 hardware decoding at
any size through VideoToolbox, D3D11VA on Windows or VAAPI on Linux. FFmpeg negotiates the pixel
format. The player maps readable hardware frames or transfers them to memory and can fall back to
software if the device fails. Use `transfer` to skip direct mapping for comparison.

Testing: `cargo test -p vignette-native` (property tests, GPU tests and the randomized engine race
test; `PROPTEST_CASES=3000` for a soak), the fuzz targets in `crates/vignette-target/fuzz`
(`cargo +nightly fuzz run sse_stream`), and `node scripts/native-bench.mjs <executable>` for
scaling. See [the limits report](../../docs/devlog/2026-12-02-native-runtime-limits.md).

The preview is an AppKit window on macOS and a winit window elsewhere. The GPU backend is Metal on
macOS, Direct3D 12 on Windows, and Vulkan (else GL) on Linux, which Chromium's shared textures
import into; `WGPU_BACKEND` overrides it. Where shared textures are unavailable (no GPU, or
Chromium's headless platform), pages paint through the CPU.

See [plan 019](../../plans/019-native-runtime.md) and its
[devlog](../../docs/devlog/2026-12-02-native-runtime.md).
