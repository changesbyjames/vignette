import { Color, Layer, Scene, Show } from "@strangecyan/vignette";
import type { ReactElement } from "react";

import { update, type ConformanceCase } from "../case.js";
import { CANVAS, FILL } from "./common.js";

function show(color: string): ReactElement {
  return (
    <Show id="basic" canvas={CANVAS}>
      <Scene id="main">
        <Layer id="bg" style={FILL}>
          <Color color={color} />
        </Layer>
      </Scene>
    </Show>
  );
}

export const basicCase = {
  description:
    "One scene with one full-canvas color source, created in an empty OBS, then recolored.",
  steps: [
    update(show("#1d4ed8"), "create everything from nothing"),
    update(show("#dc2626"), "change a color"),
    update(show("#dc2626"), "publish an unchanged show"),
  ],
} satisfies ConformanceCase;
