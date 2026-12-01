# Devlog: the OBS runtime in Rust

Running log of [plan 017](../../plans/017-rust-obs-runtime.md). Newest entries at the bottom.

## 1. Scaffold, stream types and the obs-websocket client

- The workspace is `Cargo.toml` at the root with `crates/vignette-obs` (the library),
  `crates/vignette-obs-cli` (the `vignette-obs` binary) and `xtask` (code generation). The toolchain
  is pinned to 1.94; the crates declare `rust-version = 1.88` (let chains).
- **Stream types are generated.** `pnpm --filter @strangecyan/vignette schema` exports
  `StreamMessageSchema` to `crates/vignette-obs/schema/stream.schema.json` with the main sub-schemas
  named through a Zod registry, so typify gives them real names (`Snapshot`, `Item`, `AudioFilter`,
  …). Two adjustments for generation: `z.json()` becomes an untyped value, and
  `additionalProperties: false` is dropped, because Zod objects strip unknown keys rather than
  reject them, and a runtime must accept fields a newer composer adds. `cargo xtask codegen` writes
  `stream/generated.rs`; `--check` keeps it fresh. typify needs `regress` for the `sha256-…`
  pattern.
- **obs-websocket requests are generated** for the 38 requests the runtime sends, from the vendored
  `protocol.json`: one struct per request and response. Whole numbers serialize as integers, as
  JavaScript clients send them.
- **`obws` was evaluated and not adopted**: it defines request batches only privately
  (`pub(crate) struct RequestBatch`) and has no raw request call. The convergence executor needs
  batches and plugins need raw requests, so the client is ours: about 400 lines on
  `tokio-tungstenite`, JSON encoding, password authentication, batches, events and close codes.
- Generated files are `#[rustfmt::skip]`, so `cargo fmt` does not make `codegen --check` fail.

## 2. Planner, executor, convergence, kernel and built-ins

- The planner (`plan.rs`) is a function-for-function port of `planner.ts`. Maps that the TypeScript
  iterates in insertion order are `IndexMap`s, so plans list operations in the same order. Numbers
  are written the way JavaScript writes them (`1920`, not `1920.0`), and `Math.round` is reproduced
  (halves up).
- The TypeScript runtime's XState machines (kernel, OBS connection and convergence) are one Tokio
  task, `engine.rs`, that owns all state. Async work (connect, observe, execute, creates, applies,
  the asset stage, timers) runs in spawned tasks that report back as commands; each carries a token,
  and a result for a state already left is ignored, which is what stopping an XState actor does.
- **One deliberate difference**: a handle's `input` is read when a revision is applied (after
  `update`), not on every re-plan. Every plugin in the repository changes its input only in `create`
  or `update`, so no case can tell.
- No in-process OBS transport trait: the Rust runtime is tested over the wire against the
  conformance harness's fake OBS, which is what the harness is for.
- Built-ins: color, image, video, audio, browser, frame and text. The text page is the TypeScript
  page byte for byte (`textCss`, `fontFaceCss`, `pageHtml` ported).

**Result: all twelve non-plugin conformance cases pass against the Rust binary on its first run**
(`basic`, `layout`, `scenes`, `shared-sources`, `source-lifecycle`, `media-audio`, `pages`,
`restart`, `operator`, `outage`, `failures`, `old-obs`), with no change to any `expected.json`.
