import { type ChildProcessByStdio, spawn } from "node:child_process";
import { createInterface } from "node:readline";
import type { Readable, Writable } from "node:stream";

import type { StreamMessage } from "../stream/messages.js";
import type { Target } from "../target/kernel.js";
import { parseJson, settledFor, toStatus } from "../target/status-line.js";
import type { TargetStatus } from "../target/status.js";
import {
  type ConfigureMessage,
  type Hello,
  OutboundSchema,
  type OutputState,
  PROTOCOL,
  type ProgramConfig,
  type StatsReport,
} from "./protocol.js";

/**
 * A source plugin for the native runtime: an executable speaking its process plugin protocol
 * (`vignette_native_process::plugin::serve` in Rust). The same shape as an `ObsPlugin`, so one
 * executable that serves both runtimes is one value.
 */
export interface NativePlugin {
  /** The plugin executable's path. */
  readonly binary: string;
}

/** When the runtime is started again after it exits unasked, or stops reporting. */
export interface NativeRestartOptions {
  /** The first delay; it doubles per restart up to `maximumMs`. Default 1000. */
  readonly initialMs?: number;
  /** Default 30 000. */
  readonly maximumMs?: number;
  /** A run this long resets the delay. Default 60 000. */
  readonly healthyMs?: number;
  /**
   * With statistics on, silence this long means the runtime is stuck, and it is killed and started
   * again. Default three statistics intervals, at least 10 000.
   */
  readonly stallMs?: number;
}

/** Options of {@link nativeTarget}. */
export interface NativeTargetOptions {
  /**
   * The `vignette-native` executable (inside its app bundle on macOS); default
   * `VIGNETTE_NATIVE_BINARY`. It is not installed with this package: applications ship or download
   * a platform's release archive.
   */
  readonly binary?: string;
  /** Where it keeps downloaded assets and the files sources write. Default `vignette/native` in the user's cache directory. */
  readonly dir?: string;
  /** Source plugins besides the built-ins; later ones win per kind. */
  readonly sources?: readonly NativePlugin[];
  /** Environment variables for the runtime, besides this process's; its plugins inherit them. */
  readonly env?: Readonly<Record<string, string>>;
  /** More arguments, such as `--no-web`. */
  readonly args?: readonly string[];
  /** How to encode and where to publish, until {@link NativeTarget.configure} says otherwise. */
  readonly program?: ProgramConfig;
  /** How often the runtime reports {@link StatsReport}s, in seconds. Default 5; 0 for none. */
  readonly statsSeconds?: number;
  /** When to start the runtime again; `false` never does. */
  readonly restart?: NativeRestartOptions | false;
  /** How long the runtime may take to dispose its sources and exit before it is killed. Default 10 000. */
  readonly exitGraceMs?: number;
}

/** Where the runtime's process is. */
export type ProcessPhase = "starting" | "running" | "restarting" | "failed" | "stopped";

/** The runtime's process: where it is, its ID, how often it was started again and why it last ended. */
export interface NativeProcessState {
  readonly phase: ProcessPhase;
  readonly pid?: number;
  readonly restarts: number;
  /** What the running runtime said of itself. */
  readonly hello?: Hello;
  readonly lastExit?: string;
}

/**
 * The native runtime as a target: a `Target` whose medium is `vignette-native`, running as a child
 * process, that also encodes and publishes the program as {@link configure} says.
 */
export interface NativeTarget extends Target {
  /**
   * Encode and publish as `program` says from now on: outputs no longer named finish, new ones open,
   * unchanged ones carry on; another encoding restarts the encoder. The sources are untouched.
   */
  configure(program: ProgramConfig): void;
  /** Every output's state, by ID in the configuration's order. */
  readonly outputs: Readonly<Record<string, OutputState>>;
  /** The latest statistics, once the runtime has reported. */
  readonly stats: StatsReport | undefined;
  /** The runtime's process. */
  readonly process: NativeProcessState;
}

/** The `vignette-native` executable `VIGNETTE_NATIVE_BINARY` names. */
export function nativeRuntimeBinary(): string {
  const binary = process.env.VIGNETTE_NATIVE_BINARY;
  if (binary === undefined || binary === "") {
    throw new Error(
      "No native runtime: pass `binary`, or set VIGNETTE_NATIVE_BINARY to the vignette-native executable.",
    );
  }
  return binary;
}

/** One layer's stream, as far as a new run needs it: the setup and the latest update. */
interface LayerReplay {
  setup?: StreamMessage;
  update?: StreamMessage;
}

/** What converges a new run of the runtime: the configuration, the layers, each one's stream. */
interface Replay {
  configure: string | undefined;
  /** The layers set, if any were; a runtime starts with the plain one, `""`. */
  layers: readonly string[] | undefined;
  readonly streams: Map<string, LayerReplay>;
}

/** How the runtime runs, from the options with their defaults. */
export interface Settings {
  readonly binary: string;
  readonly args: readonly string[];
  readonly env: Readonly<Record<string, string>> | undefined;
  readonly restart: Required<NativeRestartOptions> | undefined;
  readonly statsSeconds: number;
  readonly exitGraceMs: number;
}

/** A status change, a process change, or both. */
interface Changes {
  readonly status?: TargetStatus;
  readonly process?: Partial<NativeProcessState>;
}

type RuntimeChild = ChildProcessByStdio<Writable, Readable, null>;

const IDLE: TargetStatus = {
  phase: "idle",
  revision: {},
  sources: {},
  ready: {},
  sourceErrors: {},
};

/** The command line: stdin's control protocol, then where it keeps files, its plugins and more. */
function argsOf(options: NativeTargetOptions): string[] {
  const args = ["-", "--control", "--quiet"];
  if (options.dir !== undefined) args.push("--dir", options.dir);
  for (const plugin of options.sources ?? []) args.push("--source", plugin.binary);
  return [...args, ...(options.args ?? [])];
}

/** The restart policy with its defaults, or none when restarts are off. */
function restartOf(
  options: NativeTargetOptions,
  statsSeconds: number,
): Required<NativeRestartOptions> | undefined {
  if (options.restart === false) return undefined;
  const restart = options.restart ?? {};
  return {
    initialMs: restart.initialMs ?? 1000,
    maximumMs: restart.maximumMs ?? 30_000,
    healthyMs: restart.healthyMs ?? 60_000,
    stallMs: restart.stallMs ?? Math.max(statsSeconds * 3000, 10_000),
  };
}

/** How the runtime runs, from the options with their defaults. */
export function settingsOf(options: NativeTargetOptions): Settings {
  const statsSeconds = options.statsSeconds ?? 5;
  return {
    binary: options.binary ?? nativeRuntimeBinary(),
    args: argsOf(options),
    env: options.env,
    restart: restartOf(options, statsSeconds),
    statsSeconds,
    exitGraceMs: options.exitGraceMs ?? 10_000,
  };
}

/**
 * Renders a stream's snapshots with the native runtime, as a child process speaking its control
 * protocol: stream messages and the program's configuration go to its stdin, and its status, output
 * states and statistics come back on stdout. When it exits unasked, or stops reporting while
 * statistics are on, it is started again after a backoff and given the configuration, the setup and
 * the latest update again, so its sources come back by themselves; meanwhile its status is `error`,
 * saying so. {@link Target.dispose} closes its stdin: it disposes every source and finishes its
 * outputs, then exits.
 */
export function nativeTarget(options: NativeTargetOptions = {}): NativeTarget {
  return new NativeRuntimeTarget(settingsOf(options), options.program);
}

/**
 * The native runtime's process, driven over its control protocol: a `Target` for its plain layer,
 * `""`, and the layers {@link nativeStack} sets.
 */
export class NativeRuntimeTarget implements NativeTarget {
  private readonly settings: Settings;
  private readonly listeners = new Set<() => void>();
  /** Errors by message, so a status that repeats a failure keeps the same `Error`. */
  private readonly errors = new Map<string, Error>();
  private readonly replay: Replay = { configure: undefined, layers: undefined, streams: new Map() };
  /** Every layer's status but the plain layer's, by ID, bottom first. */
  private layerStatuses: ReadonlyMap<string, TargetStatus> = new Map();
  private readonly watchdog: ReturnType<typeof setInterval> | undefined = undefined;
  private currentStatus: TargetStatus = IDLE;
  private currentOutputs: Readonly<Record<string, OutputState>> = {};
  private currentStats: StatsReport | undefined = undefined;
  private processState: NativeProcessState = { phase: "starting", restarts: 0 };
  private child: RuntimeChild | undefined = undefined;
  private exited: Promise<void> = Promise.resolve();
  private disposing = false;
  private heardAt = Date.now();
  private startedAt = Date.now();
  private attempt = 0;
  private restartTimer: ReturnType<typeof setTimeout> | undefined = undefined;

  constructor(settings: Settings, program: ProgramConfig | undefined) {
    this.settings = settings;
    // Statistics are asked for with the first configuration, so there always is one.
    this.replay.configure = this.configureLine(program ?? { outputs: [] });
    if (settings.restart !== undefined && settings.statsSeconds > 0) {
      this.watchdog = setInterval(() => {
        this.checkStall();
      }, 1000);
      this.watchdog.unref();
    }
    this.start();
  }

  get status(): TargetStatus {
    return this.currentStatus;
  }

  get outputs(): Readonly<Record<string, OutputState>> {
    return this.currentOutputs;
  }

  get stats(): StatsReport | undefined {
    return this.currentStats;
  }

  get process(): NativeProcessState {
    return this.processState;
  }

  /** Layer `id`'s status: the plain layer's for `""`. */
  layerStatus(id: string): TargetStatus | undefined {
    return id === "" ? this.currentStatus : this.layerStatuses.get(id);
  }

  follow(stream: AsyncIterable<StreamMessage>): () => void {
    const iterator = stream[Symbol.asyncIterator]();
    let stopped = false;
    void (async () => {
      // Sends each message the stream yields until it ends or `stop`; a failure is status.
      try {
        for (let next = await iterator.next(); !stopped && next.done !== true;) {
          this.apply(next.value);
          next = await iterator.next();
        }
      } catch (cause) {
        const error = cause instanceof Error ? cause : new Error(String(cause));
        this.publish({ status: { ...this.currentStatus, phase: "error", error } });
      }
    })();
    return () => {
      stopped = true;
      iterator.return?.().catch(() => undefined);
    };
  }

  apply(message: StreamMessage): void {
    this.applyLayer("", message);
  }

  /** Sends one message of layer `id`'s stream; one for a layer not set is dropped. */
  applyLayer(id: string, message: StreamMessage): void {
    if (this.disposing || !this.hasLayer(id)) return;
    const replay = this.replay.streams.get(id) ?? {};
    if (message.kind === "setup") {
      replay.setup = message;
      replay.update = undefined;
    } else if (message.kind === "update") {
      replay.update = message;
    }
    this.replay.streams.set(id, replay);
    this.write(streamLine(id, message));
  }

  /**
   * Stacks these layers, bottom first, each a show of its own: a new ID starts a layer, a missing
   * one stops. The runtime starts with one layer, `""`.
   */
  setLayers(ids: readonly string[]): void {
    if (this.disposing) return;
    const layers = [...new Set(ids)];
    this.replay.layers = layers;
    for (const id of this.replay.streams.keys()) {
      if (!layers.includes(id)) this.replay.streams.delete(id);
    }
    this.layerStatuses = new Map(
      layers.filter((id) => id !== "").map((id) => [id, this.layerStatuses.get(id) ?? IDLE]),
    );
    this.write(JSON.stringify({ type: "layers", layers }));
    this.notify();
  }

  private hasLayer(id: string): boolean {
    return this.replay.layers === undefined ? id === "" : this.replay.layers.includes(id);
  }

  configure(program: ProgramConfig): void {
    if (this.disposing) return;
    const line = this.configureLine(program);
    this.replay.configure = line;
    this.write(line);
  }

  subscribe(listener: () => void): () => void {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  }

  settled(revision?: number): Promise<void> {
    return settledFor(revision, () => this.currentStatus, this.listeners);
  }

  async dispose(): Promise<void> {
    if (this.disposing) return;
    this.disposing = true;
    clearTimeout(this.restartTimer);
    clearInterval(this.watchdog);
    const running = this.child;
    if (running !== undefined) {
      running.stdin.end();
      const timer = setTimeout(() => running.kill("SIGKILL"), this.settings.exitGraceMs);
      await this.exited;
      clearTimeout(timer);
    }
    this.publish({
      status: { ...this.currentStatus, phase: "disposed" },
      process: { phase: "stopped", pid: undefined },
    });
  }

  private configureLine(program: ProgramConfig): string {
    const message: ConfigureMessage = { type: "configure", ...program };
    const { statsSeconds } = this.settings;
    return JSON.stringify(statsSeconds > 0 ? { ...message, statsSeconds } : message);
  }

  private write(line: string): void {
    const child = this.child;
    if (child === undefined || !child.stdin.writable) return;
    child.stdin.write(`${line}\n`);
  }

  private publish(changes: Changes): void {
    if (changes.status !== undefined) this.currentStatus = changes.status;
    if (changes.process !== undefined)
      this.processState = { ...this.processState, ...changes.process };
    this.notify();
  }

  private notify(): void {
    for (const listener of [...this.listeners]) listener();
  }

  private errorOf(message: string): Error {
    const known = this.errors.get(message);
    if (known !== undefined) return known;
    const error = new Error(message);
    this.errors.set(message, error);
    return error;
  }

  /** One line the runtime wrote; anything that is not a protocol message is ignored. */
  private receive(line: string): void {
    const parsed = OutboundSchema.safeParse(parseJson(line));
    if (!parsed.success) return;
    this.heardAt = Date.now();
    const message = parsed.data;
    // Each message replaces what it reports.
    switch (message.type) {
      case "hello":
        this.hello(message);
        break;
      case "status":
        this.receiveStatus(
          message.layer,
          toStatus(message.status, (text) => this.errorOf(text)),
        );
        break;
      case "outputs":
        this.currentOutputs = message.outputs;
        this.notify();
        break;
      case "stats":
        this.currentStats = message.stats;
        this.notify();
        break;
    }
  }

  /** A layer's status: the plain layer's is the target's own; a layer dropped meanwhile stays dropped. */
  private receiveStatus(layer: string | undefined, status: TargetStatus): void {
    if (layer === undefined || layer === "") {
      this.publish({ status });
      return;
    }
    if (!this.layerStatuses.has(layer)) return;
    this.layerStatuses = new Map(this.layerStatuses).set(layer, status);
    this.notify();
  }

  private hello(hello: Hello): void {
    if (hello.protocol !== PROTOCOL) {
      console.warn(
        `vignette-native speaks protocol ${String(hello.protocol)}, this driver ${String(PROTOCOL)}: messages may be misread.`,
      );
    }
    this.publish({ process: { phase: "running", hello } });
  }

  /** Starts a run of the runtime, and replays what converges it. */
  private start(): void {
    this.restartTimer = undefined;
    this.startedAt = Date.now();
    this.heardAt = Date.now();
    const { binary, args, env } = this.settings;
    const child = spawn(binary, args, {
      stdio: ["pipe", "pipe", "inherit"],
      env: { ...process.env, ...env },
    });
    this.child = child;
    this.publish({ process: { phase: "starting", pid: child.pid, hello: undefined } });
    if (this.processState.restarts > 0) {
      const phase = this.replay.streams.get("")?.update === undefined ? "idle" : "synchronising";
      this.publish({ status: { ...this.currentStatus, phase } });
    }
    createInterface({ input: child.stdout }).on("line", (line) => {
      this.receive(line);
    });
    // Writing to a runtime that has just died is an EPIPE; its exit is handled below.
    child.stdin.on("error", () => undefined);
    this.exited = new Promise((resolve) => {
      let ended = false;
      const end = (reason: string) => {
        if (ended) return;
        ended = true;
        if (this.child === child) this.child = undefined;
        resolve();
        if (!this.disposing) this.failed(reason);
      };
      child.once("error", (error) => {
        end(`could not start: ${error.message}`);
      });
      child.once("exit", (code, signal) => {
        end(`exited with ${signal ?? `code ${String(code)}`}`);
      });
    });
    const { configure, layers, streams } = this.replay;
    if (configure !== undefined) this.write(configure);
    if (layers !== undefined) this.write(JSON.stringify({ type: "layers", layers }));
    for (const [id, { setup, update }] of streams) {
      for (const message of [setup, update]) {
        if (message !== undefined) this.write(streamLine(id, message));
      }
    }
  }

  /** A run ended unasked: what it reported no longer holds; start again after a backoff, if restarts are on. */
  private failed(reason: string): void {
    this.currentStats = undefined;
    this.currentOutputs = Object.fromEntries(
      Object.entries(this.currentOutputs).map(([id, state]) => [
        id,
        { ...state, phase: "retry-wait" as const, error: `the native runtime ${reason}` },
      ]),
    );
    const restart = this.settings.restart;
    if (restart === undefined) {
      this.publish({
        status: {
          ...this.currentStatus,
          phase: "error",
          error: new Error(`The native runtime ${reason}.`),
        },
        process: { phase: "failed", pid: undefined, lastExit: reason },
      });
      return;
    }
    if (Date.now() - this.startedAt >= restart.healthyMs) this.attempt = 0;
    this.attempt += 1;
    const delay = Math.min(restart.initialMs * 2 ** (this.attempt - 1), restart.maximumMs);
    // What every layer settled no longer holds either.
    this.layerStatuses = new Map(
      [...this.layerStatuses].map(([id, status]) => [
        id,
        { ...IDLE, phase: "error", revision: { desired: status.revision.desired } },
      ]),
    );
    this.publish({
      status: {
        ...IDLE,
        phase: "error",
        revision: { desired: this.currentStatus.revision.desired },
        error: new Error(`The native runtime ${reason}; starting it again.`),
      },
      process: {
        phase: "restarting",
        pid: undefined,
        restarts: this.processState.restarts + 1,
        lastExit: reason,
      },
    });
    this.restartTimer = setTimeout(() => {
      this.start();
    }, delay);
  }

  /** Silence while statistics are on means the runtime is stuck: kill it, and it starts again. */
  private checkStall(): void {
    const stall = this.settings.restart?.stallMs;
    const child = this.child;
    if (stall === undefined || child === undefined || this.processState.phase !== "running") return;
    if (Date.now() - this.heardAt <= stall) return;
    console.warn(`vignette-native reported nothing for ${String(stall)} ms: starting it again.`);
    child.kill("SIGKILL");
  }
}

/** A stream message's line: for the plain layer without `layer`, as protocol 1 had it. */
function streamLine(layer: string, message: StreamMessage): string {
  return JSON.stringify(
    layer === "" ? { type: "stream", message } : { type: "stream", layer, message },
  );
}
