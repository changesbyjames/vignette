# The native runtime's limits: testing, races and scaling

A day of testing [plan 019](../../plans/019-native-runtime.md)'s runtime: property tests and fuzzing
for the complicated parts, randomized race tests of the engine, and benchmarks of how it scales with
sources, resolution, frame rate and bitrate. What broke was fixed; this records what was found and
where the limits are. Measured on an Apple M4 (10 cores, 32 GB), release build.

## Summary

- **Eleven bugs found and fixed**, three of them able to stall or crash a show: an invalid byte that
  stalled the stream for good, an event lost after the update that created its source, and a wgpu
  panic that ended the compositor on an oversized image.
- **Three scaling fixes**: video converts on the GPU (24 1080p sources at 60 fps went from 9.7 to 59
  fps); Chromium shares a renderer per site (100 text sources went from 12 GB to 0.9 GB);
  VideoToolbox now delivers the bitrate asked for (it delivered about 70%).
- **No data races** (ThreadSanitizer), **no leaks** (threads, processes and `leaks` flat over 150
  churn cycles), **no fuzzing crashes** after fixes (71 million runs).
- **Comfortable limits** for a broadcast at 1080p30 or 1080p60: 32 animated pages, 24 1080p videos,
  100 text sources, 5,000 static items, 4K output, all on 1–4 cores.

## Bugs found

| #   | Where           | Found by                 | What happened                                                                                                                                                                                         | Fix                                                                                                                    |
| --- | --------------- | ------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------- |
| 1   | SSE reader      | property test            | One invalid UTF-8 byte held back everything after it: the stream stalled for good while its buffer grew.                                                                                              | Incremental decoding; invalid bytes become U+FFFD.                                                                     |
| 2   | SSE parser      | property test, timing    | Every chunk rescanned the whole buffer: a long line in small chunks parsed in quadratic time (200,000 one-byte chunks: 36.7 s).                                                                       | Scanning resumes where it stopped (milliseconds).                                                                      |
| 3   | Engine          | randomized race test     | Events read while coalescing updates were routed before the update they follow, so an event for a source that update creates was lost. Minimal case: an update creating `s1`, then an event for `s1`. | Deferred until the update is applied.                                                                                  |
| 4   | Asset store     | property test            | An eviction running late, after the next setup's assets were stored, deleted them.                                                                                                                    | The newest manifest's files are always kept.                                                                           |
| 5   | Asset downloads | review, test             | No timeouts: a server that accepted and stalled held the setup, and every update after it, for good.                                                                                                  | 10 s to connect, 30 s between reads.                                                                                   |
| 6   | Audio           | property test            | One NaN or infinity (a page's Web Audio, a damaged file) poisoned a channel's EQ, compressor and gate, and the mix limiter, for good.                                                                 | Samples cleaned where sources push them; a fault resets what it reached.                                               |
| 7   | Audio           | property test            | A push at a very low rate resampled to gigabytes before trimming; a sync offset outside the schema overflowed.                                                                                        | Trimmed as it grows; offset clamped to 20 s.                                                                           |
| 8   | Compositor      | GPU test                 | A frame larger than the GPU's largest texture (a panorama, an oversized canvas) hit wgpu's default error handler, which panics, ending the compositor.                                                | GPU errors are logged; oversized frames skipped, images scaled to fit, canvases rendered smaller with the same layout. |
| 9   | Video colour    | comparison with Chromium | swscale converted all video with BT.601, so HD looked off.                                                                                                                                            | The stream's tagged matrix and range; BT.709 when untagged, which matches Chromium (measured).                         |
| 10  | Floats          | fuzzing                  | serde_json read some numbers one ulp off, even its own output, so a value the composer wrote could print differently on the text page than in JavaScript.                                             | Workspace parses with `float_roundtrip`.                                                                               |
| 11  | Colour parser   | property test            | `#+f+f+f` parsed (`from_str_radix` takes a sign).                                                                                                                                                     | Hex digits only, as the schema.                                                                                        |

## Property tests and fuzzing

- **Property tests** (proptest; 23 properties across `vignette-target` and `vignette-native`, plus
  11 regression tests for the bugs above):
  - **The stream:** SSE chunking invariance, and UTF-8 decoding equal to `from_utf8_lossy` for any
    bytes and any split.
  - **Assets:** asset file names stay in their directory.
  - **The ring and resampler:** chunking doesn't change the sound, length and range are preserved,
    pulled frames come out in order, and the buffer stays bounded and finite for any input.
  - **The DSP:** output stays finite for every in-schema parameter, recovers from faults, and the
    limiters hold their threshold. A flat EQ is transparent, the sync offset is an exact delay, and
    mute, mono, balance and gain do what they say.
  - **Item geometry:** within the frame, destination and clip; UVs within the crop; all values
    finite.
  - **Pipeline sizes:** frame sizes are even, fit the texture limit and keep the aspect ratio; frame
    rates are bounded.
  - **Output helpers:** NV12 chroma splits correctly, and frame rates become close rationals.
  - **Colour:** parsing matches the schema.
- **GPU tests**:
  - random rectangles render exactly where they're placed (pixel by pixel through the NV12
    readback);
  - a video frame's planes keep their colour across BT.709/BT.601 and video/full range, within 3
    code values;
  - an oversized frame doesn't stop the compositor.
- **Fuzzing** (`crates/vignette-target/fuzz`, cargo-fuzz, 20 minutes per target):
  - the SSE stream in arbitrary chunks: 1.9 million runs;
  - stream messages with a re-encode round trip: 21.8 million runs, after fix 10, which it found
    twice;
  - the text page, checked to never open a tag from the text: 27 million runs.
- Failing seeds are kept in `proptest-regressions/` and replay on every run.

## Races

- **The engine**, under random streams. A fake plugin records every handle's lifetime, with random
  delays and failures.
  - **What the streams contain:** sources created, updated, recreated, failing, removed and changing
    kind; scene switches; events; new setups; random gaps (so updates coalesce); and abrupt
    shutdowns mid-stream.
  - **What is checked:** each handle is disposed exactly once and never used afterwards; each source
    has at most one live handle; the status matches the final snapshot; `shown` matches the active
    scene; events reach their sources.
  - **Results:** 3,000 streams pass after fix 3, and 48 under ThreadSanitizer, with the GPU
    compositor, mixer and engine threads running.
- **ThreadSanitizer** on every `vignette-target` and `vignette-native` test: no reports.
  - Not covered: the CEF main thread and FFmpeg's internals, which aren't instrumented.
- **Churn with real sources**: 150 cycles of adding and removing 8 videos, 4 animated pages or 10
  text pages.
  - Threads and Chromium processes stay flat, and video memory stays flat.
  - Pages retain about 30 KB each per open and close inside Chromium. `leaks` finds nothing
    unreachable, so it's Chromium's bookkeeping and only matters at thousands of page lifetimes.

## Scaling

`node scripts/native-bench.mjs <executable> --suite …` reproduces these. Each scenario streams a
show to the runtime, encoded to a file, and measures 15 s after a 5 s warm-up. CPU and memory cover
the whole process tree, Chromium's helpers included.

**Column definitions:**

- **draw**: the compositor's time per frame, uploads included.
- **readback**: waiting for the GPU, then copying NV12 out.
- **encode**: VideoToolbox, H.264.

The budget is 33 ms per frame at 30 fps and 16.7 ms at 60 fps.

### Many sources, 1080p30

| Sources                      | Holds 30 fps up to              | Cost                          | Memory               |
| ---------------------------- | ------------------------------- | ----------------------------- | -------------------- |
| Colour (static)              | 5,000 items (10,000: 14 fps)    | ~4 µs of draw per item        | flat                 |
| Image 512²                   | 1,000+                          | uploaded once                 | ~1.2 MB each         |
| Video 720p30                 | 32                              | 0.07 cores, ~0.2 ms draw each | ~30 MB each          |
| Video 1080p30                | 16                              | 0.13 cores, ~0.4 ms draw each | ~70 MB each          |
| Browser, animated, same site | 32 (every page painting 30 fps) | 0.03 cores each               | ~5 MB each after fix |
| Text                         | 100+                            | idle once painted             | ~3 MB each after fix |

<details><summary>Full results</summary>

| Scenario      | fps      | late | draw ms (max) | readback ms | encode ms | CPU cores | memory |
| ------------- | -------- | ---- | ------------- | ----------- | --------- | --------- | ------ |
| color x1      | 29.97/30 | 0    | 0.59 (2.4)    | 1.84        | 1.63      | 0.13      | 414 MB |
| color x100    | 30/30    | 0    | 1.1 (6.52)    | 1.91        | 1.19      | 0.12      | 416 MB |
| color x1000   | 30.05/30 | 0    | 4.94 (8.31)   | 2.95        | 0.79      | 0.26      | 437 MB |
| color x5000   | 29.96/30 | 0    | 19.59 (50.17) | 11.29       | 0.66      | 0.94      | 524 MB |
| color x10000  | 13.84/30 | 247  | 43.5 (50.8)   | 29.01       | 0.78      | 1.02      | 621 MB |
| image x100    | 30.01/30 | 0    | 1.1 (8.24)    | 2.11        | 1.23      | 0.13      | 552 MB |
| image x1000   | 30/30    | 0    | 5.35 (11.98)  | 4.65        | 0.95      | 0.29      | 1.6 GB |
| video720 x8   | 30.03/30 | 0    | 1.92 (4.67)   | 2.23        | 0.77      | 0.6       | 684 MB |
| video720 x16  | 30.02/30 | 0    | 3.58 (33.13)  | 2.92        | 0.82      | 1.11      | 839 MB |
| video720 x24  | 29.95/30 | 0    | 5.25 (14.78)  | 3.77        | 0.84      | 1.67      | 1.2 GB |
| video720 x32  | 29.96/30 | 0    | 6.11          | 4.63        | 0.77      | 2.07      | 1.4 GB |
| video1080 x4  | 29.99/30 | 0    | 2.01 (6.22)   | 2.23        | 0.73      | 0.61      | 698 MB |
| video1080 x8  | 30/30    | 0    | 3.11 (5.91)   | 2.64        | 0.58      | 1.03      | 972 MB |
| video1080 x16 | 30/30    | 0    | 6.53 (18.3)   | 4.24        | 0.76      | 2.08      | 1.5 GB |
| browser x8    | 30/30    | 0    | 0.76 (5.73)   | 2.43        | 1.16      | 0.52      | 745 MB |
| browser x16   | 30/30    | 0    | 0.58 (2.39)   | 1.43        | 0.87      | 0.65      | 787 MB |
| browser x32   | 29.97/30 | 0    | 1.42 (3.88)   | 3.39        | 0.97      | 1.13      | 823 MB |
| text x10      | 30.02/30 | 0    | 1 (2.88)      | 2.22        | 2.22      | 0.19      | 684 MB |
| text x100     | 30.07/30 | 0    | 1.03 (11.89)  | 1.8         | 1         | 0.11      | 918 MB |

The 720p x32 row is from three isolated reruns (all 30 fps, 6–7.5 ms draw); in the full matrix one
run measured 26 fps, which did not reproduce.

</details>

### Video on the GPU (fix)

Decoded video used to be converted to RGBA on the CPU (swscale) and uploaded at 4 bytes a pixel on
the compositor's thread. Now 4:2:0 video, which covers H.264, HEVC and VP9 in practice, is uploaded
as its three planes (1.5 bytes a pixel) and converted in the shader. Other pixel formats keep the
RGBA path, now with the right matrix.

| 1080p30 sources, 60 fps canvas | fps before | fps after | draw ms before | after | CPU before | after |
| ------------------------------ | ---------- | --------- | -------------- | ----- | ---------- | ----- |
| 1                              | 60         | 60        | 0.93           | 0.58  | 0.36       | 0.34  |
| 8                              | 59.7       | 60        | 5.92           | 1.9   | 1.84       | 1.11  |
| 12                             | 58.4       | 59.7      | 9.77           | 3.07  | 2.86       | 1.68  |
| 16                             | 42.2       | 59.4      | 19.26          | 4.98  | 4.04       | 2.49  |
| 24                             | 9.7        | 59.0      | 96.9           | 6.38  | 7.01       | 3.7   |

### Chromium: one renderer per site (fix)

Each page had its own renderer process, about 120 MB each for a static text page. Pages now share a
renderer per site (`--process-per-site`):

- every text page is `file:`;
- frame pages come from the composer;
- unrelated sites still get their own process.

Same-site animated pages sharing one renderer still all paint every frame.

| Scenario    | memory before | after  | processes before | after | CPU before | after |
| ----------- | ------------- | ------ | ---------------- | ----- | ---------- | ----- |
| browser x8  | 1.5 GB        | 745 MB | 13               | 6     | 0.84       | 0.52  |
| browser x32 | 4.6 GB        | 823 MB | 37               | 6     | 1.68       | 1.13  |
| text x10    | 1.7 GB        | 684 MB | 15               | 6     | 0.2        | 0.19  |
| text x100   | 11.9 GB       | 918 MB | 105              | 6     | 0.32       | 0.11  |

The cost: a page that crashes its renderer takes its same-site neighbours with it.

### Resolution and frame rate

The mixed scene is a broadcast: full-screen 1080p video, an animated overlay page, a lower third,
eight logos.

| Output   | fps   | readback ms | encode ms | CPU  | memory  | Notes                                                                    |
| -------- | ----- | ----------- | --------- | ---- | ------- | ------------------------------------------------------------------------ |
| 720p30   | 30    | 1.2         | 0.6       | 0.3  | 0.86 GB |                                                                          |
| 1080p30  | 30    | 1.6         | 0.9       | 0.3  | 0.86 GB |                                                                          |
| 1440p30  | 30    | 2.3         | 1.5       | 0.35 | 0.87 GB |                                                                          |
| 2160p30  | 30    | 4.0         | 2.9       | 0.4  | 0.89 GB |                                                                          |
| 4320p30  | 30    | 11.4        | 34.6      | 4.5  | 2.6 GB  | At the limit: VideoToolbox encodes 8K H.264 in software.                 |
| 1080p60  | 60    | 2.0         | 1.4       | 0.5  | 0.73 GB |                                                                          |
| 1080p120 | 119.8 | 1.6         | 1.1       | 0.56 | 0.87 GB | 3 late frames in 15 s.                                                   |
| 1080p240 | 239.5 | 1.4         | 4.3       | 0.66 | 1.5 GB  | The encoder can't keep up: 15 frames and 8 audio blocks dropped in 15 s. |

**The practical ceilings on an M4 are 4K at 60 fps and 1080p at 120 fps.** Past those, H.264
encoding is the limit, not compositing. Readback (waiting for the GPU, then copying NV12) grows with
pixel count; zero-copy encoding (a plan follow-up) would remove it.

### Bitrate (fix)

Before, the encoder was given a maximum equal to the target. VideoToolbox treats a maximum as a hard
one-second data-rate limit and stays well under it. Now it gets the average only. Its one-second
peaks stay within 5% of the target, which is what an ingest limit cares about.

| Target  | delivered before (file, audio included) | video after: average | one-second peak |
| ------- | --------------------------------------- | -------------------- | --------------- |
| 1 Mb/s  | 1.81                                    | 1.44                 | 1.54            |
| 3 Mb/s  | 2.51                                    | 3.01                 | 3.10            |
| 6 Mb/s  | 4.61                                    | 6.02                 | 6.27            |
| 12 Mb/s | 8.94                                    | 12.02                | 12.47           |
| 25 Mb/s | 18.15                                   | 24.12                | 25.26           |
| 50 Mb/s | 24.99                                   | 41.37                | 43.73           |

Bitrate barely affects CPU or encode time: encoding is VideoToolbox's hardware. Two limits remain:

- **At 1 Mb/s, VideoToolbox overshoots** 1080p60 content this busy (it has a floor).
- **Above about 40 Mb/s it delivers less than asked:** this content needs no more.

## Open findings

- **Chromium can't play H.264 or AAC.** The CEF builds the `cef` crate downloads exclude proprietary
  codecs. A browser source whose page plays MP4 video shows nothing: `play()` rejects. VP9 and WebM
  play, and the colours match native video. OBS ships a CEF built with proprietary codecs. Matching
  it means building CEF with `proprietary_codecs`, which brings codec licensing with it.
- **Settling means composited, not painted.** A revision settles once its sources are created and a
  composited frame shows it. A page's first paint and a video's first frame can come later. The OBS
  runtime behaves the same.
- **Draw cost per item is a bind group and draw call each.** That's fine up to 5,000 items.
  Instanced drawing would raise the ceiling if any show ever needs more.
- **Zero-copy encoding** (an IOSurface-backed frame for VideoToolbox) would remove the NV12
  readback, which is the largest cost per frame at 4K and above.
- **Hardware video decoding** would cut the remaining CPU per video source, about 0.13 cores per
  1080p30 stream in software.

## Observability

`--stats <seconds>` writes the pipeline's statistics as a JSON line to stderr:

- frame rate, late frames, and draw, readback and encode time (mean and longest);
- dropped video frames and audio blocks;
- frames presented by sources;
- items and audible channels.

The benchmarks read these, and so can anyone watching a running show.

## Addendum: after plan 020

[Plan 020](../../plans/020-shared-target-kernel.md) moved both Rust runtimes onto one kernel,
validated messages where they are decoded, and moved frame uploads off the compositor's thread.

| Measure                         | Before plan 020 | After                                                |
| ------------------------------- | --------------- | ---------------------------------------------------- |
| Draw, 16 1080p videos at 60 fps | 4.98 ms         | 0.57–0.78 ms                                         |
| Draw, 32 720p videos at 30 fps  | 6.3 ms          | 1.2 ms                                               |
| 24 1080p videos at 60 fps       | 59.0 fps        | 58.8–59.0 fps (one run of four: 54)                  |
| Settle, 24 1080p videos         | 498 ms          | 216–238 ms (renders no longer wait for every create) |
| Settle, 10,000 colour sources   | 484 ms          | 580 ms                                               |
| Memory, 50 image sources        | 499 MB          | 346 MB (no copy of the pixels kept)                  |

What changed in behaviour, for both runtimes:

- **A message outside the schema is malformed.** A bounded number out of range, an ID that is not a
  stable ID, or a duplicate source, scene or filter ID ends the stream with an error, as an
  undecodable message does. (`mix: null`, which the composer never writes, is one: test streams that
  sent it now fail.)
- **Events wait for their source.** An event for a source the preceding update declares is delivered
  after the source is created; before, it was dropped when the source was not live yet.
- **A revision settles with the sources live when it renders**, and again as creates finish, as the
  TypeScript kernel and the OBS runtime already did; the native runtime used to wait for every
  create.
- **A failed update leaves no handle** in the native runtime too: the source is in error until its
  props change.
