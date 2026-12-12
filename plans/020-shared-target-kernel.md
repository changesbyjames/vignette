# Plan 020 — One target kernel for the Rust runtimes, schema validation, source surfaces

Status: DONE

## Why

Testing the native runtime ([the limits report](../docs/devlog/2026-12-02-native-runtime-limits.md))
fixed bugs one at a time that come from three structural causes:

1. **Two reconciliation engines.** `vignette-obs` (1,350 lines, the TypeScript kernel's design: one
   command loop, async work in tasks reporting back by token) and `vignette-native` (530 lines,
   awaiting all plugin work inline) do the same job differently. The native one lost events, held
   every source behind the slowest, and could not shut down during a stalled download; both had the
   late-eviction race.
2. **No validation where the stream is decoded.** The Zod schemas bound every number, but the
   generated Rust types enforce none of it, so defensive clamps spread through the runtime.
3. **The compositor uploads every source's frames** on its own thread, so frame time grows with the
   number of video sources, and three frame paths (memory, planes, imported textures) bind
   differently.

## Decisions

1. **Validation** happens once, in `vignette_target::stream::decode_*`, against the JSON Schema the
   Zod schemas export (embedded; `jsonschema`), plus what JSON Schema cannot say: stable IDs, filter
   IDs unique per channel, source and scene IDs unique per snapshot. A message that fails is
   `StreamError::Malformed`, as a malformed one is today. Clamps that guard against inputs the
   schema does not describe (NaN from a page's audio, image files larger than a texture, canvases
   larger than the GPU) stay; the sync-offset clamp goes.
2. **The kernel** moves to `vignette_target::kernel`, generic over a `Medium` (how a runtime creates
   handles and renders a snapshot). It is the OBS engine's kernel half, with one change: **each
   source is a task with an ordered mailbox** (wanted source, events, shown, dispose).
   - Updates dispatch to the sources as soon as they arrive; rendering is serialized, newest wins,
     results of superseded renders are ignored by token.
   - A slow create delays only its source: rendering proceeds with the live handles and repeats as
     creates finish (as the TypeScript kernel and the OBS engine do). A revision settles once the
     medium shows it with the sources live at that time; updates to live sources complete first.
   - An event reaches the sources the latest update declares, in stream order: behind a create or
     update still running. (The TypeScript kernel drops events for sources not live yet; aligning it
     is a follow-up.)
   - A failed update disposes the handle and puts the source in error until its props change, as in
     the TypeScript kernel and the OBS engine (the native engine kept the handle).
   - `shown` is the kernel's: a source is shown when the active scene places it in a visible item or
     lists it in `audio`; handles that do not care ignore it.
   - Every source's outputs are fenced by handle: a disposed or replaced handle's late frames are
     dropped.
3. **The runtimes become media.** `vignette-native`'s engine becomes `NativeMedium` (pipeline,
   per-source outputs, render = publish and wait for a composited frame). `vignette-obs`'s engine
   keeps its OBS half (connection, observe, plan, execute, page reloads) as `ObsMedium`, an actor the
   kernel renders through; its plugin readiness gate (OBS observed) moves into its `create`. The
   OBS conformance harness must pass unchanged.
4. **Source surfaces.** `VideoOutput` uploads on the presenting thread into a small ring of textures
   it owns (RGBA, or three planes and their conversion), and publishes the bound result; the
   compositor only draws. Imported textures (Chromium) publish directly.

## Phases

1. Validation, with property tests that bounded values outside the schema are rejected and every
   conformance fixture is accepted.
2. The kernel with a fake medium, and the randomized lifetime test moved to it (no GPU).
3. `NativeMedium`; native engine removed; native tests pass.
4. `ObsMedium`; OBS engine's kernel half removed; `pnpm rust:check` and both conformance runs pass.
5. Source surfaces; GPU tests and benchmarks show no regression and less draw time.

STOP if the OBS conformance harness fails in a way that needs a fixture change: that is a behaviour
change for OBS users, to be decided, not absorbed.

## Result

- Phase 1: every message is validated where it is decoded; all conformance fixture messages pass,
  property tests check bounds and ID syntax.
- Phases 2–4: `vignette_target::kernel`; `vignette-native` (530 lines of engine) and
  `vignette-obs` (1,350) are media. The randomized lifetime test runs against the kernel without a
  GPU (2,000 streams) and against the native runtime (600); it found four kernel bugs on the way,
  all fixed (a superseded failure shown as the source's state; a revision settling with an update
  still queued; a superseded source skipped with events for it behind; status built per command,
  quadratic in sources). The OBS conformance harness conforms unchanged, directly and through
  `vignette obs`, after one fix the harness caught: renders wait for removed sources' disposals, so
  a plugin's disposal reaches OBS while its input exists.
- Phase 5: frames upload on one thread per device, not the compositor's: drawing 16 1080p videos at
  60 fps takes 0.6 ms (was 5 ms). At the limit measured, 24 at 60 fps, throughput is as before
  (about 59 fps): the upload is the same work, moved; its lock is wgpu's queue lock.

## Follow-ups

- Align the TypeScript kernel's event delivery (events wait for sources the update declares).
