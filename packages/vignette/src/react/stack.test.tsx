// @vitest-environment jsdom

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, describe, expect, it } from "vitest";

import type { Item, Snapshot } from "../core/snapshot.js";
import { createAsyncQueue, type AsyncQueue } from "../stream/async-queue.js";
import type { StreamMessage } from "../stream/messages.js";
import { useScene } from "./hooks.js";
import { Stack, StackLayer, StackStage, useStack, type StackStream } from "./stack.js";

declare global {
  var IS_REACT_ACT_ENVIRONMENT: boolean | undefined;
}
globalThis.IS_REACT_ACT_ENVIRONMENT = true;

const roots: Root[] = [];
afterEach(() => {
  act(() => {
    for (const root of roots.splice(0)) root.unmount();
  });
  document.body.replaceChildren();
});

const CANVAS = { width: 1920, height: 1080 };

function item(sourceId: string): Item {
  const frame = { x: 0, y: 0, width: 640, height: 360 };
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

/** A show placing one colour, `<show>.picture`, in `main`, and another in `takeover`. */
function update(show: string, revision: number, activeScene = "main"): StreamMessage {
  const picture = `${show}.picture`;
  const card = `${show}.card`;
  const size = { width: 640, height: 360 };
  const snapshot: Snapshot = {
    revision,
    id: show,
    canvas: CANVAS,
    activeScene,
    sources: [
      { id: picture, kind: "color", props: { color: "#102030" }, size },
      { id: card, kind: "color", props: { color: "#304050" }, size },
    ],
    scenes: [
      { id: "main", items: [item(picture)] },
      { id: "takeover", items: [item(card)] },
    ],
  };
  return { kind: "update", snapshot };
}

function queue(show: string): AsyncQueue<StreamMessage> {
  const messages = createAsyncQueue<StreamMessage>();
  messages.push({
    kind: "setup",
    id: show,
    canvas: CANVAS,
    assets: { version: "v1", entries: [] },
    serve: {},
  });
  return messages;
}

/** A rendered tree: where it is, and how to render something else there. */
interface Rendered {
  readonly container: HTMLElement;
  readonly rerender: (next: ReactNode) => void;
}

function render(ui: ReactNode): Rendered {
  const container = document.createElement("div");
  document.body.append(container);
  const root = createRoot(container);
  roots.push(root);
  const client = new QueryClient();
  const rerender = (next: ReactNode) => {
    act(() => {
      root.render(<QueryClientProvider client={client}>{next}</QueryClientProvider>);
    });
  };
  rerender(ui);
  return { container, rerender };
}

/** Lets the kernels drain their effects and React commit. */
async function settle(): Promise<void> {
  await act(async () => {
    for (let tick = 0; tick < 10; tick++) await new Promise((resolve) => setTimeout(resolve, 0));
  });
}

/** Each stage in the stack, bottom first: its shown scene and the layers it shows. */
function stages(container: HTMLElement): readonly string[] {
  const stack = container.querySelector("[data-vignette-stack]");
  return [...(stack?.querySelectorAll<HTMLElement>("[data-vignette-stage]") ?? [])].map((stage) => {
    // A stage's line: its z-index, whether it takes pointer events, and the layers of the scene
    // it shows, found by the scene its `data-vignette-stage` names.
    const shown = stage.querySelector<HTMLElement>(
      `[data-vignette-scene="${stage.dataset.vignetteStage ?? ""}"]`,
    );
    const layers = [...(shown?.querySelectorAll<HTMLElement>("[data-vignette-layer]") ?? [])];
    const ids = layers.map((layer) => layer.dataset.vignetteLayer).join(",");
    return `${stage.style.zIndex} ${stage.style.pointerEvents || "auto"} ${ids}`;
  });
}

let reported: readonly string[] = [];
function StackProbe(): ReactNode {
  reported = useStack().map(
    (layer) => `${layer.id} ${layer.snapshot?.id ?? "-"} ${String(layer.status.revision.settled)}`,
  );
  return null;
}

let scene: string | undefined = undefined;
function SceneProbe(): ReactNode {
  scene = useScene()?.id;
  return null;
}

describe("<Stack>", () => {
  it("stacks every stream's stage, bottom first, looked through above the bottom", async () => {
    const grid = queue("grid");
    const overlay = queue("overlay");
    const streams: StackStream[] = [
      { id: "grid", source: grid },
      { id: "overlay", source: overlay },
    ];
    const { container } = render(
      <Stack streams={streams}>
        <StackStage />
        <StackProbe />
      </Stack>,
    );
    grid.push(update("grid", 1));
    overlay.push(update("overlay", 1));
    await settle();
    expect(stages(container)).toEqual(["0 auto grid.picture", "1 none overlay.picture"]);
    expect(reported).toEqual(["grid grid 1", "overlay overlay 1"]);
    const stack = container.querySelector<HTMLElement>("[data-vignette-stack]");
    expect(stack?.style.aspectRatio).toBe("1920 / 1080");
  });

  it("follows each stream's active scene, and its order", async () => {
    const grid = queue("grid");
    const overlay = queue("overlay");
    const { container, rerender } = render(
      <Stack
        streams={[
          { id: "grid", source: grid },
          { id: "overlay", source: overlay },
        ]}
      >
        <StackStage />
        <StackLayer id="grid">
          <SceneProbe />
        </StackLayer>
      </Stack>,
    );
    grid.push(update("grid", 1));
    overlay.push(update("overlay", 1));
    await settle();
    grid.push(update("grid", 2, "takeover"));
    await settle();
    expect(stages(container)).toEqual(["0 auto grid.card", "1 none overlay.picture"]);
    expect(scene).toBe("takeover");
    // Reordered: the same streams, kept connected, the other way up.
    rerender(
      <Stack
        streams={[
          { id: "overlay", source: overlay },
          { id: "grid", source: grid },
        ]}
      >
        <StackStage />
      </Stack>,
    );
    await settle();
    expect(stages(container)).toEqual(["0 auto overlay.picture", "1 none grid.card"]);
  });
});
