// Records the TypeScript planner's inputs and results from the OBS tests into
// crates/vignette-obs/tests/fixtures/planner.json, deduplicated, for the Rust planner to replay:
// the same input must give the same plan, operation for operation. Run with
// `pnpm --filter @strangecyan/vignette planner-fixtures` after changing the planner.
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const here = fileURLToPath(new URL(".", import.meta.url));
const output = fileURLToPath(
  new URL("../../../../crates/vignette-obs/tests/fixtures/planner.json", import.meta.url),
);
const record = join(mkdtempSync(join(tmpdir(), "vignette-planner-")), "calls.jsonl");

execFileSync("pnpm", ["exec", "vitest", "run", "--config", join(here, "vitest.config.mjs")], {
  stdio: ["ignore", "ignore", "inherit"],
  env: { ...process.env, VIGNETTE_PLANNER_RECORD: record },
});

const unique = [
  ...new Set(
    readFileSync(record, "utf8")
      .split("\n")
      .filter((line) => line !== ""),
  ),
];
const calls = unique.map((line) => JSON.parse(line));
writeFileSync(output, `${JSON.stringify(calls, null, 1)}\n`);
process.stdout.write(`wrote ${String(calls.length)} planner calls to ${output}\n`);
