import { Browser, Frame, Layer, Scene, Show, Text } from "@strangecyan/vignette";
import { frame } from "@strangecyan/vignette/frame";
import type { ReactElement } from "react";
import { z } from "zod";

import { update, type ConformanceCase } from "../case.js";
import { CANVAS } from "./common.js";

/** A frame definition; its view never renders here, only its name and params reach the snapshot. */
const Lower = frame({
  name: "Lower",
  params: z.object({ title: z.string() }),
  view: () => null,
});

interface PagesVariant {
  readonly text: string;
  readonly textHeight: number;
  readonly title: string;
  readonly url: string;
}

/** Sources OBS shows as browser pages: text the runtime writes, a frame page, a web page. */
function show(variant: PagesVariant): ReactElement {
  return (
    <Show id="pages" canvas={CANVAS}>
      <Scene id="main">
        <Layer
          id="headline"
          style={{
            position: "absolute",
            left: 80,
            top: 80,
            width: 1200,
            height: variant.textHeight,
          }}
        >
          <Text
            text={variant.text}
            style={{ fontSize: 64, fontWeight: "bold", color: "#ffffff", textAlign: "center" }}
          />
        </Layer>
        <Layer
          id="lower"
          style={{ position: "absolute", left: 80, top: 800, width: 1760, height: 200 }}
        >
          <Frame of={Lower} params={{ title: variant.title }} />
        </Layer>
        <Layer
          id="web"
          style={{ position: "absolute", left: 1320, top: 80, width: 520, height: 600 }}
        >
          <Browser url={variant.url} audio={false} />
        </Layer>
      </Scene>
    </Show>
  );
}

const first: PagesVariant = {
  text: "Hello",
  textHeight: 160,
  title: "First",
  url: "https://example.com/a",
};

export const pagesCase = {
  description:
    "Text pages the runtime writes, a frame page and a browser page: content, size, params and URL changes.",
  steps: [
    update(show(first), "create the pages"),
    update(show({ ...first, text: "Hello again" }), "change the text, same size"),
    update(show({ ...first, text: "Hello again", textHeight: 240 }), "resize the text"),
    update(
      show({ ...first, text: "Hello again", textHeight: 240, title: "Second" }),
      "change frame params",
    ),
    update(
      show({
        ...first,
        text: "Hello again",
        textHeight: 240,
        title: "Second",
        url: "https://example.com/b",
      }),
      "change the browser URL",
    ),
  ],
} satisfies ConformanceCase;
