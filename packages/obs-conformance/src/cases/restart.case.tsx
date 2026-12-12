import { Color, Image, Layer, Scene, Show, Text } from "@strangecyan/vignette";
import type { ReactElement } from "react";

import { restart, update, type ConformanceCase } from "../case.js";
import { CANVAS, FILL } from "./common.js";

/** A show the next runtime process must adopt rather than rebuild. */
function show(title: string, withLogo: boolean): ReactElement {
  return (
    <Show id="restart" canvas={CANVAS} activeScene="main">
      <Scene id="main">
        <Layer id="bg" style={FILL}>
          <Color color="#14532d" />
        </Layer>
        <Layer
          id="title"
          style={{ position: "absolute", left: 100, top: 100, width: 1000, height: 160 }}
        >
          <Text text={title} style={{ fontSize: 72 }} />
        </Layer>
        {withLogo ? (
          <Layer
            id="logo"
            style={{ position: "absolute", right: 100, bottom: 100, width: 256, height: 256 }}
          >
            <Image src="logo.png" size={{ width: 256, height: 256 }} />
          </Layer>
        ) : null}
      </Scene>
    </Show>
  );
}

export const restartCase = {
  description:
    "A new runtime process adopts what the last one left, with and without a change published while it was down.",
  steps: [
    update(show("Before", true), "first process converges"),
    restart(undefined, "restart with no change"),
    restart(show("After", false), "restart with a change published while down"),
  ],
} satisfies ConformanceCase;
