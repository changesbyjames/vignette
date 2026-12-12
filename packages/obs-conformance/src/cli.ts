#!/usr/bin/env node
/**
 * `obs-conformance <command> [case…] [options]`:
 *
 * - `generate [--check]` writes each case's `case.json` from its TSX; `--check` fails instead when
 *   one is stale.
 * - `record` runs each case against the runtime and writes its `expected.json`. Review the diff.
 * - `check` runs each case against the runtime and compares it with `expected.json`.
 *
 * `--runtime "<command>"` (or `VIGNETTE_OBS_RUNTIME`) is the runtime's command template, with
 * `{stream}`, `{obs}` and `{dir}` placeholders; the default is this repository's `vignette obs`.
 * `--obs-url <url>` and `--obs-password <password>` run against a real OBS instead of the fake:
 * only `vignette/…` and `operator/…` scenes and inputs are read and removed, and cases that need
 * the fake are skipped.
 *
 * @module
 */
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";

import { CASES } from "./cases/index.js";
import { differences } from "./compare.js";
import {
  CaseFixtureSchema,
  ExpectedFixtureSchema,
  JsonObjectSchema,
  type CaseFixture,
  type ExpectedFixture,
  type Json,
  type StepExpectation,
} from "./fixture.js";
import { generateCase, scanManifest } from "./generate.js";
import { CaseRunError, runCase, type RunOptions } from "./run-case.js";
import { splitCommand } from "./runtime.js";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const FIXTURES = join(ROOT, "fixtures");
const ASSETS = join(ROOT, "assets");
const REFERENCE_BIN = join(ROOT, "node_modules", "@strangecyan", "vignette", "bin", "vignette.js");
/** The TypeScript runtime in this repository, the reference behaviour. */
const REFERENCE_RUNTIME = [
  process.execPath,
  REFERENCE_BIN,
  "obs",
  "{stream}",
  "--obs-url",
  "{obs}",
  "--dir",
  "{dir}",
  "--status-json",
  "{sources}",
];
const REFERENCE_LABEL = "vignette obs (TypeScript reference runtime)";

const USAGE = `Usage: obs-conformance <generate|record|check> [case…] [options]

Options:
  --check                  With generate: fail if a case.json is stale instead of writing it
  --runtime "<command>"    Runtime command template with {stream}, {obs}, {dir} and {sources}
                           (default: this repository's vignette obs; env VIGNETTE_OBS_RUNTIME)
  --obs-url <url>          Run against a real OBS instead of the fake
  --obs-password <value>   Its obs-websocket password`;

const { values, positionals } = parseArgs({
  allowPositionals: true,
  options: {
    check: { type: "boolean", default: false },
    runtime: { type: "string" },
    "obs-url": { type: "string" },
    "obs-password": { type: "string" },
    help: { type: "boolean", default: false },
  },
});

const [command, ...names] = positionals;
const selected = names.length === 0 ? [...CASES.keys()] : names;
for (const name of selected) {
  if (!CASES.has(name))
    throw new Error(`Unknown case '${name}'. Cases: ${[...CASES.keys()].join(", ")}.`);
}

process.exitCode = await main();

/** Dispatches the command; help or no command prints usage. */
async function main(): Promise<number> {
  if (values.help || command === undefined) {
    process.stdout.write(`${USAGE}\n`);
    return values.help ? 0 : 1;
  }
  switch (command) {
    case "generate":
      return generate(values.check);
    case "record":
      return record();
    case "check":
      return check();
    default:
      process.stderr.write(`Unknown command '${command}'.\n\n${USAGE}\n`);
      return 1;
  }
}

/** Writes, or with `--check` verifies, each selected case's `case.json`. */
async function generate(checkOnly: boolean): Promise<number> {
  const manifest = await scanManifest(ASSETS);
  let stale = 0;
  for (const name of selected) {
    const conformanceCase = CASES.get(name);
    if (conformanceCase === undefined) continue;
    const text = serialize(await generateCase(conformanceCase, manifest));
    const file = join(FIXTURES, name, "case.json");
    const current = await readFile(file, "utf8").catch(() => undefined);
    if (current === text) continue;
    if (checkOnly) {
      process.stderr.write(`${name}: case.json is stale; run obs-conformance generate.\n`);
      stale += 1;
      continue;
    }
    await mkdir(dirname(file), { recursive: true });
    await writeFile(file, text);
    process.stdout.write(`${name}: wrote case.json\n`);
  }
  return stale === 0 ? 0 : 1;
}

/** Runs each selected case and writes what it left as its `expected.json`. */
async function record(): Promise<number> {
  let failed = 0;
  for (const name of selected) {
    process.stdout.write(`${name}\n`);
    const fixture = await readCase(name);
    const run = await runOrReport(name, fixture);
    if (run === undefined) {
      failed += 1;
      continue;
    }
    if (run.kind === "skipped") {
      process.stdout.write(`${name}: skipped, ${run.reason}\n`);
      continue;
    }
    const expected: ExpectedFixture = { recordedWith: runtimeLabel(), steps: run.steps };
    await writeFile(join(FIXTURES, name, "expected.json"), serialize(expected));
    process.stdout.write(`${name}: wrote expected.json (${String(run.steps.length)} steps)\n`);
  }
  return failed === 0 ? 0 : 1;
}

/** Runs each selected case and compares it with its `expected.json`. */
async function check(): Promise<number> {
  const real = values["obs-url"] !== undefined;
  let failed = 0;
  for (const name of selected) {
    // A skipped case passes; one that did not finish or differs fails.
    process.stdout.write(`${name}\n`);
    const fixture = await readCase(name);
    const expected = ExpectedFixtureSchema.parse(
      JSON.parse(await readFile(join(FIXTURES, name, "expected.json"), "utf8")),
    );
    const run = await runOrReport(name, fixture);
    if (run?.kind === "skipped") {
      process.stdout.write(`${name}: skipped, ${run.reason}\n`);
      continue;
    }
    const found =
      run === undefined ? ["the case did not finish"] : compareRun(expected, run.steps, real);
    if (found.length === 0) {
      process.stdout.write(`${name}: ok\n`);
      continue;
    }
    failed += 1;
    process.stdout.write(`${name}: FAILED\n${found.map((line) => `  ${line}`).join("\n")}\n`);
  }
  process.stdout.write(
    failed === 0 ? "All cases conform.\n" : `${String(failed)} case(s) differ.\n`,
  );
  return failed === 0 ? 0 : 1;
}

/** Differences per step. Against a real OBS, commands are not logged, and extra fields are fine. */
function compareRun(
  expected: ExpectedFixture,
  steps: readonly StepExpectation[],
  real: boolean,
): string[] {
  const found: string[] = [];
  if (steps.length !== expected.steps.length) {
    found.push(`expected ${String(expected.steps.length)} steps, ran ${String(steps.length)}`);
  }
  for (const [index, step] of steps.entries()) {
    const want = expected.steps[index];
    if (want === undefined) continue;
    const options = { subset: real, strictPaths: ["state.scenes", "state.inputs", "state.files"] };
    const lines = differences(comparable(want, real), comparable(step, real), options);
    found.push(...lines.map((line) => `step ${String(index + 1)}: ${line}`));
  }
  return found;
}

/** A step as JSON; against a real OBS, without the commands only the fake can log. */
function comparable(step: StepExpectation, real: boolean): Json {
  const json = JsonObjectSchema.parse(JSON.parse(JSON.stringify(step)));
  if (!real) return json;
  const { commands: _unlogged, ...rest } = json;
  return rest;
}

/** Runs a case; an error is reported, with the runtime's stderr, and becomes undefined. */
async function runOrReport(name: string, fixture: CaseFixture) {
  try {
    return await runCase(fixture, runOptions());
  } catch (cause) {
    const message = cause instanceof Error ? cause.message : String(cause);
    process.stdout.write(`${name}: ERROR ${message}\n`);
    if (cause instanceof CaseRunError && cause.runtimeLog !== "") {
      process.stdout.write(`--- runtime stderr ---\n${cause.runtimeLog}\n----------------------\n`);
    }
    return undefined;
  }
}

function runOptions(): RunOptions {
  const url = values["obs-url"];
  return {
    runtime: runtimeTemplate(),
    cwd: process.cwd(),
    assetsDir: ASSETS,
    realObs: url === undefined ? undefined : { url, password: values["obs-password"] },
    log: (line) => {
      process.stdout.write(`${line}\n`);
    },
  };
}

function runtimeTemplate(): readonly string[] {
  const template = values.runtime ?? process.env.VIGNETTE_OBS_RUNTIME;
  return template === undefined ? REFERENCE_RUNTIME : splitCommand(template);
}

function runtimeLabel(): string {
  return values.runtime ?? process.env.VIGNETTE_OBS_RUNTIME ?? REFERENCE_LABEL;
}

async function readCase(name: string): Promise<CaseFixture> {
  const text = await readFile(join(FIXTURES, name, "case.json"), "utf8");
  return CaseFixtureSchema.parse(JSON.parse(text));
}

function serialize(value: CaseFixture | ExpectedFixture): string {
  return `${JSON.stringify(value, null, 2)}\n`;
}
