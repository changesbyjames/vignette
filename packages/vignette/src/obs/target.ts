import { spawn } from "node:child_process";
import { createInterface } from "node:readline";

import { z } from "zod";

import type { StreamMessage } from "../stream/messages.js";
import { encodeStreamMessage } from "../stream/websocket.js";
import type { Target } from "../target/kernel.js";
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
  /** Source plugins besides the built-ins; later ones win per kind. */
  readonly sources?: readonly ObsPlugin[];
  /** The `vignette-obs` runtime binary; default `VIGNETTE_OBS_BINARY`, then this platform's package. */
  readonly binary?: string;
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

/** One status line the runtime writes, as `TargetStatus` with errors as their messages. */
const StatusLineSchema = z.object({
  phase: z.enum(["idle", "downloading-assets", "synchronising", "settled", "error", "disposed"]),
  revision: z.object({ desired: z.number().optional(), settled: z.number().optional() }),
  assets: z.object({ done: z.number(), total: z.number(), failed: z.array(z.string()) }).optional(),
  sources: z.record(z.string(), z.enum(["preparing", "live", "error"])),
  sourceErrors: z.record(z.string(), z.string()),
  error: z.string().optional(),
  connection: z
    .object({
      phase: z.enum(["connecting", "open", "retry-wait", "closed"]),
      error: z.string().optional(),
    })
    .optional(),
});
/** One status line the runtime writes. */
type StatusLine = z.output<typeof StatusLineSchema>;

const JsonSchema = z.json();
type Json = z.output<typeof JsonSchema>;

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
    ...(options.sources ?? []).flatMap((plugin) => ["--source", plugin.binary]),
  ];
  const child = spawn(options.binary ?? obsRuntimeBinary(), args, {
    stdio: ["pipe", "pipe", "inherit"],
  });
  const listeners = new Set<() => void>();
  /** Errors by message, so a status that repeats a failure keeps the same `Error`. */
  const errors = new Map<string, Error>();
  let status: TargetStatus = { phase: "idle", revision: {}, sources: {}, sourceErrors: {} };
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

/** A status line as `TargetStatus`, with each error message as an `Error`. */
function toStatus(line: StatusLine, errorOf: (message: string) => Error): TargetStatus {
  const { connection } = line;
  return {
    phase: line.phase,
    revision: line.revision,
    assets: line.assets,
    sources: line.sources,
    sourceErrors: Object.fromEntries(
      Object.entries(line.sourceErrors).map(([id, message]) => [id, errorOf(message)]),
    ),
    error: line.error === undefined ? undefined : errorOf(line.error),
    connection:
      connection === undefined
        ? undefined
        : {
            phase: connection.phase,
            error: connection.error === undefined ? undefined : errorOf(connection.error),
          },
  };
}

/**
 * Resolves once `revision` (default: the latest desired one) is settled; rejects when it failed or
 * the target stopped first.
 */
function settledFor(
  revision: number | undefined,
  current: () => TargetStatus,
  listeners: Set<() => void>,
): Promise<void> {
  const wanted = revision ?? current().revision.desired;
  return new Promise((resolve, reject) => {
    const check = (): boolean => {
      // Settled at or past the revision; failed at it; or gone for good.
      const status = current();
      const settled = status.revision.settled;
      if (settled !== undefined && (wanted === undefined || settled >= wanted)) {
        resolve();
        return true;
      }
      const failed = status.phase === "error" && status.revision.desired === wanted;
      if (failed || status.phase === "disposed") {
        reject(status.error ?? new Error(`Revision ${String(wanted)} did not settle.`));
        return true;
      }
      return false;
    };
    if (check()) return;
    const listener = () => {
      if (check()) listeners.delete(listener);
    };
    listeners.add(listener);
  });
}

function parseJson(line: string): Json | undefined {
  try {
    return JsonSchema.parse(JSON.parse(line));
  } catch {
    return undefined;
  }
}
