import { chmod, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { createServer, type Server } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { createElement } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { z } from "zod";

import { compose, type Composer } from "../compose/compose.js";
import { Color } from "../core/sources/color.js";
import { Layer, Scene, Show } from "../react-authoring/elements.js";
import { encodeStreamMessageSse } from "../stream/sse-codec.js";
import { runObs } from "./obs.js";

/** One `--status-json` line. */
const StatusLineSchema = z.record(z.string(), z.json());
type StatusLine = z.output<typeof StatusLineSchema>;

/** Serves `composer.stream()` as server-sent events on a free local port. */
async function serveStream(composer: Composer): Promise<Server> {
  const server = createServer((request, response) => {
    response.writeHead(200, { "content-type": "text/event-stream" });
    const abort = new AbortController();
    request.on("close", () => {
      abort.abort();
    });
    void (async () => {
      for await (const message of composer.stream(abort.signal)) {
        response.write(encodeStreamMessageSse(message));
      }
    })();
  });
  await new Promise<void>((resolve) => {
    server.listen(0, "127.0.0.1", resolve);
  });
  return server;
}

function streamUrl(server: Server): string {
  const address = server.address();
  if (address === null || !(address instanceof Object)) throw new Error("server is not bound");
  return `http://127.0.0.1:${String(address.port)}/stream`;
}

/**
 * A stand-in for the `vignette-obs` binary, for testing the JavaScript side of the contract: it
 * records its arguments and every stdin line to a log, answers each update with a settled status
 * line, and exits when stdin closes.
 */
async function fakeRuntime(directory: string): Promise<string> {
  const binary = join(directory, "fake-vignette-obs");
  const script = [
    "#!/usr/bin/env node",
    'const { appendFileSync } = require("node:fs");',
    "const log = process.env.FAKE_RUNTIME_LOG;",
    'appendFileSync(log, JSON.stringify({ args: process.argv.slice(2) }) + "\\n");',
    'const lines = require("node:readline").createInterface({ input: process.stdin });',
    'lines.on("line", (line) => {',
    '  appendFileSync(log, JSON.stringify({ stdin: JSON.parse(line) }) + "\\n");',
    "  const message = JSON.parse(line);",
    '  if (message.kind !== "update") return;',
    '  const sources = Object.fromEntries(message.snapshot.sources.map((source) => [source.id, "live"]));',
    "  const revision = message.snapshot.revision;",
    '  process.stdout.write(JSON.stringify({ phase: "settled", revision: { desired: revision, settled: revision }, sources, sourceErrors: {}, connection: { phase: "open" } }) + "\\n");',
    "});",
    'lines.on("close", () => { appendFileSync(log, JSON.stringify({ closed: true }) + "\\n"); process.exit(0); });',
  ].join("\n");
  await writeFile(binary, script);
  await chmod(binary, 0o755);
  return binary;
}

/** A served show and where its stand-in runtime logs. */
interface Fixture {
  readonly stream: string;
  readonly log: string;
  readonly directory: string;
}

const LogLineSchema = z.object({
  args: z.array(z.string()).optional(),
  stdin: z.looseObject({ kind: z.string() }).optional(),
  closed: z.boolean().optional(),
});
type LogLine = z.output<typeof LogLineSchema>;

async function readLog(path: string): Promise<LogLine[]> {
  const text = await readFile(path, "utf8").catch(() => "");
  return text
    .split("\n")
    .filter((line) => line !== "")
    .map((line) => LogLineSchema.parse(JSON.parse(line)));
}

// The stand-in runtime is a script run through its shebang, which Windows does not have.
describe.skipIf(process.platform === "win32")("runObs", () => {
  const cleanup: (() => Promise<void> | void)[] = [];
  afterEach(async () => {
    for (const step of cleanup.splice(0)) await step();
    vi.unstubAllEnvs();
  });

  async function setup(id: string): Promise<Fixture> {
    const composer = compose(
      createElement(
        Show,
        { id, canvas: { width: 1280, height: 720 } },
        createElement(
          Scene,
          { id: "main" },
          createElement(Layer, { style: { flex: 1 } }, createElement(Color, { color: "#123456" })),
        ),
      ),
    );
    await composer.ready();
    const server = await serveStream(composer);
    const directory = await mkdtemp(join(tmpdir(), "vignette-obs-cli-"));
    cleanup.push(async () => {
      server.closeAllConnections();
      server.close();
      composer.dispose();
      await rm(directory, { recursive: true, force: true });
    });
    const log = join(directory, "runtime.log");
    vi.stubEnv("VIGNETTE_OBS_BINARY", await fakeRuntime(directory));
    vi.stubEnv("FAKE_RUNTIME_LOG", log);
    return { stream: streamUrl(server), log, directory };
  }

  it("runs the OBS runtime with the stream on stdin, reports its status, and closes stdin when aborted", async () => {
    const { stream, log, directory } = await setup("live");
    const stderr = vi.spyOn(process.stderr, "write").mockReturnValue(true);
    const controller = new AbortController();
    const running = runObs({
      stream,
      obsUrl: "ws://127.0.0.1:4456",
      password: "secret",
      dir: directory,
      sources: [],
      signal: controller.signal,
    });

    await vi.waitFor(
      () => {
        expect(stderr).toHaveBeenCalledWith("obs: settled r1\n");
      },
      { timeout: 5000 },
    );
    const lines = await readLog(log);
    expect(lines[0]?.args).toEqual([
      "-",
      "--status-json",
      "--quiet",
      "--obs-url",
      "ws://127.0.0.1:4456",
      "--password",
      "secret",
      "--dir",
      directory,
    ]);
    expect(lines.map((line) => line.stdin?.kind).filter((kind) => kind !== undefined)).toEqual([
      "setup",
      "update",
    ]);

    controller.abort();
    await expect(running).resolves.toBeUndefined();
    expect((await readLog(log)).at(-1)).toEqual({ closed: true });
  });

  it("writes each status change to stdout as a JSON line with --status-json", async () => {
    const { stream } = await setup("json");
    vi.spyOn(process.stderr, "write").mockReturnValue(true);
    const stdout = vi.spyOn(process.stdout, "write").mockReturnValue(true);
    const controller = new AbortController();
    const running = runObs({ stream, sources: [], signal: controller.signal, statusJson: true });

    const records = (): StatusLine[] =>
      stdout.mock.calls.map(([chunk]) => StatusLineSchema.parse(JSON.parse(String(chunk))));
    await vi.waitFor(
      () => {
        expect(records()).toContainEqual(
          expect.objectContaining({
            phase: "settled",
            revision: { desired: 1, settled: 1 },
            sources: { "main.0": "live" },
            sourceErrors: {},
            connection: { phase: "open" },
          }),
        );
      },
      { timeout: 5000 },
    );

    controller.abort();
    await expect(running).resolves.toBeUndefined();
  });
});
