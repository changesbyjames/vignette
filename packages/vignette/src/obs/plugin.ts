import { createRequire } from "node:module";
import { dirname, join } from "node:path";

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
 * The path of an executable shipped in a per-platform npm package, `<prefix>-<os>-<arch>`
 * (`process.platform` and `process.arch`, e.g. `@strangecyan/vignette-obs-darwin-arm64`), under its
 * `bin/` directory. `from` is the `import.meta.url` of the module whose package depends on the
 * platform packages, as `optionalDependencies`, so npm installs only the one for this machine.
 * Throws when it is not installed.
 */
export function platformBinary(from: string, prefix: string, executable: string): string {
  const name = `${prefix}-${process.platform}-${process.arch}`;
  const file = process.platform === "win32" ? `${executable}.exe` : executable;
  try {
    return join(dirname(createRequire(from).resolve(`${name}/package.json`)), "bin", file);
  } catch (cause) {
    throw new Error(
      `${name} is not installed: it carries ${file} for this platform. Reinstall without --no-optional, or this platform has no build.`,
      { cause },
    );
  }
}
