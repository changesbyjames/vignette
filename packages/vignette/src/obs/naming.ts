import { isStableId } from "../core/ids.js";

const PREFIX = "vignette";
const SEPARATOR = "/";

/**
 * The managed name of a show's registry scene, `vignette/<show>`. Every managed input is created
 * in it, disabled, so an input outlives the scene items that place it.
 */
export function registrySceneName(show: string): string {
  return [PREFIX, show].join(SEPARATOR);
}

/** The managed OBS scene name of a show scene, `vignette/<show>/<scene>`. */
export function managedSceneName(show: string, scene: string): string {
  return [PREFIX, show, scene].join(SEPARATOR);
}

/** The managed OBS input name of a show source, `vignette/<show>/<source>`. */
export function managedSourceName(show: string, source: string): string {
  return [PREFIX, show, source].join(SEPARATOR);
}

/**
 * The managed OBS filter name of a channel's filter, `vignette/<show>/<filter>`. Filters are
 * named per input, so the filter ID need only be unique in its channel.
 */
export function managedFilterName(show: string, filter: string): string {
  return [PREFIX, show, filter].join(SEPARATOR);
}

/**
 * Reads a name in a show's namespace: `{ id: undefined }` for the registry scene, `{ id }` for a
 * scene or input (OBS lists scenes and inputs separately, so the list says which). Anything else,
 * including another show's resources and operator-made ones, is `undefined`: never managed.
 */
export function parseManagedName(name: string, show: string): ManagedName | undefined {
  const parts = name.split(SEPARATOR);
  if (parts[0] !== PREFIX || parts[1] !== show) return undefined;
  if (parts.length === 2) return { id: undefined };
  const id = parts[2];
  return parts.length === 3 && id !== undefined && isStableId(id) ? { id } : undefined;
}

/**
 * The show whose namespace a name is in: `<show>` of `vignette/<show>` or `vignette/<show>/<id>`.
 * Undefined for anything else, operator-made names included.
 */
export function managedShowOf(name: string): string | undefined {
  const parts = name.split(SEPARATOR);
  const show = parts[1];
  if (parts[0] !== PREFIX || show === undefined || !isStableId(show)) return undefined;
  if (parts.length === 2) return show;
  const id = parts[2];
  return parts.length === 3 && id !== undefined && isStableId(id) ? show : undefined;
}

/** A name in a show's namespace: the registry scene (`id` undefined), or a scene or input ID. */
export interface ManagedName {
  readonly id: string | undefined;
}
