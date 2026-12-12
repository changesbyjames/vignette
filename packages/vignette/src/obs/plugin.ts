import { existsSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

/**
 * An OBS source plugin: an executable that renders one or more source kinds for the OBS runtime,
 * speaking its plugin protocol over stdio (see the `vignette-obs` crate's `process_plugin`). Plugins
 * are written in Rust; `vignette_obs::process_plugin::serve` turns one into an executable.
 *
 * A plugin package exports one of these, e.g. `moqObs` from `@strangecyan/vignette-moq/obs`, whose
 * `binary` it resolves with {@link platformBinary}.
 */
export interface ObsPlugin {
  /** The plugin executable's path. */
  readonly binary: string;
}

/**
 * Resolve an executable for this machine relative to a module's `import.meta.url`.
 * A relative prefix such as `../bin` selects `../bin/<platform>-<arch>/<executable>` beside
 * the module. A package prefix selects the optional `<prefix>-<platform>-<arch>` dependency
 * and its `bin/` directory. Windows executables receive a `.exe` suffix.
 */
export function platformBinary(from: string, prefix: string, executable: string): string {
  const platform = `${process.platform}-${process.arch}`;
  const file = process.platform === "win32" ? `${executable}.exe` : executable;
  if (prefix.startsWith("./") || prefix.startsWith("../")) {
    const path = join(dirname(fileURLToPath(from)), prefix, platform, file);
    if (!existsSync(path)) {
      throw new Error(`No bundled ${file} for ${platform} at ${path}.`);
    }
    return path;
  }
  const name = `${prefix}-${platform}`;
  try {
    return join(dirname(createRequire(from).resolve(`${name}/package.json`)), "bin", file);
  } catch (cause) {
    throw new Error(
      `${name} is not installed: it carries ${file} for this platform. Reinstall without --no-optional, or this platform has no build.`,
      { cause },
    );
  }
}
