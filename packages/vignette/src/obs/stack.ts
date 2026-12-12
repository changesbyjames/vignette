import { spawn } from "node:child_process";
import { createInterface } from "node:readline";

import { z } from "zod";

import type { Snapshot } from "../core/snapshot.js";
import type { StreamMessage } from "../stream/messages.js";
import type { Target } from "../target/kernel.js";
import { parseJson } from "../target/status-line.js";
import type { TargetConnection, TargetStatus } from "../target/status.js";
import { obsRuntimeBinary, obsTarget, type ObsTargetOptions } from "./target.js";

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
export interface ObsStackOptions extends Omit<ObsTargetOptions, "program"> {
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
  /** Stops every layer and the stack's own runtime. OBS keeps its scenes, as a target leaves them. */
  dispose(): Promise<void>;
}

/** What a layer shows, from one snapshot: its show, that show's scenes, and the one shown. */
interface LayerView {
  readonly show: string;
  readonly scenes: readonly string[];
  readonly active: string;
}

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

/** One status line of `vignette-obs --stack`, with errors as their messages. */
const StackLineSchema = z.object({
  phase: z.enum(["idle", "connecting", "synchronising", "settled", "error", "disposed"]),
  revision: z.object({ desired: z.number().optional(), settled: z.number().optional() }),
  error: z.string().optional(),
  connection: z
    .object({
      phase: z.enum(["connecting", "open", "retry-wait", "closed"]),
      error: z.string().optional(),
    })
    .optional(),
});

/** One status line of `vignette-obs --stack`. */
type StackLine = z.output<typeof StackLineSchema>;

/** How long the stack's runtime may take to exit once its stdin closes before it is killed. */
const EXIT_GRACE_MS = 10_000;

/**
 * Converges several streams into one OBS, over each other: see {@link ObsStack}. Each layer runs
 * its own `vignette-obs`, as {@link obsTarget} does, and one more, `vignette-obs - --stack <id>`,
 * converges the stack's scene to what the layers' targets settled.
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
  const { id, program = true, prune = false, ...shared } = options;
  const scene = `vignette/${id}`;
  const flags: [string, string | undefined][] = [
    ["--obs-url", options.url ?? "ws://127.0.0.1:4455"],
    ["--password", options.password],
  ];
  const child = spawn(
    options.binary ?? obsRuntimeBinary(),
    [
      "-",
      "--stack",
      id,
      "--status-json",
      "--quiet",
      ...flags.flatMap(([flag, value]) => (value === undefined ? [] : [flag, value])),
      ...(program ? [] : ["--no-program"]),
    ],
    { stdio: ["pipe", "pipe", "inherit"], env: { ...process.env, ...options.env } },
  );
  const listeners = new Set<() => void>();
  /** Errors by message, so a status that repeats a failure keeps the same `Error`. */
  const errors = new Map<string, Error>();
  let layers: Following[] = [];
  let disposed = false;
  let exited = false;
  /** The revision of what the stack's runtime was last given, and the last it settled. */
  let revision = 0;
  let settledRevision: number | undefined = undefined;
  let sent: string | undefined = undefined;
  let own: Omit<ObsStackStatus, "layers"> = { phase: "idle" };
  let status: ObsStackStatus = { ...own, layers: [] };

  const errorOf = (message: string): Error => {
    const known = errors.get(message);
    if (known !== undefined) return known;
    const error = new Error(message);
    errors.set(message, error);
    return error;
  };

  function notify(): void {
    status = { ...own, layers: layerStatuses() };
    for (const listener of [...listeners]) listener();
  }

  createInterface({ input: child.stdout }).on("line", (text) => {
    // Each status line the stack's runtime writes becomes the stack's own status, its errors as
    // `Error`s; a line after disposal, or one that does not parse, is dropped.
    const parsed = StackLineSchema.safeParse(parseJson(text));
    if (!parsed.success || disposed) return;
    const line: StackLine = parsed.data;
    const { phase, error, connection } = line;
    settledRevision = line.revision.settled;
    own = {
      phase,
      error: error === undefined ? undefined : errorOf(error),
      connection:
        connection === undefined
          ? undefined
          : {
              phase: connection.phase,
              error: connection.error === undefined ? undefined : errorOf(connection.error),
            },
    };
    notify();
  });
  let markExited: () => void = () => undefined;
  const exit = new Promise<void>((resolve) => {
    markExited = resolve;
  });
  child.on("error", (error) => {
    exited = true;
    markExited();
    own = {
      ...own,
      phase: "error",
      error: new Error(`The OBS runtime could not start: ${error.message}`, { cause: error }),
    };
    notify();
  });
  child.once("exit", (code, signal) => {
    exited = true;
    if (!disposed) {
      const message = `The OBS stack runtime exited with ${signal ?? `code ${String(code)}`}.`;
      own = { ...own, phase: "error", error: new Error(message) };
      notify();
    }
    markExited();
  });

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
  function plannedLayers(): readonly LayerView[] {
    const problems = layerProblems();
    return layers.flatMap((layer) =>
      layer.shown === undefined || problems.has(layer.id) ? [] : [layer.shown],
    );
  }

  /** The shows whose scenes stay under `prune`; undefined while a layer's show is unknown. */
  function kept(): readonly string[] | undefined {
    if (!prune) return undefined;
    const shows = layers.map((layer) => layer.show ?? layer.declared);
    if (shows.some((show) => show === undefined)) return undefined;
    return [...new Set(shows.filter((show) => show !== undefined))];
  }

  /** Gives the stack's runtime what the layers show now, when that changed. */
  function push(): void {
    if (disposed || exited || !child.stdin.writable) return;
    const desired = JSON.stringify({ layers: plannedLayers(), keep: kept() ?? null });
    if (desired === sent) return;
    sent = desired;
    revision += 1;
    const line = JSON.stringify({ revision, layers: plannedLayers(), keep: kept() ?? null });
    child.stdin.write(`${line}\n`);
  }

  /** Starts following a new layer with its own target, which never touches the program scene. */
  function follow(layer: ObsStackLayer): Following {
    const target = obsTarget({
      ...shared,
      sources: layer.sources ?? shared.sources,
      program: false,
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
            push();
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
        for (const pending of following.pending.keys()) {
          if (pending <= settled) following.pending.delete(pending);
        }
        following.shown = view;
        push();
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
      const keep = new Set(next.map((layer) => layer.id));
      for (const layer of layers) {
        if (keep.has(layer.id)) continue;
        layer.unsubscribe();
        layer.stop();
        void layer.target.dispose();
      }
      layers = next.map((layer) => current.get(layer.id) ?? follow(layer));
      notify();
      push();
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
        // Settled is the stack's scene holding the latest it was given, or a stack that is gone.
        const check = () => {
          const caughtUp = settledRevision !== undefined && settledRevision >= revision;
          if (disposed || (own.phase === "settled" && caughtUp)) {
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
      const stopping = layers;
      layers = [];
      for (const layer of stopping) {
        layer.unsubscribe();
        layer.stop();
      }
      child.stdin.end();
      const timer = setTimeout(() => child.kill("SIGKILL"), EXIT_GRACE_MS);
      await Promise.all([...stopping.map((layer) => layer.target.dispose()), exit]);
      clearTimeout(timer);
      own = { ...own, phase: "disposed" };
      notify();
    },
  };
}

/** What a snapshot shows in the stack: its scenes, and the active one, else its first. */
function viewOf(snapshot: Snapshot): LayerView {
  const scenes = snapshot.scenes.map((entry) => entry.id);
  return { show: snapshot.id, scenes, active: snapshot.activeScene ?? scenes[0] ?? "" };
}
