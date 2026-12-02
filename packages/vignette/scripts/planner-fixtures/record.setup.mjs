// Vitest setup for `pnpm planner-fixtures`: wraps the OBS planner so every call the OBS tests make
// (planner, machine and target tests) is appended to $VIGNETTE_PLANNER_RECORD as one JSON line of
// its input and result. The Rust planner replays them (crates/vignette-obs/tests/planner.rs).
import { appendFileSync } from "node:fs";

import { vi } from "vitest";

const output = process.env.VIGNETTE_PLANNER_RECORD;

// oxlint-disable-next-line anti-slop/no-module-mocking -- Recording the real planner's calls, not replacing it.
vi.mock("../../src/obs/planner.js", async (importOriginal) => {
  const original = await importOriginal();
  return {
    ...original,
    planObsUpdate(input) {
      const result = original.planObsUpdate(input);
      if (output !== undefined) {
        const inputs = Object.fromEntries(
          [...input.handles].map(([id, handle]) => [id, handle.input]),
        );
        const record = {
          desired: input.desired,
          observed: input.observed,
          inputs,
          settledActiveScene: input.settledActiveScene ?? null,
          result,
        };
        appendFileSync(output, `${JSON.stringify(record)}\n`);
      }
      return result;
    },
  };
});
