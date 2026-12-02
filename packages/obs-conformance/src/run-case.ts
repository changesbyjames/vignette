/**
 * Runs one case fixture against a runtime process: serves the stream, starts the runtime against
 * a fake (or real) OBS, performs each step, waits for the runtime to settle and OBS to go quiet,
 * and reads back what the step left.
 *
 * @module
 */
import { mkdtemp, realpath, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";

import type { Snapshot } from "@strangecyan/vignette";
import type { OBSWebSocket } from "obs-websocket-js";
import { z } from "zod";

import type {
  CaseFixture,
  Command,
  StatusExpectation,
  StepExpectation,
  StepFixture,
} from "./fixture.js";
import { FakeObsServer, type LoggedRequest } from "./obs-server.js";
import { pluginBinary } from "./plugins.js";
import { RuntimeProcess, type StatusRecord, type StatusWait } from "./runtime.js";
import {
  connectClient,
  dumpObs,
  inScope,
  normalizeObject,
  request,
  type DumpContext,
} from "./state.js";
import { StreamServer } from "./stream-server.js";

/** A real OBS to run against instead of the fake. */
export interface RealObs {
  readonly url: string;
  readonly password?: string;
}

/** How to run cases. */
export interface RunOptions {
  /** The runtime's command template, with `{stream}`, `{obs}` and `{dir}` placeholders. */
  readonly runtime: readonly string[];
  /** The runtime's working directory. */
  readonly cwd: string;
  /** Where the case assets are. */
  readonly assetsDir: string;
  readonly realObs?: RealObs;
  /** Reports progress. */
  readonly log?: (line: string) => void;
}

/** A case that ran: what each step left. */
export interface CaseRan {
  readonly kind: "ran";
  readonly steps: readonly StepExpectation[];
}

/** A case that cannot run here, and why. */
export interface CaseSkipped {
  readonly kind: "skipped";
  readonly reason: string;
}

/** What running a case produced: each step's result, or why the case cannot run here. */
export type CaseRun = CaseRan | CaseSkipped;

/** A case that stopped part-way: the steps it finished, and the runtime's log. */
export class CaseRunError extends Error {
  readonly steps: readonly StepExpectation[];
  readonly runtimeLog: string;

  constructor(
    message: string,
    steps: readonly StepExpectation[],
    runtimeLog: string,
    cause: unknown,
  ) {
    super(message, { cause });
    this.steps = steps;
    this.runtimeLog = runtimeLog;
  }
}

/** One-shot requests: they change nothing a dump sees, so the harness records them. */
const ONE_SHOT_REQUESTS = new Set([
  "TriggerMediaInputAction",
  "PressInputPropertiesButton",
  "CallVendorRequest",
]);

/** How long the runtime must send nothing before a step's state is read. */
const QUIET_MS = 400;
/** How long a step may take to settle and go quiet. */
const STEP_TIMEOUT_MS = 30_000;

/** Why a case cannot run against a real OBS, if it cannot. */
function realObsBlocker(fixture: CaseFixture): string | undefined {
  if (fixture.fake !== undefined) return "it configures the fake OBS";
  if (fixture.fakeOnly !== undefined) return fixture.fakeOnly;
  const step = fixture.steps.find(
    (candidate) => candidate.kind === "fail" || candidate.kind === "outage",
  );
  return step === undefined ? undefined : `it has a '${step.kind}' step`;
}

/** Runs a case and returns what each step left. */
export async function runCase(fixture: CaseFixture, options: RunOptions): Promise<CaseRun> {
  if (options.realObs !== undefined) {
    const blocker = realObsBlocker(fixture);
    if (blocker !== undefined) return { kind: "skipped", reason: `fake OBS only: ${blocker}` };
  }
  const run = await CaseRunner.start(fixture, options);
  try {
    return { kind: "ran", steps: await run.steps() };
  } finally {
    await run.close();
  }
}

/** The servers, clients and runtime of one case run. */
class CaseRunner {
  private readonly results: StepExpectation[] = [];
  private runtime: RuntimeProcess;
  private revision = 0;
  private setupPublished = false;

  private constructor(
    private readonly fixture: CaseFixture,
    private readonly options: RunOptions,
    private readonly fake: FakeObsServer | undefined,
    private readonly stream: StreamServer,
    private readonly operator: OBSWebSocket,
    private readonly context: DumpContext,
  ) {
    this.runtime = this.startRuntime();
  }

  /**
   * Starts the fake OBS (unless a real one is given), the stream server and an operator client;
   * the runtime starts with the runner.
   */
  static async start(fixture: CaseFixture, options: RunOptions): Promise<CaseRunner> {
    const fake =
      options.realObs === undefined ? await FakeObsServer.start(fixture.fake) : undefined;
    const stream = await StreamServer.start(options.assetsDir);
    const dir = await realpath(await mkdtemp(join(tmpdir(), "obs-conformance-")));
    try {
      // The operator connects to the fake's operator path, or to the real OBS, which it cleans.
      const operatorUrl = fake?.operatorUrl ?? options.realObs?.url ?? "";
      const operator = await connectClient(operatorUrl, options.realObs?.password);
      if (options.realObs !== undefined) await cleanScope(operator);
      const context = { origin: stream.origin, dir };
      return new CaseRunner(fixture, options, fake, stream, operator, context);
    } catch (cause) {
      // Nothing else owns these yet; left open, they would keep the process alive.
      await stream.close();
      await fake?.close();
      await rm(dir, { recursive: true, force: true });
      throw cause;
    }
  }

  /**
   * Performs every step, then reads what it left once OBS is quiet; a failure carries the steps
   * finished before it.
   */
  async steps(): Promise<readonly StepExpectation[]> {
    for (const [index, step] of this.fixture.steps.entries()) {
      // Each step: perform it, wait for quiet, record the state, its commands and the status.
      const label = `step ${String(index + 1)} (${step.kind}${step.note === undefined ? "" : `: ${step.note}`})`;
      this.options.log?.(`  ${label}`);
      const mark = this.fake?.log.length ?? 0;
      try {
        await this.perform(step);
        const state = await this.quiet();
        this.results.push({
          state,
          commands: this.commandsSince(mark),
          status: statusExpectation(this.runtime.latest),
        });
      } catch (cause) {
        const reason = cause instanceof Error ? cause.message : String(cause);
        throw new CaseRunError(`${label} failed: ${reason}`, this.results, this.runtime.log, cause);
      }
    }
    return this.results;
  }

  async close(): Promise<void> {
    await this.runtime.stop();
    if (this.options.realObs !== undefined) await cleanScope(this.operator).catch(() => undefined);
    await this.operator.disconnect();
    await this.stream.close();
    await this.fake?.close();
    await rm(this.context.dir, { recursive: true, force: true });
  }

  /** Starts a runtime process against this run's stream, OBS and directory. */
  private startRuntime(): RuntimeProcess {
    return RuntimeProcess.start(
      this.options.runtime,
      {
        stream: `${this.stream.origin}/stream`,
        obs: this.fake?.url ?? this.options.realObs?.url ?? "",
        dir: this.context.dir,
        sources: (this.fixture.plugins ?? []).map(pluginBinary),
      },
      this.options.cwd,
    );
  }

  /** Performs one step and waits for the runtime to report it handled. */
  private async perform(step: StepFixture): Promise<void> {
    switch (step.kind) {
      case "update":
        this.publish(step.snapshot);
        await this.runtime.waitFor(this.reached());
        return;
      case "event":
        this.stream.publish({ kind: "event", event: step.event });
        return;
      case "operator":
        for (const operatorRequest of step.requests) {
          await request(this.operator, operatorRequest.requestType, operatorRequest.requestData);
        }
        return;
      case "restart":
        await this.restart(step.snapshot);
        return;
      case "outage":
        await this.outage(step.snapshot);
        return;
      case "fail":
        for (const failure of step.failures) this.requireFake().fail(failure);
        this.publish(step.snapshot);
        await this.runtime.waitFor(this.reached());
        return;
    }
  }

  private async restart(snapshot: Snapshot | undefined): Promise<void> {
    await this.runtime.stop();
    if (snapshot !== undefined) this.publish(snapshot);
    this.runtime = this.startRuntime();
    if (this.revision > 0) await this.runtime.waitFor(this.reached());
  }

  /** Takes OBS away until the runtime notices, publishes meanwhile, then gives it back. */
  private async outage(snapshot: Snapshot | undefined): Promise<void> {
    const fake = this.requireFake();
    fake.setDown(true);
    await this.runtime.waitFor({
      description: "the runtime to notice OBS is gone",
      test: (status) => status.connection !== undefined && status.connection.phase !== "open",
    });
    if (snapshot !== undefined) {
      this.publish(snapshot);
      const { revision } = snapshot;
      await this.runtime.waitFor({
        description: `the runtime to receive revision ${String(revision)} while OBS is gone`,
        test: (status) => status.revision.desired === revision,
      });
    }
    fake.setDown(false);
    const reached = this.reached();
    await this.runtime.waitFor({
      description: `${reached.description} after reconnecting`,
      test: (status) => reached.test(status) && status.connection?.phase === "open",
    });
  }

  private publish(snapshot: Snapshot): void {
    if (!this.setupPublished) {
      this.stream.publish({ ...this.fixture.setup, serve: this.stream.serve });
      this.setupPublished = true;
    }
    this.stream.publish({ kind: "update", snapshot });
    this.revision = snapshot.revision;
  }

  /** The current revision settled, or refused as a whole (a preflight error). */
  private reached(): StatusWait {
    const { revision } = this;
    return {
      description: `revision ${String(revision)} to settle`,
      test: (status) =>
        status.revision.settled === revision ||
        (status.phase === "error" && status.revision.desired === revision),
      timeoutMs: STEP_TIMEOUT_MS,
    };
  }

  /**
   * Waits until the runtime has sent nothing for a while (fake OBS) and two reads of OBS agree,
   * then returns the state. Pages reload and events echo after a revision settles, so settling
   * alone is not the end of a step.
   */
  private async quiet(): Promise<StepExpectation["state"]> {
    const deadline = performance.now() + STEP_TIMEOUT_MS;
    while (performance.now() < deadline) {
      await this.runtimeQuiet(deadline);
      const first = await dumpObs(this.operator, this.context);
      await delay(QUIET_MS / 2);
      const second = await dumpObs(this.operator, this.context);
      if (
        JSON.stringify(first) === JSON.stringify(second) &&
        this.lastRuntimeRequestAge() >= QUIET_MS
      ) {
        return second;
      }
    }
    throw new Error(`OBS did not go quiet within ${String(STEP_TIMEOUT_MS)} ms.`);
  }

  private async runtimeQuiet(deadline: number): Promise<void> {
    while (this.lastRuntimeRequestAge() < QUIET_MS && performance.now() < deadline) {
      await delay(50);
    }
  }

  /** Milliseconds since the runtime's last request; infinite against a real OBS. */
  private lastRuntimeRequestAge(): number {
    const last = this.fake?.log.findLast((entry) => entry.role === "runtime");
    return last === undefined ? Number.POSITIVE_INFINITY : performance.now() - last.at;
  }

  /** The runtime's successful one-shot requests since `mark`, normalized and sorted. */
  private commandsSince(mark: number): Command[] {
    const log = this.fake?.log.slice(mark) ?? [];
    return log
      .filter(
        (entry) => entry.role === "runtime" && entry.ok && ONE_SHOT_REQUESTS.has(entry.requestType),
      )
      .map((entry) => this.command(entry))
      .toSorted((a, b) => JSON.stringify(a).localeCompare(JSON.stringify(b)));
  }

  private command(entry: LoggedRequest): Command {
    const { inputName, ...requestData } = entry.requestData;
    return {
      requestType: entry.requestType,
      inputName: z.string().catch("").parse(inputName),
      requestData: normalizeObject(requestData, this.context),
    };
  }

  private requireFake(): FakeObsServer {
    if (this.fake === undefined) throw new Error("This step needs the fake OBS.");
    return this.fake;
  }
}

/** The status a step is compared on: without error messages, which are each runtime's own. */
function statusExpectation(status: StatusRecord | undefined): StatusExpectation {
  if (status === undefined) {
    return { phase: "none", sources: {}, sourceErrors: [], error: false };
  }
  return {
    phase: status.phase,
    sources: status.sources,
    sourceErrors: Object.keys(status.sourceErrors).toSorted(),
    error: status.error !== undefined,
    connection: status.connection?.phase,
  };
}

const NamedListSchema = z.object({
  scenes: z.array(z.looseObject({ sceneName: z.string() })).default([]),
  inputs: z.array(z.looseObject({ inputName: z.string() })).default([]),
});
type NamedList = z.output<typeof NamedListSchema>;

/** Removes every scene and input in the harness's scope from a real OBS. */
async function cleanScope(client: OBSWebSocket): Promise<void> {
  const { scenes }: NamedList = NamedListSchema.parse(await request(client, "GetSceneList"));
  for (const { sceneName } of scenes.filter((scene) => inScope(scene.sceneName))) {
    await request(client, "RemoveScene", { sceneName }).catch(() => undefined);
  }
  const { inputs } = NamedListSchema.parse(await request(client, "GetInputList"));
  for (const { inputName } of inputs.filter((input) => inScope(input.inputName))) {
    await request(client, "RemoveInput", { inputName }).catch(() => undefined);
  }
}
