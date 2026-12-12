# vignette-obs

The [Vignette](https://github.com/changesbyjames/vignette) OBS runtime as a Rust library: follow a
show's stream and converge OBS Studio to each snapshot over obs-websocket 5. It is what the
`vignette-obs` binary runs (and what `@strangecyan/vignette/obs` runs, as that binary), and it can
be embedded in any Tokio program.

```rust,no_run
use vignette_obs::{ObsRuntime, stream};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let runtime = ObsRuntime::builder()
        .url("ws://127.0.0.1:4455")
        .password("secret")
        .build()?;
    let _following = runtime.follow(stream::connect("http://localhost:4173/stream", Default::default())?);
    let mut status = runtime.watch_status();
    while status.changed().await.is_ok() {
        println!("{}", status.borrow().describe());
    }
    Ok(())
}
```

## What it does

- Reads the stream (server-sent events or a WebSocket) and keeps the show's assets as local files.
- Creates one handle per source with the source kind's plugin, then plans and executes the
  obs-websocket requests that make OBS match the snapshot: scenes, inputs, items, transforms,
  stacking, visibility, audio, managed filters and the program scene.
- Re-reads OBS after every change it makes or sees, until there is nothing left to do.
- Never touches anything outside `vignette/<show>`, and refuses a stream for another show.
- With `ObsRuntimeBuilder::program(false)` (`--no-program`), never sets the program scene: for a
  layer of a stack. `stack::ObsStack` (`vignette-obs - --stack <id>`) nests several shows' scenes in
  one scene, `vignette/<id>`, bottom layer first with only each layer's active scene shown, and puts
  it on program; `@strangecyan/vignette/obs`'s `obsStack` drives one per stack.

## Plugins

A plugin renders one source kind. Implement [`ObsSourcePlugin`]: `create` returns an [`ObsHandle`]
per source, whose `input` is the OBS input the source becomes. A handle without `update` is
re-created when its props change. The `PluginContext` gives a plugin the canvas, the input kinds OBS
has, downloaded assets, frame URLs, free ports, stable file paths and obs-websocket requests about
its own input.

There are two ways to run a plugin:

- **In-process**, registered with `ObsRuntimeBuilder::plugin`, for a Rust program that embeds the
  runtime, or a custom `vignette-obs` built with
  `vignette_obs_cli::main_with(vec![Arc::new(MyPlugin)])`.
- **As its own executable**, which is how plugins ship: `main` calls
  `vignette_obs::process_plugin::serve(vec![Arc::new(MyPlugin)])`, and the runtime loads it with
  `--source <path>` (`process_plugin::ProcessPlugin`). The executable speaks newline-delimited
  JSON-RPC on stdio, so it needs no ABI shared with the runtime. `packages/moq/obs-plugin` is the
  worked example.

## Conformance

The runtime is measured against the TypeScript runtime's recorded behaviour by the conformance
harness in `packages/obs-conformance`: `pnpm test:obs-conformance:rust`.
