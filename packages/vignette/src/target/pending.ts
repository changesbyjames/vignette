import type { Item, PendingBoundary, Snapshot, SnapshotScene, Source } from "../core/snapshot.js";

/**
 * Whether a target's medium has drawn a source: `ready` once it has, `loading` until then, and
 * `failed` when its plugin failed, so it never will.
 */
export type SourceReadiness = "ready" | "loading" | "failed";

/** What a boundary shows: its content's items and the sources they place. */
interface Content {
  /** The content's identity: the IDs of the sources it places, in order. */
  readonly key: string;
  readonly items: readonly Item[];
  readonly sources: readonly Source[];
}

/**
 * What a target remembers about each boundary between snapshots, by `<scene>/<boundary>`: the
 * content whose items are visible, which is from an earlier snapshot while it is held. Empty for
 * a show without `<Pending>`.
 */
export type PendingState = ReadonlyMap<string, Content>;

/** A target with no boundary state yet. */
export const NO_PENDING: PendingState = new Map();

/** What a target should render now. */
export interface Presentation {
  readonly state: PendingState;
  /**
   * The snapshot to hand the medium: plain items and sources, with no boundaries left in it.
   * Held content is still in it, over the new content that is not ready yet, and each fallback
   * is placed, hidden unless it shows.
   */
  readonly snapshot: Snapshot;
  /** The sources whose readiness decides a boundary: the content of every boundary. */
  readonly watched: ReadonlySet<string>;
  /** Changes exactly when a boundary shows something else, so an unchanged one need not render. */
  readonly signature: string;
}

/** What one boundary contributes to its scene. */
interface BoundaryOutput {
  /** `<scene>/<boundary>`. */
  readonly key: string;
  readonly shown: Content;
  readonly items: readonly Item[];
  /** Sources of held content, which the snapshot no longer has. */
  readonly held: readonly Source[];
  /** The sources the boundary waits on. */
  readonly watched: readonly string[];
  readonly signature: string;
}

/** What one call of `presentPending` reads, and collects across scenes. */
interface Pass {
  readonly previous: PendingState;
  readonly sources: ReadonlyMap<string, Source>;
  readonly readiness: (sourceId: string) => SourceReadiness;
  readonly outputs: BoundaryOutput[];
}

/**
 * Decides, for one target, what each `<Pending>` boundary of `snapshot` shows: purely, from the
 * content the boundary showed last and the readiness of its content's sources. Nothing here
 * depends on time.
 *
 * - The fallback shows exactly while a source of the content is not ready.
 * - With `hold: "previous"`, when the content becomes a different source from the one shown, the
 *   shown one is kept, stacked over the new one, until every source of the new content is ready;
 *   then it goes. The new content is visible beneath it all along, never hidden: a medium draws
 *   what it shows, so a source shown only once it is ready may take a few frames to appear (an
 *   OBS media source does), and the picture would be blank for them. A source that fails ends
 *   the hold.
 * - A held item whose source the new snapshot places elsewhere in the scene is let go, because a
 *   scene shows a source once.
 *
 * A snapshot without boundaries is returned as it is.
 */
export function presentPending(
  previous: PendingState,
  snapshot: Snapshot,
  readiness: (sourceId: string) => SourceReadiness,
): Presentation {
  if (!snapshot.scenes.some((scene) => scene.pending !== undefined)) {
    return { state: NO_PENDING, snapshot, watched: new Set(), signature: "" };
  }
  const sources = new Map(snapshot.sources.map((source) => [source.id, source]));
  const pass: Pass = { previous, sources, readiness, outputs: [] };
  const scenes = snapshot.scenes.map((scene) => presentScene(scene, pass));
  // Held sources left the snapshot; one it still has stays as the snapshot has it.
  const held = new Map<string, Source>();
  for (const output of pass.outputs) {
    for (const source of output.held) if (!sources.has(source.id)) held.set(source.id, source);
  }
  return {
    state: new Map(pass.outputs.map(({ key, shown }) => [key, shown])),
    snapshot: { ...snapshot, scenes, sources: [...snapshot.sources, ...held.values()] },
    watched: new Set(pass.outputs.flatMap(({ watched }) => watched)),
    signature: pass.outputs.map(({ key, signature }) => `${key}=${signature}`).join(";"),
  };
}

/** A scene with each of its boundaries resolved into plain items; unchanged without any. */
function presentScene(scene: SnapshotScene, pass: Pass): SnapshotScene {
  const boundaries = scene.pending;
  if (boundaries === undefined) return scene;
  const placed = placedSources(scene);
  const outputs = new Map<PendingBoundary, BoundaryOutput>();
  for (const boundary of boundaries) {
    const key = `${scene.id}/${boundary.id}`;
    const target = contentOf(scene, boundary, pass.sources);
    const output = presentBoundary(key, boundary, pass.previous.get(key), target, placed, pass);
    outputs.set(boundary, output);
    pass.outputs.push(output);
  }
  return { id: scene.id, items: stack(scene, outputs), audio: scene.audio };
}

/** Every source the scene's own snapshot places: by its items, and by its boundaries' fallbacks. */
function placedSources(scene: SnapshotScene): ReadonlySet<string> {
  const placed = new Set(scene.items.map((item) => item.sourceId));
  for (const boundary of scene.pending ?? []) {
    for (const item of boundary.fallback) placed.add(item.sourceId);
  }
  return placed;
}

/** The boundary's content in this snapshot. */
function contentOf(
  scene: SnapshotScene,
  boundary: PendingBoundary,
  sources: ReadonlyMap<string, Source>,
): Content {
  const ids = new Set(boundary.content);
  const items = scene.items.filter((item) => ids.has(item.id));
  const placed = [...new Set(items.map((item) => item.sourceId))];
  return {
    key: placed.join(","),
    items,
    sources: placed.flatMap((id) => sources.get(id) ?? []),
  };
}

/** The scene's items with each boundary's items in place of its content, at `at`. */
function stack(
  scene: SnapshotScene,
  outputs: ReadonlyMap<PendingBoundary, BoundaryOutput>,
): readonly Item[] {
  const content = new Set([...outputs.keys()].flatMap((boundary) => boundary.content));
  const items: Item[] = [];
  for (let index = 0; index <= scene.items.length; index += 1) {
    // Each boundary's items go in at its `at`; the scene's own content items they replace are skipped.
    for (const [boundary, output] of outputs) {
      if (Math.min(boundary.at, scene.items.length) === index) items.push(...output.items);
    }
    const item = scene.items[index];
    if (item !== undefined && !content.has(item.id)) items.push(item);
  }
  return items;
}

/**
 * One boundary, back to front: the new content, the kept items of held content over it, and the
 * fallback, hidden unless the content is loading.
 */
function presentBoundary(
  key: string,
  boundary: PendingBoundary,
  shown: Content | undefined,
  target: Content,
  placed: ReadonlySet<string>,
  pass: Pass,
): BoundaryOutput {
  const states = target.sources.map((source) => pass.readiness(source.id));
  const loading = states.some((state) => state !== "ready");
  const holds = loading && boundary.hold === "previous" && !states.includes("failed");
  const held = holds && shown?.key !== target.key ? keptOf(shown, placed) : undefined;
  return {
    key,
    shown: held ?? target,
    items: [
      ...target.items,
      ...(held?.items ?? []).map(heldItem),
      ...boundary.fallback.map((item) => (loading ? item : hidden(item))),
    ],
    held: heldSources(held),
    watched: target.sources.map((source) => source.id),
    signature: [target.key, held?.key, loading].join("|"),
  };
}

/** The sources of the held content's kept items. */
function heldSources(held: Content | undefined): readonly Source[] {
  const kept = new Set(held?.items.map((item) => item.sourceId));
  return held?.sources.filter((source) => kept.has(source.id)) ?? [];
}

/**
 * The shown content with only the items that can be kept: those whose source the new snapshot
 * places nowhere else in the scene. Undefined when nothing of it can be.
 */
function keptOf(shown: Content | undefined, placed: ReadonlySet<string>): Content | undefined {
  const items = (shown?.items ?? []).filter((item) => !placed.has(item.sourceId));
  return shown === undefined || items.length === 0 ? undefined : { ...shown, items };
}

/**
 * A held item under an ID of its own, because the content replacing it is usually the same layer
 * and so has the same item ID. `~` is in no layer ID, and media match an item by its source.
 */
function heldItem(item: Item): Item {
  return { ...item, id: `${item.id}~held` };
}

function hidden(item: Item): Item {
  return item.visible ? { ...item, visible: false } : item;
}
