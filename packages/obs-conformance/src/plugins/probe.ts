/**
 * The `probe` source kind: a third-party kind that exists to exercise everything an OBS plugin may
 * do, so a runtime's plugin support is measured like its built-ins. Its OBS plugin is the Rust
 * executable `vignette-obs-probe` (`crates/vignette-obs-probe`), which a runtime loads with `--source`.
 *
 * @module
 */
import { defineSource } from "@strangecyan/vignette";
import { z } from "zod";

/** What the probe's plugin does on purpose. */
export const ProbeFailureSchema = z.enum(["none", "create", "update"]);
/** What the probe's plugin does on purpose. */
export type ProbeFailure = z.output<typeof ProbeFailureSchema>;

/**
 * A probe. `page` writes a page through `sourceFile` and shows it; otherwise it shows `frame`'s
 * page, if any. `asset` is resolved through the plugin's assets. `recreate` gives a handle without
 * `update`, so changed props re-create it. `fail` makes `create` or `update` reject.
 */
export const Probe = defineSource({
  kind: "probe",
  props: z.object({
    label: z.string(),
    page: z.boolean().default(false),
    asset: z.string().min(1).optional(),
    frame: z.string().min(1).optional(),
    recreate: z.boolean().default(false),
    fail: ProbeFailureSchema.default("none"),
  }),
  size: (_props, { canvas, layer }) => layer ?? canvas,
  assets: ["asset"],
  media: () => ({ audio: true, video: true }),
});
