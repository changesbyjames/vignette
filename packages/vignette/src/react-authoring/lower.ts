import type { z } from "zod";

import { AudioChannelSchema, MixSchema, type AudioChannel } from "../core/audio.js";
import { PICTURE_ONLY, type SourceDefinition } from "../core/define-source.js";
import type { Size } from "../core/geometry.js";
import { diagnostic, type Diagnostic, type DiagnosticCode } from "../core/diagnostics.js";
import { isStableId, STABLE_ID_RULE } from "../core/ids.js";
import type {
  GroupLayoutNode,
  InlineSource,
  BoundaryTag,
  LayoutNode,
  PendingPart,
  ShowTree,
  ShowTreeScene,
  SourceRef,
} from "../core/show-tree.js";
import {
  CanvasSchema,
  LayerPropsSchema,
  LayoutStyleSchema,
  PendingHoldSchema,
  type Canvas,
  type LayoutStyle,
  type PendingHold,
  type Source,
  type SourceProps,
} from "../core/snapshot.js";
import type {
  HostContainer,
  HostNode,
  LayerHostNode,
  FallbackHostNode,
  PendingHostNode,
  SceneHostNode,
  ShowHostNode,
  SourceHostNode,
} from "./host-types.js";

/**
 * The host tree lowered into compiler input. `tree` is absent when the root is not one valid
 * `<Show>`; otherwise invalid parts are dropped from it and reported in `diagnostics`.
 * `definitions` holds every source kind the show renders, keyed by kind.
 */
export interface LoweredShow {
  readonly tree?: ShowTree;
  readonly definitions: ReadonlyMap<string, SourceDefinition>;
  readonly diagnostics: readonly Diagnostic[];
}

/** State shared by one lowering pass. */
interface LowerContext {
  /** The canvas size alone, as kinds' `size` functions see it (no frame rate). */
  readonly canvas: Size;
  readonly definitions: Map<string, SourceDefinition>;
  readonly diagnostics: Diagnostic[];
  /** IDs of lowered sources without a picture. */
  readonly pictureless: Set<string>;
}

/**
 * Where a layer sits: its scene, and whether its ID is rooted at the scene ID because neither it
 * nor any ancestor layer has an explicit `id`.
 */
interface LayerScope {
  readonly sceneId: string;
  readonly rooted: boolean;
  /** The part of a `<Pending>` the layer is inside, if any. */
  readonly pending?: PendingPart;
}

/** The fields every lowered layer has, whether it groups layers or places a source. */
type LayerBase = Pick<GroupLayoutNode, "id" | "style" | "layer">;

/** A scene fills the canvas; its root is the flex container of the scene's layers. */
const SCENE_STYLE: LayoutStyle = { width: "100%", height: "100%" };

/**
 * Walks the host tree once and produces the compiler's input. Layer IDs are the explicit `id` or
 * `<parentId>.<index>` among layer siblings, rooted at the scene ID (`main.0.1`). An inline source
 * takes its layer's ID; because source IDs are show-scoped and layer IDs scene-scoped, a layer ID
 * not rooted at the scene ID (an explicit one, or one derived below it) is qualified with the
 * scene (`main.camera`, `main.camera.0`) when it names the inline source.
 */
export function lowerShow(container: HostContainer): LoweredShow {
  const definitions = new Map<string, SourceDefinition>();
  const diagnostics: Diagnostic[] = [];
  const [root, ...rest] = container.children;
  if (root?.type !== "show" || rest.length > 0) {
    diagnostics.push(
      diagnostic("INVALID_TREE", "error", "show", "A show renders exactly one <Show> at its root."),
    );
    return { definitions, diagnostics };
  }
  const canvas = showIdentity(root, diagnostics);
  if (canvas === undefined) return { definitions, diagnostics };

  const context: LowerContext = {
    canvas: { width: canvas.width, height: canvas.height },
    definitions,
    diagnostics,
    pictureless: new Set(),
  };
  const mix =
    root.props.mix === undefined
      ? undefined
      : parseInto(MixSchema, root.props.mix, "show.mix", context);
  const sharedSources: Source[] = [];
  const scenes: ShowTreeScene[] = [];
  for (const child of visible(root.children)) {
    if (child.type === "scene") pushDefined(scenes, lowerScene(child, context));
    else if (child.type === "source") pushDefined(sharedSources, lowerSharedSource(child, context));
    else misplaced(child, "show", "<Show> holds only scenes and shared sources.", context);
  }
  const tree: ShowTree = {
    id: root.props.id,
    canvas,
    activeScene: root.props.activeScene,
    sharedSources,
    scenes,
    pictureless: context.pictureless,
    mix,
  };
  return { tree, definitions, diagnostics };
}

/** Validates the show's ID and canvas; without both nothing else can be lowered. */
function showIdentity(node: ShowHostNode, diagnostics: Diagnostic[]): Canvas | undefined {
  const idValid = isStableId(node.props.id);
  if (!idValid) diagnostics.push(diagnostic("INVALID_SHOW_ID", "error", "show.id", STABLE_ID_RULE));
  const canvas = CanvasSchema.safeParse(node.props.canvas);
  if (!canvas.success) pushIssues(diagnostics, "INVALID_CANVAS", "show.canvas", canvas.error);
  return idValid && canvas.success ? canvas.data : undefined;
}

function lowerScene(node: SceneHostNode, context: LowerContext): ShowTreeScene | undefined {
  const id = node.props.id;
  if (!isStableId(id)) {
    context.diagnostics.push(diagnostic("INVALID_SCENE_ID", "error", "scene", STABLE_ID_RULE));
    return undefined;
  }
  const scope: LayerScope = { sceneId: id, rooted: true };
  const children = lowerLayers(node.children, id, `scene.${id}`, scope, context);
  return { id, root: { id, style: SCENE_STYLE, layer: {}, children } };
}

/**
 * Lowers the layers under a scene or group layer. Siblings are indexed among layers only, and
 * hidden layers keep their index, so a suspended layer does not shift its siblings' IDs. A
 * `<Pending>` is looked through: its children are indexed as if it were not there.
 */
function lowerLayers(
  nodes: readonly HostNode[],
  parentId: string,
  parentPath: string,
  scope: LayerScope,
  context: LowerContext,
): LayoutNode[] {
  return lowerEntries(
    expand(nodes, parentId, scope, context),
    parentId,
    parentPath,
    scope,
    context,
  );
}

/** One child of a scene or layer once its `<Pending>`s are looked through. */
interface Entry {
  readonly node: HostNode;
  /** The boundary the child is content of, or whose fallback it is. */
  readonly boundary?: BoundaryTag;
  /** The child's `<Pending>` is hidden (suspended in the composer), so the child is too. */
  readonly hidden: boolean;
}

/**
 * The children of a scene or layer with each `<Pending>` replaced by what it holds: its
 * children, as content of the boundary, then its fallback. A boundary's key is
 * `<parent>.pending.<n>`, counted among the parent's boundaries. A `<Pending>` inside another's
 * children or fallback is refused: a fallback that could itself be pending has nothing to fall
 * back to, and content with a boundary of its own would have two fallbacks answering for it.
 */
function expand(
  nodes: readonly HostNode[],
  parentId: string,
  scope: LayerScope,
  context: LowerContext,
): Entry[] {
  const entries: Entry[] = [];
  let boundaries = 0;
  for (const node of nodes) {
    if (node.type !== "pending") {
      entries.push({ node, hidden: false });
      continue;
    }
    const key = `${parentId}.pending.${String(boundaries++)}`;
    const hold = boundaryHold(node, key, scope, context);
    if (hold === undefined) continue;
    // Content first, then the fallback, which is stacked above it.
    const fallbacks = node.children.filter((child) => child.type === "fallback");
    for (const child of node.children) {
      if (child.type === "fallback") continue;
      if (child.type === "pending") {
        // Refused here, because `lowerEntries` would only call it misplaced.
        const nested = `${parentId}.pending.${String(boundaries++)}`;
        boundaryHold(child, nested, { ...scope, pending: "content" }, context);
        continue;
      }
      entries.push({ node: child, boundary: { key, part: "content", hold }, hidden: node.hidden });
    }
    for (const child of fallbacks) {
      entries.push({ node: child, boundary: { key, part: "fallback", hold }, hidden: node.hidden });
    }
  }
  return entries;
}

/** What each part of a `<Pending>` is called in a diagnostic. */
const PART_NAMES = { content: "children", fallback: "fallback" } as const;

/** The boundary's `hold`, or undefined, with a diagnostic, when the boundary cannot be one. */
function boundaryHold(
  node: PendingHostNode,
  key: string,
  scope: LayerScope,
  context: LowerContext,
): PendingHold | undefined {
  const path = `scene.${scope.sceneId}.layer.${key}`;
  if (scope.pending !== undefined) {
    context.diagnostics.push(
      diagnostic(
        "NESTED_PENDING",
        "error",
        path,
        `A <Pending> is inside the ${PART_NAMES[scope.pending]} of another <Pending>; boundaries do not nest.`,
        [key],
      ),
    );
    return undefined;
  }
  return parseInto(PendingHoldSchema, node.props.hold ?? "none", `${path}.hold`, context);
}

/** Lowers expanded children that are layers or fallbacks; anything else is misplaced. */
function lowerEntries(
  entries: readonly Entry[],
  parentId: string,
  parentPath: string,
  scope: LayerScope,
  context: LowerContext,
): LayoutNode[] {
  const lowered: LayoutNode[] = [];
  let index = 0;
  for (const entry of entries) {
    // A fallback becomes its boundary's overlay; a layer takes the next index among layers, and
    // inside a boundary the scope that refuses another; anything else visible is misplaced.
    const { node, boundary } = entry;
    if (node.type === "fallback") {
      const fallback = lowerFallback(node, boundary, scope, context);
      if (fallback !== undefined) lowered.push(tagged(fallback, entry));
    } else if (node.type === "layer") {
      const inner = boundary === undefined ? scope : { ...scope, pending: boundary.part };
      const layer = lowerLayer(node, `${parentId}.${String(index)}`, inner, context);
      index += 1;
      if (layer !== undefined) lowered.push(tagged(layer, entry));
    } else if (!node.hidden && !entry.hidden) {
      misplaced(node, parentPath, "A scene holds only layers.", context);
    }
  }
  return lowered;
}

/** A lowered child or fallback with its boundary, hidden when its `<Pending>` is. */
function tagged(node: LayoutNode, { boundary, hidden }: Entry): LayoutNode {
  const layer = hidden ? { ...node.layer, visible: false } : node.layer;
  return { ...node, layer, boundary };
}

/** A fallback, and a source its `<Pending>` wraps, fill the layer the `<Pending>` is in. */
const FILL_STYLE: LayoutStyle = {
  position: "absolute",
  top: 0,
  left: 0,
  width: "100%",
  height: "100%",
};

/**
 * A boundary's fallback: a layer `<key>.fallback` that fills the layer its `<Pending>` is in and
 * places one source or groups layers. Being absolute, it takes no part in that layer's flex
 * layout, so the content is laid out as if the `<Pending>` were not there.
 */
function lowerFallback(
  node: FallbackHostNode,
  boundary: BoundaryTag | undefined,
  scope: LayerScope,
  context: LowerContext,
): LayoutNode | undefined {
  if (boundary === undefined) return undefined;
  const base: LayerBase = { id: `${boundary.key}.fallback`, style: FILL_STYLE, layer: {} };
  return lowerContents(node, base, { ...scope, pending: "fallback" }, context);
}

/** A layer with a source child places it; otherwise it groups its layer children. */
function lowerLayer(
  node: LayerHostNode,
  derivedId: string,
  parentScope: LayerScope,
  context: LowerContext,
): LayoutNode | undefined {
  const { id: explicitId, style, ...presentation } = node.props;
  const id = explicitId ?? derivedId;
  const path = `scene.${parentScope.sceneId}.layer.${id}`;
  if (!isStableId(id)) {
    context.diagnostics.push(diagnostic("INVALID_LAYER_ID", "error", path, STABLE_ID_RULE));
    return undefined;
  }
  const scope: LayerScope = {
    sceneId: parentScope.sceneId,
    rooted: parentScope.rooted && explicitId === undefined,
    pending: parentScope.pending,
  };
  const parsedStyle = parseInto(LayoutStyleSchema, style ?? {}, `${path}.style`, context);
  const parsedLayer = parseInto(LayerPropsSchema, presentation, path, context);

  // Suspense hides a layer instead of removing it; keep its identity and hide its content.
  const layer = node.hidden ? { ...parsedLayer, visible: false } : (parsedLayer ?? {});
  const base: LayerBase = { id, style: style === undefined ? undefined : parsedStyle, layer };
  // Lower the contents even when this layer's props are invalid, so every problem is reported.
  const lowered = lowerContents(node, base, scope, context);
  return parsedStyle === undefined || parsedLayer === undefined ? undefined : lowered;
}

/** A layer with a visible source or `<Use>` child places it; otherwise it groups its layers. */
function lowerContents(
  node: LayerHostNode | FallbackHostNode,
  base: LayerBase,
  scope: LayerScope,
  context: LowerContext,
): LayoutNode | undefined {
  const entries = expand(node.children, base.id, scope, context);
  const placements = entries.filter(
    ({ node: child, hidden }) =>
      (child.type === "source" || child.type === "use") && !child.hidden && !hidden,
  );
  if (placements.length > 0) return placeSource(entries, placements, scope, context, base);
  const path = `scene.${scope.sceneId}.layer.${base.id}`;
  return { ...base, children: lowerEntries(entries, base.id, path, scope, context) };
}

/** Lowers a layer's one `source` or `use` child, rejecting layers that also hold layers. */
function placeSource(
  entries: readonly Entry[],
  placements: readonly Entry[],
  scope: LayerScope,
  context: LowerContext,
  base: LayerBase,
): LayoutNode | undefined {
  const { id } = base;
  const path = `scene.${scope.sceneId}.layer.${id}`;
  for (const { node: child } of entries) {
    if (child.type === "show" || child.type === "scene") {
      misplaced(child, path, "A layer holds layers or one source.", context);
    }
  }
  if (entries.some(({ node: child }) => child.type === "layer")) {
    context.diagnostics.push(
      diagnostic(
        "LAYER_HAS_BOTH",
        "error",
        path,
        `Layer '${id}' holds both a source and layers; a layer places one source or groups layers.`,
        [id],
      ),
    );
    return undefined;
  }
  const [placement, ...extra] = placements;
  if (placement === undefined || extra.length > 0) {
    context.diagnostics.push(
      diagnostic("INVALID_TREE", "error", path, `Layer '${id}' places more than one source.`, [id]),
    );
    return undefined;
  }
  const source = lowerPlacement(placement.node, inlineSourceId(id, scope), path, context);
  if (source === undefined) return undefined;
  const fallbacks = entries.filter(({ node: child }) => child.type === "fallback");
  if (fallbacks.length === 0) return { ...base, source };
  return boundedSource(base, source, placement, fallbacks, scope, context);
}

/**
 * A layer whose source a `<Pending>` wraps: a group with the layer's style, so it takes the same
 * frame, holding the source and then the fallback, each filling it. The source's layer keeps the
 * layer's ID and how its content is fitted; the group takes `<id>.pending` and passes the layer's
 * `visible` and `opacity` down to both.
 */
function boundedSource(
  base: LayerBase,
  source: InlineSource | SourceRef,
  placement: Entry,
  fallbacks: readonly Entry[],
  scope: LayerScope,
  context: LowerContext,
): LayoutNode {
  const { visible, opacity, ...fitting } = base.layer;
  const content: LayoutNode = {
    id: base.id,
    style: FILL_STYLE,
    layer: fitting,
    source,
    boundary: placement.boundary,
  };
  const id = `${base.id}.pending`;
  const path = `scene.${scope.sceneId}.layer.${id}`;
  const children = [content, ...lowerEntries(fallbacks, id, path, scope, context)];
  return { id, style: base.style, layer: { visible, opacity }, children };
}

/** Layer IDs rooted at the scene ID are already unique in the show; others are qualified. */
function inlineSourceId(layerId: string, scope: LayerScope): string {
  return scope.rooted ? layerId : `${scope.sceneId}.${layerId}`;
}

/**
 * A `<Use>` becomes a reference; an inline source is validated against its kind and gets its
 * `size` bound to the canvas, with the layer's size supplied by the compiler.
 */
function lowerPlacement(
  node: HostNode,
  defaultId: string,
  path: string,
  context: LowerContext,
): InlineSource | SourceRef | undefined {
  if (node.type === "use") return { ref: node.props.source };
  if (node.type !== "source") return undefined;
  const id = node.props.id ?? defaultId;
  const definition = node.props.definition;
  const props = sourceProps(node, `${path}.source`, context);
  if (props === undefined || !validSourceId(id, `${path}.source`, context)) return undefined;
  const audio = sourceAudio(node, id, props, `${path}.source`, context);
  if (audio === INVALID) return undefined;
  const canvas = context.canvas;
  return {
    id,
    kind: definition.kind,
    props: props.json,
    audio,
    size: (layer) => definition.size(props.parsed, { canvas, layer }),
  };
}

/** A source declared in `<Show>` must have an ID; it is sized without a layer. */
function lowerSharedSource(node: SourceHostNode, context: LowerContext): Source | undefined {
  const id = node.props.id;
  if (id === undefined) {
    context.diagnostics.push(
      diagnostic(
        "INVALID_SOURCE_ID",
        "error",
        "show.source",
        `A ${node.props.definition.kind} source declared in <Show> needs an id so <Use> can place it.`,
      ),
    );
    return undefined;
  }
  const path = `source.${id}`;
  const props = sourceProps(node, path, context);
  if (props === undefined || !validSourceId(id, path, context)) return undefined;
  const audio = sourceAudio(node, id, props, path, context);
  if (audio === INVALID) return undefined;
  const definition = node.props.definition;
  const size = definition.size(props.parsed, { canvas: context.canvas });
  return {
    id,
    kind: definition.kind,
    props: props.json,
    size,
    audio,
  };
}

/** A source whose `audio` prop could not be lowered, already reported. */
const INVALID = Symbol("invalid audio");

/**
 * The source's audio channel, with defaults filled in, when its kind carries audio and its
 * `audio` prop is not `false`; records a source without a picture. A channel on a kind without
 * audio is `AUDIO_UNSUPPORTED`.
 */
function sourceAudio(
  node: SourceHostNode,
  id: string,
  props: ParsedSourceProps,
  path: string,
  context: LowerContext,
): AudioChannel | undefined | typeof INVALID {
  const definition = node.props.definition;
  const media = definition.media?.(props.parsed) ?? PICTURE_ONLY;
  if (!media.video) context.pictureless.add(id);
  const input = node.props.audio;
  if (input === false) return undefined;
  if (!media.audio) {
    if (input === undefined) return undefined;
    context.diagnostics.push(
      diagnostic(
        "AUDIO_UNSUPPORTED",
        "error",
        `${path}.audio`,
        `A ${definition.kind} source has no audio, so it takes no audio channel.`,
        [id],
      ),
    );
    return INVALID;
  }
  return parseInto(AudioChannelSchema, input ?? {}, `${path}.audio`, context) ?? INVALID;
}

/** A kind's props as its `size` function takes them and as the snapshot carries them. */
interface ParsedSourceProps {
  readonly parsed: z.output<SourceDefinition["props"]>;
  readonly json: SourceProps;
}

/** Records the kind and validates props with its schema. */
function sourceProps(
  node: SourceHostNode,
  path: string,
  context: LowerContext,
): ParsedSourceProps | undefined {
  const definition = node.props.definition;
  context.definitions.set(definition.kind, definition);
  const parsed = parseInto(definition.props, node.props.props, `${path}.props`, context);
  if (parsed === undefined) return undefined;
  // SAFETY: A kind's props schema describes JSON data (SourceDefinition contract); the snapshot carries its output unchanged.
  return { parsed, json: parsed as SourceProps };
}

function validSourceId(id: string, path: string, context: LowerContext): boolean {
  if (isStableId(id)) return true;
  context.diagnostics.push(diagnostic("INVALID_SOURCE_ID", "error", path, STABLE_ID_RULE, [id]));
  return false;
}

/** Parses with a zod schema, turning each issue into an `INVALID_PROPS` diagnostic. */
function parseInto<Schema extends z.ZodType>(
  schema: Schema,
  input: z.input<Schema>,
  path: string,
  context: LowerContext,
): z.output<Schema> | undefined {
  const result = schema.safeParse(input);
  if (result.success) return result.data;
  pushIssues(context.diagnostics, "INVALID_PROPS", path, result.error);
  return undefined;
}

function pushIssues(
  diagnostics: Diagnostic[],
  code: DiagnosticCode,
  path: string,
  error: z.ZodError,
): void {
  for (const issue of error.issues) {
    const issuePath = issue.path.map(String).join(".");
    diagnostics.push(
      diagnostic(code, "error", issuePath === "" ? path : `${path}.${issuePath}`, issue.message),
    );
  }
}

function misplaced(node: HostNode, path: string, hint: string, context: LowerContext): void {
  context.diagnostics.push(
    diagnostic("INVALID_TREE", "error", path, `<${elementName(node)}> cannot go here. ${hint}`),
  );
}

const ELEMENT_NAMES = {
  show: "Show",
  scene: "Scene",
  layer: "Layer",
  use: "Use",
  pending: "Pending",
  fallback: "Pending",
} as const;

function elementName(node: HostNode): string {
  return node.type === "source" ? node.props.definition.kind : ELEMENT_NAMES[node.type];
}

/** Hidden scenes and shared sources (inside a suspended boundary) are absent until they reveal. */
function visible(nodes: readonly HostNode[]): HostNode[] {
  return nodes.filter((node) => !node.hidden);
}

function pushDefined<T>(target: T[], value: T | undefined): void {
  if (value !== undefined) target.push(value);
}
