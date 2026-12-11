// Writes the stream's JSON Schema to crates/vignette-target/schema/stream.schema.json, from which the
// Rust runtime generates its stream types (`cargo xtask codegen`). The composer→runtime contract
// is the Zod schemas in this package; this file is their exported form, and CI checks it is fresh
// with `--check`. Named sub-schemas become `$defs`, so the generated Rust types have their names.
//
// Run after `pnpm build`: it reads the built package.
import { readFileSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { z } from "zod";

import * as vignette from "../dist/index.js";

const packageRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const output = resolve(packageRoot, "../../crates/vignette-target/schema/stream.schema.json");

/** Schemas exported under their own names, so they are `$defs` rather than inlined copies. */
const NAMED = [
  "SetupMessage",
  "UpdateMessage",
  "EventMessage",
  "ShowEvent",
  "Serve",
  "AssetManifest",
  "AssetEntry",
  "Canvas",
  "Snapshot",
  "SnapshotScene",
  "PendingBoundary",
  "PendingHold",
  "Source",
  "Item",
  "ContentPlacement",
  "ContentAlignment",
  "HorizontalAlignment",
  "VerticalAlignment",
  "Rect",
  "Insets",
  "Size",
  "Fit",
  "AudioChannel",
  "AudioFilter",
  "AudioMonitor",
  "Mix",
];

// oxlint-disable-next-line house/require-zod-output-type -- A registry of schema names, not a schema; it has no output type.
const NamesSchema = z.registry();
for (const name of NAMED) {
  const NamedSchema = vignette[`${name}Schema`];
  if (NamedSchema === undefined) throw new Error(`@strangecyan/vignette exports no ${name}Schema.`);
  NamesSchema.add(NamedSchema, { id: name });
}

// oxlint-disable-next-line house/require-pascal-case-schema-name -- A JSON Schema document, not a Zod schema.
const exported = z.toJSONSchema(vignette.StreamMessageSchema, {
  io: "output",
  target: "draft-2020-12",
  metadata: NamesSchema,
  unrepresentable: "throw",
});
/**
 * Adjusts the export for code generation, as a `JSON.parse` reviver: `z.json()` (exported as an
 * anonymous recursive `__schema0`) becomes the unconstrained schema `{}`, an untyped JSON value;
 * and `additionalProperties: false` is dropped, because Zod objects strip unknown keys rather than
 * rejecting them, so a runtime must accept fields a newer composer adds.
 */
function forGeneration(key, value) {
  if (key === "additionalProperties" && value === false) return undefined;
  if (/^__schema\d+$/u.test(key)) return undefined;
  if (/^#\/\$defs\/__schema\d+$/u.test(String(value?.$ref))) return {};
  return value;
}

const adjusted = JSON.parse(JSON.stringify({ title: "StreamMessage", ...exported }), forGeneration);
const text = `${JSON.stringify(adjusted, null, 2)}\n`;

if (process.argv.includes("--check")) {
  const current = readFileSync(output, "utf8");
  if (current !== text) {
    process.stderr.write(`${output} is stale; run pnpm --filter @strangecyan/vignette schema.\n`);
    process.exit(1);
  }
} else {
  writeFileSync(output, text);
  process.stdout.write(`wrote ${output}\n`);
}
