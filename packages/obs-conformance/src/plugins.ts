/**
 * The source plugins cases may ask a runtime to load, by name. A case names plugins rather than
 * modules so a runtime in another language can map each name to its own implementation; the
 * TypeScript runtime loads the module here with `--source`.
 *
 * @module
 */
import { fileURLToPath } from "node:url";

/** Each plugin's OBS module, built next to this file. */
const PLUGIN_MODULES: ReadonlyMap<string, string> = new Map([
  ["probe", fileURLToPath(new URL("plugins/probe-obs.js", import.meta.url))],
]);

/** The module of a named plugin. */
export function pluginModule(name: string): string {
  const module = PLUGIN_MODULES.get(name);
  if (module === undefined) {
    throw new Error(`Unknown plugin '${name}'. Plugins: ${[...PLUGIN_MODULES.keys()].join(", ")}.`);
  }
  return module;
}
