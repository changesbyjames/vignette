import {
  and,
  assign,
  enqueueActions,
  fromCallback,
  fromPromise,
  not,
  raise,
  setup,
  stateIn,
  stopChild,
  type EventObject,
} from "xstate";

import type { AssetEntry } from "../core/assets.js";
import type { Snapshot, Source } from "../core/snapshot.js";
import type { SetupMessage, ShowEvent, StreamMessage } from "../stream/messages.js";
import type { TargetHandle } from "./kernel.js";
import { NO_PENDING, presentPending, type PendingState, type SourceReadiness } from "./pending.js";
import type { SourceStatus, TargetAssetProgress, TargetAudio, TargetConnection } from "./status.js";

/** What the kernel knows about the target it runs, fixed at creation. */
export interface KernelInput {
  /** The target keeps an asset store, so setup runs the asset stage. */
  readonly assets: boolean;
  /**
   * The kinds the target has plugins for, when it checks them: a snapshot using any other kind
   * fails its revision before any handle is created or the medium renders. Without it, a source
   * of a kind with no plugin fails alone, as its `create` does.
   */
  readonly plugins?: ReadonlySet<string>;
}

/** A running `watchReady` actor: the handle it watches and its actor ID. */
export interface ReadyWatcher<Handle> {
  readonly handle: Handle;
  readonly actor: string;
}

/** One source's plugin handle, by source ID. */
export interface HandleEntry<Handle> {
  readonly status: SourceStatus;
  /** Why the source is `error`. */
  readonly error?: Error;
  /** The latest source for this ID. */
  readonly source: Source;
  readonly handle?: Handle;
  /** The source `handle` reflects; the next apply updates the handle when it differs. */
  readonly current?: Source;
}

/** Kernel context. Async work lives in actors; this is only what status and the next apply need. */
export interface KernelContext<Handle> {
  readonly input: KernelInput;
  readonly setup?: SetupMessage;
  /**
   * The latest snapshot of the stream the target can render, as the composer sent it. A later
   * one using a kind with no plugin is refused on arrival and never replaces it.
   */
  readonly raw?: Snapshot;
  /** What each `<Pending>` boundary of `raw` shows; see `presentPending`. */
  readonly boundaries: PendingState;
  /** The signature of the last presentation, which changes when a boundary shows something else. */
  readonly signature: string;
  /** The sources whose readiness decides a boundary. */
  readonly watched: ReadonlySet<string>;
  /** The readiness watchers running, by source ID. */
  readonly watching: ReadonlyMap<string, ReadyWatcher<Handle>>;
  /** What each watched handle last reported. */
  readonly ready: ReadonlyMap<string, boolean>;
  /** Watchers spawned so far, so each gets an ID of its own. */
  readonly spawned: number;
  /**
   * A presentation was held back until new watchers report, and must reach the medium once they
   * have, even if no boundary then shows anything else.
   */
  readonly owed: boolean;
  /** The snapshot last handed to the medium: `raw` with its boundaries resolved. */
  readonly snapshot?: Snapshot;
  /** The latest presented snapshot not yet applied; later ones replace it. */
  readonly pending?: Snapshot;
  readonly plan?: ApplyPlan<Handle>;
  readonly desired?: number;
  readonly settled?: number;
  /** The revision of the last failed apply, until an apply succeeds. */
  readonly failed?: number;
  readonly assets?: TargetAssetProgress;
  /**
   * The actor downloading the assets of a setup that changed only its assets while ready, until it
   * is done. Nothing new is applied meanwhile, so no source is created before its asset is stored.
   */
  readonly refreshing?: string;
  /** Asset refreshes started so far, so each actor gets an ID of its own. */
  readonly refreshes: number;
  /**
   * An asset refresh finished: the next apply that settles evicts what the setup no longer lists,
   * once the medium has stopped showing it.
   */
  readonly stale: boolean;
  readonly handles: ReadonlyMap<string, HandleEntry<Handle>>;
  readonly connection?: TargetConnection;
  readonly audio?: TargetAudio;
  /** The failure behind the `error` state, or the last failed apply while ready. */
  readonly error?: Error;
}

/** What the `apply` actor does: settle handles, then render the snapshot. */
export interface ApplyPlan<Handle> {
  readonly snapshot: Snapshot;
  /** Handles whose source ID is gone. */
  readonly disposals: readonly Handle[];
  /** Live handles whose source changed, in order. */
  readonly updates: readonly HandleUpdate<Handle>[];
  /** Every live handle by source ID; a handle whose update fails is left out. */
  readonly handles: ReadonlyMap<string, Handle>;
}

/** A source whose plugin failed, and its error. */
export interface SourceFailure {
  readonly id: string;
  readonly error: Error;
}

/** A live handle and the changed source it must take. */
export interface HandleUpdate<Handle> {
  readonly id: string;
  readonly handle: Handle;
  readonly source: Source;
}

/** The `apply` actor's result. It never rejects: a medium failure is `error`. */
export interface ApplyOutput {
  /** Sources whose handle failed to update, and why; the actor disposed those handles. */
  readonly failed: readonly SourceFailure[];
  readonly error?: Error;
}

/**
 * Input of the `watchReady` actor: the handle whose readiness it reports as `ready` events. Its
 * first report must be sent synchronously when it starts (`false` when the handle has nothing
 * to say yet), because the kernel holds presentations back until it arrives.
 */
export interface WatchInput<Handle> {
  readonly id: string;
  /** The actor's own ID, sent with each report. */
  readonly actor: string;
  readonly handle: Handle;
}

/** Input of the `createHandle` actor. */
export interface CreateInput {
  readonly source: Source;
  readonly setup: SetupMessage;
}

/** A setup message arrived. */
export interface SetupEvent {
  readonly type: "setup";
  readonly setup: SetupMessage;
}
/** An update message arrived. */
export interface UpdateEvent {
  readonly type: "update";
  readonly snapshot: Snapshot;
}
/** An event message arrived. */
export interface ShowEventEvent {
  readonly type: "event";
  readonly event: ShowEvent;
}
/** `follow(stream)`: spawn a reader of `stream` named `id`. */
export interface FollowEvent {
  readonly type: "follow";
  readonly id: string;
  readonly stream: AsyncIterable<StreamMessage>;
}
/** `follow`'s stop function. */
export interface UnfollowEvent {
  readonly type: "unfollow";
  readonly id: string;
}
/** A followed stream threw. */
export interface StreamFailedEvent {
  readonly type: "streamFailed";
  readonly error: Error;
}
/** One asset of the asset stage finished. */
export interface AssetProgressEvent {
  readonly type: "assetProgress";
  readonly name: string;
  readonly error?: Error;
}
/** The asset stage finished; `error` when any asset failed. */
export interface AssetsDoneEvent {
  readonly type: "assetsDone";
  readonly error?: Error;
}
/** A plugin's `create` resolved with `handle` for `source`. */
export interface HandleCreatedEvent<Handle> {
  readonly type: "handleCreated";
  readonly id: string;
  readonly handle: Handle;
  readonly source: Source;
}
/** A plugin's `create` rejected. */
export interface HandleFailedEvent {
  readonly type: "handleFailed";
  readonly id: string;
  /** The kind whose plugin rejected; a source that changed kind since has another creator. */
  readonly kind: string;
  readonly error: Error;
}
/** The medium reported its connection. */
export interface ConnectionEvent {
  readonly type: "connection";
  readonly connection: TargetConnection;
}
/** The medium reported its audio. */
export interface AudioEvent {
  readonly type: "audio";
  readonly audio: TargetAudio;
}
/** A watched handle reported whether its medium has drawn its source. */
export interface ReadyEvent {
  readonly type: "ready";
  readonly id: string;
  /** The watcher that reported, so a report from a replaced one is ignored. */
  readonly actor: string;
  readonly ready: boolean;
}
/**
 * Raised by the machine itself: resolve the boundaries of `raw` again. `force` queues the result
 * for the medium even when no boundary shows anything else.
 */
export interface PresentEvent {
  readonly type: "present";
  readonly force: boolean;
}
/** `dispose()` was called. */
export interface DisposeEvent {
  readonly type: "dispose";
}

/** Everything the kernel reacts to. */
export type KernelEvent<Handle> =
  | SetupEvent
  | UpdateEvent
  | ShowEventEvent
  | FollowEvent
  | UnfollowEvent
  | StreamFailedEvent
  | AssetProgressEvent
  | AssetsDoneEvent
  | HandleCreatedEvent<Handle>
  | HandleFailedEvent
  | ConnectionEvent
  | AudioEvent
  | ReadyEvent
  | PresentEvent
  | DisposeEvent;

/** Params of the `route` action. */
export interface RouteParams<Handle> {
  readonly event: ShowEvent;
  readonly handles: ReadonlyMap<string, Handle>;
}

/**
 * The target kernel (plan §6.2). `createTarget` provides the I/O: `ensureAssets` (sends `assetProgress`/`assetsDone`), `createHandle` (sends `handleCreated`/
 * `handleFailed`; disposes a handle that resolves after it was stopped), `apply`, `connection`
 * `watchReady` (sends `ready` as a handle reports it)
 * and the fire-and-forget `disposeHandles`, `evictAssets` and `route` actions. Every snapshot is
 * resolved by `presentPending` before it is diffed, so a held source keeps its handle. Superseded work is
 * cancelled by stopping its actor: leaving a state stops its asset stage or apply, and removing a
 * source stops its `create`, so no result needs a generation or token.
 */
export function createKernelMachine<Handle extends TargetHandle>() {
  return setup({
    types: {
      // SAFETY: XState reads these three only as type carriers.
      context: {} as KernelContext<Handle>,
      // SAFETY: as above.
      events: {} as KernelEvent<Handle>,
      // SAFETY: as above.
      input: {} as KernelInput,
    },
    actors: {
      ensureAssets: fromCallback<EventObject, SetupMessage>(missing),
      createHandle: fromCallback<EventObject, CreateInput>(missing),
      apply: fromPromise<ApplyOutput, ApplyPlan<Handle>>(missing),
      watchReady: fromCallback<EventObject, WatchInput<Handle>>(missing),
      connection: fromCallback<EventObject>(() => undefined),
      audio: fromCallback<EventObject>(() => undefined),
      follow: followStream,
    },
    guards: {
      sameSetup: ({ context, event }) =>
        event.type === "setup" && sameSetup(context.setup, event.setup),
      sameStream: ({ context, event }) =>
        event.type === "setup" && sameStream(context.setup, event.setup),
    },
    actions: {
      disposeHandles: (_args, _handles: readonly Handle[]) => missing(),
      evictAssets: (_args, _keep: readonly AssetEntry[]) => missing(),
      route: (_args, _params: RouteParams<Handle>) => missing(),
    },
  }).createMachine({
    id: "kernel",
    context: ({ input }) => ({
      input,
      handles: new Map(),
      boundaries: NO_PENDING,
      signature: "",
      watched: new Set(),
      watching: new Map(),
      ready: new Map(),
      spawned: 0,
      owed: false,
      refreshes: 0,
      stale: false,
    }),
    invoke: [{ src: "connection" }, { src: "audio" }],
    initial: "idle",
    on: {
      setup: [
        {
          // A reconnect replays the setup already applied: keep the handles, and let the
          // replayed update converge. Revisions restart, because a restarted composer counts
          // from 1 again. A target that has not got past its asset stage retries.
          guard: and([stateIn("#kernel.ready"), "sameSetup"]),
          actions: assign({ desired: undefined, settled: undefined, failed: undefined }),
        },
        {
          // The same stream with other assets, such as an image a show was given: keep every
          // handle, download what is new beside them, and apply nothing until it is stored.
          guard: and([stateIn("#kernel.ready"), "sameStream"]),
          actions: enqueueActions(({ context, event, enqueue }) => {
            if (context.refreshing !== undefined) enqueue.stopChild(context.refreshing);
            const total = context.input.assets ? event.setup.assets.entries.length : 0;
            if (total === 0) {
              enqueue.assign({ setup: event.setup, refreshing: undefined, stale: true });
              return;
            }
            const id = `assets:${String(context.refreshes)}`;
            enqueue.spawnChild("ensureAssets", { id, input: event.setup });
            enqueue.assign({
              setup: event.setup,
              refreshing: id,
              refreshes: context.refreshes + 1,
              assets: { done: 0, total, failed: [] },
            });
          }),
        },
        {
          // A new stream: drop everything from the old one and start over.
          target: ".starting",
          reenter: true,
          actions: enqueueActions(({ context, event, enqueue }) => {
            // Stop everything running for the old stream, dispose its handles, and reset.
            for (const [id, entry] of context.handles) {
              if (entry.status === "preparing") enqueue.stopChild(creatorId(id, entry.source.kind));
            }
            for (const watcher of context.watching.values()) enqueue.stopChild(watcher.actor);
            if (context.refreshing !== undefined) enqueue.stopChild(context.refreshing);
            enqueue({ type: "disposeHandles", params: liveHandles(context.handles) });
            enqueue({ type: "evictAssets", params: event.setup.assets.entries });
            enqueue.assign({
              setup: event.setup,
              handles: new Map(),
              raw: undefined,
              boundaries: NO_PENDING,
              signature: "",
              watched: new Set(),
              watching: new Map(),
              ready: new Map(),
              owed: false,
              snapshot: undefined,
              pending: undefined,
              plan: undefined,
              assets: undefined,
              refreshing: undefined,
              stale: false,
              desired: undefined,
              settled: undefined,
              failed: undefined,
              error: undefined,
            });
          }),
        },
      ],
      update: [
        {
          // A revision using a kind the target cannot render fails on arrival, before anything
          // is touched. `raw` stays the last renderable revision, so the medium keeps showing it
          // and a handle that arrives later is still drawn into it. A target that has failed
          // keeps the failure that stopped it.
          guard: and([
            not(stateIn("#kernel.error")),
            ({ context, event }) => unrenderable(context.input, event.snapshot) !== undefined,
          ]),
          actions: assign(({ context, event }) => ({
            desired: event.snapshot.revision,
            error: unrenderable(context.input, event.snapshot),
            failed: event.snapshot.revision,
          })),
        },
        {
          actions: [
            assign({
              raw: ({ event }) => event.snapshot,
              desired: ({ event }) => event.snapshot.revision,
            }),
            raise({ type: "present", force: true }),
          ],
        },
      ],
      ready: {
        actions: [
          assign({
            ready: ({ context, event }) =>
              context.watching.get(event.id)?.actor === event.actor
                ? new Map(context.ready).set(event.id, event.ready)
                : context.ready,
          }),
          raise({ type: "present", force: false }),
        ],
      },
      present: {
        actions: enqueueActions(({ context, event, enqueue }) => {
          // Resolve the boundaries and watch the readiness they wait on.
          const { raw } = context;
          if (raw === undefined) return;
          const result = presentPending(context.boundaries, raw, (id) => readinessOf(context, id));
          const watchers = diffWatchers(context, result.watched);
          for (const actor of watchers.stop) enqueue.stopChild(actor);
          for (const [id, { handle, actor }] of watchers.start) {
            enqueue.spawnChild("watchReady", { id: actor, input: { id, actor, handle } });
          }
          const { watching, ready, spawned } = watchers;
          const changed = event.force || context.owed || result.signature !== context.signature;
          if ([...watching.keys()].some((id) => !ready.has(id))) {
            // A new watcher has not reported yet, and its source may well have drawn already:
            // presenting it as loading would flash the fallback. Its first report is already
            // queued (`WatchInput`), and presents again; until then nothing new is queued.
            enqueue.assign({
              watching,
              ready,
              spawned,
              owed: changed,
              pending: changed ? undefined : context.pending,
            });
            return;
          }
          enqueue.assign({
            boundaries: result.state,
            signature: result.signature,
            watched: result.watched,
            watching,
            ready,
            spawned,
            owed: false,
            pending: changed ? result.snapshot : context.pending,
          });
        }),
      },
      event: {
        actions: {
          type: "route",
          params: ({ context, event }) => ({
            event: event.event,
            handles: new Map(liveEntries(context.handles)),
          }),
        },
      },
      follow: {
        actions: enqueueActions(({ event, enqueue }) => {
          enqueue.spawnChild("follow", { id: event.id, input: event.stream });
        }),
      },
      unfollow: { actions: stopChild(({ event }) => event.id) },
      streamFailed: { target: ".error", actions: assign({ error: ({ event }) => event.error }) },
      handleCreated: {
        // Only the creator of the source's current kind is live; see `diffHandles`.
        guard: ({ context, event }) =>
          context.handles.get(event.id)?.source.kind === event.source.kind,
        actions: [
          stopChild(({ event }) => creatorId(event.id, event.source.kind)),
          assign(({ context, event }) => ({
            handles: withEntry(context.handles, event.id, (entry) => ({
              status: "live",
              source: entry.source,
              handle: event.handle,
              current: event.source,
            })),
          })),
          // Re-render so the medium swaps the placeholder for the handle.
          raise({ type: "present", force: true }),
        ],
      },
      handleFailed: {
        guard: ({ context, event }) => context.handles.get(event.id)?.source.kind === event.kind,
        actions: [
          stopChild(({ event }) => creatorId(event.id, event.kind)),
          assign({ handles: ({ context, event }) => failSources(context.handles, [event]) }),
          raise({ type: "present", force: false }),
        ],
      },
      connection: { actions: assign({ connection: ({ event }) => event.connection }) },
      audio: { actions: assign({ audio: ({ event }) => event.audio }) },
      dispose: ".disposed",
    },
    states: {
      idle: {},
      // Transient: the asset stage, if the setup names assets this target keeps.
      starting: {
        always: [
          { guard: ({ context }) => assetCount(context) === 0, target: "ready" },
          { target: "downloading-assets" },
        ],
      },
      "downloading-assets": {
        entry: assign({
          assets: ({ context }) => ({ done: 0, total: assetCount(context), failed: [] }),
        }),
        invoke: { src: "ensureAssets", input: ({ context }) => context.setup ?? missing() },
        on: {
          assetProgress: { actions: assign({ assets: progressed }) },
          assetsDone: [
            {
              guard: ({ event }) => event.error !== undefined,
              target: "error",
              actions: assign({ error: ({ event }) => event.error }),
            },
            { target: "ready" },
          ],
        },
      },
      ready: {
        initial: "idle",
        on: {
          // An asset refresh (see `setup`): its progress, then applying again. A refresh that
          // failed is reported and applied anyway, so only the sources naming what is missing
          // fail, and the rest of the show goes on.
          assetProgress: { actions: assign({ assets: progressed }) },
          assetsDone: {
            guard: ({ context }) => context.refreshing !== undefined,
            actions: assign(({ event }) =>
              event.error === undefined
                ? { refreshing: undefined, stale: true }
                : { refreshing: undefined, stale: true, error: event.error },
            ),
          },
        },
        states: {
          // Apply whenever something is pending: an update, or a handle that just arrived.
          idle: {
            always: [
              {
                guard: ({ context }) =>
                  context.pending !== undefined && context.refreshing === undefined,
                target: "applying",
                actions: enqueueActions(({ context, enqueue }) => {
                  // Diff handles against the pending snapshot: spawn creates, stop abandoned
                  // ones, and hand the rest to `apply` as its plan.
                  const snapshot = context.pending;
                  if (snapshot === undefined || context.setup === undefined) return;
                  const diff = diffHandles(context.handles, snapshot.sources);
                  for (const source of diff.create) {
                    enqueue.spawnChild("createHandle", {
                      id: creatorId(source.id, source.kind),
                      input: { source, setup: context.setup },
                    });
                  }
                  for (const id of diff.abandon) enqueue.stopChild(id);
                  enqueue.assign({
                    handles: diff.handles,
                    snapshot,
                    pending: undefined,
                    plan: {
                      snapshot,
                      disposals: diff.disposals,
                      updates: diff.updates,
                      handles: new Map(liveEntries(diff.handles)),
                    },
                  });
                }),
              },
            ],
          },
          applying: {
            invoke: {
              src: "apply",
              input: ({ context }) => context.plan ?? missing(),
              onDone: {
                target: "idle",
                actions: [
                  // A handle that failed to update is no longer waited for.
                  raise({ type: "present", force: false }),
                  assign(({ context, event }) => {
                    // Failed handle updates become source errors; the revision settles or fails.
                    const revision = context.plan?.snapshot.revision ?? 0;
                    const { error, failed } = event.output;
                    const handles = failSources(context.handles, failed);
                    if (error !== undefined) {
                      return { handles, plan: undefined, error, failed: revision };
                    }
                    const settled = Math.max(context.settled ?? revision, revision);
                    // Rendering a revision older than one refused for a missing plugin (a handle
                    // arrived after the refusal) leaves that failure standing.
                    return revision < (context.failed ?? 0)
                      ? { handles, plan: undefined, settled }
                      : { handles, plan: undefined, settled, error: undefined, failed: undefined };
                  }),
                  enqueueActions(({ context, enqueue }) => {
                    // What an asset refresh left behind, now the medium shows this revision.
                    if (!context.stale || context.setup === undefined) return;
                    enqueue({ type: "evictAssets", params: context.setup.assets.entries });
                    enqueue.assign({ stale: false });
                  }),
                ],
              },
            },
          },
        },
      },
      error: {},
      disposed: { type: "final" },
    },
  });
}

/** Reads a stream until it ends or the actor is stopped, sending each message to the kernel. */
const followStream = fromCallback<EventObject, AsyncIterable<StreamMessage>>(
  ({ input, sendBack }) => {
    const iterator = input[Symbol.asyncIterator]();
    let stopped = false;
    void (async () => {
      try {
        for (let next = await iterator.next(); !stopped && next.done !== true;) {
          sendBack(messageEvent(next.value));
          next = await iterator.next();
        }
      } catch (cause) {
        sendBack({ type: "streamFailed", error: asError(cause) });
      }
    })();
    return () => {
      stopped = true;
      iterator.return?.().catch(() => undefined);
    };
  },
);

export function messageEvent(message: StreamMessage): SetupEvent | UpdateEvent | ShowEventEvent {
  switch (message.kind) {
    case "setup":
      return { type: "setup", setup: message };
    case "update":
      return { type: "update", snapshot: message.snapshot };
    case "event":
      return { type: "event", event: message.event };
  }
}

/** The result of comparing the handle map with a snapshot's sources. */
interface HandleDiff<Handle> {
  readonly handles: ReadonlyMap<string, HandleEntry<Handle>>;
  /** Sources to create: new IDs, and failed IDs whose source changed. */
  readonly create: readonly Source[];
  /**
   * Creators to stop: of IDs the snapshot no longer has, and of IDs whose kind changed, while
   * their `create` is pending.
   */
  readonly abandon: readonly string[];
  readonly disposals: readonly Handle[];
  readonly updates: readonly HandleUpdate<Handle>[];
}

/**
 * Diffs handles by source ID and kind. A handle belongs to one kind's plugin, so a source whose
 * kind changed is a new source under an old ID: its old handle is disposed (or its create
 * abandoned) and it is created by its new kind's plugin, never updated by the old one. Otherwise a
 * new ID, or a failed one whose source changed, is created; a live handle whose source changed is
 * updated; an ID that is gone is disposed or its create abandoned.
 */
function diffHandles<Handle>(
  previous: ReadonlyMap<string, HandleEntry<Handle>>,
  sources: readonly Source[],
): HandleDiff<Handle> {
  const handles = new Map<string, HandleEntry<Handle>>();
  const create: Source[] = [];
  const updates: HandleUpdate<Handle>[] = [];
  const replaced = new Map<string, HandleEntry<Handle>>();
  for (const source of sources) {
    // Replace, create, update, or carry the entry over with its latest source.
    const entry = previous.get(source.id);
    if (entry !== undefined && entry.source.kind !== source.kind) {
      replaced.set(source.id, entry);
      create.push(source);
      handles.set(source.id, { status: "preparing", source });
    } else if (
      entry === undefined ||
      (entry.status === "error" && !sameSource(entry.source, source))
    ) {
      create.push(source);
      handles.set(source.id, { status: "preparing", source });
    } else if (entry.handle !== undefined && !sameSource(entry.current ?? source, source)) {
      updates.push({ id: source.id, handle: entry.handle, source });
      handles.set(source.id, { ...entry, source, current: source });
    } else {
      handles.set(source.id, { ...entry, source });
    }
  }
  const gone = [...previous].filter(([id]) => !handles.has(id));
  const retired = [...gone, ...replaced];
  return {
    handles,
    create,
    updates,
    abandon: retired.flatMap(([id, entry]) =>
      entry.status === "preparing" ? [creatorId(id, entry.source.kind)] : [],
    ),
    disposals: liveHandles(new Map(retired)),
  };
}

/** Sources are plain JSON with schema-ordered keys, so serialised equality is structural. */
function sameSource(left: Source, right: Source): boolean {
  return (
    left === right ||
    (left.kind === right.kind &&
      JSON.stringify(left.props) === JSON.stringify(right.props) &&
      left.size.width === right.size.width &&
      left.size.height === right.size.height)
  );
}

/** Replaces the entry of a source still in the map; a removed ID is left alone. */
function withEntry<Handle>(
  handles: ReadonlyMap<string, HandleEntry<Handle>>,
  id: string,
  next: (entry: HandleEntry<Handle>) => HandleEntry<Handle>,
): ReadonlyMap<string, HandleEntry<Handle>> {
  const entry = handles.get(id);
  if (entry === undefined) return handles;
  return new Map(handles).set(id, next(entry));
}

/**
 * Whether two setups describe the same stream: show, canvas, assets and serve locations.
 * Setups are plain decoded data, so their JSON forms compare field by field.
 */
function sameSetup(current: SetupMessage | undefined, next: SetupMessage): boolean {
  return current !== undefined && JSON.stringify(current) === JSON.stringify(next);
}

/**
 * Whether a setup is the same stream as the current one with other assets: the same show, canvas
 * and serve locations, so every handle still stands.
 */
function sameStream(current: SetupMessage | undefined, next: SetupMessage): boolean {
  if (current === undefined) return false;
  const { assets: _current, ...left } = current;
  const { assets: _next, ...right } = next;
  return JSON.stringify(left) === JSON.stringify(right);
}

/** What `progressed` reads: the kernel's context and one asset's progress. */
interface ProgressArgs<Handle> {
  readonly context: KernelContext<Handle>;
  readonly event: AssetProgressEvent;
}

/** The asset progress with one more asset done or failed. */
function progressed<Handle>({
  context: { assets = { done: 0, total: 0, failed: [] } },
  event,
}: ProgressArgs<Handle>): TargetAssetProgress {
  return event.error === undefined
    ? { ...assets, done: assets.done + 1 }
    : { ...assets, failed: [...assets.failed, event.name] };
}

/** Marks sources `error` with their errors, dropping their handles. */
function failSources<Handle>(
  handles: ReadonlyMap<string, HandleEntry<Handle>>,
  failures: readonly SourceFailure[],
): ReadonlyMap<string, HandleEntry<Handle>> {
  return failures.reduce(
    (next, { id, error }) =>
      withEntry(next, id, ({ source }) => ({ status: "error", error, source })),
    handles,
  );
}

/** `[id, handle]` for every live source. */
export function liveEntries<Handle>(
  handles: ReadonlyMap<string, HandleEntry<Handle>>,
): [string, Handle][] {
  return [...handles].flatMap(([id, entry]) =>
    entry.status === "live" && entry.handle !== undefined ? [[id, entry.handle]] : [],
  );
}

function liveHandles<Handle>(handles: ReadonlyMap<string, HandleEntry<Handle>>): Handle[] {
  return liveEntries(handles).map(([, handle]) => handle);
}

/** Which readiness watchers keep running, start and stop for a new set of watched sources. */
interface WatcherDiff<Handle> {
  readonly watching: ReadonlyMap<string, ReadyWatcher<Handle>>;
  /** What the watchers that keep running last reported. */
  readonly ready: ReadonlyMap<string, boolean>;
  readonly start: readonly [string, ReadyWatcher<Handle>][];
  /** Actor IDs of the watchers to stop. */
  readonly stop: readonly string[];
  readonly spawned: number;
}

/**
 * Diffs the running watchers against the sources boundaries wait on. Only a live handle that
 * reports readiness is watched (any other is ready when live); a source whose handle was replaced
 * gets a new watcher, and starts over as not ready.
 */
function diffWatchers<Handle extends TargetHandle>(
  context: KernelContext<Handle>,
  watched: ReadonlySet<string>,
): WatcherDiff<Handle> {
  let spawned = context.spawned;
  const watching = new Map<string, ReadyWatcher<Handle>>();
  const ready = new Map<string, boolean>();
  const start: [string, ReadyWatcher<Handle>][] = [];
  for (const id of watched) {
    // Keep the watcher of an unchanged handle, with its report; start one for a new handle.
    const handle = context.handles.get(id)?.handle;
    if (handle?.ready === undefined) continue;
    const running = context.watching.get(id);
    const watcher =
      running?.handle === handle ? running : { handle, actor: `ready:${String(spawned++)}` };
    watching.set(id, watcher);
    const reported = context.ready.get(id);
    if (watcher !== running) start.push([id, watcher]);
    else if (reported !== undefined) ready.set(id, reported);
  }
  const stop = [...context.watching]
    .filter(([id, watcher]) => watching.get(id) !== watcher)
    .map(([, watcher]) => watcher.actor);
  return { watching, ready, start, stop, spawned };
}

/**
 * Whether the medium has drawn a source: a live handle that reports readiness is ready once it
 * says so, and any other live handle at once.
 */
export function readinessOf<Handle extends TargetHandle>(
  context: KernelContext<Handle>,
  id: string,
): SourceReadiness {
  const entry = context.handles.get(id);
  if (entry === undefined || entry.status === "preparing") return "loading";
  if (entry.status === "error" || entry.handle === undefined) return "failed";
  if (entry.handle.ready === undefined) return "ready";
  return context.ready.get(id) === true ? "ready" : "loading";
}

/** Why a snapshot cannot be rendered: kinds it uses that no plugin renders. */
function unrenderable(input: KernelInput, snapshot: Snapshot): Error | undefined {
  if (input.plugins === undefined) return undefined;
  const absent = [...new Set(snapshot.sources.map((source) => source.kind))]
    .filter((kind) => input.plugins?.has(kind) !== true)
    .sort();
  if (absent.length === 0) return undefined;
  return new Error(absent.map((kind) => `missing source plugin for kind "${kind}"`).join("; "));
}

function assetCount<Handle>(context: KernelContext<Handle>): number {
  return context.input.assets ? (context.setup?.assets.entries.length ?? 0) : 0;
}

/** The `createHandle` actor of a source ID for one kind; a kind change gets its own creator. */
function creatorId(sourceId: string, kind: string): string {
  return `create:${kind}:${sourceId}`;
}

/** Placeholder for the I/O `createTarget` provides, and for state that is always present. */
function missing(): never {
  throw new Error("The kernel machine ran without its setup, plan or I/O.");
}

export function asError(cause: unknown, message = "The target failed."): Error {
  return cause instanceof Error ? cause : new Error(message, { cause });
}
