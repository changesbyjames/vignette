import { Color, Frame, Layer, Scene, Show } from "@strangecyan/vignette";
import { frame } from "@strangecyan/vignette/frame";
import type { ReactElement } from "react";

import { outage, update, type ConformanceCase } from "../case.js";
import { CANVAS, FILL } from "./common.js";

const Clock = frame({ name: "Clock", view: () => null });

function show(color: string): ReactElement {
  return (
    <Show id="outage" canvas={CANVAS}>
      <Scene id="main">
        <Layer id="bg" style={FILL}>
          <Color color={color} />
        </Layer>
        <Layer
          id="clock"
          style={{ position: "absolute", left: 40, top: 40, width: 400, height: 120 }}
        >
          <Frame of={Clock} />
        </Layer>
      </Scene>
    </Show>
  );
}

export const outageCase = {
  description:
    "OBS goes away and comes back: the runtime reconnects, converges what changed meanwhile and reloads pages.",
  steps: [
    update(show("#334155"), "converge"),
    outage(undefined, "OBS drops and returns, nothing changed"),
    outage(show("#be123c"), "OBS drops, a revision arrives meanwhile"),
  ],
} satisfies ConformanceCase;
