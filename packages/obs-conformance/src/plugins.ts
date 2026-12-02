/**
 * The source plugins cases may ask a runtime to load, by name: each an executable the runtime runs
 * with `--source`, which `{sources}` in a runtime template passes.
 *
 * - `probe`: the conformance probe (`crates/vignette-obs-probe`), `VIGNETTE_PROBE_BINARY` or the
 *   workspace's `target/release` build.
 * - `moq`: `@strangecyan/vignette-moq`'s plugin, from its platform package. The harness runs it
 *   against a stand-in `moq` CLI (`fake-moq.ts`).
 *
 * @module
 */
import { existsSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

import { moqObs } from "@strangecyan/vignette-moq/obs";

const WORKSPACE = fileURLToPath(new URL("../../..", import.meta.url));
const EXE = process.platform === "win32" ? ".exe" : "";

function probeBinary(): string {
  const override = process.env.VIGNETTE_PROBE_BINARY;
  if (override !== undefined && override !== "") return override;
  const built = join(WORKSPACE, "target", "release", `vignette-obs-probe${EXE}`);
  if (existsSync(built)) return built;
  throw new Error(
    `The probe plugin is not built: run cargo build --release -p vignette-obs-probe, or set VIGNETTE_PROBE_BINARY.`,
  );
}

/** Each plugin's executable, resolved when a case asks for it. */
const PLUGINS: ReadonlyMap<string, () => string> = new Map([
  ["probe", probeBinary],
  ["moq", () => moqObs.binary],
]);

/** The executable of a named plugin. */
export function pluginBinary(name: string): string {
  const binary = PLUGINS.get(name);
  if (binary === undefined) {
    throw new Error(`Unknown plugin '${name}'. Plugins: ${[...PLUGINS.keys()].join(", ")}.`);
  }
  return binary();
}
