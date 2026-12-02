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
