import { Color, Layer, Scene, Show } from "@strangecyan/vignette";
import type { ReactElement } from "react";

import { failing, update, type ConformanceCase } from "../case.js";
import { CANVAS, FILL } from "./common.js";

function show(colors: readonly string[]): ReactElement {
  return (
    <Show id="failures" canvas={CANVAS}>
      <Scene id="main">
        {colors.map((color, index) => (
          <Layer key={color} id={`c${String(index)}`} style={{ ...FILL, left: index * 100 }}>
            <Color color={color} />
          </Layer>
        ))}
      </Scene>
    </Show>
  );
}

export const failuresCase = {
  description:
    "OBS refuses requests, as not ready or as failures, and the runtime still converges.",
  steps: [
    update(show(["#000000"]), "converge"),
    failing(
      [{ requestType: "CreateInput", code: 207, comment: "Not ready.", count: 2 }],
      show(["#000000", "#ffffff"]),
      "OBS is not ready twice",
    ),
    failing(
      [{ requestType: "SetInputSettings", code: 600, comment: "Gone.", count: 1 }],
      show(["#111111", "#ffffff"]),
      "a settings request fails once",
    ),
  ],
} satisfies ConformanceCase;
