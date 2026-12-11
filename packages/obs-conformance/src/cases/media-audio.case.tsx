import { Audio, Layer, Scene, Show, Video, type AudioChannelInput } from "@strangecyan/vignette";
import type { ReactElement } from "react";

import { event, update, type ConformanceCase } from "../case.js";
import { CANVAS, FILL } from "./common.js";

/** A video and an audio-only source with audio channels: volume, balance, sync, monitoring, tracks, filters. */
function show(clip: AudioChannelInput, bed: AudioChannelInput | false): ReactElement {
  return (
    <Show id="media" canvas={CANVAS} mix={{ volumeDb: -2 }}>
      <Scene id="main">
        <Layer id="clip" style={FILL} fit="contain">
          <Video
            src="clip.mp4"
            size={{ width: 1280, height: 720 }}
            loop
            restartOnShow
            audio={clip}
          />
        </Layer>
        <Layer id="bed">
          <Audio src="tone.wav" loop audio={bed} />
        </Layer>
      </Scene>
    </Show>
  );
}

const clipBase: AudioChannelInput = {
  volumeDb: -6,
  balance: -0.5,
  syncOffsetMs: 120,
  monitor: "monitor-and-output",
  tracks: [1, 2],
  filters: [
    { kind: "gain", id: "boost", db: 3 },
    { kind: "compressor", id: "glue", ratio: 4 },
  ],
};

export const mediaAudioCase = {
  description:
    "Video and audio sources from assets with audio channels, mix volume, filters, a media event and muting.",
  steps: [
    update(show(clipBase, { volumeDb: -12 }), "create media with audio channels"),
    update(
      show(
        {
          ...clipBase,
          volumeDb: -3,
          filters: [
            { kind: "compressor", id: "glue", ratio: 4 },
            { kind: "eq", id: "tone", lowDb: 2 },
          ],
        },
        { volumeDb: -12, muted: true },
      ),
      "change volume, replace and reorder filters, mute the bed",
    ),
    event({ kind: "media:restart", sourceId: "main.clip" }, "restart the clip"),
    update(show(clipBase, false), "drop the bed's audio channel"),
  ],
} satisfies ConformanceCase;
