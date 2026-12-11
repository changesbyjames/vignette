import { describe, expect, it } from "vitest";

import {
  planObsStack,
  type ObservedObsStackItem,
  type ObsStackPlannedLayer,
  type ObsStackPlannerInput,
} from "./stack-planner.js";

const STACK = "vignette/program";

const grid: ObsStackPlannedLayer = { show: "grid", scenes: ["main", "takeover"], active: "main" };
const overlay: ObsStackPlannedLayer = { show: "overlay", scenes: ["main"], active: "main" };

const EVERY_SCENE = [
  "vignette/grid",
  "vignette/grid/main",
  "vignette/grid/takeover",
  "vignette/overlay",
  "vignette/overlay/main",
];

function stackItem(sceneItemId: number, sourceName: string, enabled = true): ObservedObsStackItem {
  return { sceneItemId, sceneItemIndex: sceneItemId - 1, sourceName, sceneItemEnabled: enabled };
}

function plan(input: Partial<ObsStackPlannerInput>): readonly string[] {
  const requests = planObsStack({
    scene: STACK,
    layers: [grid, overlay],
    observed: { scenes: [...EVERY_SCENE, STACK], items: [], program: STACK },
    program: false,
    ...input,
  });
  return requests.map(({ requestType, requestData }) => {
    // One line per request: what it names (an item's source or ID, else a scene), then whether it
    // shows the item and where it moves it, when it says.
    const detail = JSON.stringify(
      requestData.sourceName ?? requestData.sceneItemId ?? requestData.sceneName,
    ).replaceAll('"', "");
    const flags =
      "sceneItemEnabled" in requestData ? ` ${JSON.stringify(requestData.sceneItemEnabled)}` : "";
    const index =
      "sceneItemIndex" in requestData ? ` @${JSON.stringify(requestData.sceneItemIndex)}` : "";
    return `${requestType} ${detail}${flags}${index}`;
  });
}

describe("planObsStack", () => {
  it("creates the scene with every layer's scenes, bottom first, only the active ones shown", () => {
    expect(plan({ observed: { scenes: EVERY_SCENE }, program: true })).toEqual([
      "CreateScene vignette/program",
      "CreateSceneItem vignette/grid/main true",
      "CreateSceneItem vignette/grid/takeover false",
      "CreateSceneItem vignette/overlay/main true",
      "SetCurrentProgramScene vignette/program",
    ]);
  });

  it("waits for a layer's scenes until its target has made them", () => {
    const scenes = ["vignette/grid", "vignette/grid/main", STACK];
    expect(plan({ observed: { scenes, items: [] } })).toEqual([
      "CreateSceneItem vignette/grid/main true",
    ]);
  });

  it("is empty once the scene holds what the layers show", () => {
    const items = [
      stackItem(1, "vignette/grid/main"),
      stackItem(2, "vignette/grid/takeover", false),
      stackItem(3, "vignette/overlay/main"),
    ];
    expect(plan({ observed: { scenes: [...EVERY_SCENE, STACK], items } })).toEqual([]);
  });

  it("shows a layer's new active scene before hiding the old one", () => {
    const items = [
      stackItem(1, "vignette/grid/main"),
      stackItem(2, "vignette/grid/takeover", false),
      stackItem(3, "vignette/overlay/main"),
    ];
    const layers = [{ ...grid, active: "takeover" }, overlay];
    expect(plan({ layers, observed: { scenes: [...EVERY_SCENE, STACK], items } })).toEqual([
      "SetSceneItemEnabled 2 true",
      "SetSceneItemEnabled 1 false",
    ]);
  });

  it("removes what no layer places, and repeats, before reordering in a later step", () => {
    const items = [
      stackItem(1, "vignette/overlay/main"),
      stackItem(2, "Operator camera"),
      stackItem(3, "vignette/grid/main"),
      stackItem(4, "vignette/grid/main"),
      stackItem(5, "vignette/grid/takeover", false),
    ];
    expect(plan({ observed: { scenes: [...EVERY_SCENE, STACK], items } })).toEqual([
      "RemoveSceneItem 2",
      "RemoveSceneItem 4",
    ]);
  });

  it("orders the items as the layers are once nothing is created or removed", () => {
    const items = [
      stackItem(1, "vignette/overlay/main"),
      stackItem(2, "vignette/grid/main"),
      stackItem(3, "vignette/grid/takeover", false),
    ];
    expect(plan({ observed: { scenes: [...EVERY_SCENE, STACK], items } })).toEqual([
      "SetSceneItemIndex 2 @0",
      "SetSceneItemIndex 3 @1",
      "SetSceneItemIndex 1 @2",
    ]);
  });

  it("removes every other show's scenes last, when told which shows stay", () => {
    const items = [
      stackItem(1, "vignette/grid/main"),
      stackItem(2, "vignette/grid/takeover", false),
    ];
    const scenes = [
      "vignette/grid",
      "vignette/grid/main",
      "vignette/grid/takeover",
      "vignette/broadcast",
      "vignette/broadcast/main",
      "vignette/program/extra",
      "Operator's scene",
      STACK,
    ];
    const observed = { scenes, items, program: "vignette/broadcast/main" };
    expect(plan({ layers: [grid], observed, program: true, keep: new Set(["grid"]) })).toEqual([
      "SetCurrentProgramScene vignette/program",
      "RemoveScene vignette/broadcast",
      "RemoveScene vignette/broadcast/main",
    ]);
    expect(plan({ layers: [grid], observed: { scenes, items, program: STACK } })).toEqual([]);
    // Nothing to put on program yet: what is on it stays until there is.
    const waiting = {
      scenes: ["vignette/broadcast", "vignette/broadcast/main"],
      program: "vignette/broadcast/main",
    };
    expect(
      plan({ layers: [grid], observed: waiting, program: true, keep: new Set(["grid"]) }),
    ).toEqual(["CreateScene vignette/program"]);
  });

  it("puts the scene on program only when asked and something is in it", () => {
    const observed = { scenes: [...EVERY_SCENE, STACK], items: [], program: "Starting soon" };
    expect(plan({ layers: [], observed, program: true })).toEqual([]);
    expect(plan({ layers: [overlay], observed, program: true })).toEqual([
      "CreateSceneItem vignette/overlay/main true",
      "SetCurrentProgramScene vignette/program",
    ]);
    expect(plan({ layers: [overlay], observed, program: false })).toEqual([
      "CreateSceneItem vignette/overlay/main true",
    ]);
  });
});
