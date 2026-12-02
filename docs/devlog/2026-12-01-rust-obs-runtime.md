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

## 3. Plugins: the process protocol, the JavaScript host and a Rust probe

- **Process plugins** (`process_plugin.rs`): a plugin process speaks newline-delimited JSON-RPC 2.0
  on stdio. The runtime calls `initialize`, `load`, `create`, `update`, `event` and `dispose`; the
  process calls back `resolveAsset`, `sourceFile`, `request` and `port` for a handle's context, and
  may notify `input` when a handle's input changes by itself. A handle without `update` answers
  `{ recreate: true }`, and the runtime re-creates it, as the TypeScript runtime does.
- **`@strangecyan/vignette/obs/plugin-host`** (`src/cli/plugin-host.ts`) serves any JavaScript
  `ObsSourcePlugin` module over that protocol: `vignette-obs --source <module.js>` runs
  `node <plugin-host> <module>`, with the host resolved from the working directory. Frame URLs are
  computed in the host, since `context.frames` is synchronous. stdout carries the protocol, so the
  host sends `console.log` to stderr.
- **Plugins linked into a Rust build**: the CLI is now a library too, and
  `vignette_obs_cli::main_with(plugins)` runs the same command line with extra plugins.
  `crates/vignette-obs-probe` uses it to build `vignette-obs-probe`: the conformance probe ported to
  Rust and linked in.

**Result:** the `plugin` and `plugin-fallback` cases pass with the JavaScript probe through the
plugin host and with the Rust probe linked in, against the same recorded `expected.json`, trace for
trace (load and create counts, page hashes, dispose and event marks).

## 4. The planner, differentially; the namespace, as a property

- `pnpm --filter @strangecyan/vignette planner-fixtures` runs the OBS tests (planner, machine and
  target) with the planner wrapped, and records every call's input and result:
  `crates/vignette-obs/tests/fixtures/planner.json`, 130 distinct calls covering 16 operation kinds
  and 7 refusals. `tests/planner.rs` replays them through the Rust planner: **every call gives the
  same plan, operation for operation**. Tampering with one recorded key fails the test, as it
  should.
- `tests/namespace.rs` (proptest, 512 cases) plans the recorded snapshots against generated
  observations mixing the show's resources with another show's and an operator's, including operator
  items in managed scenes, and checks that no operation creates, changes or removes anything outside
  `vignette/<show>`.

## 5. Packaging

- `vignette obs --runtime rust` runs the Rust binary with the same flags: `VIGNETTE_OBS_BINARY`, or
  the platform's `@strangecyan/vignette-obs-<os>-<arch>` package. SIGTERM reaches the binary, which
  disposes every source before disconnecting; the harness's `restart` case passes through the
  launcher.
- `scripts/pack-obs-runtime.mjs <triple> <binary>` writes a platform package (`os`/`cpu` set,
  `bin/vignette-obs`). The packages are not `optionalDependencies` of `@strangecyan/vignette` yet:
  they are unpublished, and listing them would break installs. That is a release follow-up, with a
  CI matrix to build each target.
- `cargo publish --dry-run -p vignette-obs` passes; the name is free on crates.io. The planner
  fixtures are excluded from the crate. `vignette-obs-cli` can be published once `vignette-obs` is.

## Consistency

Three full runs each of every case against the TypeScript runtime, the Rust runtime (JavaScript
probe through the plugin host), and the Rust-linked probe for the plugin cases: all conform, every
run.

## 6. Real OBS, and videos

On the Windows test PC's isolated OBS 33.0.1 (obs-websocket 5.7.6, real GPU, password set,
disposable `vignette-test` collection), with the Rust runtime cross-compiled from macOS
(`x86_64-pc-windows-gnu`, MinGW; `dlltool` cannot take a target directory with spaces, so build into
one without):

- **The conformance harness against real OBS**: every case a real OBS can run (10 of 14; `outage`,
  `failures`, `old-obs` and `plugin-fallback` need the fake) conforms with the TypeScript runtime,
  the Rust runtime (the JavaScript probe through the plugin host, on Windows), and the Rust-linked
  probe. This is also the first check of the Rust client's password authentication against OBS.
- It found three fake-versus-OBS gaps, all in the harness: a real OBS always has a program scene
  (one outside the harness's scope now reads as `null`); Windows paths (compared with `/` under
  `{dir}`); and **OBS cannot keep a `null` inside input settings: it reads back as `{}`**. The probe
  wrote `asset: null`, so its settings never matched, every convergence re-applied them, each
  re-apply's `InputSettingsChanged` started another, and the loop brought the isolated OBS down. The
  probe now writes `""`.
- **Open question**: any plugin whose settings hold a `null` would loop the same way, in either
  runtime. Both could strip nulls before sending, or treat `{}` as matching `null`. That changes
  both runtimes' behaviour, so it is left for a decision.
- **Videos** (not committed; `recordings/` in the worktree): the kitchen-sink show driven by the
  Rust runtime, with the MoQ plugin through the JavaScript plugin host, recorded by OBS for 37 s;
  halfway through the runtime is killed and a new one started. OBS stays on air meanwhile (the frame
  pages keep following the stream; text and MoQ freeze), and the new process adopts everything. The
  same scenario with the TypeScript runtime, which adopts what the Rust runtime left; and both side
  by side.

## 7. Rust only, in place (plan 018)

The TypeScript OBS runtime is gone, with no fallback. `@strangecyan/vignette/obs`'s `obsTarget` runs
`vignette-obs -` as a child process: each stream message goes to its stdin as a JSON line, and its
`--status-json` lines come back as `TargetStatus`, with error messages turned back into `Error`s
(the same `Error` for a repeated message, so status identity stays stable). Closing stdin is the
shutdown signal on every platform (Windows has no SIGTERM): the runtime disposes every source while
OBS is connected, closes its plugin processes' stdin so they do the same, and exits.

- **No JavaScript OBS plugins.** `ObsSourcePlugin`, the built-in JS OBS plugins, the plugin host,
  `--runtime`, and `obsTarget`'s `transport`, `clock`, `retry`, `frames`, `builtins` and
  `assets.fetch` are removed. A plugin is an `ObsPlugin`, `{ binary }`: an executable speaking the
  process plugin protocol. `vignette_obs::process_plugin::serve` is now its plugin side, so any Rust
  `ObsSourcePlugin` becomes an executable in one line; context calls (`resolve_asset`,
  `source_file`, `request`) go back to the runtime, so `resolve_asset` became async.
- **MoQ is a separate Rust plugin**, `packages/moq/obs-plugin` (`vignette-moq-obs`), with only the
  relay path: the native `moq_source` path is gone. It ports the JS relay exactly, down to the
  stderr line the soak harness parses. `@strangecyan/vignette-moq/obs` exports `moqObs`, a reference
  to the binary in this platform's `@strangecyan/vignette-moq-obs-*` package.
- **Packaging.** `npm/` holds the ten platform packages (two binaries × macOS arm64 and x64, Linux
  x64 and arm64, Windows x64) as workspace members and `optionalDependencies`, so the workspace
  links them as npm installs them. `pnpm build` starts with `scripts/native-packages.mjs build`, so
  building now needs a Rust toolchain. The OBS container image gets a Rust build stage.
- **Tests.** The OBS unit tests went with the code they tested (planner, machine, executor, target);
  the Rust tests, the recorded planner fixtures and the conformance harness cover it. The `runObs`
  tests now drive a stand-in runtime script, which checks the stdin and stdout contract and the
  shutdown without the Rust build. The harness gained a `moq` case: the real MoQ plugin against a
  stand-in `moq` CLI.

**Result:** all fifteen cases conform through `vignette obs` (the JS layer and the binary) and
against the binary directly; the fourteen recorded before the cut-over are unchanged. No relay or
plugin process outlives a run.
