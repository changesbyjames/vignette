import { spawn } from "node:child_process";
import { createInterface } from "node:readline";

import type { StreamMessage } from "../stream/messages.js";
import { encodeStreamMessage } from "../stream/websocket.js";
import type { Target } from "../target/kernel.js";
import { parseJson, settledFor, StatusLineSchema, toStatus } from "../target/status-line.js";
import type { TargetStatus } from "../target/status.js";
import { platformBinary, type ObsPlugin } from "./plugin.js";

/** Options of {@link obsTarget}. Locations come from the stream; these only say where OBS is. */
export interface ObsTargetOptions {
  /** obs-websocket URL. Default `ws://127.0.0.1:4455`. */
  readonly url?: string;
  readonly password?: string;
  /**
   * Keeps the files OBS loads: downloaded assets in `assets/`, plugin files such as text pages in
   * `sources/`. They outlive the target, because OBS reloads its saved inputs whenever it starts.
   * Default `vignette/obs` in the user's cache directory.
   */
  readonly dir?: string;
  /**
   * Whether to put the show's active scene on program. Default `true`; `false` for a show
   * something else puts on air, such as an `obsStack` layer, which never touches the
   * program scene.
   */
  readonly program?: boolean;
  /** Source plugins besides the built-ins; later ones win per kind. */
  readonly sources?: readonly ObsPlugin[];
  /** The `vignette-obs` runtime binary; default `VIGNETTE_OBS_BINARY`, then this platform's package. */
  readonly binary?: string;
  /**
   * Environment variables for the runtime, besides this process's; its plugins inherit them, so
   * an application can tell its plugins its own settings, such as where its relay listens.
   */
  readonly env?: Readonly<Record<string, string>>;
}

/**
 * The `vignette-obs` binary: `VIGNETTE_OBS_BINARY`, or the one in this platform's
 * `@strangecyan/vignette-obs-<os>-<arch>` package.
 */
export function obsRuntimeBinary(): string {
  const override = process.env.VIGNETTE_OBS_BINARY;
  if (override !== undefined && override !== "") return override;
  return platformBinary(import.meta.url, "@strangecyan/vignette-obs", "vignette-obs");
}

/** What the target was stopped by, if anything. */
type Ending = "running" | "disposing" | "exited";

/** How long the runtime may take to dispose its sources and exit before it is killed. */
const EXIT_GRACE_MS = 10_000;

/**
 * Converges OBS to a stream's snapshots, with the Rust OBS runtime (`vignette-obs`) as a child
 * process: stream messages go to its stdin, its status comes back on stdout. It connects when the
 * first snapshot is ready to apply, never touches anything outside `vignette/<show>`, refuses a
 * stream for another show, and reports its websocket as `status.connection`. Closing its stdin,
 * which {@link Target.dispose} does and this process exiting does too, makes it dispose every source
 * while OBS is still connected, then exit.
 */
export function obsTarget(options: ObsTargetOptions = {}): Target {
  const flags: [string, string | undefined][] = [
    ["--obs-url", options.url ?? "ws://127.0.0.1:4455"],
    ["--password", options.password],
    ["--dir", options.dir],
  ];
  const args = [
    "-",
    "--status-json",
    "--quiet",
    ...flags.flatMap(([flag, value]) => (value === undefined ? [] : [flag, value])),
    ...(options.program === false ? ["--no-program"] : []),
    ...(options.sources ?? []).flatMap((plugin) => ["--source", plugin.binary]),
  ];
  const child = spawn(options.binary ?? obsRuntimeBinary(), args, {
    stdio: ["pipe", "pipe", "inherit"],
    env: { ...process.env, ...options.env },
  });
  const listeners = new Set<() => void>();
  /** Errors by message, so a status that repeats a failure keeps the same `Error`. */
  const errors = new Map<string, Error>();
  let status: TargetStatus = {
    phase: "idle",
    revision: {},
    sources: {},
    ready: {},
    sourceErrors: {},
  };
  let ending: Ending = "running";

  const errorOf = (message: string): Error => {
    const known = errors.get(message);
    if (known !== undefined) return known;
    const error = new Error(message);
    errors.set(message, error);
    return error;
  };
  const publish = (next: TargetStatus) => {
    status = next;
    for (const listener of [...listeners]) listener();
  };
  const fail = (error: Error) => {
    publish({ ...status, phase: "error", error });
  };

  createInterface({ input: child.stdout }).on("line", (line) => {
    const parsed = StatusLineSchema.safeParse(parseJson(line));
    if (parsed.success) publish(toStatus(parsed.data, errorOf));
  });
  child.on("error", (error) => {
    ending = "exited";
    fail(new Error(`The OBS runtime could not start: ${error.message}`, { cause: error }));
  });
  const exited = new Promise<void>((resolve) => {
    child.once("exit", (code, signal) => {
      // An exit nobody asked for is a failure; a disposal's is the end of the target.
      const asked = ending === "disposing";
      ending = "exited";
      if (asked) publish({ ...status, phase: "disposed" });
      else fail(new Error(`The OBS runtime exited with ${signal ?? `code ${String(code)}`}.`));
      resolve();
    });
  });
  const write = (message: StreamMessage) => {
    if (ending !== "running" || !child.stdin.writable) return;
    child.stdin.write(`${encodeStreamMessage(message)}\n`);
  };

  return {
    follow(stream) {
      const iterator = stream[Symbol.asyncIterator]();
      let stopped = false;
      void (async () => {
        // Writes each message the stream yields until it ends or `stop`; a failure is status.
        try {
          for (let next = await iterator.next(); !stopped && next.done !== true;) {
            write(next.value);
            next = await iterator.next();
          }
        } catch (cause) {
          fail(cause instanceof Error ? cause : new Error(String(cause)));
        }
      })();
      return () => {
        stopped = true;
        iterator.return?.().catch(() => undefined);
      };
    },
    apply: write,
    get status() {
      return status;
    },
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    settled: (revision) => settledFor(revision, () => status, listeners),
    async dispose() {
      if (ending !== "running") return;
      ending = "disposing";
      child.stdin.end();
      const timer = setTimeout(() => child.kill("SIGKILL"), EXIT_GRACE_MS);
      await exited;
      clearTimeout(timer);
    },
  };
}
