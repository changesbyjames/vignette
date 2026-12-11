import { createHash } from "node:crypto";
import { mkdir } from "node:fs/promises";
import { join } from "node:path";

import {
  createActor,
  fromCallback,
  fromPromise,
  waitFor,
  type Actor,
  type SnapshotFrom,
} from "xstate";
import { z } from "zod";

import type { Snapshot, Source } from "../core/snapshot.js";
import type { StreamMessage } from "../stream/messages.js";
import type { AssetFetcher } from "../target/asset-store.js";
import { createTarget, type Target, type TargetSourcePlugin } from "../target/kernel.js";
import type { TargetAudio, TargetConnection } from "../target/status.js";
import { fileAssetStore } from "./asset-store.js";
import { bootstrapObsState } from "./bootstrap.js";
import { defaultObsDirectory } from "./directory.js";
import { ObsPreflightError } from "./errors.js";
import { subscribeToObsEvents } from "./events.js";
import { executeObsPlan } from "./executor.js";
import { obsMachine, type ObsDesired, type ObsMachineContext, type ObsOutcome } from "./machine.js";
import { managedSourceName, registrySceneName } from "./naming.js";
import { needsCropToBounds } from "./planner.js";
import type { ObsHandle, ObsPluginContext, ObsSourcePlugin } from "./plugin.js";
import { freePort } from "./port.js";
import { browserObs } from "./sources/browser.js";
import { colorObs } from "./sources/color.js";
import { frameObs } from "./sources/frame.js";
import { imageObs } from "./sources/image.js";
import { textObs } from "./sources/text.js";
import { videoObs } from "./sources/video.js";
import { audioObs } from "./sources/audio.js";
import { obsAudioStatus } from "./audio.js";
import type { ObsTransport } from "./transport.js";
import { ObsWebSocketTransport } from "./websocket-transport.js";

/** A local override for where assets come from. */
export interface ObsAssetOptions {
  /** Downloads one asset; defaults to `serve.assets` + name from the stream's setup. */
  readonly fetch?: AssetFetcher;
}

/** Backoff for reconnects and "not ready" retries. */
export interface ObsRetryOptions {
  /** First delay; doubles per attempt. Default 250 ms. */
  readonly initialDelayMs?: number;
  /** Largest delay. Default 10 s. */
  readonly maximumDelayMs?: number;
  /** Each delay is randomised by up to this fraction either way. Default 0.2. */
  readonly jitterRatio?: number;
  /** "Not ready" answers retried before reconnecting. Default 5. */
  readonly maximumNotReadyAttempts?: number;
}

/** Timers and randomness, injectable so tests control time. */
export interface ObsClock {
  /** Runs `callback` after `delayMs`; returns a function that cancels it. */
  schedule(delayMs: number, callback: () => void): () => void;
  /** A number in `[0, 1)`, for backoff jitter. */
  random(): number;
}

/** Options of {@link obsTarget}. Locations come from the stream; these only override them. */
export interface ObsTargetOptions {
  /** obs-websocket URL. Default `ws://127.0.0.1:4455`. */
  readonly url?: string;
  readonly password?: string;
  readonly assets?: ObsAssetOptions;
  /**
   * Keeps the files OBS loads: downloaded assets in `assets/`, plugin files such as text pages in
   * `sources/`. They outlive the target, because OBS reloads its saved inputs whenever it starts.
   * Default `vignette/obs` in the user's cache directory.
   */
  readonly dir?: string;
  /**
   * The page URL of a frame source; defaults to `serve.frames` and `serve.stream` from setup. A
   * URL that changes with `build`, the frame bundle's build hash, reloads the page on a new bundle.
   */
  readonly frames?: (frame: string, sourceId: string, build?: string) => string;
  /** Plugins for source kinds; later entries win per kind, including over the built-ins. */
  readonly sources?: readonly ObsSourcePlugin[];
  /** Registers the built-in color, image, video, browser, frame and text plugins. Default `true`. */
  readonly builtins?: boolean;
  /** Backoff for reconnects and "not ready" retries. */
  readonly retry?: ObsRetryOptions;
  /**
   * Whether the target puts the show's `activeScene` on program. Default `true`. With `false` it
   * never sets the program scene, and its scenes go out only where something else places them:
   * an `obsStack` nests them in its own scene, or an operator does.
   */
  readonly program?: boolean;
  /** How requests reach OBS; defaults to obs-websocket. Tests pass a fake. */
  readonly transport?: ObsTransport;
  /** Timers and jitter; defaults to real timers. Tests pass a manual clock. */
  readonly clock?: ObsClock;
}

/** The built-in OBS plugins, registered unless `builtins: false`. */
const BUILTIN_PLUGINS: readonly ObsSourcePlugin[] = [
  colorObs,
  imageObs,
  textObs,
  videoObs,
  audioObs,
  browserObs,
  frameObs,
];

/** Real timers and `Math.random`. */
export const SYSTEM_CLOCK: ObsClock = {
  schedule(delayMs, callback) {
    const timer = setTimeout(callback, delayMs);
    return () => {
      clearTimeout(timer);
    };
  },
  random: Math.random,
};

/** The running OBS machine. */
type ObsActor = Actor<typeof obsMachine>;

/**
 * Converges OBS to a stream's snapshots. It connects when the first snapshot is ready to apply,
 * reads the scenes and inputs in `vignette/<show>`, executes a dependency-ordered plan, and
 * re-reads until the plan is empty; `update` resolves then. It never touches anything outside
 * that namespace, refuses a stream for another show, and reports its websocket as
 * `status.connection`.
 */
export function obsTarget(options: ObsTargetOptions = {}): Target {
  const transport = options.transport ?? new ObsWebSocketTransport();
  const clock = options.clock ?? SYSTEM_CLOCK;
  const retry = options.retry ?? {};
  const machine = obsMachine.provide({
    actors: {
      connect: fromPromise(() => {
        const url = options.url ?? "ws://127.0.0.1:4455";
        return transport.connect({ url, password: options.password, rpcVersion: 1 });
      }),
      // A failed disconnect leaves nothing to clean up; the next connect replaces the socket.
      disconnect: fromPromise(() =>
        transport.disconnect().then(
          () => undefined,
          () => undefined,
        ),
      ),
      observe: fromPromise(({ input }) => bootstrapObsState(transport, input)),
      execute: fromPromise(async ({ input, signal }) => {
        await executeObsPlan(transport, input.plan, () => !signal.aborted);
        return input.epoch;
      }),
      events: fromCallback(({ sendBack }) => subscribeToObsEvents(transport, sendBack)),
      timer: fromCallback(({ input, sendBack }) =>
        clock.schedule(backoff(input, retry, clock.random()), () => {
          sendBack({ type: "timer" });
        }),
      ),
    },
  });
  const actor = createActor(machine, {
    input: {
      maximumNotReady: retry.maximumNotReadyAttempts ?? 5,
      program: options.program !== false,
    },
  }).start();
  const plugins = [
    ...(options.builtins === false ? [] : BUILTIN_PLUGINS),
    ...(options.sources ?? []),
  ];
  const reloads = reloadPagesWhenConverged(actor, transport);
  const watchDrawn: WatchDrawn = (sourceId, report) =>
    pollDrawn(sourceId, report, actor, transport, clock);
  const stopCoverNote = noteCoverWithoutCropToBounds(actor);
  const dir = options.dir ?? defaultObsDirectory();
  let reportAudio: ((audio: TargetAudio) => void) | undefined = undefined;
  let lastAudio = "";
  const target = createTarget<ObsHandle, ObsPluginContext>({
    kind: "obs",
    sources: plugins.map((plugin) => afterObservation(plugin, actor, watchDrawn)),
    assets: fileAssetStore(join(dir, "assets")),
    fetchAsset: options.assets?.fetch,
    connection(report) {
      let last: TargetConnection | undefined = undefined;
      const subscription = actor.subscribe((snapshot) => {
        // Report changes only: the kernel compares connections by identity.
        const next = connectionOf(snapshot);
        if (next === undefined || (next.phase === last?.phase && next.error === last.error)) return;
        last = next;
        report(next);
      });
      return () => {
        subscription.unsubscribe();
      };
    },
    audio(report) {
      reportAudio = report;
      return () => {
        reportAudio = undefined;
      };
    },
    context: (base) => ({
      ...base,
      frames: options.frames ?? base.frames,
      get inputKinds() {
        return new Set(actor.getSnapshot().context.observed?.inputKinds);
      },
      port: freePort,
      async sourceFile(sourceId, extension) {
        const { show } = actor.getSnapshot().context;
        if (show === undefined) throw new Error("The target has no show yet.");
        // The input name is unique per show and source; its digest is a safe file name.
        const name = createHash("sha256").update(managedSourceName(show, sourceId)).digest("hex");
        const sources = join(dir, "sources");
        await mkdir(sources, { recursive: true });
        return join(sources, `${name.slice(0, 32)}${extension}`);
      },
      async request(sourceId, requestType, data) {
        const { context } = actor.getSnapshot();
        const connected = actor.getSnapshot().matches({ connection: "connected" });
        if (!connected || context.show === undefined) throw new Error("OBS is not connected.");
        const inputName = managedSourceName(context.show, sourceId);
        return transport.call(requestType, { ...data, inputName });
      },
    }),
    update(snapshot, handles) {
      // Report what of the snapshot's audio OBS cannot apply, when that changes.
      const audio = obsAudioStatus(snapshot);
      const key = JSON.stringify(audio);
      if (key !== lastAudio) {
        lastAudio = key;
        reportAudio?.(audio);
      }
      return converge(actor, snapshot, handles);
    },
    async dispose() {
      reloads.stop();
      stopCoverNote();
      actor.stop();
      await transport.disconnect().catch(() => undefined);
    },
  });
  // Every setup, including the one a reconnecting stream replays, may follow a server outage.
  const tap = async function* (stream: AsyncIterable<StreamMessage>) {
    for await (const message of stream) {
      if (message.kind === "setup") reloads.request();
      yield message;
    }
  };
  return {
    get status() {
      return target.status;
    },
    follow: (stream) => target.follow(tap(stream)),
    apply(message) {
      if (message.kind === "setup") reloads.request();
      target.apply(message);
    },
    subscribe: (listener) => target.subscribe(listener),
    settled: (revision) => target.settled(revision),
    dispose: () => target.dispose(),
  };
}

/** Page reloads the OBS target asks for: `request` after a setup, `stop` on dispose. */
interface PageReloads {
  request(): void;
  stop(): void;
}

/**
 * Reloads browser pages OBS may be showing stale, once OBS has converged them live:
 *
 * - Frame pages, after OBS connects and after each stream setup. OBS loads a page when it starts,
 *   and a page it loaded while the show's server was down stays an error page: its URL never
 *   changes, so convergence alone never reloads it. Frame pages rebuild themselves from the
 *   stream, so a reload costs a blink, not state.
 * - Text pages, after OBS connects: changes pushed while OBS was unreachable never arrived, and
 *   the page file, which the plugin rewrote, has them.
 */
function reloadPagesWhenConverged(actor: ObsActor, transport: ObsTransport): PageReloads {
  // Each connect and each setup starts a generation; a page is reloaded once per generation of
  // its kind. Connecting also covers the target's start: OBS may have started before the server.
  let connects = 0;
  let setups = 0;
  const generations = new Map<string, () => string>([
    ["frame", () => `${String(connects)}.${String(setups)}`],
    ["text", () => String(connects)],
  ]);
  const reloaded = new Map<string, string>();
  let connected = false;
  let seen: ObsOutcome | undefined = undefined;
  const subscription = actor.subscribe((snapshot) => {
    const nowConnected = snapshot.matches({ connection: "connected" });
    if (nowConnected && !connected) connects += 1;
    connected = nowConnected;
    const { outcome, show } = snapshot.context;
    const fresh = outcome !== seen;
    seen = outcome;
    // Only a newly settled convergence, while connected, places pages worth reloading.
    if (!fresh || !connected || show === undefined || outcome?.error !== undefined) return;
    if (outcome !== undefined) reloadPages(outcome.desired, show);
  });
  /**
   * Presses refresh on each live page not yet reloaded in its kind's generation; failures are
   * moot, because the next generation tries again.
   */
  function reloadPages({ snapshot, handles }: ObsDesired, show: string): void {
    for (const source of snapshot.sources) {
      // Skips kinds without pages, sources not live yet, and pages reloaded in this generation.
      const generation = generations.get(source.kind)?.();
      if (generation === undefined || !handles.has(source.id)) continue;
      if (reloaded.get(source.id) === generation) continue;
      reloaded.set(source.id, generation);
      const inputName = managedSourceName(show, source.id);
      transport
        .call("PressInputPropertiesButton", { inputName, propertyName: "refreshnocache" })
        .catch(() => undefined);
    }
  }
  return {
    request() {
      setups += 1;
    },
    stop() {
      subscription.unsubscribe();
    },
  };
}

/**
 * Warns once, the first time an observed OBS takes no `cropToBounds` (obs-websocket before 5.5.0,
 * bundled with OBS Studio before 30.2) while the show has a whole-source `fit="cover"`. The
 * planner then draws such layers with a crop computed from the declared source size, as before
 * 3.1, which is wrong for a picture of another size; returns the unsubscribe.
 */
function noteCoverWithoutCropToBounds(actor: ObsActor): () => void {
  let noted = false;
  const subscription = actor.subscribe((snapshot) => {
    // Nothing to say until OBS is observed and a snapshot is desired; never twice; never for an
    // OBS that crops to bounds or a show without a whole-source cover.
    const { observed, desired } = snapshot.context;
    if (noted || observed === undefined || observed.cropToBounds === true) return;
    if (desired === undefined || !needsCropToBounds(desired.snapshot)) return;
    noted = true;
    console.warn(
      'vignette: this OBS is older than 30.2 (obs-websocket 5.5.0) and cannot crop a scene item to its bounds, so fit="cover" layers are cropped by each source\'s declared size, and a source whose real picture size differs from it is drawn wrongly. Update OBS to 30.2 or later.',
    );
  });
  return () => {
    subscription.unsubscribe();
  };
}

/**
 * Hands `snapshot` to the machine and resolves when convergence settles for it; rejects when its
 * plan fails, OBS invalidates the session, or the target is disposed. A snapshot for another
 * show is refused before the machine sees it.
 */
async function converge(
  actor: ObsActor,
  snapshot: Snapshot,
  handles: ReadonlyMap<string, ObsHandle>,
): Promise<void> {
  const { show } = actor.getSnapshot().context;
  if (show !== undefined && snapshot.id !== show) {
    throw new ObsPreflightError(
      `The stream is for show '${snapshot.id}', but this OBS target manages '${show}'; refusing to touch OBS.`,
    );
  }
  actor.send({ type: "apply", snapshot, handles });
  const { desired } = actor.getSnapshot().context;
  const { outcome } = await unlessTerminal(
    actor,
    (context) => context.outcome?.desired === desired,
  );
  if (outcome?.error !== undefined) throw outcome.error;
}

/** Resolves once `ready` holds; rejects if OBS invalidates the session or the target stops first. */
async function unlessTerminal(
  actor: ObsActor,
  ready: (context: ObsMachineContext) => boolean,
): Promise<ObsMachineContext> {
  const { context } = await waitFor(
    actor,
    (state) => ready(state.context) || state.matches({ connection: "terminal" }),
  );
  if (!ready(context)) throw context.error ?? new Error("OBS invalidated the session.");
  return context;
}

/** The `connection` region as the kernel's connection report; nothing before the first connect. */
function connectionOf(snapshot: SnapshotFrom<typeof obsMachine>): TargetConnection | undefined {
  const { error } = snapshot.context;
  if (snapshot.matches({ connection: "connecting" })) return { phase: "connecting" };
  if (snapshot.matches({ connection: "connected" })) return { phase: "open" };
  if (snapshot.matches({ connection: "retry-wait" })) return { phase: "retry-wait", error };
  if (snapshot.matches({ connection: "terminal" })) return { phase: "closed", error };
  return undefined;
}

/**
 * Runs a plugin's `create` once OBS has been observed, so `inputKinds` is known. A handle without
 * `update` is re-created when its props change, so a plugin that only maps props to an input
 * needs nothing else.
 */
function afterObservation(
  plugin: ObsSourcePlugin,
  actor: ObsActor,
  watchDrawn: WatchDrawn,
): TargetSourcePlugin<ObsHandle, ObsPluginContext> {
  return {
    ...plugin,
    async create(source, context) {
      await unlessTerminal(actor, (state) => state.observed !== undefined);
      const handle = await createSupported(plugin, source, context);
      const lasting = handle.update === undefined ? recreating(plugin, handle, context) : handle;
      return withReadiness(lasting, source.id, watchDrawn);
    },
  };
}

/** Reports whether OBS has drawn a source's input, until the returned function is called. */
type WatchDrawn = (sourceId: string, report: (ready: boolean) => void) => () => void;

/** How often an input not yet drawn is asked for its size. */
const DRAWN_POLL_MS = 50;
/** How often a drawn input is asked again, in case it stops drawing. */
const DRAWN_RECHECK_MS = 1000;

/**
 * The handle as the kernel watches it: its own `ready` when it has one; else `live` or `drawn`
 * by its `readiness`, or by its input when it names none. `inner` is asked each time, because a
 * re-created handle may answer differently.
 */
function withReadiness(inner: ObsHandle, sourceId: string, watchDrawn: WatchDrawn): ObsHandle {
  // What OBS last said about drawing the input, told at once to the next watcher (OBS can only
  // be asked asynchronously), so a source that has drawn does not read as loading meanwhile.
  // Forgotten when the input changes.
  let drawn: boolean | undefined = undefined;
  return {
    get input() {
      return inner.input;
    },
    get readiness() {
      return inner.readiness;
    },
    update: (source) => {
      drawn = undefined;
      return inner.update?.(source);
    },
    dispose: () => inner.dispose?.(),
    event: (event) => inner.event?.(event),
    ready(report) {
      // The plugin's own signal; else a `drawn` input polled, told the last answer first; else
      // ready at once.
      if (inner.ready !== undefined) return inner.ready(report);
      if ((inner.readiness ?? defaultReadiness(inner)) === "drawn") {
        if (drawn !== undefined) report(drawn);
        return watchDrawn(sourceId, (next) => {
          drawn = next;
          report(next);
        });
      }
      report(true);
      return () => undefined;
    },
  };
}

/**
 * An `ffmpeg_source` draws its first frame some time after it is created, so it is ready once
 * drawn. Every other input kind is ready as soon as it exists.
 */
function defaultReadiness({ input }: ObsHandle): "live" | "drawn" {
  return input.kind === "ffmpeg_source" ? "drawn" : "live";
}

/** The ID of a scene item, from `GetSceneItemId`. */
const SceneItemIdSchema = z.object({ sceneItemId: z.number() });
/** The ID of a scene item, from `GetSceneItemId`. */
type SceneItemId = z.output<typeof SceneItemIdSchema>;

/** The size OBS reports for a scene item's source, from `GetSceneItemTransform`. */
const DrawnSizeSchema = z.object({
  sceneItemTransform: z.object({ sourceWidth: z.number(), sourceHeight: z.number() }),
});
/** The size OBS reports for a scene item's source, from `GetSceneItemTransform`. */
type DrawnSize = z.output<typeof DrawnSizeSchema>;

/**
 * Polls whether OBS has drawn a source's input: the size of its item in the show's registry
 * scene, which is 0 until an asynchronous video input decodes its first frame. OBS sends no
 * event for it (neither `SceneItemTransformChanged` nor `MediaInputPlaybackStarted` fires), and
 * `GetMediaInputStatus` says `PLAYING` from the moment the input is created. The registry item
 * is disabled, which does not stop the input loading. A request that fails (OBS is
 * disconnected, or the input is not created yet) reads as not drawn, and is asked again.
 */
function pollDrawn(
  sourceId: string,
  report: (ready: boolean) => void,
  actor: ObsActor,
  transport: ObsTransport,
  clock: ObsClock,
): () => void {
  let stopped = false;
  let cancel: () => void = () => undefined;
  let sceneItemId: number | undefined = undefined;
  let last: boolean | undefined = undefined;
  async function drawn(): Promise<boolean> {
    // Not drawn while OBS is away; else the size of the input's registry item, found once.
    const state = actor.getSnapshot();
    const { show } = state.context;
    if (show === undefined || !state.matches({ connection: "connected" })) {
      // A restarted OBS numbers its registry items afresh, so the cached ID may name another.
      sceneItemId = undefined;
      return false;
    }
    const sceneName = registrySceneName(show);
    if (sceneItemId === undefined) {
      const sourceName = managedSourceName(show, sourceId);
      const found: SceneItemId = SceneItemIdSchema.parse(
        await transport.call("GetSceneItemId", { sceneName, sourceName }),
      );
      sceneItemId = found.sceneItemId;
    }
    const { sceneItemTransform: size }: DrawnSize = DrawnSizeSchema.parse(
      await transport.call("GetSceneItemTransform", { sceneName, sceneItemId }),
    );
    return size.sourceWidth > 0 && size.sourceHeight > 0;
  }
  async function poll(): Promise<void> {
    const ready = await drawn().catch(() => {
      // The item may be gone with a re-created input; look it up again.
      sceneItemId = undefined;
      return false;
    });
    if (stopped) return;
    if (ready !== last) report(ready);
    last = ready;
    cancel = clock.schedule(ready ? DRAWN_RECHECK_MS : DRAWN_POLL_MS, () => {
      void poll();
    });
  }
  void poll();
  return () => {
    stopped = true;
    cancel();
  };
}

/**
 * Creates a handle whose input kind OBS has. An input kind OBS lacks fails this source, not the
 * show: the planner skips a source without a handle, so the rest of the show still converges.
 */
async function createSupported(
  plugin: ObsSourcePlugin,
  source: Source,
  context: ObsPluginContext,
): Promise<ObsHandle> {
  const handle = await plugin.create(source, context);
  const { kind } = handle.input;
  if (context.inputKinds.has(kind)) return handle;
  await handle.dispose?.();
  throw new Error(`OBS has no input kind '${kind}' for source '${source.id}'.`);
}

/** A handle that answers `update` by creating its replacement and disposing itself. */
function recreating(
  plugin: ObsSourcePlugin,
  first: ObsHandle,
  context: ObsPluginContext,
): ObsHandle {
  let current = first;
  return {
    get input() {
      return current.input;
    },
    // Readiness is the current handle's, so `withReadiness` sees what the plugin declared.
    get readiness() {
      return current.readiness;
    },
    get ready() {
      if (current.ready === undefined) return undefined;
      return (report: (ready: boolean) => void) => current.ready?.(report) ?? (() => undefined);
    },
    async update(source: Source) {
      const previous = current;
      current = await createSupported(plugin, source, context);
      await previous.dispose?.();
    },
    async dispose() {
      await current.dispose?.();
    },
    async event(event) {
      await current.event?.(event);
    },
  };
}

/** Capped exponential backoff for `attempt`, randomised by the jitter ratio. */
export function backoff(attempt: number, retry: ObsRetryOptions, random: number): number {
  const initial = Math.max(1, retry.initialDelayMs ?? 250);
  const maximum = Math.max(initial, retry.maximumDelayMs ?? 10_000);
  const jitter = Math.min(1, Math.max(0, retry.jitterRatio ?? 0.2));
  const base = Math.min(maximum, initial * 2 ** attempt);
  return Math.max(0, Math.round(base * (1 + (random * 2 - 1) * jitter)));
}
