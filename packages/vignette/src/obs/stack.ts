import { z } from "zod";

import type { Snapshot } from "../core/snapshot.js";
import type { StreamMessage } from "../stream/messages.js";
import type { Target } from "../target/kernel.js";
import type { TargetConnection, TargetStatus } from "../target/status.js";
import { readObsErrorCode } from "./errors.js";
import { registrySceneName } from "./naming.js";
import { planObsStack, type ObservedObsStack, type ObsStackPlannedLayer } from "./stack-planner.js";
import { backoff, obsTarget, SYSTEM_CLOCK, type ObsTargetOptions } from "./target.js";
import type { ObsTransport } from "./transport.js";
import { ObsWebSocketTransport } from "./websocket-transport.js";

/** One layer of a stack: a stream, kept across {@link ObsStack.set} calls by its `id`. */
export interface ObsStackLayer {
  /** Keys the layer: the same ID keeps its target and the stream it follows. */
  readonly id: string;
  /** The layer's stream. Read only when the layer first appears; another stream needs another ID. */
  readonly stream: AsyncIterable<StreamMessage>;
  /**
   * The show its stream is for, when known ahead: with `prune`, that show's scenes stay while
   * the stream connects. The show its snapshots name takes precedence.
   */
  readonly show?: string;
  /**
   * The plugins for the source kinds of this layer's show beyond the built-ins, in place of the
   * stack's `sources`: a stream from elsewhere may be given fewer than the stack's own.
   */
  readonly sources?: ObsTargetOptions["sources"];
}

/** Options of {@link obsStack}: those of every layer's {@link obsTarget}, and the stack's own. */
export interface ObsStackOptions extends Omit<ObsTargetOptions, "program" | "transport"> {
  /**
   * The stack's ID: its scene is `vignette/<id>`. A stable ID, and not the show ID of any stream
   * in it, whose registry scene has that name.
   */
  readonly id: string;
  /**
   * Whether to put the stack's scene on program once something is in it. Default `true`. It is
   * set once, so an operator who switches away is not fought.
   */
  readonly program?: boolean;
  /**
   * Whether the stack is all that converges vignette shows in this OBS. Default `false`. With
   * `true`, once the show of every layer is known, from its snapshots or its `show`, the scenes of
   * any other show are removed, and with them its inputs: a layer dropped, a show its layer's
   * stream stopped naming, or what an earlier run left.
   */
  readonly prune?: boolean;
  /**
   * Makes a connection to OBS: one for each layer's target and one for the stack's scene. Default
   * obs-websocket. Tests pass `() => fake.client()` (`@strangecyan/vignette/obs/testing`).
   */
  readonly transport?: () => ObsTransport;
}

/** Where one layer is. */
export interface ObsStackLayerStatus {
  readonly id: string;
  /** The show its stream is for: as its snapshots name it, else as the layer was set with. */
  readonly show?: string;
  /** The scene of that show the stack shows, once its target settled a snapshot. */
  readonly scene?: string;
  /** Its target's status. */
  readonly target: TargetStatus;
  /** Why the stack leaves it out: it is for the stack's own ID, or a show a lower layer has. */
  readonly error?: Error;
}

/** Where a stack is: its own scene's convergence, its connection, and each layer. */
export interface ObsStackStatus {
  readonly phase: "idle" | "connecting" | "synchronising" | "settled" | "error" | "disposed";
  readonly connection?: TargetConnection;
  /** The layers, bottom first. */
  readonly layers: readonly ObsStackLayerStatus[];
  /** Why the stack's scene last failed to converge; cleared once it does. */
  readonly error?: Error;
}

/**
 * Several streams converged into one OBS, over each other. Each layer is an {@link obsTarget}
 * with `program: false`, converging its show's `vignette/<show>/…` as it would alone; the stack
 * nests every layer's scenes in its own, `vignette/<id>`, bottom layer first, with only each
 * layer's active scene enabled, and puts that scene on program. A layer switching scenes is an
 * item shown and another hidden, a cut, rather than a program scene change.
 */
export interface ObsStack {
  /** The stack's scene, `vignette/<id>`: what goes on program. */
  readonly scene: string;
  /** Sets the layers, bottom first: new IDs start following, missing ones stop. */
  set(layers: readonly ObsStackLayer[]): void;
  /** Current status; a new object whenever it changes. */
  readonly status: ObsStackStatus;
  /** Calls `listener` after every status change; returns an unsubscribe function. */
  subscribe(listener: () => void): () => void;
  /** Resolves once the stack's scene holds what its layers currently show. */
  settled(): Promise<void>;
  /** Stops every layer and disconnects. OBS keeps its scenes, as a target leaves them. */
  dispose(): Promise<void>;
}

/** What a layer shows, from one snapshot. */
type LayerView = ObsStackPlannedLayer;

/** One layer while the stack follows it. */
interface Following {
  readonly id: string;
  readonly target: Target;
  /** Views of the snapshots its stream sent, by revision, until one settles. */
  readonly pending: Map<number, LayerView>;
  /** What its target last settled. */
  shown?: LayerView;
  /** The show its snapshots name. */
  show?: string;
  /** The show it was set with, ahead of any snapshot. */
  readonly declared?: string;
  stop: () => void;
  unsubscribe: () => void;
}

/** Scenes or the stack's items changed, so the stack's scene may need converging again. */
const STACK_EVENTS = [
  "SceneCreated",
  "SceneRemoved",
  "SceneNameChanged",
  "SceneItemCreated",
  "SceneItemRemoved",
  "SceneItemListReindexed",
  "SceneItemEnableStateChanged",
  "CurrentSceneCollectionChanged",
  "CurrentProgramSceneChanged",
];

/** Converging rounds in a row before a stack's scene that never settles counts as failing. */
const MAXIMUM_ROUNDS = 8;

/** `GetSceneList`, as far as the stack reads it. */
const SceneListSchema = z.object({ scenes: z.array(z.object({ sceneName: z.string() })) });
type SceneList = z.output<typeof SceneListSchema>;

/** `GetSceneItemList` of the stack's scene, as far as the stack reads it. */
const SceneItemListSchema = z.object({
  sceneItems: z.array(
    z.object({
      sceneItemId: z.number(),
      sceneItemIndex: z.number(),
      sourceName: z.string(),
      sceneItemEnabled: z.boolean(),
    }),
  ),
});
type SceneItemList = z.output<typeof SceneItemListSchema>;

/** `GetCurrentProgramScene`. */
const ProgramSceneSchema = z.object({ currentProgramSceneName: z.string().optional() });
type ProgramScene = z.output<typeof ProgramSceneSchema>;

/**
 * Converges several streams into one OBS, over each other: see {@link ObsStack}.
 *
 * ```ts
 * const stack = obsStack({ id: "program", url, password });
 * stack.set([
 *   { id: "grid", stream: fromSse("https://example.com/grid/stream") },
 *   { id: "overlay", stream: fromSse("https://example.com/overlay/stream") },
 * ]);
 * ```
 */
export function obsStack(options: ObsStackOptions): ObsStack {
  const {
    id,
    program = true,
    prune = false,
    transport: makeTransport,
    clock = SYSTEM_CLOCK,
    ...shared
  } = options;
  const scene = registrySceneName(id);
  const transport = makeTransport?.() ?? new ObsWebSocketTransport();
  const retry = options.retry ?? {};
  const listeners = new Set<() => void>();
  let layers: Following[] = [];
  let programPending = program;
  let connected = false;
  let attempt = 0;
  let running = false;
  let dirty = true;
  let disposed = false;
  let cancelRetry: () => void = () => undefined;
  let own: Omit<ObsStackStatus, "layers"> = { phase: "idle" };
  let status: ObsStackStatus = { ...own, layers: [] };

  function notify(): void {
    status = { ...own, layers: layerStatuses() };
    for (const listener of [...listeners]) listener();
  }

  function report(changes: Partial<Omit<ObsStackStatus, "layers">>): void {
    own = { ...own, ...changes };
    notify();
  }

  /** Each layer's status, with why one is left out. */
  function layerStatuses(): readonly ObsStackLayerStatus[] {
    const problems = layerProblems();
    return layers.map((layer) => ({
      id: layer.id,
      show: layer.show ?? layer.declared,
      scene: layer.shown?.active,
      target: layer.target.status,
      error: problems.get(layer.id),
    }));
  }

  /** Layers the stack leaves out: one for its own ID, or for a show a lower layer already has. */
  function layerProblems(): ReadonlyMap<string, Error> {
    const problems = new Map<string, Error>();
    const shows = new Set<string>();
    for (const layer of layers) {
      if (layer.show === undefined) continue;
      if (layer.show === id) {
        problems.set(
          layer.id,
          new Error(`Layer '${layer.id}' is for show '${id}', the stack's own ID.`),
        );
      } else if (shows.has(layer.show)) {
        problems.set(
          layer.id,
          new Error(`Layer '${layer.id}' is for show '${layer.show}', which a lower layer has.`),
        );
      }
      shows.add(layer.show);
    }
    return problems;
  }

  /** What the stack's scene should nest: every layer with a settled view, bottom first. */
  function plannedLayers(): readonly ObsStackPlannedLayer[] {
    const problems = layerProblems();
    return layers.flatMap((layer) =>
      layer.shown === undefined || problems.has(layer.id) ? [] : [layer.shown],
    );
  }

  /** The shows whose scenes stay under `prune`; undefined while a layer's show is unknown. */
  function kept(): ReadonlySet<string> | undefined {
    if (!prune) return undefined;
    const shows = layers.map((layer) => layer.show ?? layer.declared);
    if (shows.some((show) => show === undefined)) return undefined;
    return new Set(shows.filter((show) => show !== undefined));
  }

  /** Converge the stack's scene again soon. */
  function poke(): void {
    dirty = true;
    if (!running && !disposed) void run();
  }

  /** Converges, or schedules a retry when that fails; then reports where it got to. */
  async function run(): Promise<void> {
    running = true;
    try {
      await converge();
    } catch (cause) {
      if (!disposed) retryLater(cause instanceof Error ? cause : new Error(String(cause)));
    } finally {
      running = false;
    }
    if (disposed) return;
    notify();
    // Something asked again while the last round was executing.
    if (dirty && own.phase !== "error") void run();
  }

  /**
   * Rounds while asked to look again. A round that changed something looks again at once, to see
   * what it did; more such rounds in a row than the most mean the scene never settles, a failure.
   */
  async function converge(): Promise<void> {
    let rounds = 0;
    while (dirty && !disposed) {
      dirty = false;
      const changed = await round();
      rounds = changed ? rounds + 1 : 0;
      if (rounds > MAXIMUM_ROUNDS) throw new Error(`The stack scene '${scene}' did not settle.`);
    }
  }

  /** Observes, plans and executes once; says whether it changed anything. */
  async function round(): Promise<boolean> {
    if (!connected) await connect();
    const planned = plannedLayers();
    const observed = await observe();
    const plan = planObsStack({
      scene,
      layers: planned,
      observed,
      program: programPending,
      keep: kept(),
    });
    if (plan.length === 0) {
      // The program is set once, so an operator's later switch stands.
      if (observed.program === scene) programPending = false;
      attempt = 0;
      own = { ...own, phase: "settled", error: undefined };
      return false;
    }
    report({ phase: "synchronising" });
    for (const request of plan) await transport.call(request.requestType, request.requestData);
    dirty = true;
    return true;
  }

  async function connect(): Promise<void> {
    report({ phase: "connecting", connection: { phase: "connecting" } });
    await transport.connect({
      url: options.url ?? "ws://127.0.0.1:4455",
      password: options.password,
      rpcVersion: 1,
    });
    connected = true;
    report({ connection: { phase: "open" } });
  }

  async function observe(): Promise<ObservedObsStack> {
    const list: SceneList = SceneListSchema.parse(await transport.call("GetSceneList"));
    const scenes = list.scenes.map((entry) => entry.sceneName);
    const current: ProgramScene = ProgramSceneSchema.parse(
      await transport.call("GetCurrentProgramScene"),
    );
    const programScene = current.currentProgramSceneName;
    if (!scenes.includes(scene)) return { scenes, program: programScene };
    const items: SceneItemList = SceneItemListSchema.parse(
      await transport.call("GetSceneItemList", { sceneName: scene }),
    );
    return { scenes, items: items.sceneItems, program: programScene };
  }

  /** Waits with backoff, reconnecting first: a failed request may mean OBS went away. */
  function retryLater(error: Error): void {
    const delay = backoff(attempt, retry, clock.random());
    attempt += 1;
    connected = false;
    void transport.disconnect().catch(() => undefined);
    report({ phase: "error", error, connection: { phase: "retry-wait", error } });
    cancelRetry();
    cancelRetry = clock.schedule(delay, () => {
      own = { ...own, phase: "connecting" };
      poke();
    });
  }

  const unsubscribeEvents = [
    ...STACK_EVENTS.map((event) => transport.on(event, poke)),
    transport.on("ConnectionClosed", (cause) => {
      // OBS went away while connected: retry, naming the close code when an abrupt close gives no
      // reason. A close the stack caused itself (disposing, or dropping a failed connection) is not.
      if (disposed || !connected) return;
      const code = readObsErrorCode(cause);
      const suffix = code === undefined ? "" : ` (code ${String(code)})`;
      retryLater(cause instanceof Error ? cause : new Error(`The OBS connection closed${suffix}.`));
    }),
  ];

  /** Starts following a new layer with its own target, which never touches the program scene. */
  function follow(layer: ObsStackLayer): Following {
    const sources = layer.sources ?? shared.sources;
    const target = obsTarget({
      ...shared,
      sources,
      clock,
      program: false,
      transport: makeTransport?.(),
    });
    const following: Following = {
      id: layer.id,
      target,
      declared: layer.show,
      pending: new Map(),
      stop: () => undefined,
      unsubscribe: () => undefined,
    };
    const tap = async function* (stream: AsyncIterable<StreamMessage>) {
      for await (const message of stream) {
        if (message.kind === "update") {
          following.pending.set(message.snapshot.revision, viewOf(message.snapshot));
          if (following.show !== message.snapshot.id) {
            following.show = message.snapshot.id;
            notify();
          }
        }
        yield message;
      }
    };
    following.unsubscribe = target.subscribe(() => {
      // A newly settled revision changes what the layer shows.
      const settled = target.status.revision.settled;
      const view = settled === undefined ? undefined : following.pending.get(settled);
      if (settled !== undefined && view !== undefined) {
        for (const revision of following.pending.keys()) {
          if (revision <= settled) following.pending.delete(revision);
        }
        following.shown = view;
        poke();
      }
      notify();
    });
    following.stop = target.follow(tap(layer.stream));
    return following;
  }

  return {
    scene,
    set(next) {
      if (disposed) return;
      const current = new Map(layers.map((layer) => [layer.id, layer]));
      const kept = new Set(next.map((layer) => layer.id));
      for (const layer of layers) {
        if (kept.has(layer.id)) continue;
        layer.unsubscribe();
        layer.stop();
        void layer.target.dispose();
      }
      layers = next.map((layer) => current.get(layer.id) ?? follow(layer));
      notify();
      poke();
    },
    get status() {
      return status;
    },
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    settled() {
      return new Promise((resolve) => {
        // Settled is a converged scene with nothing more asked of it, or a stack that is gone.
        const check = () => {
          if (disposed || (own.phase === "settled" && !dirty && !running)) {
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
      cancelRetry();
      for (const unsubscribe of unsubscribeEvents) unsubscribe();
      const stopping = layers;
      layers = [];
      for (const layer of stopping) {
        layer.unsubscribe();
        layer.stop();
      }
      await Promise.all(stopping.map((layer) => layer.target.dispose()));
      await transport.disconnect().catch(() => undefined);
      report({ phase: "disposed" });
    },
  };
}

/** What a snapshot shows in the stack: its scenes, and the active one, else its first. */
function viewOf(snapshot: Snapshot): LayerView {
  const scenes = snapshot.scenes.map((entry) => entry.id);
  return { show: snapshot.id, scenes, active: snapshot.activeScene ?? scenes[0] ?? "" };
}
