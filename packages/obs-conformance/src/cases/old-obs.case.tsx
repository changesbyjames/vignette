import { Browser, Color, Image, Layer, Scene, Show } from "@strangecyan/vignette";
import type { ReactElement } from "react";

import { update, type ConformanceCase } from "../case.js";
import { CANVAS, FILL } from "./common.js";

function show(withBrowser: boolean): ReactElement {
  return (
    <Show id="old-obs" canvas={CANVAS}>
      <Scene id="main">
        <Layer id="bg" style={FILL}>
          <Color color="#000000" />
        </Layer>
        <Layer id="cover" style={{ position: "absolute", width: 600, height: 300 }} fit="cover">
          <Image src="logo.png" size={{ width: 256, height: 256 }} />
        </Layer>
        {withBrowser ? (
          <Layer id="web" style={{ position: "absolute", left: 700, width: 600, height: 300 }}>
            <Browser url="https://example.com" audio={false} />
          </Layer>
        ) : null}
      </Scene>
    </Show>
  );
}

export const oldObsCase = {
  description: "An OBS without cropToBounds (obs-websocket 5.4) and without browser sources.",
  fake: {
    obsWebSocketVersion: "5.4.0",
    inputKinds: ["color_source_v3", "image_source", "ffmpeg_source"],
  },
  steps: [
    update(show(false), "cover fit without cropToBounds"),
    update(show(true), "a browser source OBS cannot create"),
    update(show(false), "the browser source goes"),
  ],
} satisfies ConformanceCase;
