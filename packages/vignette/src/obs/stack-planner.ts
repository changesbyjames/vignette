import { managedSceneName, managedShowOf } from "./naming.js";
import type { ObsJsonObject } from "./operations.js";

/** One layer of a stack as the planner sees it: its show, that show's scenes, and the one shown. */
export interface ObsStackPlannedLayer {
  readonly show: string;
  /** The scene IDs of the snapshot its target last settled, in snapshot order. */
  readonly scenes: readonly string[];
  /** The scene shown: the snapshot's `activeScene`, else its first scene. */
  readonly active: string;
}

/** One item of the stack's scene, as `GetSceneItemList` reports it. */
export interface ObservedObsStackItem {
  readonly sceneItemId: number;
  readonly sceneItemIndex: number;
  readonly sourceName: string;
  readonly sceneItemEnabled: boolean;
}

/** What the stack planner reads of OBS. */
export interface ObservedObsStack {
  /** Every scene name OBS has. */
  readonly scenes: readonly string[];
  /** The stack scene's items, bottom first; undefined while the scene does not exist. */
  readonly items?: readonly ObservedObsStackItem[];
  /** The scene on program, when OBS reports one. */
  readonly program?: string;
}

/** What the stack planner converges. */
export interface ObsStackPlannerInput {
  /** The stack's scene, `vignette/<stack>`. */
  readonly scene: string;
  /** The layers, bottom first. */
  readonly layers: readonly ObsStackPlannedLayer[];
  readonly observed: ObservedObsStack;
  /** Whether to put the stack's scene on program, once something is in it. */
  readonly program: boolean;
  /**
   * The shows whose scenes stay: every other show's (`vignette/<show>` and the scenes under it)
   * are removed, and OBS frees their inputs with the last scene placing them. The stack's own
   * scene always stays. Undefined removes nothing.
   */
  readonly keep?: ReadonlySet<string>;
}

/** One obs-websocket request of a stack plan, executed in order. */
export interface ObsStackRequest {
  readonly requestType: string;
  readonly requestData: ObsJsonObject;
}

/** An item the stack's scene should have: a show's scene, nested, enabled while it is shown. */
interface DesiredItem {
  readonly sourceName: string;
  readonly enabled: boolean;
}

/**
 * Plans one step towards the stack's scene nesting every layer's scenes, bottom layer first, each
 * layer showing only its active scene. Pure. An empty plan means converged; otherwise execute it,
 * observe again and plan again. Ordering waits for a step without creates or removes, because
 * indices are only meaningful once the scene holds exactly the items it should.
 *
 * The stack's scene is managed whole: an item in it that no layer places is removed, whoever
 * added it. Nothing outside it is touched; a layer's scenes are its own target's to converge.
 */
export function planObsStack(input: ObsStackPlannerInput): readonly ObsStackRequest[] {
  const { scene, observed } = input;
  const existing = new Set(observed.scenes);
  // A layer's scene is nested only once its target has made it.
  const desired = input.layers.flatMap((layer) =>
    layer.scenes.flatMap((id): DesiredItem[] => {
      const sourceName = managedSceneName(layer.show, id);
      return existing.has(sourceName) ? [{ sourceName, enabled: id === layer.active }] : [];
    }),
  );
  if (observed.items === undefined) {
    // A new scene takes its items in order, each on top of the last.
    const create: ObsStackRequest = {
      requestType: "CreateScene",
      requestData: { sceneName: scene },
    };
    const items = desired.map((item) => createItem(scene, item));
    return [create, ...items, ...programRequests(input, desired), ...pruneRequests(input, desired)];
  }
  const wanted = new Map(desired.map((item) => [item.sourceName, item]));
  const seen = new Set<string>();
  const removes: ObsStackRequest[] = [];
  const kept: ObservedObsStackItem[] = [];
  for (const item of [...observed.items].sort(byIndex)) {
    // Anything not placed, and every repeat of an item that is, goes.
    if (!wanted.has(item.sourceName) || seen.has(item.sourceName)) {
      removes.push({
        requestType: "RemoveSceneItem",
        requestData: { sceneName: scene, sceneItemId: item.sceneItemId },
      });
      continue;
    }
    seen.add(item.sourceName);
    kept.push(item);
  }
  const creates = desired
    .filter((item) => !seen.has(item.sourceName))
    .map((item) => createItem(scene, item));
  // Show before hiding, so a layer switching scenes never shows neither.
  const toggles = kept.flatMap((item) => {
    const enabled = wanted.get(item.sourceName)?.enabled ?? false;
    if (item.sceneItemEnabled === enabled) return [];
    const requestData = {
      sceneName: scene,
      sceneItemId: item.sceneItemId,
      sceneItemEnabled: enabled,
    };
    return [{ requestType: "SetSceneItemEnabled", requestData, enabled }];
  });
  toggles.sort((left, right) => Number(right.enabled) - Number(left.enabled));
  const enables = toggles.map(({ requestType, requestData }) => ({ requestType, requestData }));
  const structural = removes.length > 0 || creates.length > 0;
  const ordering = structural ? [] : orderRequests(scene, kept, desired);
  const program = programRequests(input, desired);
  return [
    ...creates,
    ...enables,
    ...removes,
    ...ordering,
    ...program,
    ...pruneRequests(input, desired),
  ];
}

/** Places a show's scene in the stack's scene, enabled while it is shown. */
function createItem(scene: string, item: DesiredItem): ObsStackRequest {
  return {
    requestType: "CreateSceneItem",
    requestData: {
      sceneName: scene,
      sourceName: item.sourceName,
      sceneItemEnabled: item.enabled,
    },
  };
}

/** Moves every item to its place when the scene's order differs from the layers'. */
function orderRequests(
  scene: string,
  kept: readonly ObservedObsStackItem[],
  desired: readonly DesiredItem[],
): readonly ObsStackRequest[] {
  const ordered = kept.every((item, index) => item.sourceName === desired[index]?.sourceName);
  if (ordered) return [];
  const ids = new Map(kept.map((item) => [item.sourceName, item.sceneItemId]));
  return desired.flatMap((item, sceneItemIndex) => {
    const sceneItemId = ids.get(item.sourceName);
    if (sceneItemId === undefined) return [];
    return [
      {
        requestType: "SetSceneItemIndex",
        requestData: { sceneName: scene, sceneItemId, sceneItemIndex },
      },
    ];
  });
}

/** Puts the stack's scene on program, when asked to and something is in it. */
function programRequests(
  input: ObsStackPlannerInput,
  desired: readonly DesiredItem[],
): readonly ObsStackRequest[] {
  if (!input.program || desired.length === 0 || input.observed.program === input.scene) return [];
  return [{ requestType: "SetCurrentProgramScene", requestData: { sceneName: input.scene } }];
}

/**
 * Removes the scenes of every show not kept: last, and while the stack is to go on program only
 * once something is in it to put there, so a scene on program is not removed for nothing. A
 * show's registry scene goes with the rest.
 */
function pruneRequests(
  input: ObsStackPlannerInput,
  desired: readonly DesiredItem[],
): readonly ObsStackRequest[] {
  const { keep } = input;
  if (keep === undefined) return [];
  const waiting = input.program && input.observed.program !== input.scene && desired.length === 0;
  if (waiting) return [];
  const own = managedShowOf(input.scene);
  return input.observed.scenes.flatMap((sceneName) => {
    const show = managedShowOf(sceneName);
    if (show === undefined || show === own || keep.has(show)) return [];
    return [{ requestType: "RemoveScene", requestData: { sceneName } }];
  });
}

function byIndex(left: ObservedObsStackItem, right: ObservedObsStackItem): number {
  return left.sceneItemIndex - right.sceneItemIndex;
}
