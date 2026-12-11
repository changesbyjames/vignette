import {
  Suspense,
  createContext,
  useContext,
  useLayoutEffect,
  useMemo,
  useState,
  useSyncExternalStore,
  type CSSProperties,
  type ReactNode,
} from "react";

import type { Canvas, Snapshot } from "../core/snapshot.js";
import type { StreamMessage } from "../stream/messages.js";
import type { TargetStatus } from "../target/status.js";
import { StreamContext, useStreamContext, type StreamContextValue } from "./context.js";
import { Stage } from "./stage.js";
import { Stream, type StreamProps } from "./stream.js";

/** One stream of a {@link Stack}, keyed by its `id`. */
export interface StackStream {
  /** Keys the stream: the same ID keeps its connection while the stack's order changes. */
  readonly id: string;
  /** The stream's URL, as `<Stream url>` takes it. */
  readonly url?: string;
  /** Any other wire, as `<Stream source>` takes it; takes precedence over `url`. */
  readonly source?: AsyncIterable<StreamMessage>;
  /**
   * The plugins for the source kinds of this stream beyond the built-ins, in place of the stack's
   * `sources`: a stream from elsewhere may be given fewer than the stack's own.
   */
  readonly sources?: StreamProps["sources"];
}

/** Props of {@link Stack}: `<Stream>`'s, for every stream in it, and the streams. */
export interface StackProps extends Omit<StreamProps, "url" | "source" | "children"> {
  /** The streams, bottom first. */
  readonly streams: readonly StackStream[];
  readonly children?: ReactNode;
}

/** One stream of a stack, as {@link useStack} reports it. */
export interface StackLayerState {
  readonly id: string;
  /** Its latest snapshot, before the first undefined. */
  readonly snapshot?: Snapshot;
  /** Its target status, as `useStreamStatus()` reads it inside the stream. */
  readonly status: TargetStatus;
}

/** A registered stream: its ID and what its `<Stream>` gives its descendants. */
interface Registered {
  readonly id: string;
  readonly value: StreamContextValue;
}

/** The streams of one `<Stack>`, in its order, as an external store. */
interface StackStore {
  readonly register: (id: string, value: StreamContextValue) => () => void;
  readonly setOrder: (order: readonly string[]) => void;
  readonly subscribe: (listener: () => void) => () => void;
  /**
   * The registered streams, bottom first: a new array when one is registered (again, as its
   * `<Stream>`'s context changes with its snapshot) or leaves, or the order changes. Not for a
   * change of status alone.
   */
  readonly read: () => readonly Registered[];
  /** Each registered stream's state, bottom first; a new array whenever any of them changes. */
  readonly layers: () => readonly StackLayerState[];
}

/** A registered stream's context, and how to stop watching it. */
interface Registration {
  readonly value: StreamContextValue;
  readonly stop: () => void;
}

function createStackStore(): StackStore {
  const registered = new Map<string, Registration>();
  const listeners = new Set<() => void>();
  let order: readonly string[] = [];
  let entries: readonly Registered[] = [];
  let states: readonly StackLayerState[] = [];

  function notify(): void {
    for (const listener of [...listeners]) listener();
  }

  /** Each registered stream's state now, bottom first. */
  function statesOf(from: readonly Registered[]): readonly StackLayerState[] {
    return from.map(({ id, value }) => ({
      id,
      snapshot: value.client.state.snapshot,
      status: value.client.state.status,
    }));
  }

  /** The registrations or the order changed: new entries, and the states with them. */
  function rebuild(): void {
    entries = order.flatMap((id) => {
      const entry = registered.get(id);
      return entry === undefined ? [] : [{ id, value: entry.value }];
    });
    states = statesOf(entries);
    notify();
  }

  /**
   * A stream's state changed: new states, but the same entries, so `<StackStage>` is not rendered
   * again for it. Its stages report readiness and media to their streams as they render, which
   * change those streams' status: were the stack's stages rendered again for every such change,
   * each would feed the next.
   */
  function refresh(): void {
    const next = statesOf(entries);
    const same =
      next.length === states.length &&
      next.every((state, index) => {
        const previous = states[index];
        return (
          previous !== undefined &&
          state.id === previous.id &&
          state.snapshot === previous.snapshot &&
          state.status === previous.status
        );
      });
    if (same) return;
    states = next;
    notify();
  }

  return {
    register: (id, value) => {
      registered.get(id)?.stop();
      const stop = value.client.subscribe(refresh);
      registered.set(id, { value, stop });
      rebuild();
      return () => {
        if (registered.get(id)?.value !== value) return;
        stop();
        registered.delete(id);
        rebuild();
      };
    },
    setOrder: (next) => {
      if (next.length === order.length && next.every((id, index) => order[index] === id)) return;
      order = next;
      rebuild();
    },
    subscribe: (listener) => {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    read: () => entries,
    layers: () => states,
  };
}

const StackContext = createContext<StackStore | undefined>(undefined);

function useStackStore(): StackStore {
  const store = useContext(StackContext);
  if (store === undefined) {
    throw new Error("<StackStage>, <StackLayer> and useStack() must be rendered inside <Stack>.");
  }
  return store;
}

/**
 * Several streams shown over each other, bottom first, as an `obsStack` puts them in one OBS.
 * Each is a `<Stream>` of its own, with its own connection, sources and sound: its show's mix is
 * its own bus, as in OBS, where a show's mix is applied to its own inputs. A source two streams
 * place plays twice. Render `<StackStage>` for the picture, `<StackLayer id>` around anything that
 * reads one stream with the `<Stream>` hooks, and `useStack()` for every stream's state.
 *
 * ```tsx
 * <Stack streams={[{ id: "grid", url: gridUrl }, { id: "overlay", url: overlayUrl }]}>
 *   <StackStage className="w-full" />
 * </Stack>
 * ```
 */
export function Stack({ streams, children, ...props }: StackProps): ReactNode {
  const [store] = useState(createStackStore);
  const order = useMemo(() => streams.map((stream) => stream.id), [streams]);
  useLayoutEffect(() => {
    store.setOrder(order);
  }, [store, order]);
  return (
    <StackContext value={store}>
      {streams.map((stream) => (
        <Stream
          key={stream.id}
          {...props}
          url={stream.url}
          source={stream.source}
          sources={stream.sources ?? props.sources}
        >
          <Register id={stream.id} />
        </Stream>
      ))}
      {children}
    </StackContext>
  );
}

/** Props of {@link Register}. */
interface RegisterProps {
  readonly id: string;
}

/** Hands the stack what its `<Stream>` gives its descendants, while mounted. */
function Register({ id }: RegisterProps): ReactNode {
  const store = useStackStore();
  const value = useStreamContext();
  useLayoutEffect(() => store.register(id, value), [store, id, value]);
  return null;
}

/** Props of {@link StackStage}. */
export interface StackStageProps {
  readonly className?: string;
  /** Merged over the stage's defaults: relative positioning and the bottom stream's aspect ratio. */
  readonly style?: CSSProperties;
}

/**
 * Every stream's `<Stage>` in one box, bottom first, each showing its active scene and scaled to
 * fit the box, which takes the bottom stream's aspect ratio. Streams should share a canvas: one
 * of another shape is fitted inside the box. Only the bottom stream takes pointer events; the
 * streams over it are looked through. A stream's stage shows nothing while its setup and assets
 * load, each in its own Suspense boundary, so the rest of the stack shows meanwhile.
 */
export function StackStage({ className, style }: StackStageProps): ReactNode {
  const store = useStackStore();
  const registered = useSyncExternalStore(store.subscribe, store.read, store.read);
  const canvas = canvasOf(registered[0]?.value);
  const aspectRatio =
    canvas === undefined ? undefined : `${String(canvas.width)} / ${String(canvas.height)}`;
  return (
    <div
      className={className}
      data-vignette-stack=""
      style={{ position: "relative", overflow: "hidden", aspectRatio, ...style }}
    >
      {registered.map(({ id, value }, index) => (
        // Each stage suspends on its own while its stream's setup and assets load. Suspending
        // outside the stack would hide the streams too, and each stream hidden or shown again
        // changes the stack, which would render the stage, and suspend it, again.
        <Suspense key={id} fallback={null}>
          <StreamContext value={value}>
            <Stage style={layerStyle(index)} />
          </StreamContext>
        </Suspense>
      ))}
    </div>
  );
}

/** A stream's stage in the stack: over the box, above those below it, clicked through above the bottom. */
function layerStyle(index: number): CSSProperties {
  return {
    position: "absolute",
    inset: 0,
    zIndex: index,
    pointerEvents: index === 0 ? undefined : "none",
  };
}

/** A stream's canvas, known from its setup before its first snapshot. */
function canvasOf(value: StreamContextValue | undefined): Canvas | undefined {
  const state = value?.client.state;
  return state?.setup?.canvas ?? state?.snapshot?.canvas;
}

/** Props of {@link StackLayer}. */
export interface StackLayerProps {
  /** The stream, by its ID in the stack. */
  readonly id: string;
  readonly children?: ReactNode;
}

/**
 * Renders `children` inside one stream of the stack, so the `<Stream>` hooks and `<Stage>` read
 * it: `<StackLayer id="overlay"><Stage scene="preview" /></StackLayer>`. Renders nothing until the
 * stream has mounted, and nothing for an ID not in the stack.
 */
export function StackLayer({ id, children }: StackLayerProps): ReactNode {
  const store = useStackStore();
  const registered = useSyncExternalStore(store.subscribe, store.read, store.read);
  const value = registered.find((entry) => entry.id === id)?.value;
  if (value === undefined) return null;
  return <StreamContext value={value}>{children}</StreamContext>;
}

/** Every stream of the nearest `<Stack>`, bottom first: its ID, latest snapshot and status. */
export function useStack(): readonly StackLayerState[] {
  const store = useStackStore();
  return useSyncExternalStore(store.subscribe, store.layers, store.layers);
}
