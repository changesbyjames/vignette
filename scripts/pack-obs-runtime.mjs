// Packs the Rust OBS runtime for npm: one package per platform, `@strangecyan/vignette-obs-<os>-<arch>`
// (Node's `process.platform` and `process.arch`), holding `bin/vignette-obs[.exe]` and published at
// `@strangecyan/vignette`'s version. `vignette obs --runtime rust` runs the installed one.
//
//   node scripts/pack-obs-runtime.mjs <target-triple> <binary> [--out <dir>]
//
// e.g. `cargo build --release -p vignette-obs-cli --target aarch64-apple-darwin`, then
// `node scripts/pack-obs-runtime.mjs aarch64-apple-darwin target/aarch64-apple-darwin/release/vignette-obs`.
// It writes `<out>/vignette-obs-<os>-<arch>/` (default out: `target/npm`), ready for `npm publish`.
import { chmodSync, copyFileSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");

/** Rust target triples and the Node platform and architecture they run on. */
const TARGETS = new Map([
  ["aarch64-apple-darwin", ["darwin", "arm64"]],
  ["x86_64-apple-darwin", ["darwin", "x64"]],
  ["x86_64-unknown-linux-gnu", ["linux", "x64"]],
  ["aarch64-unknown-linux-gnu", ["linux", "arm64"]],
  ["x86_64-pc-windows-msvc", ["win32", "x64"]],
  ["x86_64-pc-windows-gnu", ["win32", "x64"]],
]);

const [triple, binary] = process.argv.slice(2);
const outIndex = process.argv.indexOf("--out");
const out = resolve(root, outIndex === -1 ? "target/npm" : process.argv[outIndex + 1]);
const target = TARGETS.get(triple ?? "");
if (target === undefined || binary === undefined) {
  process.stderr.write(
    `Usage: pack-obs-runtime.mjs <target-triple> <binary> [--out <dir>]\nTargets: ${[...TARGETS.keys()].join(", ")}\n`,
  );
  process.exit(1);
}
const [os, cpu] = target;
const vignette = JSON.parse(readFileSync(join(root, "packages/vignette/package.json"), "utf8"));
const name = `vignette-obs-${os}-${cpu}`;
const directory = join(out, name);
const executable = os === "win32" ? "vignette-obs.exe" : "vignette-obs";

mkdirSync(join(directory, "bin"), { recursive: true });
copyFileSync(resolve(binary), join(directory, "bin", executable));
chmodSync(join(directory, "bin", executable), 0o755);
const manifest = {
  name: `@strangecyan/${name}`,
  version: vignette.version,
  description: `The Vignette OBS runtime (vignette-obs) for ${os} ${cpu}.`,
  license: vignette.license,
  repository: vignette.repository,
  os: [os],
  cpu: [cpu],
  files: ["bin"],
  publishConfig: { access: "public" },
};
writeFileSync(join(directory, "package.json"), `${JSON.stringify(manifest, null, 2)}\n`);
writeFileSync(
  join(directory, "README.md"),
  `# @strangecyan/${name}\n\nThe Vignette OBS runtime binary for ${os} ${cpu}, used by \`vignette obs --runtime rust\` from \`@strangecyan/vignette\`.\n`,
);
process.stdout.write(`packed ${directory}\n`);
