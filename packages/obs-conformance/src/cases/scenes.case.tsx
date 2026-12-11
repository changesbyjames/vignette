import { Color, Layer, Scene, Show } from "@strangecyan/vignette";
import type { ReactElement } from "react";

import { update, type ConformanceCase } from "../case.js";
import { CANVAS, FILL } from "./common.js";

interface ScenesVariant {
  readonly active: string;
  readonly withExtra: boolean;
  readonly swapped: boolean;
}

/** Program scene switches, a scene added and removed, and layers restacked. */
function show(variant: ScenesVariant): ReactElement {
  const layers = [
    <Layer key="a" id="a" style={{ position: "absolute", width: 800, height: 600 }}>
      <Color color="#22c55e" />
    </Layer>,
    <Layer
      key="b"
      id="b"
      style={{ position: "absolute", left: 400, top: 300, width: 800, height: 600 }}
    >
      <Color color="#3b82f6" />
    </Layer>,
  ];
  return (
    <Show id="scenes" canvas={CANVAS} activeScene={variant.active}>
      <Scene id="main">
        <Layer id="bg" style={FILL}>
          <Color color="#000000" />
        </Layer>
        {variant.swapped ? layers.toReversed() : layers}
      </Scene>
      <Scene id="brb">
        <Layer id="bg" style={FILL}>
          <Color color="#7c3aed" />
        </Layer>
      </Scene>
      {variant.withExtra ? (
        <Scene id="extra">
          <Layer id="bg" style={FILL}>
            <Color color="#eab308" />
          </Layer>
        </Scene>
      ) : null}
    </Show>
  );
}

export const scenesCase = {
  description:
    "Two scenes and the program scene, a third scene added and removed, two layers restacked.",
  steps: [
    update(
      show({ active: "main", withExtra: false, swapped: false }),
      "two scenes, main on program",
    ),
    update(show({ active: "brb", withExtra: false, swapped: false }), "switch the program scene"),
    update(show({ active: "extra", withExtra: true, swapped: false }), "add a scene and cut to it"),
    update(show({ active: "main", withExtra: false, swapped: true }), "remove it and restack main"),
  ],
} satisfies ConformanceCase;
