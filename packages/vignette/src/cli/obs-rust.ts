import { spawn } from "node:child_process";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";

import type { ObsCommand } from "./options.js";

/** The npm package carrying the Rust runtime's binary for this platform. */
export function rustRuntimePackage(): string {
  return `@strangecyan/vignette-obs-${process.platform}-${process.arch}`;
}

/**
 * The `vignette-obs` binary: `VIGNETTE_OBS_BINARY`, or the one in this platform's
 * `@strangecyan/vignette-obs-<os>-<arch>` package.
 */
export function rustRuntimeBinary(): string {
  const override = process.env.VIGNETTE_OBS_BINARY;
  if (override !== undefined && override !== "") return override;
  const name = rustRuntimePackage();
  try {
    const manifest = createRequire(import.meta.url).resolve(`${name}/package.json`);
    return join(
      dirname(manifest),
      "bin",
      process.platform === "win32" ? "vignette-obs.exe" : "vignette-obs",
    );
  } catch (cause) {
    throw new Error(
      `--runtime rust needs ${name} installed (or VIGNETTE_OBS_BINARY set to a vignette-obs binary).`,
      { cause },
    );
  }
}

/** The binary's arguments for a `vignette obs` command line: the same flags. */
export function rustRuntimeArguments(command: ObsCommand): string[] {
  const flags: [string, string | undefined][] = [
    ["--obs-url", command.obsUrl],
    ["--password", command.password],
    ["--dir", command.dir],
  ];
  return [
    command.stream,
    ...flags.flatMap(([flag, value]) => (value === undefined ? [] : [flag, value])),
    ...command.sources.flatMap((source) => ["--source", source]),
    ...(command.statusJson ? ["--status-json"] : []),
  ];
}

/**
 * `vignette obs --runtime rust`: runs the Rust runtime with the same flags until `signal` aborts,
 * then asks it to shut down (SIGTERM), which disposes every source while OBS is still connected.
 */
export async function runRustObs(command: ObsCommand, signal: AbortSignal): Promise<void> {
  const child = spawn(rustRuntimeBinary(), rustRuntimeArguments(command), { stdio: "inherit" });
  const stop = () => {
    child.kill("SIGTERM");
  };
  signal.addEventListener("abort", stop, { once: true });
  try {
    await new Promise<void>((resolve, reject) => {
      child.once("error", reject);
      child.once("exit", (code, killed) => {
        // A clean exit, or the shutdown this command asked for, is success; anything else fails.
        if (code === 0 || killed === "SIGTERM" || signal.aborted) resolve();
        else reject(new Error(`vignette-obs exited with ${killed ?? `code ${String(code)}`}.`));
      });
    });
  } finally {
    signal.removeEventListener("abort", stop);
  }
}
