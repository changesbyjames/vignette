import { Color, Image, Layer, Scene, Show } from "@strangecyan/vignette";
import type { ReactElement } from "react";

import { update, type ConformanceCase } from "../case.js";
import { CANVAS, FILL } from "./common.js";

type Slot = "none" | "color" | "image";

/** A layer whose source appears, changes kind under the same ID, and goes. */
function show(slot: Slot): ReactElement {
  const box = { position: "absolute", left: 200, top: 200, width: 512, height: 512 } as const;
  return (
    <Show id="lifecycle" canvas={CANVAS}>
      <Scene id="main">
        <Layer id="bg" style={FILL}>
          <Color color="#020617" />
        </Layer>
        {slot === "color" ? (
          <Layer id="slot" style={box}>
            <Color color="#f43f5e" />
          </Layer>
        ) : null}
        {slot === "image" ? (
          <Layer id="slot" style={box} fit="contain">
            <Image src="logo.png" size={{ width: 256, height: 256 }} />
          </Layer>
        ) : null}
      </Scene>
    </Show>
  );
}

export const sourceLifecycleCase = {
  description:
    "A source added, replaced by a source of another kind with the same ID, and removed. OBS refuses the kind change on purpose: replacing the input would lose filters an operator added, so the revision fails until the input is removed in OBS.",
  steps: [
    update(show("none"), "background only"),
    update(show("color"), "add a color source"),
    update(
      show("image"),
      "same ID, now an image: the kernel replaces the handle, OBS refuses to replace the input",
    ),
    update(show("none"), "remove it"),
  ],
} satisfies ConformanceCase;
