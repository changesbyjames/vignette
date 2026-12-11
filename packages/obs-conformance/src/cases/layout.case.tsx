import { Color, Image, Layer, Scene, Show } from "@strangecyan/vignette";
import type { ReactElement } from "react";

import { update, type ConformanceCase } from "../case.js";
import { CANVAS, FILL } from "./common.js";

interface LayoutVariant {
  readonly gap: number;
  readonly sidebar: number;
  readonly rotation: number;
  readonly opacity: number;
  readonly logoVisible: boolean;
}

/** Yoga layout, fits, crops, alignment, rotation, opacity and visibility, as item transforms. */
function show(variant: LayoutVariant): ReactElement {
  return (
    <Show id="layout" canvas={CANVAS}>
      <Scene id="main">
        <Layer id="bg" style={FILL}>
          <Color color="#111827" />
        </Layer>
        <Layer
          style={{
            width: "100%",
            height: "100%",
            padding: 60,
            gap: variant.gap,
            flexDirection: "row",
          }}
        >
          <Layer id="side" style={{ width: variant.sidebar }} rotation={variant.rotation}>
            <Color color="#f97316" />
          </Layer>
          <Layer style={{ flex: 1, gap: variant.gap }}>
            <Layer id="contain" style={{ flex: 1 }} fit="contain" align={{ horizontal: "left" }}>
              <Image src="logo.png" size={{ width: 256, height: 256 }} />
            </Layer>
            <Layer id="cover" style={{ flex: 1 }} fit="cover" opacity={variant.opacity}>
              <Image src="logo.png" size={{ width: 256, height: 256 }} />
            </Layer>
            <Layer
              id="stretch"
              style={{ height: 120 }}
              fit="stretch"
              crop={{ left: 16, right: 16 }}
              visible={variant.logoVisible}
            >
              <Image src="logo.png" size={{ width: 256, height: 256 }} />
            </Layer>
          </Layer>
        </Layer>
      </Scene>
    </Show>
  );
}

export const layoutCase = {
  description:
    "Nested Yoga layout with contain, cover and stretch fits, a crop, alignment, rotation, opacity and a hidden layer.",
  steps: [
    update(show({ gap: 24, sidebar: 360, rotation: 0, opacity: 1, logoVisible: true }), "lay out"),
    update(
      show({ gap: 48, sidebar: 480, rotation: 5, opacity: 0.5, logoVisible: true }),
      "resize, rotate and fade",
    ),
    update(
      show({ gap: 48, sidebar: 480, rotation: 5, opacity: 0.5, logoVisible: false }),
      "hide a layer",
    ),
    update(
      show({ gap: 24, sidebar: 360, rotation: 0, opacity: 1, logoVisible: true }),
      "back to the first layout",
    ),
  ],
} satisfies ConformanceCase;
