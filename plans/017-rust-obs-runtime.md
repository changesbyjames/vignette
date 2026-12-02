# Plan 017 — The OBS runtime in Rust, as a library crate

Status: IN PROGRESS (steps 1–8 done, see docs/devlog/2026-12-01-rust-obs-runtime.md; step 9, the switch-over, awaits the operator's decision)

## Objective

Reimplement the OBS runtime (what `vignette obs` runs today: follow a show's stream, converge OBS
to each snapshot, report status) in Rust. Ship it as a library crate that another Rust project can
embed, and as a binary that `vignette obs` launches. It must pass every case of the OBS conformance
harness (`packages/obs-conformance`) without a single change to an `expected.json`. Once it does,
the Rust runtime becomes the only non-web runtime, and the TypeScript OBS target is retired in a
later plan.

The TypeScript runtime stays the reference until then. Its behaviour, not this plan's prose, is the
specification: where this plan and a recorded fixture disagree, the fixture wins and the
disagreement is a STOP.

## Decisions

1. **The core is the convergence engine, not the websocket client.** The work is the planner
   (desired snapshot + observed OBS + plugin inputs → ordered operations or refusals), the
   convergence loop around it, the target kernel (plugin handle lifetimes, the asset stage, status)
   and the plugin host. The obs-websocket client is a thin edge.
2. **Two crates, split no further until a second consumer appears.** `vignette-obs` is the
   library; `vignette-obs-cli` is the binary. A separate obs-websocket client crate, a separate
   stream crate and so on are rejected for now, as plan 001 rejected premature package splits.
3. **The stream's types are generated from the Zod schemas; nothing else is.** `StreamMessageSchema`
   exports to JSON Schema (`z.toJSONSchema`, `io: "output"`; checked to work on 2026-12-01), and
   `typify` turns that into serde types. The generated file is checked in and CI checks it is fresh,
   as `obs-conformance generate --check` does for fixtures. The composer→runtime contract can then
   never drift between languages.
4. **obs-websocket requests are typed for the subset the runtime uses, with a raw path beside
   them.** A small generator reads the vendored `reference/obs-websocket/protocol.json` (5.7.4) and
   emits request and response structs for the requests in `REQUIRED_OBS_REQUESTS` plus the few
   others the runtime sends. `call_raw(type, json) -> json` and `call_batch` stay untyped, because
   plugins send arbitrary requests (`context.request`). Evaluate `obws` first: adopt it only if it
   supports request batches and raw requests. Otherwise write the client (about 300 lines on
   `tokio-tungstenite`).
5. **JSON encoding only.** The fake and OBS both speak JSON. MessagePack (`rmp-serde`) is an
   optional feature, added only if someone needs it.
6. **Lifecycles are tasks that own an enum, not a state-machine crate.** Each lifecycle the
   TypeScript code models with XState (connection, convergence, kernel) is one tokio task. It owns
   its state as an `enum`, receives events on an `mpsc` channel, and loops on `tokio::select!`.
   Time comes from an injectable `Clock` trait, so retry and backoff tests use a manual clock, as
   `ManualClock` does today.
7. **Plugins: Rust traits for code that links the crate, a process protocol for everyone else.**
   - A Rust project embedding the crate registers plugins in code: `ObsSourcePlugin` and
     `ObsHandle` traits, statically linked. Built-ins are implemented the same way. This is what
     "a plugin defines a Rust entry point" means.
   - The `vignette-obs` binary loads third-party plugins out of process: a plugin is a command
     speaking newline-delimited JSON-RPC 2.0 on stdio. A Node shim (a new
     `@strangecyan/vignette/obs/plugin-host` export) wraps any existing JS `ObsSourcePlugin` module,
     so Moq and the conformance `probe` keep working unchanged.
   - Dynamic libraries (`libloading`, `abi_stable`) are rejected: Rust has no stable ABI. WASM
     components are deferred: plugins that spawn processes and take ports (Moq) need host functions
     nobody has designed yet.
8. **The kind-change refusal stays.** An input of the wrong kind is never replaced, because that
   would lose filters an operator added (`planner.ts`, `planInput`). The `source-lifecycle` and
   `plugin` cases record it.
9. **Text pages are byte-for-byte.** Port `textCss`, `fontFaceCss` and the page template exactly;
   the `pages` and `restart` cases compare page files by hash.

## Crate layout

```
Cargo.toml                       # workspace: members = ["crates/*"], edition 2024
rust-toolchain.toml              # pinned stable (1.94 at the time of writing)
crates/
  vignette-obs/                  # the library, published as `vignette-obs`
    schema/stream.schema.json    # exported from Zod, checked in
    src/
      lib.rs                     # public API re-exports; #![deny(missing_docs)]
      stream/                    # generated types (generated.rs), SSE and WebSocket readers, reconnect
      obs/                       # client, generated requests (protocol.rs), events, auth
      observe.rs                 # bootstrapObsState: one consistent read of the namespace
      plan/                      # the planner: pure, no I/O, no async
      execute.rs                 # runs a plan; batches; maps failures
      converge.rs                # the connection + convergence task
      kernel/                    # handle lifetimes, asset stage, status, events
      plugin.rs                  # ObsSourcePlugin, ObsHandle, PluginContext
      sources/                   # built-ins: color, image, video, audio, browser, frame, text
      assets.rs                  # content-addressed file store
      naming.rs, directory.rs, clock.rs, status.rs, error.rs
  vignette-obs-cli/              # binary `vignette-obs`: clap, --status-json, process plugins
xtask/                           # `cargo xtask codegen` (stream types, obs requests), `codegen --check`
```

`vignette-obs` features: `sse` and `websocket-stream` (default on), `builtins` (default on),
`msgpack` (off). TLS through `rustls` only, never OpenSSL. Check before the first publish that the
name `vignette-obs` is free on crates.io.

## Public library API

The API mirrors the TypeScript `Target` contract, so embedding the crate feels like using
`obsTarget`:

```rust
let runtime = ObsRuntime::builder()
    .obs(ObsConnect::new("ws://127.0.0.1:4455").password(secret))
    .dir(cache_dir)                    // default: the same per-platform cache dir as defaultObsDirectory()
    .plugin(MyPlugin::new())           // repeatable; later wins per kind, including over built-ins
    .builtins(true)
    .retry(RetryOptions::default())    // 250 ms initial, ×2, 10 s cap, 0.2 jitter, 5 not-ready retries
    .build()?;

let following = runtime.follow(vignette_obs::stream::connect(url)?); // or any Stream<Item = Result<StreamMessage>>
runtime.apply(message);                                               // one message, for hosts that own the stream
let mut status = runtime.status();                                    // tokio::sync::watch::Receiver<TargetStatus>
runtime.settled(revision).await?;
runtime.shutdown().await;                                             // disposes handles, disconnects
```

Library rules: no stdout or stderr writes (only `tracing`), no global state, no `process::exit`,
no panics on any input from the stream or OBS. Every future is `Send + 'static`. Cancellation uses
`tokio_util::sync::CancellationToken`. `thiserror` errors are public and `#[non_exhaustive]`. The
planner, observer and executor are `pub(crate)`. A `testing` feature exposes `ManualClock` and a
transport trait for tests, as `@strangecyan/vignette/obs/testing` does.

```rust
pub trait ObsSourcePlugin: Send + Sync + 'static {
    fn kind(&self) -> &str;
    fn load(&self) -> BoxFuture<'_, Result<(), PluginError>> { ready(Ok(())) }
    fn create(&self, source: Source, cx: PluginContext) -> BoxFuture<'_, Result<Box<dyn ObsHandle>, PluginError>>;
}
pub trait ObsHandle: Send {
    fn input(&self) -> ObsInput;                         // read on every convergence
    /// Default `Recreate`: a handle without update is re-created on changed props.
    fn update(&mut self, source: Source) -> BoxFuture<'_, Result<Updated, PluginError>> { ready(Ok(Updated::Recreate)) }
    fn event(&mut self, event: ShowEvent) -> BoxFuture<'_, ()> { ready(()) }
    fn dispose(self: Box<Self>) -> BoxFuture<'static, ()> { ready(()) }
}
```

`PluginContext` has what `ObsPluginContext` has: `canvas`, `cancel` (the abort signal),
`assets().resolve(name)`, `frames(frame, id, build)`, `input_kinds()`, `port()`,
`source_file(id, ext)` and `request(id, type, json)`. Boxed futures keep the traits object-safe; a
move to native async traits waits until `dyn` async traits are stable.

## The CLI contract

`vignette-obs <stream-url> [--obs-url] [--password] [--dir] [--source <spec>]… [--status-json]`
takes exactly the flags `vignette obs` does, so the harness template only changes its program:

```
vignette-obs {stream} --obs-url {obs} --dir {dir} --status-json {sources}
```

`--status-json` writes `statusRecord` lines (`cli/obs.ts`); the human status line goes to stderr.
SIGTERM and SIGINT shut down gracefully, and a second signal exits. A `--source` naming a JS module
runs it through the Node shim; a spec naming an executable runs it directly.

## Behaviour to port exactly

Read the TypeScript source for each; the harness checks all of it.

- **Names** (`obs/naming.ts`): `vignette/<show>` registry scene holding every managed input,
  disabled; `vignette/<show>/<scene>`; `vignette/<show>/<source>`; filters `vignette/<show>/<filter>`.
  Nothing outside the namespace is ever modified.
- **Files** (`obs/asset-store.ts`, `obs/target.ts`): assets at `<dir>/assets/<hex sha256><ext>`;
  plugin files at `<dir>/sources/<first 32 hex of sha256(managed input name)><ext>`; neither is
  deleted on shutdown.
- **Capabilities** (`obs/bootstrap.ts`): `REQUIRED_OBS_REQUESTS` preflight; `cropToBounds` from
  obs-websocket 5.5.0; input kinds from `GetInputKindList`.
- **Convergence** (`obs/machine.ts`): observe → plan → execute → observe until the plan is empty;
  `remoteChanged` re-observes; status 207 retries up to 5 times before reconnecting; scene
  collection switches pause; a preflight problem fails the revision and keeps the last one.
- **Page reloads** (`reloadPagesWhenConverged` in `obs/target.ts`): frame pages once per connect
  and per setup, text pages once per connect, after a live convergence.
- **Planner details** (`obs/planner.ts`, 917 lines): transforms, fit, crop, alignment, rotation,
  opacity, stacking order, program scene changes only when `activeScene` changes, audio channels
  and managed filters, and the kind-change refusal.

## Steps and milestones

Each milestone ends with every gate green and the named harness cases passing against the Rust
binary (`pnpm --filter @vignette/obs-conformance check <cases> --runtime "…"`).

1. **Scaffold.** Workspace, toolchain pin, both crates, `xtask`, CI-equivalent root scripts
   (`pnpm rust:check` running fmt, clippy, test and doc). Add `obs-conformance serve-fake --port`
   so Rust integration tests use the same fake OBS as the harness.
2. **Stream types and readers.** Export `stream.schema.json` from Zod (`pnpm --filter
   @strangecyan/vignette schema`), generate `stream/generated.rs` with `typify`, then implement the
   SSE and WebSocket readers with reconnect. Gate: every fixture's `case.json` snapshots and setup
   deserialize and re-serialize to identical JSON.
3. **obs-websocket client.** Hello, Identify, authentication, requests, batches (`haltOnFailure`),
   events and close codes, tested against `serve-fake` and its injected failures.
4. **Planner, as a differential port.** Add a TS script that records planner inputs and outputs
   from `planner.test.ts` and the harness runs as JSON. Rust tests replay them: the same input must
   give the same plan, operation for operation. Add `proptest` invariants: nothing outside the
   namespace, the plan reaches a fixed point.
5. **Executor, convergence, kernel, assets; built-ins color, image, browser.** Cases: `basic`,
   `layout`, `scenes`, `shared-sources`, `operator`, `failures`, `outage`, `old-obs`.
6. **Remaining built-ins: video, audio, frame, text.** Cases: `media-audio`, `pages`, `restart`,
   `source-lifecycle`.
7. **Plugin host.** Traits are done in 5; now the JSON-RPC process protocol, the Node shim export,
   and a Rust port of `probe` as the reference Rust plugin. Cases: `plugin` and `plugin-fallback`,
   run once with the JS probe through the shim and once with the Rust probe linked in. Both must
   match the same `expected.json`.
8. **Packaging.** Per-platform npm packages carrying the binary as optional dependencies of
   `@strangecyan/vignette`, as esbuild does. `vignette obs` gains `--runtime rust|node` with
   `node` as the default. `cargo publish --dry-run` passes for both crates.
9. **Switch-over** (a decision for the operator, not automatic): default `vignette obs` to the Rust
   runtime once every case passes against it, a real-OBS run (`check --obs-url`) passes, and the
   kitchen-sink OBS integration test passes through the Rust binary.

## Verification gates

- The six repository gates in `AGENTS.md`.
- `cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test`,
  `RUSTDOCFLAGS=-Dwarnings cargo doc --no-deps`, `cargo xtask codegen --check`.
- The conformance harness against the Rust binary for the milestone's cases, then all cases, three
  runs in a row (the TypeScript runtime passes 6 of 6 today).
- `pnpm test:obs-conformance` against the TypeScript runtime still passes, so the reference does
  not move under the port.

## STOP conditions

- A case cannot pass without changing an `expected.json`. Re-recording is a behaviour change: stop
  and ask. Never edit expectations to fit the port.
- The Zod-exported schema loses information `typify` needs (a refinement, a transform, a record
  of JSON): stop and decide between adjusting the schema and writing those types by hand.
- The harness's fake OBS differs from real OBS in a way the port depends on: fix the fake
  (`FakeObs` in `@strangecyan/vignette/obs/testing`) and re-record with review, as a separate change.
- `obws` is adopted and later needs patching to support batches or raw requests: stop and switch
  to the in-house client instead of forking.

## Deferred

- WASM plugins.
- MessagePack.
- Retiring the TypeScript OBS target and `FakeObs`'s role as the reference (after step 9).
- Splitting the obs-websocket client into its own crate (when a second consumer appears).
