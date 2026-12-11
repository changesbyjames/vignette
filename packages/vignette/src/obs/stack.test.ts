import { mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { afterEach, describe, expect, it } from "vitest";

import type { Item, Snapshot, Source } from "../core/snapshot.js";
import { createAsyncQueue, type AsyncQueue } from "../stream/async-queue.js";
import type { StreamMessage } from "../stream/messages.js";
import { obsStack, type ObsStack, type ObsStackOptions } from "./stack.js";
import { FakeObs, ManualClock } from "./testing.js";

const CANVAS = { width: 1920, height: 1080 };

function item(sourceId: string): Item {
  const frame = { x: 0, y: 0, width: 1920, height: 1080 };
  return {
    id: sourceId,
    sourceId,
    frame,
    placement: {
      destination: frame,
      sourceCrop: { top: 0, right: 0, bottom: 0, left: 0 },
      alignment: { horizontal: "center", vertical: "center" },
    },
    visible: true,
    opacity: 1,
    rotation: 0,
  };
}

function color(id: string): Source {
  return { id, kind: "color", props: { color: "#102030" }, size: CANVAS };
}

/** A show with a `main` scene and a `takeover` scene, `activeScene` on whichever is given. */
function snapshot(show: string, revision: number, activeScene = "main"): Snapshot {
  return {
    revision,
    id: show,
    canvas: CANVAS,
    sources: [color("a"), color("b")],
    scenes: [
      { id: "main", items: [item("a")] },
      { id: "takeover", items: [item("b")] },
    ],
    activeScene,
  };
}

/** A stream of `show`, already sent its setup. */
function stream(show: string): AsyncQueue<StreamMessage> {
  const queue = createAsyncQueue<StreamMessage>();
  queue.push({
    kind: "setup",
    id: show,
    canvas: CANVAS,
    assets: { version: "v1", entries: [] },
    serve: {},
  });
  return queue;
}

interface Harness {
  readonly obs: FakeObs;
  readonly stack: ObsStack;
}

const stacks: ObsStack[] = [];

afterEach(async () => {
  await Promise.all(stacks.splice(0).map((stack) => stack.dispose()));
});

function harness(options: Partial<ObsStackOptions> = {}): Harness {
  const obs = new FakeObs();
  const stack = obsStack({
    id: "program",
    url: "ws://fake",
    transport: () => obs.client(),
    clock: new ManualClock(),
    dir: mkdtempSync(join(tmpdir(), "vignette-obs-stack-test-")),
    ...options,
  });
  stacks.push(stack);
  return { obs, stack };
}

/** Waits, a macrotask at a time, until `predicate` holds. */
async function until(
  predicate: () => boolean,
  describe: () => object | string | undefined,
): Promise<void> {
  for (let turn = 0; turn < 500; turn += 1) {
    if (predicate()) return;
    await new Promise((resolve) => setTimeout(resolve, 0));
  }
  throw new Error(`Timed out: ${JSON.stringify(describe())}`);
}

/** The stack's scene's items, bottom first, `!` marking hidden ones. */
function stacked(obs: FakeObs): readonly string[] {
  const scene = obs.scenes.find((entry) => entry.sceneName === "vignette/program");
  return (scene?.items ?? []).map(
    (entry) => `${entry.sceneItemEnabled ? "" : "!"}${entry.sourceName}`,
  );
}

/** Waits until the stack's scene holds `expected`. */
async function untilStacked(harness: Harness, expected: readonly string[]): Promise<void> {
  await until(
    () => JSON.stringify(stacked(harness.obs)) === JSON.stringify(expected),
    () => ({ stacked: stacked(harness.obs), status: harness.stack.status }),
  );
}

describe("obsStack", () => {
  it("nests each layer's scenes in one scene, bottom first, and puts it on program", async () => {
    const h = harness();
    const grid = stream("grid");
    const overlay = stream("overlay");
    h.stack.set([
      { id: "grid", stream: grid },
      { id: "overlay", stream: overlay },
    ]);
    grid.push({ kind: "update", snapshot: snapshot("grid", 1) });
    overlay.push({ kind: "update", snapshot: snapshot("overlay", 1) });
    await untilStacked(h, [
      "vignette/grid/main",
      "!vignette/grid/takeover",
      "vignette/overlay/main",
      "!vignette/overlay/takeover",
    ]);
    await until(
      () => h.obs.programSceneName === "vignette/program",
      () => h.obs.programSceneName,
    );
    // Only the stack sets the program scene; its layers never do.
    const programs = h.obs
      .calls("SetCurrentProgramScene")
      .map((call) => call.requestData?.sceneName);
    expect(programs).toEqual(["vignette/program"]);
    expect(h.stack.status.layers.map((layer) => [layer.id, layer.show, layer.scene])).toEqual([
      ["grid", "grid", "main"],
      ["overlay", "overlay", "main"],
    ]);
  });

  it("switches a layer's scene inside the stack, without touching the program scene", async () => {
    const h = harness();
    const grid = stream("grid");
    h.stack.set([{ id: "grid", stream: grid }]);
    grid.push({ kind: "update", snapshot: snapshot("grid", 1) });
    await untilStacked(h, ["vignette/grid/main", "!vignette/grid/takeover"]);
    await until(
      () => h.obs.programSceneName === "vignette/program",
      () => h.obs.programSceneName,
    );
    h.obs.programSceneName = "Operator's scene";
    grid.push({ kind: "update", snapshot: snapshot("grid", 2, "takeover") });
    await untilStacked(h, ["!vignette/grid/main", "vignette/grid/takeover"]);
    await h.stack.settled();
    // Set once: the operator's switch away stands.
    expect(h.obs.programSceneName).toBe("Operator's scene");
  });

  it("reorders and drops layers as they are set", async () => {
    const h = harness({ program: false });
    const grid = stream("grid");
    const overlay = stream("overlay");
    h.stack.set([
      { id: "grid", stream: grid },
      { id: "overlay", stream: overlay },
    ]);
    grid.push({ kind: "update", snapshot: snapshot("grid", 1) });
    overlay.push({ kind: "update", snapshot: snapshot("overlay", 1) });
    await untilStacked(h, [
      "vignette/grid/main",
      "!vignette/grid/takeover",
      "vignette/overlay/main",
      "!vignette/overlay/takeover",
    ]);
    h.stack.set([
      { id: "overlay", stream: overlay },
      { id: "grid", stream: grid },
    ]);
    await untilStacked(h, [
      "vignette/overlay/main",
      "!vignette/overlay/takeover",
      "vignette/grid/main",
      "!vignette/grid/takeover",
    ]);
    h.stack.set([{ id: "grid", stream: grid }]);
    await untilStacked(h, ["vignette/grid/main", "!vignette/grid/takeover"]);
    expect(h.obs.programSceneName).toBeUndefined();
  });

  it("leaves out a layer for a show a lower layer already has", async () => {
    const h = harness();
    const first = stream("grid");
    const second = stream("grid");
    h.stack.set([
      { id: "first", stream: first },
      { id: "second", stream: second },
    ]);
    first.push({ kind: "update", snapshot: snapshot("grid", 1) });
    second.push({ kind: "update", snapshot: snapshot("grid", 1) });
    await untilStacked(h, ["vignette/grid/main", "!vignette/grid/takeover"]);
    await until(
      () => h.stack.status.layers[1]?.error !== undefined,
      () => h.stack.status,
    );
    expect(h.stack.status.layers[1]?.error?.message).toContain("which a lower layer has");
  });

  it("prunes other shows' scenes once every layer's show is known", async () => {
    const h = harness({ prune: true });
    const legacy = stream("broadcast");
    h.stack.set([{ id: "legacy", stream: legacy }]);
    legacy.push({ kind: "update", snapshot: snapshot("broadcast", 1) });
    await untilStacked(h, ["vignette/broadcast/main", "!vignette/broadcast/takeover"]);
    // The overlay's stream has sent nothing yet, but its show is known: the grid's is not, so
    // nothing goes until it is.
    const grid = stream("grid");
    const overlay = stream("overlay");
    h.stack.set([
      { id: "grid", stream: grid },
      { id: "overlay", stream: overlay, show: "overlay" },
    ]);
    await h.stack.settled();
    expect(h.obs.scenes.map((scene) => scene.sceneName)).toContain("vignette/broadcast/main");
    grid.push({ kind: "update", snapshot: snapshot("grid", 1) });
    await untilStacked(h, ["vignette/grid/main", "!vignette/grid/takeover"]);
    await until(
      () => !h.obs.scenes.some((scene) => scene.sceneName.startsWith("vignette/broadcast")),
      () => h.obs.scenes.map((scene) => scene.sceneName),
    );
    expect(h.obs.inputs.some((input) => input.inputName.startsWith("vignette/broadcast"))).toBe(
      false,
    );
  });
});
