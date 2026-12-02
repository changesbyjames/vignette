# vignette-obs

The [Vignette](https://github.com/changesbyjames/vignette) OBS runtime as a Rust library: follow a
show's stream and converge OBS Studio to each snapshot over obs-websocket 5. It is what the
`vignette-obs` binary runs, and it can be embedded in any Tokio program.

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

## Plugins

A plugin renders one source kind. Implement [`ObsSourcePlugin`] and register it with
`ObsRuntimeBuilder::plugin`; it returns an [`ObsHandle`] per source, whose `input` is the OBS input
the source becomes. A handle without `update` is re-created when its props change. The
`PluginContext` gives a plugin the canvas, the input kinds OBS has, downloaded assets, frame URLs,
free ports, stable file paths and obs-websocket requests about its own input.

Plugins in other languages run as separate processes speaking JSON-RPC on stdio
(`process_plugin::ProcessPlugin`); `@strangecyan/vignette/obs/plugin-host` serves any JavaScript
plugin that way.

To ship a `vignette-obs` with your plugins compiled in, depend on `vignette-obs-cli` and call
`vignette_obs_cli::main_with(vec![Arc::new(MyPlugin)])` from your `main`.

## Conformance

The runtime is measured against the TypeScript runtime's recorded behaviour by the conformance
harness in `packages/obs-conformance`: `pnpm test:obs-conformance:rust`.
