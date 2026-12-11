import { Color, Layer, Scene, Show, Use } from "@strangecyan/vignette";
import { Moq } from "@strangecyan/vignette-moq";
import type { ReactElement } from "react";

import { update, type ConformanceCase } from "../case.js";
import { CANVAS, FILL } from "./common.js";

interface MoqVariant {
  readonly latencyMs: number;
  readonly disableWhenHidden: boolean;
  readonly withMoq: boolean;
}

/** A shared MoQ broadcast placed in two scenes, as the kitchen sink does. */
function show(variant: MoqVariant): ReactElement {
  return (
    <Show id="moq" canvas={CANVAS} activeScene="main">
      {variant.withMoq ? (
        <Moq
          id="camera"
          url="https://relay.example/moq"
          broadcast="studio cam"
          size={{ width: 1280, height: 720 }}
          latencyMs={variant.latencyMs}
          disableWhenHidden={variant.disableWhenHidden}
          audio={{ volumeDb: -3 }}
        />
      ) : null}
      <Scene id="main">
        <Layer id="bg" style={FILL}>
          <Color color="#0f172a" />
        </Layer>
        {variant.withMoq ? (
          <Layer
            id="camera"
            style={{ position: "absolute", left: 160, top: 90, width: 1600, height: 900 }}
            fit="cover"
          >
            <Use source="camera" />
          </Layer>
        ) : null}
      </Scene>
    </Show>
  );
}

export const moqCase = {
  description:
    "The moq plugin, a separate plugin executable: a media source playing RTMP from a moq CLI relay it runs (here a stand-in), restarted on the same port when what it subscribes to changes.",
  plugins: ["moq"],
  fakeOnly: "it relays through the stand-in moq CLI",
  steps: [
    update(
      show({ latencyMs: 100, disableWhenHidden: true, withMoq: true }),
      "a relayed MoQ source",
    ),
    update(
      show({ latencyMs: 400, disableWhenHidden: true, withMoq: true }),
      "new latency: the relay restarts, the input stays",
    ),
    update(
      show({ latencyMs: 400, disableWhenHidden: false, withMoq: true }),
      "keep the stream while hidden: the input changes",
    ),
    update(show({ latencyMs: 400, disableWhenHidden: false, withMoq: false }), "the source goes"),
  ],
} satisfies ConformanceCase;
