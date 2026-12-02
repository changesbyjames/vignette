# OBS runtime conformance

A black-box harness that measures an OBS runtime, the process that follows a show's stream and
converges OBS to it, against recorded behaviour. It exists so a new runtime (the Rust one) can be
held to what `vignette obs` does today, case by case, without sharing any code with it.

A runtime is treated as a process. The harness serves it a stream, gives it an OBS to talk to,
performs each step of a case, waits for it to settle, and reads back what OBS holds.

## The runtime contract

A runtime conforms to the harness when it:

- runs from a command template with `{stream}` (an SSE stream URL), `{obs}` (an obs-websocket URL)
  and `{dir}` (where to keep the files OBS loads) placeholders, and a `{sources}` argument that
  becomes `--source <module>` for each source plugin a case loads;
- speaks obs-websocket v5 with JSON or MessagePack, and no password unless the template passes one;
- writes its status to stdout as one JSON object per line, on every change, as
  `vignette obs --status-json` does:
  `{ phase, revision: { desired, settled }, sources, sourceErrors, error?, connection?: { phase, error? }, assets? }`,
  with errors as message strings. The harness waits for `revision.settled` to reach each published
  revision (or `phase: "error"` at it), and reads `connection.phase` across outages;
- exits on SIGTERM.

The reference runtime's template is
`node vignette.js obs {stream} --obs-url {obs} --dir {dir} --status-json {sources}`.

The Rust runtime (`crates/vignette-obs-cli`) takes the same flags: `pnpm test:obs-conformance:rust`
at the root builds it and runs every case against it, with the JavaScript probe through the plugin
host, then the plugin cases again against `vignette-obs-probe`, which has the Rust probe linked in
(its template has no `{sources}`).

## Commands

Build first (`pnpm build` at the root, or `pnpm --filter @vignette/obs-conformance build`), then,
from this package:

```sh
pnpm generate              # write fixtures/<case>/case.json from src/cases
node dist/cli.js generate --check   # fail if a case.json is stale
pnpm record                # run the reference runtime, write fixtures/<case>/expected.json
pnpm check                 # run a runtime and compare it with expected.json
pnpm check basic layout    # only some cases
pnpm check --runtime "./target/release/vignette-obs {stream} --obs {obs} --dir {dir}"
```

`VIGNETTE_OBS_RUNTIME` sets the runtime template too. `--obs-url <url>` and
`--obs-password <password>` run against a real OBS instead of the fake (see below).

## Cases and fixtures

A case is TSX in `src/cases/`: the show at each step, and what happens between steps. Register new
cases in `src/cases/index.ts`. Steps are:

| Step       | What the harness does                                                                      |
| ---------- | ------------------------------------------------------------------------------------------ |
| `update`   | Publishes the show's next snapshot and waits for it to settle.                             |
| `event`    | Publishes a one-shot show event, such as `media:restart`.                                  |
| `operator` | Sends obs-websocket requests as an operator. Operator resources are named `operator/…`.    |
| `restart`  | Stops the runtime, optionally publishes a revision while it is down, and starts a new one. |
| `outage`   | Drops and refuses the runtime's OBS connections, optionally publishes, then lets it back.  |
| `fail`     | Makes the fake OBS fail the runtime's next requests of a type, then publishes.             |

`generate` composes every show into a snapshot and writes `fixtures/<case>/case.json`, so a runtime
is measured against data and never against the composer. `record` runs the reference runtime and
writes `expected.json`: per step, the normalized OBS state, the one-shot commands the runtime sent,
and its status. Both files are committed, and every change to `expected.json` is reviewed as a
change of behaviour.

The state is every `vignette/…` and `operator/…` scene and input: items with their transforms,
inputs with their settings, audio and filters, the program scene, and the SHA-256 of every file
under `{dir}` an input names (the text pages the runtime writes, downloaded assets). UUIDs and scene
item IDs are dropped; the harness's origin becomes `{origin}` and the runtime's directory `{dir}`.
Items of a show's registry scene (`vignette/<show>`) are sorted by name, since they only keep inputs
alive. Numbers compare within 1e-4. Status is compared without error messages, which are each
runtime's own wording.

## Source plugins

Cases name the plugins they need (`plugins: ["probe"]`); `src/plugins.ts` maps each name to its OBS
module, which `{sources}` passes to the runtime. A runtime that implements plugins another way, such
as a Rust entry point, maps the same names to its own implementations.

`probe` (`src/plugins/probe.ts`, `probe-obs.ts`) is a third-party source kind that uses every member
of the OBS plugin contract and leaves a trace of each: `load` and `create` counts, the chosen input
kind from `inputKinds`, `canvas`, a resolved asset, a frame URL and whether `port` gave a port, all
in its input's `vignette_probe` settings; a page written through `sourceFile`, hashed like any file;
and `update`, `dispose` and `event` as vendor requests through `request`, recorded as commands. Its
`recreate` prop drops `update`, so changed props re-create it, and `fail` makes `create` or `update`
reject. The `plugin` and `plugin-fallback` cases drive it.

## The fake OBS and a real one

The fake is `FakeObs` from `@strangecyan/vignette/obs/testing` behind an obs-websocket server. Like
OBS, it sends every client an event for each change a request makes. The runtime connects on `/`;
the harness's operator and state reads connect on `/operator`, so they are neither logged as the
runtime's requests nor dropped by an outage.

The expectations are only as good as the fake's fidelity. Run the cases against a real, disposable
OBS now and then to check it:

```sh
pnpm check --obs-url ws://127.0.0.1:4455 --obs-password secret \
  --runtime "node ../vignette/bin/vignette.js obs {stream} --obs-url {obs} --password secret --dir {dir} --status-json"
```

Against a real OBS, only `vignette/…` and `operator/…` scenes and inputs are read, and they are
removed before and after each case. Cases with `fail` or `outage` steps or fake settings are
skipped. The comparison is a subset one there, since OBS reports every transform field and default
setting, and commands are not compared, since only the fake logs requests.
