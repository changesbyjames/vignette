/**
 * The runtime under test, as a process. Any implementation qualifies that follows the contract:
 *
 * - it takes the stream URL, the obs-websocket URL and a directory for the files OBS loads, from a
 *   command template with `{stream}`, `{obs}` and `{dir}` placeholders, and the source plugins a
 *   case needs from a `{sources}` argument, which becomes `--source <module>` per plugin;
 * - it writes its status to stdout as one JSON object per line on every change, in the shape of
 *   {@link StatusRecordSchema} (`vignette obs --status-json`);
 * - it shuts down on SIGTERM.
 *
 * @module
 */
import { spawn, type ChildProcess } from "node:child_process";
import { chmodSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { createInterface } from "node:readline";

import { z } from "zod";

/** One status line. Unknown fields are ignored, so runtimes may report more. */
export const StatusRecordSchema = z.looseObject({
  phase: z.string(),
  revision: z.looseObject({ desired: z.number().optional(), settled: z.number().optional() }),
  sources: z.record(z.string(), z.string()).default({}),
  sourceErrors: z.record(z.string(), z.string()).default({}),
  error: z.string().optional(),
  connection: z.looseObject({ phase: z.string(), error: z.string().optional() }).optional(),
});
/** One status line. */
export type StatusRecord = z.output<typeof StatusRecordSchema>;

/** Values for a command template's placeholders. */
export interface RuntimeLaunch {
  readonly stream: string;
  readonly obs: string;
  readonly dir: string;
  /** Plugin modules to load, for `{sources}`. */
  readonly sources: readonly string[];
}

/** The stand-in `moq` CLI, made executable (a build leaves it without the bit). */
function fakeMoq(): string {
  const path = fileURLToPath(new URL("fake-moq.js", import.meta.url));
  chmodSync(path, 0o755);
  return path;
}

/** A status condition to wait for, and how to describe it when it times out. */
export interface StatusWait {
  readonly description: string;
  readonly test: (status: StatusRecord) => boolean;
  readonly timeoutMs?: number;
}

interface Waiter {
  readonly wait: StatusWait;
  readonly resolve: (status: StatusRecord) => void;
  readonly reject: (error: Error) => void;
}

/** How much of the runtime's stderr to keep for failure reports. */
const STDERR_LIMIT = 8_000;

/** A running runtime process and its reported statuses. */
export class RuntimeProcess {
  /** Every status it reported, oldest first. */
  readonly statuses: StatusRecord[] = [];
  private readonly child: ChildProcess;
  private readonly waiters = new Set<Waiter>();
  private stderr = "";
  private exit: string | undefined = undefined;
  private readonly exited: Promise<void>;

  private constructor(argv: readonly string[], cwd: string) {
    const [command, ...args] = argv;
    if (command === undefined) throw new Error("The runtime command is empty.");
    this.child = spawn(command, args, {
      cwd,
      stdio: ["ignore", "pipe", "pipe"],
      // `moq` sources relay through the stand-in CLI, so cases need no network and no moq-cli.
      env: { ...process.env, VIGNETTE_MOQ_CLI: fakeMoq() },
    });
    this.exited = new Promise((resolve) => {
      this.child.on("exit", (code, signal) => {
        this.exit = signal === null ? `exited with code ${String(code)}` : `killed by ${signal}`;
        this.failWaiters(new Error(`The runtime ${this.exit} before ${this.pending()}.`));
        resolve();
      });
      this.child.on("error", (error) => {
        this.exit = `failed to start: ${error.message}`;
        this.failWaiters(new Error(`The runtime ${this.exit}`));
        resolve();
      });
    });
    this.child.stderr?.on("data", (chunk: Buffer) => {
      this.stderr = (this.stderr + chunk.toString()).slice(-STDERR_LIMIT);
    });
    if (this.child.stdout !== null) {
      createInterface({ input: this.child.stdout }).on("line", (line) => {
        this.receive(line);
      });
    }
  }

  /** Starts `template` with its placeholders filled in. */
  static start(template: readonly string[], launch: RuntimeLaunch, cwd: string): RuntimeProcess {
    const argv = template.flatMap((argument) =>
      argument === "{sources}"
        ? launch.sources.flatMap((module) => ["--source", module])
        : [
            argument
              .replaceAll("{stream}", launch.stream)
              .replaceAll("{obs}", launch.obs)
              .replaceAll("{dir}", launch.dir),
          ],
    );
    return new RuntimeProcess(argv, cwd);
  }

  /** The latest status, if any. */
  get latest(): StatusRecord | undefined {
    return this.statuses.at(-1);
  }

  /** The tail of its stderr, for failure reports. */
  get log(): string {
    return this.stderr;
  }

  /**
   * Resolves with the first status, from the latest one on, that passes `wait.test`; rejects on
   * timeout or exit.
   */
  waitFor(wait: StatusWait): Promise<StatusRecord> {
    const latest = this.latest;
    if (latest !== undefined && wait.test(latest)) return Promise.resolve(latest);
    if (this.exit !== undefined) {
      return Promise.reject(new Error(`The runtime ${this.exit} before ${wait.description}.`));
    }
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.waiters.delete(waiter);
        const last = JSON.stringify(this.latest ?? null);
        reject(new Error(`Timed out waiting for ${wait.description}; last status ${last}.`));
      }, wait.timeoutMs ?? 20_000);
      const waiter: Waiter = {
        wait,
        resolve: (status) => {
          clearTimeout(timer);
          resolve(status);
        },
        reject: (error) => {
          clearTimeout(timer);
          reject(error);
        },
      };
      this.waiters.add(waiter);
    });
  }

  /** Sends SIGTERM and waits for exit; kills it if it has not exited after `graceMs`. */
  async stop(graceMs = 5_000): Promise<void> {
    if (this.exit !== undefined) return;
    this.child.kill("SIGTERM");
    const timer = setTimeout(() => {
      this.child.kill("SIGKILL");
    }, graceMs);
    await this.exited;
    clearTimeout(timer);
  }

  private receive(line: string): void {
    const status = parseStatus(line);
    if (status === undefined) return;
    this.statuses.push(status);
    for (const waiter of [...this.waiters]) {
      if (!waiter.wait.test(status)) continue;
      this.waiters.delete(waiter);
      waiter.resolve(status);
    }
  }

  private pending(): string {
    return [...this.waiters].map((waiter) => waiter.wait.description).join(", ") || "stopping";
  }

  private failWaiters(error: Error): void {
    for (const waiter of [...this.waiters]) waiter.reject(error);
    this.waiters.clear();
  }
}

/** A status from one stdout line; other lines are ignored. */
function parseStatus(line: string): StatusRecord | undefined {
  try {
    return StatusRecordSchema.safeParse(JSON.parse(line)).data;
  } catch {
    return undefined;
  }
}

/**
 * Splits a command template into arguments at whitespace; double quotes group an argument that
 * contains spaces.
 */
export function splitCommand(template: string): string[] {
  const parts: string[] = [];
  for (const match of template.matchAll(/"([^"]*)"|(\S+)/gu)) {
    parts.push(match[1] ?? match[2] ?? "");
  }
  return parts;
}
