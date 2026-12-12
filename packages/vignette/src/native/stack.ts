import type { Snapshot } from "../core/snapshot.js";
import type { StreamMessage } from "../stream/messages.js";
import type { TargetStatus } from "../target/status.js";
import type { OutputState, ProgramConfig, StatsReport } from "./protocol.js";
import {
  type NativeProcessState,
  NativeRuntimeTarget,
  type NativeTargetOptions,
  settingsOf,
} from "./target.js";

/** One layer of a native stack: a stream, kept across {@link NativeStack.set} calls by its `id`. */
export interface NativeStackLayer {
  /** Keys the layer: the same ID keeps its sources and the stream it follows. Not empty. */
  readonly id: string;
  /** The layer's stream. Read only when the layer first appears; another stream needs another ID. */
  readonly stream: AsyncIterable<StreamMessage>;
}

/** Where one layer is. */
export interface NativeStackLayerStatus {
  readonly id: string;
  /** The show its snapshots name, once one arrived. */
  readonly show?: string;
  /** The scene of that show the program shows, once its layer settled a snapshot. */
  readonly scene?: string;
  /** The layer's status, as a target's. */
  readonly target: TargetStatus;
}

/** Where a native stack is: each layer, bottom first, and the runtime's process. */
export interface NativeStackStatus {
  readonly layers: readonly NativeStackLayerStatus[];
  readonly process: NativeProcessState;
}

/**
 * Several streams composited into one program by one native runtime, each over the last: every
 * layer follows its own stream with its own sources, the program draws each layer's active scene
 * over the ones below, in the bottom layer's canvas (a layer of another shape is fitted inside,
 * centred), and each show's mix is its own bus. A layer switching scenes is a cut within the
 * program.
 */
export interface NativeStack {
  /** Sets the layers, bottom first: new IDs start following, missing ones stop. */
  set(layers: readonly NativeStackLayer[]): void;
  /** Current status; a new object whenever it changes. */
  readonly status: NativeStackStatus;
  /** Encode and publish as `program` says from now on, as {@link NativeTarget.configure} does. */
  configure(program: ProgramConfig): void;
  /** Every output's state, by ID in the configuration's order. */
  readonly outputs: Readonly<Record<string, OutputState>>;
  /** The latest statistics, once the runtime has reported; a stack's sources are `<layer>/<source>`. */
  readonly stats: StatsReport | undefined;
  /** Calls `listener` after every status change; returns an unsubscribe function. */
  subscribe(listener: () => void): () => void;
  /** Resolves once every layer has settled the latest revision its stream sent, or the stack is gone. */
  settled(): Promise<void>;
  /** Stops every layer and the runtime: it disposes every source and finishes its outputs. */
  dispose(): Promise<void>;
}

/** What a layer shows, from one snapshot: its show, and the scene on program. */
interface LayerView {
  readonly show: string;
  readonly active: string | undefined;
}

/** One layer while the stack follows it. */
interface Following {
  readonly id: string;
  /** Views of the snapshots its stream sent, by revision, until one settles. */
  readonly pending: Map<number, LayerView>;
  /** What it last settled. */
  shown?: LayerView;
  /** The show its snapshots name. */
  show?: string;
  stop: () => void;
}

/**
 * Composites several streams into one program with the native runtime: see {@link NativeStack}.
 * Its options are {@link nativeTarget}'s, and so is its process: one runtime, supervised and given
 * every layer again when it is started again.
 *
 * ```ts
 * const stack = nativeStack({ program: { outputs: [{ id: "program", kind: "stream", url }] } });
 * stack.set([
 *   { id: "grid", stream: fromSse("https://example.com/grid/stream") },
 *   { id: "overlay", stream: fromSse("https://example.com/overlay/stream") },
 * ]);
 * ```
 */
export function nativeStack(options: NativeTargetOptions = {}): NativeStack {
  const runtime = new NativeRuntimeTarget(settingsOf(options), options.program);
  const listeners = new Set<() => void>();
  let layers: Following[] = [];
  let disposed = false;
  let status: NativeStackStatus = { layers: [], process: runtime.process };
  // The plain layer has no stream in a stack: only the named layers are drawn.
  runtime.setLayers([]);

  function notify(): void {
    status = {
      process: runtime.process,
      layers: layers.map((layer) => ({
        id: layer.id,
        show: layer.show,
        scene: layer.shown?.active,
        target: runtime.layerStatus(layer.id) ?? runtime.status,
      })),
    };
    for (const listener of [...listeners]) listener();
  }

  runtime.subscribe(() => {
    // The runtime's process or a layer changed: move each layer's view on, then report.
    for (const layer of layers) {
      // A newly settled revision changes what the layer shows: its view of that revision; views
      // of revisions up to it are dropped.
      const settled = runtime.layerStatus(layer.id)?.revision.settled;
      const view = settled === undefined ? undefined : layer.pending.get(settled);
      if (settled === undefined || view === undefined) continue;
      for (const revision of layer.pending.keys()) {
        if (revision <= settled) layer.pending.delete(revision);
      }
      layer.shown = view;
    }
    notify();
  });

  /** Starts sending a new layer's stream to the runtime. */
  function follow(layer: NativeStackLayer): Following {
    const following: Following = { id: layer.id, pending: new Map(), stop: () => undefined };
    const iterator = layer.stream[Symbol.asyncIterator]();
    let stopped = false;
    void (async () => {
      // Sends each message the stream yields until it ends or the layer goes; a failure ends it.
      try {
        for (let next = await iterator.next(); !stopped && next.done !== true;) {
          const message = next.value;
          if (message.kind === "update") {
            following.pending.set(message.snapshot.revision, viewOf(message.snapshot));
            following.show = message.snapshot.id;
          }
          runtime.applyLayer(layer.id, message);
          next = await iterator.next();
        }
      } catch (cause) {
        console.warn(`The stream of layer '${layer.id}' failed:`, cause);
      }
    })();
    following.stop = () => {
      stopped = true;
      iterator.return?.().catch(() => undefined);
    };
    return following;
  }

  return {
    set(next) {
      if (disposed) return;
      if (next.some((layer) => layer.id === "")) {
        throw new Error("A native stack's layer needs an ID that is not empty.");
      }
      const current = new Map(layers.map((layer) => [layer.id, layer]));
      const kept = new Set(next.map((layer) => layer.id));
      for (const layer of layers) {
        if (!kept.has(layer.id)) layer.stop();
      }
      // The runtime knows the layers before any of their messages arrive.
      runtime.setLayers(next.map((layer) => layer.id));
      layers = next.map((layer) => current.get(layer.id) ?? follow(layer));
      notify();
    },
    get status() {
      return status;
    },
    configure(program) {
      runtime.configure(program);
    },
    get outputs() {
      return runtime.outputs;
    },
    get stats() {
      return runtime.stats;
    },
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    settled() {
      return new Promise((resolve) => {
        // Every layer at or past the latest revision it was sent, or a stack that is gone.
        const check = () => {
          const caughtUp = status.layers.every((layer) => {
            const { desired, settled } = layer.target.revision;
            return desired === undefined || (settled !== undefined && settled >= desired);
          });
          if (disposed || caughtUp) {
            listeners.delete(check);
            resolve();
          }
        };
        listeners.add(check);
        check();
      });
    },
    async dispose() {
      if (disposed) return;
      disposed = true;
      for (const layer of layers) layer.stop();
      await runtime.dispose();
      notify();
    },
  };
}

/** What a snapshot shows: its show, and its active scene, else its first. */
function viewOf(snapshot: Snapshot): LayerView {
  return { show: snapshot.id, active: snapshot.activeScene ?? snapshot.scenes[0]?.id };
}
