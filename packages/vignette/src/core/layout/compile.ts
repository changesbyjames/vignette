import { diagnostic, sortDiagnostics, type Diagnostic } from "../diagnostics.js";
import {
  CENTER_ALIGNMENT,
  intersectRects,
  rectEquals,
  type ContentAlignment,
  type Rect,
  type Size,
} from "../geometry.js";
import { deepFreeze } from "../objects.js";
import {
  isGroupNode,
  isSourceRef,
  type BoundaryTag,
  type LayoutNode,
  type ShowTree,
  type ShowTreeScene,
  type SourceLayoutNode,
} from "../show-tree.js";
import type {
  ContentPlacement,
  Item,
  LayerAlign,
  PendingBoundary,
  Snapshot,
  SnapshotScene,
  Source,
} from "../snapshot.js";
import { calculateContentPlacement } from "./content-fit.js";
import type { LayoutEngine, LayoutRecord } from "./layout-engine.js";
import { roundRect } from "./rounding.js";

interface CompileSuccess {
  readonly ok: true;
  readonly snapshot: Snapshot;
  readonly diagnostics: readonly Diagnostic[];
}

interface CompileFailure {
  readonly ok: false;
  readonly diagnostics: readonly Diagnostic[];
}

/** Inputs controlling one compilation. The active scene comes from the tree. */
export interface CompileOptions {
  readonly revision: number;
  readonly layoutEngine: LayoutEngine;
  /**
   * The frame bundle's build hash, stamped on every `frame` source as its `build` prop, so a new
   * bundle changes the frame page URL targets open. Omitted, frame sources carry no `build`.
   */
  readonly frameBuild?: string;
}

/** Successful immutable snapshot compilation or deterministic diagnostics. */
export type CompileResult = CompileSuccess | CompileFailure;

/** Presentation a group layer passes down to the layers inside it. */
interface Inherited {
  readonly visible: boolean;
  readonly opacity: number;
  /** The `<Pending>` boundary the layers are under, if any. */
  readonly boundary?: BoundaryBuilder;
}

/** A `<Pending>` boundary while its scene compiles. */
interface OpenBoundary {
  readonly id: string;
  readonly content: string[];
  at: number;
  readonly fallback: Item[];
  readonly hold: PendingBoundary["hold"];
}

/** The boundary a layer is under, and as which of its parts. */
interface BoundaryBuilder {
  readonly boundary: OpenBoundary;
  readonly part: BoundaryTag["part"];
}

/** What one scene compiles into: its items back to front, and its `<Pending>` boundaries by key. */
interface SceneOutput {
  readonly items: Item[];
  readonly pending: Map<string, OpenBoundary>;
}

/** Mutable state shared by every record of one compilation. */
interface CompileContext {
  readonly canvas: Rect;
  readonly shared: ReadonlyMap<string, Source>;
  readonly inlineSources: Source[];
  readonly diagnostics: Diagnostic[];
  readonly pictureless: ReadonlySet<string>;
}

/**
 * Lays out a lowered show and compiles it into an immutable snapshot. The input must already be
 * valid: lowering checked props schemas and `validateShow` the structure (duplicate IDs, dangling
 * `<Use>`). The compiler reports only what layout itself can get wrong. Items are clipped to the
 * canvas and nothing else.
 */
export function compileShow(tree: ShowTree, options: CompileOptions): CompileResult {
  const context: CompileContext = {
    canvas: { x: 0, y: 0, width: tree.canvas.width, height: tree.canvas.height },
    shared: new Map(tree.sharedSources.map((source) => [source.id, source])),
    inlineSources: [],
    diagnostics: [],
    pictureless: tree.pictureless ?? new Set(),
  };

  const scenes = tree.scenes.flatMap((scene) => compileScene(scene, options.layoutEngine, context));
  const diagnostics = sortDiagnostics(context.diagnostics);
  if (diagnostics.some((item) => item.severity === "error")) return { ok: false, diagnostics };

  // Snapshots cross the core→target boundary, so the finished snapshot is deep-frozen once
  // to make accidental mutation by any consumer fail loudly.
  const snapshot: Snapshot = deepFreeze({
    revision: options.revision,
    id: tree.id,
    canvas: { ...tree.canvas },
    activeScene: tree.activeScene,
    sources: stampFrameBuild([...tree.sharedSources, ...context.inlineSources], options.frameBuild),
    scenes,
    mix: tree.mix,
  });
  return { ok: true, snapshot, diagnostics };
}

/** `sources` with every `frame` source carrying `build`; unchanged without one. */
function stampFrameBuild(sources: readonly Source[], build: string | undefined): readonly Source[] {
  if (build === undefined) return sources;
  return sources.map((source) =>
    source.kind === "frame" ? { ...source, props: { ...source.props, build } } : source,
  );
}

/** Keep layout failures local to their scene so diagnostics from other scenes remain deterministic. */
function compileScene(
  scene: ShowTreeScene,
  engine: LayoutEngine,
  context: CompileContext,
): readonly SnapshotScene[] {
  try {
    // Pictureless layers leave the tree for `audio`; the rest are laid out and compiled.
    const output: SceneOutput = { items: [], pending: new Map() };
    const audio: string[] = [];
    const root = withoutPictureless(scene.root, `scene.${scene.id}`, true, audio, context);
    const records = root === undefined ? [] : engine.layout([root], context.canvas);
    for (const record of records) {
      compileRecord(record, `scene.${scene.id}`, context.canvas, ROOT, output, context);
    }
    return [
      {
        id: scene.id,
        items: output.items,
        audio: audio.length === 0 ? undefined : audio,
        pending: output.pending.size === 0 ? undefined : [...output.pending.values()],
      },
    ];
  } catch (cause) {
    context.diagnostics.push(
      diagnostic(
        "LAYOUT_COMPILE_FAILED",
        "error",
        `scene.${scene.id}`,
        cause instanceof Error ? cause.message : "Layout failed with an unknown error.",
        [scene.id],
      ),
    );
    return [];
  }
}

const ROOT: Inherited = { visible: true, opacity: 1 };

/** Presentation a layer without a picture cannot use. */
const PICTURE_PROPS = ["fit", "align", "crop", "opacity", "rotation"] as const;

/**
 * `node` without the layers that place a source with no picture, which take no part in layout.
 * Each such layer that is visible adds its source to `audio`, the sources the scene is heard
 * with; an inline one also joins the snapshot's sources, sized to the canvas. Layout and
 * presentation set on such a layer is ignored, with a warning.
 */
function withoutPictureless(
  node: LayoutNode,
  path: string,
  visible: boolean,
  audio: string[],
  context: CompileContext,
): LayoutNode | undefined {
  const shown = visible && node.layer.visible !== false;
  if (isGroupNode(node)) {
    const children = node.children.flatMap((child) => {
      const kept = withoutPictureless(child, `${path}.${child.id}`, shown, audio, context);
      return kept === undefined ? [] : [kept];
    });
    return { ...node, children };
  }
  const id = isSourceRef(node.source) ? node.source.ref : node.source.id;
  if (!context.pictureless.has(id)) return node;
  if (!isSourceRef(node.source)) {
    const inline = node.source;
    context.inlineSources.push({
      id: inline.id,
      kind: inline.kind,
      props: inline.props,
      size: inline.size(context.canvas),
      audio: inline.audio,
    });
  }
  const ignored = PICTURE_PROPS.filter((key) => node.layer[key] !== undefined);
  if (Object.keys(node.style ?? {}).length > 0 || ignored.length > 0) {
    context.diagnostics.push(
      diagnostic(
        "INVALID_LAYOUT_VALUE",
        "warning",
        path,
        `Layer '${node.id}' places '${id}', which has no picture, so its style and presentation are ignored.`,
        [node.id, id],
      ),
    );
  }
  if (shown) audio.push(id);
  return undefined;
}

/** Groups pass their origin and presentation down; only layers that place a source become items. */
function compileRecord(
  record: LayoutRecord,
  scenePath: string,
  parentOrigin: Rect,
  inherited: Inherited,
  output: SceneOutput,
  context: CompileContext,
): void {
  const rawFrame: Rect = {
    x: parentOrigin.x + record.frame.x,
    y: parentOrigin.y + record.frame.y,
    width: record.frame.width,
    height: record.frame.height,
  };
  const node = record.node;
  const boundary = boundaryOf(node.boundary, inherited, output);
  const presentation: Inherited = {
    visible: inherited.visible && node.layer.visible !== false,
    opacity: inherited.opacity * (node.layer.opacity ?? 1),
    boundary,
  };
  if (isGroupNode(node)) {
    // A group passes `visible` and `opacity` down. Its `rotation` is ignored: rotating a group
    // would need composed transforms per item, which no target models and the README does not
    // promise. `fit`, `align` and `crop` describe placed content, so a group has nothing to apply
    // them to.
    for (const child of record.children) {
      compileRecord(child, scenePath, rawFrame, presentation, output, context);
    }
  } else {
    const item = compileItem(node, `${scenePath}.${record.path}`, rawFrame, presentation, context);
    if (item !== undefined) place(item, boundary, output);
  }
  // The fallback is stacked above everything its boundary's content compiled into.
  if (boundary !== undefined && node.boundary?.part === "content") {
    boundary.boundary.at = output.items.length;
  }
}

/** The boundary a tagged layer opens, or the one its ancestors opened, if any. */
function boundaryOf(
  tag: BoundaryTag | undefined,
  inherited: Inherited,
  output: SceneOutput,
): BoundaryBuilder | undefined {
  if (tag === undefined) return inherited.boundary;
  const open = output.pending.get(tag.key);
  if (open !== undefined) return { boundary: open, part: tag.part };
  const boundary: OpenBoundary = {
    id: tag.key,
    content: [],
    at: output.items.length,
    fallback: [],
    hold: tag.hold,
  };
  output.pending.set(tag.key, boundary);
  return { boundary, part: tag.part };
}

/**
 * Puts an item where it belongs: a fallback's in its boundary, kept apart for a target that
 * knows boundaries to stack; any other among the scene's items, where a target that knows
 * nothing of boundaries draws it, and listed as its boundary's content when it has one.
 */
function place(item: Item, placed: BoundaryBuilder | undefined, output: SceneOutput): void {
  if (placed?.part === "fallback") {
    placed.boundary.fallback.push(item);
    return;
  }
  output.items.push(item);
  placed?.boundary.content.push(item.id);
}

/** Resolve the placed source, size inline sources from the rounded frame, then fit the content. */
function compileItem(
  node: SourceLayoutNode,
  path: string,
  rawFrame: Rect,
  presentation: Inherited,
  context: CompileContext,
): Item | undefined {
  const frame = roundRect(rawFrame);
  if (frame.width <= 0 || frame.height <= 0) {
    context.diagnostics.push(
      diagnostic(
        "INVALID_LAYOUT_VALUE",
        "error",
        path,
        `Layer '${node.id}' resolved to a non-positive frame.`,
        [node.id],
      ),
    );
    return undefined;
  }

  const source = resolveSource(node, frame, context);

  const placement = fitContent(node, path, frame, source, context);
  if (placement === undefined) return undefined;

  // Clip before rounding so fractional Yoga geometry does not change intersection decisions.
  const onCanvas = intersectRects(context.canvas, rawFrame);
  const clip = onCanvas === undefined ? undefined : roundRect(onCanvas);
  return {
    id: node.id,
    sourceId: source.id,
    frame,
    placement,
    clip: clip === undefined || rectEquals(clip, frame) ? undefined : clip,
    visible: presentation.visible && onCanvas !== undefined,
    opacity: presentation.opacity,
    rotation: node.layer.rotation ?? 0,
  };
}

function resolveSource(node: SourceLayoutNode, frame: Size, context: CompileContext): Source {
  if (!isSourceRef(node.source)) {
    const inline = node.source;
    const source: Source = {
      id: inline.id,
      kind: inline.kind,
      props: inline.props,
      size: inline.size({ width: frame.width, height: frame.height }),
      audio: inline.audio,
    };
    context.inlineSources.push(source);
    return source;
  }
  const shared = context.shared.get(node.source.ref);
  // validateShow reports a dangling <Use> before compilation; reaching this is a caller bug.
  if (shared === undefined) throw new Error(`Layer '${node.id}' uses undeclared source.`);
  return shared;
}

function fitContent(
  node: SourceLayoutNode,
  path: string,
  frame: Rect,
  source: Source,
  context: CompileContext,
): ContentPlacement | undefined {
  const result = calculateContentPlacement({
    destination: frame,
    fit: node.layer.fit ?? "stretch",
    alignment: contentAlignment(node.layer.align),
    sourceSize: source.size,
    manualCrop: node.layer.crop,
  });
  if (result.ok) return result.placement;
  context.diagnostics.push(
    diagnostic("INVALID_LAYOUT_VALUE", "error", path, `Layer '${node.id}': ${result.message}`, [
      node.id,
      source.id,
    ]),
  );
  return undefined;
}

/** A layer's `align` names either axis; an omitted axis is centered. */
function contentAlignment(align: LayerAlign | undefined): ContentAlignment {
  return {
    horizontal: align?.horizontal ?? CENTER_ALIGNMENT.horizontal,
    vertical: align?.vertical ?? CENTER_ALIGNMENT.vertical,
  };
}
