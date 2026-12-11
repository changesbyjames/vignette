/**
 * Turns a TSX case into its `case.json`: each show composed into a snapshot with the revision it
 * will be published at, operator requests checked, the setup taken from the first composition.
 *
 * @module
 */
import { createHash } from "node:crypto";
import { readdir, readFile } from "node:fs/promises";
import { join, relative, sep } from "node:path";

import {
  compose,
  type AssetEntry,
  type AssetManifest,
  type SetupMessage,
  type Snapshot,
} from "@strangecyan/vignette";
import type { ReactElement } from "react";
import { z } from "zod";

import type { CaseStep, ConformanceCase } from "./case.js";
import {
  CaseFixtureSchema,
  InjectedFailureSchema,
  type CaseFixture,
  type OperatorRequest,
  type StepFixture,
} from "./fixture.js";

/** The frame build every frame source carries, as `bundle` would stamp it. */
const FRAME_BUILD = "sha256-conformance";

/**
 * Where compose believes the show is served. Locations are the runner's to publish, so the
 * fixture's setup keeps none of these; no snapshot carries a location.
 */
const PLACEHOLDER_SERVE = {
  stream: "http://conformance.invalid/stream",
  assets: "http://conformance.invalid/assets/",
  frames: "http://conformance.invalid/frames.html",
};

/** Every file in the assets directory, as the manifest a show's setup publishes. */
export async function scanManifest(assetsDir: string): Promise<AssetManifest> {
  const files = await readdir(assetsDir, { recursive: true, withFileTypes: true });
  const entries: AssetEntry[] = [];
  for (const file of files.filter((entry) => entry.isFile())) {
    const path = join(file.parentPath, file.name);
    const bytes = await readFile(path);
    entries.push({
      name: relative(assetsDir, path).split(sep).join("/"),
      hash: `sha256-${createHash("sha256").update(bytes).digest("base64")}`,
    });
  }
  return {
    version: "conformance",
    entries: entries.toSorted((a, b) => a.name.localeCompare(b.name)),
  };
}

/** A case's fixture. Fails on a show whose identity changes, or an operator touching the show. */
export async function generateCase(
  conformanceCase: ConformanceCase,
  manifest: AssetManifest,
): Promise<CaseFixture> {
  let revision = 0;
  const setups: SetupMessage[] = [];
  const composeNext = async (show: ReactElement): Promise<Snapshot> => {
    revision += 1;
    const composed = await composeOnce(show, revision, manifest);
    const first = setups[0] ?? composed.setup;
    if (
      composed.setup.id !== first.id ||
      JSON.stringify(composed.setup.canvas) !== JSON.stringify(first.canvas)
    ) {
      throw new Error(`Revision ${String(revision)} changes the show's id or canvas.`);
    }
    setups.push(composed.setup);
    return composed.snapshot;
  };
  const steps: StepFixture[] = [];
  for (const step of conformanceCase.steps) steps.push(await stepFixture(step, composeNext));
  const setup = setups[0];
  if (setup === undefined) throw new Error("A case needs at least one show.");
  const fixture = {
    description: conformanceCase.description,
    fake: conformanceCase.fake,
    plugins: conformanceCase.plugins,
    fakeOnly: conformanceCase.fakeOnly,
    setup: { ...setup, serve: {} },
    steps,
  };
  // The fixture must survive its own schema unchanged, or runtimes would read something else.
  const json = JSON.stringify(fixture);
  if (JSON.stringify(CaseFixtureSchema.parse(JSON.parse(json))) !== json) {
    throw new Error("The generated fixture does not round-trip through its schema.");
  }
  return CaseFixtureSchema.parse(JSON.parse(json));
}

type ComposeNext = (show: ReactElement) => Promise<Snapshot>;

/** One step's fixture: shows become snapshots at the next revision; actions pass through. */
async function stepFixture(step: CaseStep, composeNext: ComposeNext): Promise<StepFixture> {
  switch (step.kind) {
    case "update":
      return { kind: "update", note: step.note, snapshot: await composeNext(step.show) };
    case "event":
      return { kind: "event", note: step.note, event: step.event };
    case "operator":
      for (const operatorRequest of step.requests) checkOperatorRequest(operatorRequest);
      return { kind: "operator", note: step.note, requests: step.requests };
    case "restart":
    case "outage":
      return {
        kind: step.kind,
        note: step.note,
        snapshot: step.show === undefined ? undefined : await composeNext(step.show),
      };
    case "fail":
      return {
        kind: "fail",
        note: step.note,
        failures: step.failures.map((failure) => InjectedFailureSchema.parse(failure)),
        snapshot: await composeNext(step.show),
      };
  }
}

interface Composed {
  readonly setup: SetupMessage;
  readonly snapshot: Snapshot;
}

/** Composes one show at a given revision, as a stateless host would, and disposes it. */
async function composeOnce(
  show: ReactElement,
  revision: number,
  manifest: AssetManifest,
): Promise<Composed> {
  const composer = compose(show, {
    revision,
    assets: manifest,
    frameBuild: FRAME_BUILD,
    serve: PLACEHOLDER_SERVE,
  });
  try {
    const [setup, update] = await composer.bootstrap();
    return { setup, snapshot: update.snapshot };
  } finally {
    composer.dispose();
  }
}

const NAME_FIELDS = ["sceneName", "inputName", "sourceName"];
const NameSchema = z.string();
type Name = z.output<typeof NameSchema>;

/** Operators may create and name only `operator/…` resources; anything they touch is named. */
function checkOperatorRequest(operatorRequest: OperatorRequest): void {
  if (!operatorRequest.requestType.startsWith("Create")) return;
  for (const field of NAME_FIELDS) {
    // A created input names its scene too, which may be the show's.
    if (field === "sceneName" && operatorRequest.requestType !== "CreateScene") continue;
    const parsed = NameSchema.safeParse(operatorRequest.requestData?.[field]);
    const name: Name | undefined = parsed.success ? parsed.data : undefined;
    if (name !== undefined && !name.startsWith("operator/")) {
      throw new Error(
        `Operator request ${operatorRequest.requestType} creates '${name}'; operator resources are named 'operator/…'.`,
      );
    }
  }
}
