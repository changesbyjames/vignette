import { stat } from "node:fs/promises";
import { createRequire } from "node:module";
import { extname, isAbsolute, resolve } from "node:path";
import { pathToFileURL } from "node:url";

import { z } from "zod";

import type { ObsPlugin } from "../obs/plugin.js";

/** Any value with an `ObsPlugin`'s member: a plugin executable's path. */
const PluginExportSchema = z.custom<ObsPlugin>(
  (value) => z.object({ binary: z.string().min(1) }).safeParse(value).success,
);
type PluginExport = z.output<typeof PluginExportSchema>;

const ExportedListSchema = z.array(z.unknown());
type ExportedList = z.output<typeof ExportedListSchema>;

/** Every plugin a module exports, directly or inside an exported array; other exports are ignored. */
const PluginModuleSchema = z.looseObject({}).transform((namespace) =>
  Object.values(namespace)
    .flatMap((value): ExportedList => {
      const list = ExportedListSchema.safeParse(value);
      return list.success ? list.data : [value];
    })
    .flatMap((value): readonly PluginExport[] => {
      const plugin = PluginExportSchema.safeParse(value);
      return plugin.success ? [plugin.data] : [];
    }),
);
type PluginModule = z.output<typeof PluginModuleSchema>;

/** URL schemes are at least two characters, so Windows drive letters are treated as paths. */
const URL_SPECIFIER = /^[A-Za-z][A-Za-z\d+.-]+:/u;

/** Extensions of modules, as opposed to plugin executables. */
const MODULE_EXTENSIONS = new Set([".js", ".mjs", ".cjs", ".ts", ".mts"]);

/**
 * Loads the OBS source plugins each `--source` names, in order: a path to a plugin executable, or
 * a module whose exports (including a default export, and arrays) are plugins, such as
 * `@strangecyan/vignette-moq/obs`. A module with none is an error. Relative paths and bare package
 * specifiers resolve from `cwd`.
 */
export async function loadPlugins(
  specifiers: readonly string[],
  cwd: string,
): Promise<readonly ObsPlugin[]> {
  const plugins: ObsPlugin[] = [];
  const seen = new Set<string>();
  for (const specifier of specifiers) {
    for (const plugin of await pluginsOf(specifier, cwd)) {
      // A plugin's binary resolves here, so a missing platform package fails with its name.
      const binary = plugin.binary;
      if (seen.has(binary)) continue;
      seen.add(binary);
      plugins.push({ binary });
    }
  }
  return plugins;
}

/** A path to a file that is not a module is an executable; anything else is a module to import. */
async function pluginsOf(specifier: string, cwd: string): Promise<readonly ObsPlugin[]> {
  const path = isAbsolute(specifier) ? specifier : resolve(cwd, specifier);
  if (!MODULE_EXTENSIONS.has(extname(path).toLowerCase()) && (await isFile(path))) {
    return [{ binary: path }];
  }
  const exported = await importPlugins(specifier, cwd);
  if (exported.length === 0) {
    throw new Error(
      `Source module '${specifier}' exports no OBS source plugins (objects with a binary).`,
    );
  }
  return exported;
}

async function isFile(path: string): Promise<boolean> {
  try {
    return (await stat(path)).isFile();
  } catch {
    return false;
  }
}

async function importPlugins(specifier: string, cwd: string): Promise<PluginModule> {
  try {
    return PluginModuleSchema.parse(
      await import(/* @vite-ignore */ resolveSpecifier(specifier, cwd)),
    );
  } catch (cause) {
    const reason = cause instanceof Error ? cause.message : String(cause);
    throw new Error(`Could not load source module '${specifier}': ${reason}`, { cause });
  }
}

/** URLs pass through; paths resolve against `cwd`; bare specifiers prefer the project's install. */
function resolveSpecifier(specifier: string, cwd: string): string {
  if (URL_SPECIFIER.test(specifier)) return specifier;
  if (specifier.startsWith(".") || isAbsolute(specifier)) {
    return pathToFileURL(resolve(cwd, specifier)).href;
  }
  try {
    return pathToFileURL(createRequire(resolve(cwd, "package.json")).resolve(specifier)).href;
  } catch {
    // Not installed in the project (or exported for `import` only): let Node resolve it.
    return specifier;
  }
}
