# Architecture

[`README.md`](../README.md) is the specification; this page maps it onto the code. Plan
[014](../plans/014-vision-refactor.md) records the decisions behind it.

```
show (React) ──▶ composer ──▶ stream ──▶ target (React, DOM, OBS, or yours)
```

## Pieces and where they live

Everything is one package, `packages/vignette` (`@strangecyan/vignette` on npm), split by directory
under `src/`.

| Directory         | Holds                                                                                        | Entry                                                              |
| ----------------- | -------------------------------------------------------------------------------------------- | ------------------------------------------------------------------ |
| `core`            | snapshot schemas, `defineSource` and the built-in definitions, validation, the Yoga compiler | `@strangecyan/vignette`                                            |
| `react-authoring` | `<Show>`, `<Scene>`, `<Layer>`, `<Use>`, the reconciler host config, lowering to a show tree | `@strangecyan/vignette`                                            |
| `compose`         | `compose()`: React root, compile on commit, publish the stream (`machine.ts`)                | `@strangecyan/vignette`                                            |
| `stream`          | `setup` / `update` / `event` messages, the replaying hub, `toSseEvent`, `fromSse`            | `@strangecyan/vignette`                                            |
| `target`          | `createTarget`: the kernel every target shares (plugin checks, asset stage, plugin lifetime) | `@strangecyan/vignette`                                            |
| `react`           | `<Stream>`, `<Stage>`, hooks and the built-in React views                                    | `@strangecyan/vignette/react`                                      |
| `dom`             | `domTarget` and the built-in DOM plugins                                                     | `@strangecyan/vignette/dom`                                        |
| `obs`             | `obsTarget`, which runs the Rust OBS runtime as a child process; `FakeObs`                   | `@strangecyan/vignette/obs`, `@strangecyan/vignette/obs/testing`   |
| `native`          | `nativeTarget`, which runs the native runtime as a supervised child process                  | `@strangecyan/vignette/native`                                     |
| `frame`           | `frame()` for shows; `mountFrames`, the frame page's entry (`frames.js` only)                | `@strangecyan/vignette/frame`, `@strangecyan/vignette/frame/mount` |
| `bundle`          | `bundle()`, `scanAssets`, the `frames.html` template                                         | `@strangecyan/vignette/bundle`                                     |
| `vite`, `cli`     | the Vite plugin and the `vignette` command                                                   | `@strangecyan/vignette/vite`, bin                                  |

`packages/moq` (`@strangecyan/vignette-moq`) is a source kind built only on the public plugin
interfaces, the worked example of [README §7](../README.md#7-making-your-own-sources-and-plugins).
Its OBS plugin is a Rust crate (`packages/moq/obs-plugin`) and executable.

The OBS runtime is Rust: `crates/vignette-obs` (the library: stream types generated from the Zod
schemas, the obs-websocket client, planner, executor, kernel, built-in OBS plugins and the process
plugin protocol), `crates/vignette-obs-cli` (the `vignette-obs` binary `obsTarget` runs) and
`crates/vignette-obs-probe` (the conformance probe plugin). The release workflow builds the
executables with `scripts/native-packages.mjs` and bundles them under each npm package's
`bin/<platform>-<arch>/`. `packages/obs-conformance` measures the runtime against recorded
behaviour.

The native runtime (`crates/vignette-native`, experimental) replaces OBS: it composites, mixes,
encodes and publishes a show itself. Programs drive it over its control protocol
(`vignette-native - --control`): `nativeTarget` from TypeScript, `vignette-native-process`
(`NativeProcess`) from Rust. Both supervise it, start it again with the show replayed when it dies,
and set its encoding and outputs (streams and recordings) while it runs. Its process plugins name a
native input per source; `vignette-native-process::plugin` is their side, and one executable can
serve both runtimes.

## Boundaries

`AGENTS.md` lists the import rules; `oxlint.config.ts` enforces them. In short: `core`, `stream`,
`compose`, `react-authoring` and `target` run anywhere and import no Node, DOM, OBS or bundler code;
`obs` never imports the browser targets and they never import `obs`; `frame`, `bundle`, `vite` and
`cli` sit on top. Clients (`react`, `dom`, the dev and `preview` pages) know nothing about shows,
scenes or frames: they render frames as iframes to the frame page, and `frames.js` is the only
bundle that contains frame components. `vite` and `playwright` are optional peers that only
`bundle`, `vite` and the `dev`, `build` and `preview` commands import, lazily.

## How a commit becomes pixels

1. React commits into an in-memory host tree. Host methods only mutate local nodes
   ([ADR 0001](adr/0001-memory-host.md)).
2. The composer lowers the tree to a show tree (derived IDs, inline vs. shared sources), validates
   props with each kind's zod schema, runs Yoga once ([ADR 0002](adr/0002-yoga-is-canonical.md)),
   and publishes an immutable snapshot. Diagnostics are composer status, never stream payload.
3. The stream replays `setup` and the latest `update` to every new subscriber; `event`s are live
   only.
4. A target's kernel downloads assets named in the manifest (verifying hashes). For each update it
   checks it has a plugin for every kind the snapshot uses, then creates, updates and disposes one
   plugin handle per source ID and hands the medium the snapshot plus the live handles.
5. The medium converges: React re-renders `<Stage>`, the DOM target patches positioned elements, and
   the Rust OBS runtime plans and executes obs-websocket requests until a fresh observation needs no
   plan ([ADR 0003](adr/0003-exclusive-obs-ownership.md)). The promise the medium's `update()`
   returns resolves when it has converged; that is the only "revision settled" signal the kernel
   uses.

Locations are never derived: the host passes `serve` to `compose`, setup publishes it, and targets
read it from there.

## State machines

The composer (`compose/machine.ts`) and the target kernel (`target/kernel-machine.ts`) are XState v5
machines: `setup({ types, actions, guards, actors }).createMachine(...)`, with async work as
`fromPromise` / `fromCallback` actors, so leaving a state cancels its work. Tests drive them with
`createActor` and fake actors. The SSE client's reconnect (`stream/sse.ts`) is a plain loop with one
phase, reported through `onConnection`. The Rust OBS runtime keeps its kernel and its connection and
convergence lifecycles in one Tokio task (`engine.rs`) that owns their state, with async work in
spawned tasks that report back; leaving a state cancels its task.

Status is observable through `status` and `subscribe()` as one `TargetStatus` for every target: the
kernel owns `phase`, `revision`, `assets`, per-source state and `sourceErrors`; a medium with a
connection (OBS's websocket, the React client's SSE) reports it as `connection` through
`CreateTargetOptions.connection(report)`. Target failures never throw into the composer.
