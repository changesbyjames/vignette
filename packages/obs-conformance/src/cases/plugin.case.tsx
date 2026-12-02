import { Color, Layer, Scene, Show } from "@strangecyan/vignette";
import type { ReactElement } from "react";

import { event, restart, update, type ConformanceCase } from "../case.js";
import { Probe, type ProbeFailure } from "../plugins/probe.js";
import { CANVAS } from "./common.js";

interface PluginVariant {
  readonly a: string;
  readonly aFails?: ProbeFailure;
  readonly b?: string;
  readonly cWidth: number;
  /** `c` as a probe, or replaced by a color source under the same ID. */
  readonly cIsColor?: boolean;
  /** A probe whose `create` rejects. */
  readonly withD?: boolean;
}

/** Third-party sources: probes using every member of the OBS plugin contract. */
function show(variant: PluginVariant): ReactElement {
  return (
    <Show id="plugin" canvas={CANVAS}>
      <Scene id="main">
        <Layer id="a" style={{ position: "absolute", left: 0, top: 0, width: 640, height: 360 }}>
          <Probe
            label={variant.a}
            page
            asset="logo.png"
            fail={variant.aFails ?? "none"}
            audio={{ volumeDb: -6 }}
          />
        </Layer>
        {variant.b === undefined ? null : (
          <Layer
            id="b"
            style={{ position: "absolute", left: 640, top: 0, width: 640, height: 360 }}
          >
            <Probe label={variant.b} frame="Lower" recreate audio={false} />
          </Layer>
        )}
        <Layer
          id="c"
          style={{ position: "absolute", left: 0, top: 400, width: variant.cWidth, height: 200 }}
        >
          {variant.cIsColor === true ? (
            <Color color="#22d3ee" />
          ) : (
            <Probe label="c" audio={false} />
          )}
        </Layer>
        {variant.withD === true ? (
          <Layer
            id="d"
            style={{ position: "absolute", left: 1280, top: 0, width: 320, height: 180 }}
          >
            <Probe label="d" fail="create" />
          </Layer>
        ) : null}
      </Scene>
    </Show>
  );
}

export const pluginCase = {
  description:
    "A third-party source plugin's whole contract: load, create, inputKinds, canvas, assets, frames, port, sourceFile, update, re-create, request, events, failures, dispose, a kind change and a restart.",
  plugins: ["probe"],
  steps: [
    update(show({ a: "a1", b: "b1", cWidth: 640 }), "create three probes"),
    update(show({ a: "a2", b: "b2", cWidth: 800 }), "update a and c, re-create b"),
    event({ kind: "probe:ping", sourceId: "main.a" }, "an event addressed to a"),
    event({ kind: "probe:all" }, "an event addressed to no source"),
    update(
      show({ a: "a2", aFails: "update", b: "b2", cWidth: 800, withD: true }),
      "a fails to update, d to create",
    ),
    update(show({ a: "a3", cWidth: 800 }), "a recovers, b and d go"),
    restart(undefined, "a new runtime process loads the plugin again and adopts the probes"),
    update(
      show({ a: "a3", cWidth: 800, cIsColor: true }),
      "c becomes a color source under the same ID: the probe is disposed, OBS refuses to replace the input",
    ),
  ],
} satisfies ConformanceCase;

export const pluginFallbackCase = {
  description:
    "A plugin choosing its input kind from inputKinds: without browser_source, the probe falls back.",
  plugins: ["probe"],
  fake: { inputKinds: ["color_source_v3", "image_source", "ffmpeg_source"] },
  steps: [
    update(
      <Show id="plugin-fallback" canvas={CANVAS}>
        <Scene id="main">
          <Layer id="p" style={{ position: "absolute", width: 320, height: 180 }}>
            <Probe label="fallback" asset="logo.png" />
          </Layer>
        </Scene>
      </Show>,
      "a probe in an OBS without browser sources",
    ),
  ],
} satisfies ConformanceCase;
