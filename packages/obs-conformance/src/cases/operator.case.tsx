import { Color, Layer, Scene, Show } from "@strangecyan/vignette";
import type { ReactElement } from "react";

import { operator, update, type ConformanceCase } from "../case.js";
import { CANVAS, FILL } from "./common.js";

function show(color: string): ReactElement {
  return (
    <Show id="operated" canvas={CANVAS} activeScene="main">
      <Scene id="main">
        <Layer id="bg" style={FILL}>
          <Color color={color} />
        </Layer>
      </Scene>
      <Scene id="other">
        <Layer id="bg" style={FILL}>
          <Color color="#a855f7" />
        </Layer>
      </Scene>
    </Show>
  );
}

export const operatorCase = {
  description:
    "Operator resources are never touched, and operator changes to managed resources are repaired or kept, as the runtime does.",
  steps: [
    operator(
      [
        { requestType: "CreateScene", requestData: { sceneName: "operator/desk" } },
        {
          requestType: "CreateInput",
          requestData: {
            sceneName: "operator/desk",
            inputName: "operator/desk-color",
            inputKind: "color_source_v3",
            inputSettings: { color: 4278190335 },
            sceneItemEnabled: true,
          },
        },
        { requestType: "SetCurrentProgramScene", requestData: { sceneName: "operator/desk" } },
      ],
      "an operator's own scene, on program",
    ),
    update(show("#0ea5e9"), "the show arrives"),
    operator(
      [
        {
          requestType: "SetInputSettings",
          requestData: {
            inputName: "vignette/operated/main.bg",
            inputSettings: { color: 4278255360 },
          },
        },
      ],
      "the operator recolors a managed input",
    ),
    operator(
      [{ requestType: "RemoveScene", requestData: { sceneName: "vignette/operated/other" } }],
      "the operator removes a managed scene",
    ),
    operator(
      [{ requestType: "SetCurrentProgramScene", requestData: { sceneName: "operator/desk" } }],
      "the operator cuts to their own scene",
    ),
    update(show("#f59e0b"), "the next revision"),
  ],
} satisfies ConformanceCase;
