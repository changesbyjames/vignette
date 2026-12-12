import { Browser, Color, Layer, Scene, Show, Use } from "@strangecyan/vignette";
import type { ReactElement } from "react";

import { update, type ConformanceCase } from "../case.js";
import { CANVAS, FILL } from "./common.js";

interface SharedVariant {
  readonly inFocus: boolean;
  readonly declared: boolean;
  readonly url: string;
}

/** A shared source declared once and placed in two scenes, then unplaced, then removed. */
function show(variant: SharedVariant): ReactElement {
  return (
    <Show id="shared" canvas={CANVAS} activeScene="main">
      {variant.declared ? (
        <Browser
          id="chat"
          url={variant.url}
          viewport={{ width: 1280, height: 720 }}
          audio={false}
        />
      ) : null}
      <Scene id="main">
        <Layer id="bg" style={FILL}>
          <Color color="#0f172a" />
        </Layer>
        {variant.declared ? (
          <Layer
            id="chat"
            style={{ position: "absolute", left: 100, top: 100, width: 640, height: 360 }}
          >
            <Use source="chat" />
          </Layer>
        ) : null}
      </Scene>
      <Scene id="focus">
        {variant.declared && variant.inFocus ? (
          <Layer id="chat" style={FILL} fit="contain">
            <Use source="chat" />
          </Layer>
        ) : null}
      </Scene>
    </Show>
  );
}

export const sharedSourcesCase = {
  description:
    "A shared browser source placed in two scenes with <Use>, changed, unplaced from one, then removed.",
  steps: [
    update(
      show({ inFocus: true, declared: true, url: "https://example.com/chat" }),
      "place in two scenes",
    ),
    update(
      show({ inFocus: true, declared: true, url: "https://example.com/chat?v=2" }),
      "change its URL",
    ),
    update(
      show({ inFocus: false, declared: true, url: "https://example.com/chat?v=2" }),
      "unplace from focus",
    ),
    update(
      show({ inFocus: false, declared: false, url: "https://example.com/chat?v=2" }),
      "remove it",
    ),
  ],
} satisfies ConformanceCase;
