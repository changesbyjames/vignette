# @strangecyan/vignette-moq

A Media over QUIC source kind for Vignette, and the reference for writing your own (README §7). One
definition, one plugin per target, each in its own entry so a show never bundles code for a target
it does not run.

| Entry                             | Export    | Use                                                                             |
| --------------------------------- | --------- | ------------------------------------------------------------------------------- |
| `@strangecyan/vignette-moq`       | `Moq`     | the source component, in a show                                                 |
| `@strangecyan/vignette-moq/react` | `MoqView` | `<Stream sources={[MoqView]}>`                                                  |
| `@strangecyan/vignette-moq/dom`   | `moqDom`  | `domTarget(element, { sources: [moqDom] })`                                     |
| `@strangecyan/vignette-moq/obs`   | `moqObs`  | `obsTarget({ sources: [moqObs] })`, or `--source @strangecyan/vignette-moq/obs` |

```tsx
import { Layer, Scene, Show, Use } from "@strangecyan/vignette";
import { Moq } from "@strangecyan/vignette-moq";

export default (
  <Show id="demo" canvas={{ width: 1920, height: 1080 }}>
    <Moq
      id="camera"
      url="https://cdn.moq.dev/demo"
      broadcast="bbb.hang"
      size={{ width: 1280, height: 720 }}
    />
    <Scene id="main">
      <Layer style={{ flex: 1 }} fit="cover">
        <Use source="camera" />
      </Layer>
    </Scene>
  </Show>
);
```

Props: `url`, `broadcast`, `size` (the broadcast's resolution, used for `fit`), `latencyMs` (default
100), and optional `video`, `audio`, `quality` (`auto` or a rendition name) and `disableWhenHidden`.

The React and DOM plugins render `@moq/watch`'s `<moq-watch>`, loaded on first use.

The OBS plugin, `@strangecyan/vignette-moq/obs`, is a Rust plugin executable (`obs-plugin/`) that
the OBS runtime runs as its own process. This package bundles the executables for macOS and Linux
(arm64 and x64) and Windows (x64). Each source becomes a stock media source playing RTMP from a
[`moq` CLI](https://github.com/moq-dev/moq) relay that the plugin runs on a free local port for the
source's lifetime: `moq --connect <url> --broadcast <broadcast> export rtmp --listen <port>`.
Install `moq` (moq-cli 0.14 or later; prebuilt binaries are on its GitHub releases) on the machine
running `vignette obs`, or point `VIGNETTE_MOQ_CLI` at it. `latencyMs` becomes `--max-age`, a
`quality` other than `auto` becomes `--video-name`, `audio: false` mutes the input, and
`disableWhenHidden` closes the stream while the source is off air. A media source always shows the
video track, so `video: false` does not hide it. Without `moq` the source reports an error and the
rest of the scene converges. A relay that exits is restarted, after 1 s and up to 10 s apart.
