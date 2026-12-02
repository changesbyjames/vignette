import type { AudioChannel, Mix } from "./audio.js";
import type { Size } from "./geometry.js";
import type {
  Canvas,
  LayerProps,
  LayoutStyle,
  PendingHold,
  Source,
  SourceProps,
} from "./snapshot.js";

/**
 * A source declared inline under a layer. Its ID is the layer's; its size depends on the layer's
 * laid-out frame, so the lowering step binds the kind's `size` function here and the compiler
 * calls it once layout is known.
 */
export interface InlineSource {
  readonly id: string;
  readonly kind: string;
  readonly props: SourceProps;
  /** The source's audio channel, when it carries audio. */
  readonly audio?: AudioChannel;
  size(layer: Size): Size;
}

/** A `<Use source>` placement of a shared source declared at show level. */
export interface SourceRef {
  readonly ref: string;
}

/** Which side of a `<Pending>` boundary a layer is on: what it shows, or what shows meanwhile. */
export type PendingPart = "content" | "fallback";

/** The `<Pending>` boundary a layer belongs to, and as which part. */
export interface BoundaryTag {
  /** The boundary's key, unique in its scene. */
  readonly key: string;
  readonly part: PendingPart;
  readonly hold: PendingHold;
}

interface LayoutNodeBase {
  readonly id: string;
  readonly style?: LayoutStyle;
  readonly layer: LayerProps;
  /**
   * Set on the topmost layers of a `<Pending>`'s children and of its fallback; every layer
   * beneath them belongs to the same boundary.
   */
  readonly boundary?: BoundaryTag;
}

/** A layer that groups other layers for layout. It never becomes a target object. */
export interface GroupLayoutNode extends LayoutNodeBase {
  readonly children: readonly LayoutNode[];
}

/** A layer that places one source. It becomes one snapshot item. */
export interface SourceLayoutNode extends LayoutNodeBase {
  readonly source: InlineSource | SourceRef;
}

/** One layer of a scene, as the layout compiler consumes it. */
export type LayoutNode = GroupLayoutNode | SourceLayoutNode;

/** One scene: a root layer that fills the canvas and holds the scene's layers. */
export interface ShowTreeScene {
  readonly id: string;
  readonly root: LayoutNode;
}

/**
 * The compiler's input: the React host tree lowered into plain data with every ID resolved.
 * Shared sources are already sized because their size cannot depend on any one layer.
 */
export interface ShowTree {
  readonly id: string;
  readonly canvas: Canvas;
  readonly activeScene?: string;
  readonly sharedSources: readonly Source[];
  readonly scenes: readonly ShowTreeScene[];
  /** IDs of the sources, shared or inline, that have no picture; their layers are not laid out. */
  readonly pictureless?: ReadonlySet<string>;
  /** The master bus, when the show sets one. */
  readonly mix?: Mix;
}

/** Tests whether a layout node groups other layers. */
export function isGroupNode(node: LayoutNode): node is GroupLayoutNode {
  return "children" in node;
}

/** Tests whether a layer's source is a reference to a shared source. */
export function isSourceRef(source: InlineSource | SourceRef): source is SourceRef {
  return "ref" in source;
}
