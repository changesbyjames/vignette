import type { SourceHostProps } from "../core/define-source.js";
import type { MixInput } from "../core/audio.js";
import type { Canvas, LayerProps, LayoutStyle, PendingHold } from "../core/snapshot.js";

/** Host element types the show renderer accepts. */
export type HostType = "show" | "scene" | "layer" | "source" | "use" | "pending" | "fallback";

/** Props of the `show` host element rendered by `<Show>`. */
export interface ShowHostProps {
  readonly id: string;
  readonly canvas: Canvas;
  readonly activeScene?: string;
  /** The master bus: a volume added to every channel and an optional limiter. */
  readonly mix?: MixInput;
}

/** Props of the `scene` host element rendered by `<Scene>`. */
export interface SceneHostProps {
  readonly id: string;
}

/** Props of the `layer` host element rendered by `<Layer>`. */
export interface LayerHostProps extends LayerProps {
  readonly id?: string;
  readonly style?: LayoutStyle;
}

/** Props of the `use` host element rendered by `<Use>`. */
export interface UseHostProps {
  readonly source: string;
}

/** Props of the `pending` host element rendered by `<Pending>`. */
export interface PendingHostProps {
  /**
   * What happens to the content shown when different content takes its place and is not ready:
   * `none` (the default) drops it at once; `previous` keeps showing it until the new is ready.
   */
  readonly hold?: PendingHold;
}

/** Props of the `fallback` host element, which holds a `<Pending>`'s fallback: none. */
export type FallbackHostProps = Readonly<Record<never, never>>;

/** Props of every host element, keyed by host type. */
export interface HostPropsByType {
  readonly show: ShowHostProps;
  readonly scene: SceneHostProps;
  readonly layer: LayerHostProps;
  readonly source: SourceHostProps;
  readonly use: UseHostProps;
  readonly pending: PendingHostProps;
  readonly fallback: FallbackHostProps;
}

/** Props of any host element; the element's `type` says which. */
export type HostProps = HostPropsByType[HostType];

interface HostNodeBase {
  readonly hostId: number;
  parent: HostNode | HostContainer | null;
  readonly children: HostNode[];
  hidden: boolean;
}

/** A mounted `<Show>`. */
export interface ShowHostNode extends HostNodeBase {
  readonly type: "show";
  props: ShowHostProps;
}

/** A mounted `<Scene>`. */
export interface SceneHostNode extends HostNodeBase {
  readonly type: "scene";
  props: SceneHostProps;
}

/** A mounted `<Layer>`. */
export interface LayerHostNode extends HostNodeBase {
  readonly type: "layer";
  props: LayerHostProps;
}

/** A mounted source component. */
export interface SourceHostNode extends HostNodeBase {
  readonly type: "source";
  props: SourceHostProps;
}

/** A mounted `<Use>`. */
export interface UseHostNode extends HostNodeBase {
  readonly type: "use";
  props: UseHostProps;
}

/** A mounted `<Pending>`. */
export interface PendingHostNode extends HostNodeBase {
  readonly type: "pending";
  props: PendingHostProps;
}

/** The fallback of a mounted `<Pending>`; the boundary's other children are its content. */
export interface FallbackHostNode extends HostNodeBase {
  readonly type: "fallback";
  props: FallbackHostProps;
}

/** One mounted host element, discriminated by `type`. */
export type HostNode =
  | ShowHostNode
  | SceneHostNode
  | LayerHostNode
  | SourceHostNode
  | UseHostNode
  | PendingHostNode
  | FallbackHostNode;

/** The renderer root: the host tree React mutates, plus commit bookkeeping for the composer. */
export interface HostContainer {
  readonly children: HostNode[];
  commitRevision: number;
  commitActive: boolean;
  readonly onCommit: (revision: number) => void;
}
