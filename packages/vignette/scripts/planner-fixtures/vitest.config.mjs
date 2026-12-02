// `pnpm planner-fixtures`: runs the OBS tests with the planner recorded (record.setup.mjs).
import { fileURLToPath } from "node:url";

import { defineConfig } from "vitest/config";

const root = fileURLToPath(new URL("../..", import.meta.url));

export default defineConfig({
  root,
  test: {
    include: ["src/obs/planner.test.ts", "src/obs/machine.test.ts", "src/obs/target.test.ts"],
    setupFiles: [fileURLToPath(new URL("record.setup.mjs", import.meta.url))],
    fileParallelism: false,
  },
});
