import { createHash } from "node:crypto";

import { describe, expect, it } from "vitest";
import { z } from "zod";

import type { AssetEntry } from "../core/assets.js";
import type { Item, PendingBoundary, Snapshot, Source } from "../core/snapshot.js";
import { createAsyncQueue } from "../stream/async-queue.js";
import type { SetupMessage, ShowEvent, StreamMessage } from "../stream/messages.js";
import { createAssetStore, type AssetStore } from "./asset-store.js";
import { createTarget, type TargetHandle, type TargetSourcePlugin } from "./kernel.js";
import type { TargetConnection } from "./status.js";

const logoBytes = new TextEncoder().encode("logo bytes");
const logo: AssetEntry = {
  name: "logo.png",
  hash: `sha256-${createHash("sha256").update(logoBytes).digest("base64")}`,
};

function setup(entries: readonly AssetEntry[] = []): SetupMessage {
  return {
    kind: "setup",
    id: "show",
    canvas: { width: 1920, height: 1080 },
    assets: { version: "v1", entries },
    serve: { assets: "https://show.example/assets/" },
  };
}

function source(id: string, asset?: string): Source {
  return {
    id,
    kind: "test",
    props: asset === undefined ? {} : { src: asset },
    size: { width: 10, height: 10 },
  };
}

function update(revision: number, sources: readonly Source[]): StreamMessage {
  return {
    kind: "update",
    snapshot: {
      revision,
      id: "show",
      canvas: { width: 1920, height: 1080 },
      sources,
      scenes: [{ id: "main", items: [] }],
    },
  };
}

/** An in-memory store and the locations it released. */
interface MemoryStore {
  readonly store: AssetStore;
  readonly released: string[];
}

/** An asset store keeping bytes in memory, built on the shared bookkeeping. */
function memoryStore(): MemoryStore {
  const released: string[] = [];
  const store = createAssetStore<string>({
    store: (entry) => `memory:${entry.name}`,
    release: (location) => {
      released.push(location);
    },
  });
  return { store, released };
}

interface RecordingHandle extends TargetHandle {
  readonly id: string;
  readonly location?: string;
  readonly events: ShowEvent[];
}

/** The test kind's props: an optional asset name. */
const TestPropsSchema = z.object({ src: z.string().optional() });
/** The test kind's props: an optional asset name. */
type TestProps = z.output<typeof TestPropsSchema>;

/** A plugin whose handles record events and resolve their `src` asset on create. */
const recordingPlugin: TargetSourcePlugin<RecordingHandle> = {
  kind: "test",
  async create(created, context) {
    const { src }: TestProps = TestPropsSchema.parse(created.props);
    const location = src === undefined ? undefined : await context.assets.resolve(src);
    const events: ShowEvent[] = [];
    return {
      id: created.id,
      location,
      events,
      event(event) {
        events.push(event);
      },
    };
  },
};

/** A promise resolved from outside, for controlling timing. */
interface Deferred<T> {
  readonly promise: Promise<T>;
  readonly resolve: (value: T) => void;
}

/** A deferred promise for controlling fetch timing. */
function deferred<T>(): Deferred<T> {
  let resolve: (value: T) => void = () => undefined;
  const promise = new Promise<T>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

/** What the medium saw in one render. */
interface AppliedRender {
  readonly revision: number;
  readonly locations: (string | undefined)[];
}

describe("createTarget", () => {
  it("downloads and verifies assets before the first update reaches the medium", async () => {
    const log: string[] = [];
    const download = deferred<Uint8Array>();
    const { store } = memoryStore();
    const applied: AppliedRender[] = [];
    const target = createTarget<RecordingHandle>({
      kind: "test",
      sources: [recordingPlugin],
      assets: store,
      fetchAsset: (entry) => {
        log.push(`fetch ${entry.name}`);
        return download.promise;
      },
      update(snapshot: Snapshot, handles) {
        log.push(`update ${String(snapshot.revision)}`);
        applied.push({
          revision: snapshot.revision,
          locations: [...handles.values()].map((handle) => handle.location),
        });
      },
    });

    target.apply(setup([logo]));
    target.apply(update(1, [source("a", "logo.png")]));
    await waitFor(() => log.length > 0);
    expect(target.status.phase).toBe("downloading-assets");
    expect(log).toEqual(["fetch logo.png"]);

    download.resolve(logoBytes);
    await target.settled(1);
    await waitFor(() => target.status.sources.a === "live" && target.status.phase === "settled");

    expect(log.slice(0, 2)).toEqual(["fetch logo.png", "update 1"]);
    expect(applied.at(-1)).toEqual({ revision: 1, locations: ["memory:logo.png"] });
    expect(target.status.assets).toEqual({ done: 1, total: 1, failed: [] });
    await target.dispose();
  });

  it("fails the asset stage on a hash mismatch and never renders", async () => {
    const updates: number[] = [];
    const target = createTarget<RecordingHandle>({
      kind: "test",
      sources: [recordingPlugin],
      assets: memoryStore().store,
      fetchAsset: () => Promise.resolve(new TextEncoder().encode("tampered")),
      update(snapshot) {
        updates.push(snapshot.revision);
      },
    });
    target.apply(setup([logo]));
    target.apply(update(1, []));
    const settled = target.settled(1);

    await expect(settled).rejects.toThrow(/failed verification/u);
    expect(target.status).toMatchObject({
      phase: "error",
      assets: { done: 0, total: 1, failed: ["logo.png"] },
    });
    expect(updates).toEqual([]);
    await target.dispose();
  });

  it("fails the asset stage when assets are listed but serve.assets is absent", async () => {
    const target = createTarget({
      kind: "test",
      assets: memoryStore().store,
      update: () => undefined,
    });
    target.apply({ ...setup([logo]), serve: {} });
    await expect(target.settled()).rejects.toThrow(/MISSING_SERVE/u);
    expect(target.status).toMatchObject({ phase: "error", assets: { failed: ["logo.png"] } });
    await target.dispose();
  });

  it("fails a revision using a kind without a plugin before creating or rendering it", async () => {
    const rendered: number[] = [];
    const target = createTarget<RecordingHandle>({
      kind: "test",
      sources: [recordingPlugin],
      update(snapshot) {
        rendered.push(snapshot.revision);
      },
    });
    target.apply(setup());
    target.apply(update(1, [source("a"), { ...source("m"), kind: "moq" }]));
    await expect(target.settled(1)).rejects.toThrow('missing source plugin for kind "moq"');
    expect(target.status).toMatchObject({ phase: "error", sources: {} });
    expect(rendered).toEqual([]);

    // The same stream carries on: a revision the target can render clears the error.
    target.apply(update(2, [source("a")]));
    await waitFor(() => target.status.phase === "settled" && target.status.sources.a === "live");
    expect(target.status.error).toBeUndefined();
    await target.dispose();
  });

  it("draws a handle that arrives after a revision was refused into the last one it can render", async () => {
    const renders: string[][] = [];
    let resolveA: (handle: TargetHandle) => void = () => undefined;
    const target = createTarget({
      kind: "test",
      sources: [
        {
          kind: "test",
          create: () =>
            new Promise<TargetHandle>((resolve) => {
              resolveA = resolve;
            }),
        },
      ],
      update(_snapshot, handles) {
        renders.push([...handles.keys()]);
      },
    });
    target.apply(setup());
    target.apply(update(1, [source("a")]));
    await target.settled(1);
    expect(renders.at(-1)).toEqual([]);

    target.apply(update(2, [source("a"), { ...source("m"), kind: "moq" }]));
    await expect(target.settled(2)).rejects.toThrow('missing source plugin for kind "moq"');

    // `a` replaces its placeholder in revision 1, and revision 2 stays refused.
    resolveA({});
    await waitFor(() => renders.at(-1)?.includes("a") === true);
    expect(target.status).toMatchObject({ phase: "error", sources: { a: "live" } });
    expect(target.status.error?.message).toContain('missing source plugin for kind "moq"');
    await target.dispose();
  });

  it("routes events to the addressed handle, or to every handle and the target", async () => {
    const targetEvents: string[] = [];
    let handles: ReadonlyMap<string, RecordingHandle> = new Map();
    const target = createTarget<RecordingHandle>({
      kind: "test",
      sources: [recordingPlugin],
      update(_snapshot, current) {
        handles = current;
      },
      event(event) {
        targetEvents.push(event.kind);
      },
    });
    target.apply(setup());
    target.apply(update(1, [source("a"), source("b")]));
    await waitFor(() => handles.size === 2);

    target.apply({ kind: "event", event: { kind: "media:restart", sourceId: "a" } });
    target.apply({ kind: "event", event: { kind: "flash" } });
    await waitFor(() => targetEvents.length === 2);

    expect(handles.get("a")?.events.map((event) => event.kind)).toEqual(["media:restart", "flash"]);
    expect(handles.get("b")?.events.map((event) => event.kind)).toEqual(["flash"]);
    expect(targetEvents).toEqual(["media:restart", "flash"]);
    await target.dispose();
  });

  it("follows a stream until stopped and reports stream failure as status", async () => {
    const revisions: number[] = [];
    const target = createTarget({
      kind: "log",
      update(snapshot) {
        revisions.push(snapshot.revision);
      },
    });
    const first = createAsyncQueue<StreamMessage>();
    const stop = target.follow(first);
    first.push(setup([]));
    first.push(update(1, []));
    await target.settled(1);
    expect(target.status).toMatchObject({ phase: "settled", revision: { desired: 1, settled: 1 } });

    stop();
    first.push(update(2, []));
    await new Promise((resolve) => setTimeout(resolve, 10));
    expect(target.status.revision.desired).toBe(1);

    const second = createAsyncQueue<StreamMessage>();
    target.follow(second);
    second.fail(new Error("connection lost"));
    await waitFor(() => target.status.phase === "error");
    expect(target.status.error?.message).toBe("connection lost");
    expect(revisions).toEqual([1]);
    await target.dispose();
  });

  it("resolves settled(revision) once that revision or a later one is applied", async () => {
    const gate = deferred<undefined>();
    const target = createTarget({
      kind: "slow",
      update: async () => gate.promise,
    });
    target.apply(setup([]));
    target.apply(update(1, []));
    target.apply(update(3, []));
    let settled = false;
    const waiting = target.settled(2).then(() => {
      settled = true;
    });
    await Promise.resolve();
    expect(settled).toBe(false);
    expect(target.status.phase).toBe("synchronising");

    gate.resolve(undefined);
    await waiting;
    await target.settled();
    expect(target.status).toMatchObject({ phase: "settled", revision: { desired: 3, settled: 3 } });
    await target.dispose();
    expect(target.status.phase).toBe("disposed");
  });

  it("settles a revision only when the medium's update promise resolves", async () => {
    const gate = deferred<undefined>();
    let fail = true;
    const target = createTarget({
      kind: "converging",
      async update() {
        await gate.promise;
        if (fail) throw new Error("medium refused");
      },
    });
    target.apply(setup([]));
    target.apply(update(1, []));
    const first = target.settled(1);
    await waitFor(() => target.status.phase === "synchronising");

    gate.resolve(undefined);
    await expect(first).rejects.toThrow("medium refused");
    expect(target.status).toMatchObject({ phase: "error", revision: { desired: 1 } });
    expect(target.status.revision.settled).toBeUndefined();

    fail = false;
    target.apply(update(2, []));
    await target.settled(2);
    expect(target.status).toMatchObject({ phase: "settled", revision: { settled: 2 } });
    expect(target.status.error).toBeUndefined();
    await target.dispose();
  });

  it("renders the rest of the scene when checkPlugins is off and a kind has no plugin", async () => {
    let rendered: readonly string[] = [];
    const target = createTarget<RecordingHandle>({
      kind: "frame-page",
      sources: [recordingPlugin],
      checkPlugins: false,
      update(_snapshot, handles) {
        rendered = [...handles.keys()];
      },
    });
    target.apply(setup([]));
    target.apply(update(1, [source("a"), { ...source("m"), kind: "moq" }]));
    await target.settled(1);
    await waitFor(() => rendered.length === 1 && target.status.phase === "settled");

    expect(rendered).toEqual(["a"]);
    expect(target.status).toMatchObject({ phase: "settled", sources: { a: "live", m: "error" } });
    await target.dispose();
  });

  it("reports the medium's connection in status and stops reporting on dispose", async () => {
    let report: (connection: TargetConnection) => void = () => undefined;
    let stopped = false;
    const target = createTarget({
      kind: "connected",
      update: () => undefined,
      connection(next) {
        report = next;
        return () => {
          stopped = true;
        };
      },
    });
    const statuses: (TargetConnection | undefined)[] = [];
    target.subscribe(() => statuses.push(target.status.connection));
    const error = new Error("refused");

    report({ phase: "connecting" });
    report({ phase: "retry-wait", error });
    expect(statuses).toEqual([{ phase: "connecting" }, { phase: "retry-wait", error }]);
    expect(target.status.phase).toBe("idle");

    await target.dispose();
    expect(stopped).toBe(true);
  });

  it("keeps handles when a reconnect replays the same setup, and starts over on a new one", async () => {
    let created = 0;
    let disposed = 0;
    const phases: string[] = [];
    const target = createTarget({
      kind: "test",
      sources: [
        {
          kind: "test",
          create() {
            created += 1;
            return {
              dispose() {
                disposed += 1;
              },
            };
          },
        },
      ],
      update: () => undefined,
    });
    target.subscribe(() => phases.push(target.status.phase));
    target.apply(setup());
    target.apply(update(1, [source("a")]));
    await waitFor(() => target.status.sources.a === "live" && target.status.phase === "settled");
    phases.length = 0;

    // What a reconnect delivers: the same setup, then the latest update again.
    target.apply(setup());
    target.apply(update(1, [source("a")]));
    await target.settled(1);
    expect({ created, disposed }).toEqual({ created: 1, disposed: 0 });
    expect(phases).not.toContain("checking-plugins");

    // A restarted composer replays the same setup but counts revisions from 1 again.
    target.apply(update(5, [source("a")]));
    await target.settled(5);
    target.apply(setup());
    target.apply(update(1, [source("a")]));
    await waitFor(() => target.status.revision.settled === 1);
    expect(created).toBe(1);

    target.apply({ ...setup(), canvas: { width: 1280, height: 720 } });
    target.apply(update(1, [source("a")]));
    await waitFor(() => created === 2 && target.status.phase === "settled");
    expect(disposed).toBe(1);
    await target.dispose();
  });

  it("evicts assets missing from a new setup once the next revision is applied", async () => {
    const { store, released } = memoryStore();
    const target = createTarget({
      kind: "test",
      assets: store,
      fetchAsset: () => Promise.resolve(logoBytes),
      update: () => undefined,
    });
    target.apply(setup([logo]));
    target.apply(update(1, []));
    await target.settled(1);
    target.apply(setup([]));
    expect(released).toEqual([]);
    target.apply(update(2, []));
    await waitFor(() => released.length === 1);
    expect(released).toEqual(["memory:logo.png"]);
    await target.dispose();
  });

  it("keeps every handle when only the assets change, and applies once the new ones are stored", async () => {
    const frameBytes = new TextEncoder().encode("frame bytes");
    const frame: AssetEntry = {
      name: "frame.png",
      hash: `sha256-${createHash("sha256").update(frameBytes).digest("base64")}`,
    };
    const download = deferred<Uint8Array>();
    const { store, released } = memoryStore();
    const created: string[] = [];
    const disposed: string[] = [];
    const applied: AppliedRender[] = [];
    const target = createTarget<RecordingHandle>({
      kind: "test",
      sources: [
        {
          kind: "test",
          async create(next, context) {
            created.push(next.id);
            const handle = await recordingPlugin.create(next, context);
            return {
              ...handle,
              dispose() {
                disposed.push(next.id);
              },
            };
          },
        },
      ],
      assets: store,
      fetchAsset: (entry) =>
        entry.name === frame.name ? download.promise : Promise.resolve(logoBytes),
      update(snapshot: Snapshot, handles) {
        applied.push({
          revision: snapshot.revision,
          locations: [...handles.values()].map((handle) => handle.location),
        });
      },
    });
    target.apply(setup([logo]));
    target.apply(update(1, [source("a", "logo.png")]));
    await waitFor(() => target.status.sources.a === "live" && target.status.phase === "settled");

    // The show is given a frame: the same stream, with one more asset.
    target.apply(setup([logo, frame]));
    target.apply(update(2, [source("a", "logo.png"), source("b", "frame.png")]));
    await waitFor(() => target.status.assets?.total === 2);
    expect(target.status.revision.settled).toBe(1);
    expect(created).toEqual(["a"]);

    download.resolve(frameBytes);
    await waitFor(() => target.status.sources.b === "live" && target.status.phase === "settled");
    expect(created).toEqual(["a", "b"]);
    expect(disposed).toEqual([]);
    expect(applied.at(-1)).toEqual({
      revision: 2,
      locations: ["memory:logo.png", "memory:frame.png"],
    });

    // The logo is dropped: kept until the revision without it is applied, then released.
    target.apply(setup([frame]));
    target.apply(update(3, [source("b", "frame.png")]));
    await waitFor(() => released.length === 1);
    expect(released).toEqual(["memory:logo.png"]);
    expect(disposed).toEqual(["a"]);
    await target.dispose();
  });
});

/** One item as the medium was handed it: `<id>:<source>`, in brackets when hidden. */
function drawn(snapshot: Snapshot): string[] {
  return (snapshot.scenes[0]?.items ?? []).map((item) => {
    const label = `${item.id}:${item.sourceId}`;
    return item.visible ? label : `(${label})`;
  });
}

function item(id: string, sourceId: string): Item {
  const frame = { x: 0, y: 0, width: 10, height: 10 };
  return {
    id,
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

/** A snapshot whose one boundary, `slot`, shows `camera` over a backdrop, with a fallback. */
function slotUpdate(
  revision: number,
  camera: string,
  hold: PendingBoundary["hold"] = "previous",
): StreamMessage {
  return {
    kind: "update",
    snapshot: {
      revision,
      id: "show",
      canvas: { width: 1920, height: 1080 },
      sources: [source("bg"), source(camera), source("badge")],
      scenes: [
        {
          id: "main",
          items: [item("bg", "bg"), item("slot", camera)],
          pending: [
            {
              id: "slot",
              content: ["slot"],
              at: 2,
              fallback: [item("slot.fallback", "badge")],
              hold,
            },
          ],
        },
      ],
    },
  };
}

/** A target whose cameras say when they have drawn. */
function pendingHarness() {
  const reports = new Map<string, (ready: boolean) => void>();
  /** Whether each camera has drawn, which a new watcher is told at once. */
  const pictures = new Map<string, boolean>();
  const renders: string[][] = [];
  const disposed: string[] = [];
  const target = createTarget({
    kind: "test",
    sources: [
      {
        kind: "test",
        create: ({ id }): TargetHandle => ({
          // Cameras draw when the test says so; everything else is ready once live.
          ready: id.startsWith("camera")
            ? (report) => {
                reports.set(id, report);
                report(pictures.get(id) === true);
                return () => reports.delete(id);
              }
            : undefined,
          dispose() {
            disposed.push(id);
          },
        }),
      },
    ],
    update(snapshot) {
      renders.push(drawn(snapshot));
    },
  });
  return {
    target,
    disposed,
    renders,
    /** What the medium shows now. */
    shown: () => renders.at(-1),
    /** The medium drew a camera's first frame, or lost its picture. */
    draw: async (id: string, ready = true) => {
      await waitFor(() => reports.has(id));
      pictures.set(id, ready);
      reports.get(id)?.(ready);
      await flush();
    },
  };
}

/** Lets the kernel's actors settle. */
async function flush(): Promise<void> {
  for (let turn = 0; turn < 5; turn += 1) await new Promise((resolve) => setTimeout(resolve, 0));
}

describe("createTarget with <Pending> boundaries", () => {
  it("shows the fallback exactly while the content has not drawn", async () => {
    const { target, shown, draw } = pendingHarness();
    target.apply(setup());
    target.apply(slotUpdate(1, "camera-a", "none"));
    await target.settled(1);
    await flush();
    expect(shown()).toEqual(["bg:bg", "slot:camera-a", "slot.fallback:badge"]);
    expect(target.status.ready).toEqual({ "camera-a": false });

    await draw("camera-a");
    expect(shown()).toEqual(["bg:bg", "slot:camera-a", "(slot.fallback:badge)"]);
    expect(target.status.ready).toEqual({ "camera-a": true });

    // A picture that goes away again brings the fallback back.
    await draw("camera-a", false);
    expect(shown()).toEqual(["bg:bg", "slot:camera-a", "slot.fallback:badge"]);
    await target.dispose();
  });

  it("drops the old content at once without a hold", async () => {
    const { target, shown, draw, disposed } = pendingHarness();
    target.apply(setup());
    target.apply(slotUpdate(1, "camera-a", "none"));
    await draw("camera-a");

    target.apply(slotUpdate(2, "camera-b", "none"));
    await target.settled(2);
    await flush();
    expect(shown()).toEqual(["bg:bg", "slot:camera-b", "slot.fallback:badge"]);
    expect(disposed).toContain("camera-a");
    await target.dispose();
  });

  it("holds the content it showed until the new content has drawn, and never shows neither", async () => {
    const { target, shown, draw, disposed } = pendingHarness();
    target.apply(setup());
    target.apply(slotUpdate(1, "camera-a"));
    await draw("camera-a");
    expect(shown()).toEqual(["bg:bg", "slot:camera-a", "(slot.fallback:badge)"]);

    target.apply(slotUpdate(2, "camera-b"));
    await target.settled(2);
    await flush();
    // The old camera stays, past the snapshot that removed it, over the new one as it loads.
    expect(shown()).toEqual([
      "bg:bg",
      "slot:camera-b",
      "slot~held:camera-a",
      "slot.fallback:badge",
    ]);
    expect(target.status.ready).toEqual({ "camera-b": false });
    expect(target.status.sources["camera-a"]).toBe("live");
    expect(disposed).toEqual([]);

    await draw("camera-b");
    // Shown and removed in one render.
    expect(shown()).toEqual(["bg:bg", "slot:camera-b", "(slot.fallback:badge)"]);
    await waitFor(() => disposed.includes("camera-a"));
    expect(target.status.sources["camera-a"]).toBeUndefined();
    await target.dispose();
  });

  it("never shows the fallback over content that has already drawn when it is waited on again", async () => {
    const { target, renders, draw } = pendingHarness();
    target.apply(setup());
    target.apply(slotUpdate(1, "camera-a"));
    await draw("camera-a");
    // Camera A is held while B loads, so nothing watches it; then the content is A again.
    target.apply(slotUpdate(2, "camera-b"));
    await target.settled(2);
    await flush();
    const before = renders.length;

    target.apply(slotUpdate(3, "camera-a"));
    await target.settled(3);
    await flush();
    expect(renders.slice(before)).toEqual([["bg:bg", "slot:camera-a", "(slot.fallback:badge)"]]);
    await target.dispose();
  });
});

/** Polls a condition across macrotasks, for effects that settle asynchronously. */
async function waitFor(condition: () => boolean): Promise<void> {
  for (let attempt = 0; attempt < 100; attempt += 1) {
    if (condition()) return;
    await new Promise((resolve) => setTimeout(resolve, 1));
  }
  throw new Error("Condition was not met.");
}
