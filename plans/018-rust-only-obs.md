# Plan 018 — The OBS runtime is Rust only

Status: DONE (see docs/devlog/2026-12-01-rust-obs-runtime.md, entry 7)

## Objective

Replace the TypeScript OBS runtime with the Rust one in place, with no fallback: `obsTarget` and
`vignette obs` keep their shape, and run the Rust runtime underneath. OBS source plugins are Rust
only; MoQ's OBS plugin becomes a real separate plugin that keeps only its relay path.

## Decisions

1. **The runtime runs as a child process.** `obsTarget` spawns `vignette-obs -`: stream messages go
   to its stdin as JSON lines, status comes back on stdout (`--status-json`), and closing stdin, on
   `dispose()` or when the host exits, disposes every source while OBS is still connected, then
   exits. A napi addon was considered; with JavaScript plugins gone, nothing needs to run in the Node
   process, and one binary serves every host. Windows has no SIGTERM, so stdin closing is the
   shutdown signal everywhere.
2. **Plugins are separate processes.** A plugin is an executable that speaks newline-delimited
   JSON-RPC on stdio (`vignette_obs::process_plugin`): `serve(plugins)` is the plugin's side,
   `ProcessPlugin::spawn` the runtime's. No ABI is shared and no unsafe code is needed. Rust programs
   can still link plugins in (`ObsRuntimeBuilder::plugin`, `vignette_obs_cli::main_with`).
3. **There is no JavaScript OBS plugin API.** `ObsSourcePlugin` and friends, the built-in JS OBS
   plugins, the plugin host and `vignette obs --runtime` are removed. A JS package refers to its
   plugin with an `ObsPlugin` (`{ binary }`); `--source` takes such a module or an executable path.
4. **Binaries ship as per-platform packages** (`npm/<name>-<os>-<arch>`), `optionalDependencies` of
   the package that runs them: `@strangecyan/vignette-obs-*` for `@strangecyan/vignette`,
   `@strangecyan/vignette-moq-obs-*` for `@strangecyan/vignette-moq`. In the workspace they are
   members, linked as npm installs them; `scripts/native-packages.mjs build` fills the host's.
5. **MoQ keeps only the relay.** The `moq_source` path is removed; `packages/moq/obs-plugin` relays
   through the `moq` CLI exactly as the JavaScript plugin did (arguments, readiness probe, supervised
   restarts with the same stderr line, SIGTERM then SIGKILL).
6. **`FakeObs` stays** in `@strangecyan/vignette/obs/testing` for the harness; `ManualClock` goes.

## Follow-ups

- A CI matrix that builds both binaries for every target in `scripts/native-packages.mjs` and
  publishes the platform packages before `@strangecyan/vignette` and `@strangecyan/vignette-moq`.
- `pnpm build` needs a Rust toolchain; CI images must have one.
