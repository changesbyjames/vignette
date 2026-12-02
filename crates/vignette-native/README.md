# vignette-native

An experimental runtime that does for a [Vignette](https://github.com/changesbyjames/vignette) show
what OBS does, in one process: it follows the show's stream, renders each source through its plugin,
composites the active scene with wgpu, mixes the sound, and encodes (H.264 and AAC through FFmpeg's
libraries) and publishes the program to RTSP, or anything else FFmpeg writes. Nothing directs it but
the stream. It is headless, with an optional preview window. macOS only for now.

```sh
vignette-native http://127.0.0.1:3000/stream --output rtsp://127.0.0.1:8554/show --preview
```

## Building

It needs FFmpeg's libraries (`brew install ffmpeg`), Ninja (`cef-dll-sys` builds CEF's C++ wrapper
with it) and CMake, and downloads CEF (about 500 MB) unless `CEF_PATH` names a copy. It is not a
default workspace member, so `cargo build` at the root leaves it out:

```sh
cargo build --release -p vignette-native --bins
target/release/vignette-native-bundle          # assembles target/release/vignette-native.app
target/release/vignette-native.app/Contents/MacOS/vignette-native <stream> --output <url>
```

Chromium needs the app bundle (CEF's framework and its helper apps). Run unbundled, the runtime
warns and `browser`, `frame` and `text` sources fail; `--no-web` skips Chromium on purpose.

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
  settles once a composited frame shows it; `connection` is the output's.

A build with more plugins: `vignette_native::cli::main_with(vec![Arc::new(MyPlugin)])`, bundled with
`vignette-native-bundle <executable>`.

See [plan 019](../../plans/019-native-runtime.md) and its
[devlog](../../docs/devlog/2026-12-02-native-runtime.md).
