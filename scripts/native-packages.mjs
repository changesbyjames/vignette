// The Rust binaries' npm packages: one per platform, `npm/<name>-<os>-<arch>` (Node's
// `process.platform` and `process.arch`), each holding `bin/<executable>[.exe]`. They are
// `optionalDependencies` of the package that runs them, so npm installs only the one for the
// machine:
//
// - `@strangecyan/vignette-obs-*`: `vignette-obs`, the OBS runtime, for `@strangecyan/vignette/obs`.
// - `@strangecyan/vignette-moq-obs-*`: `vignette-moq-obs`, the `moq` plugin, for
//   `@strangecyan/vignette-moq/obs`.
//
//   node scripts/native-packages.mjs manifests        write every package.json (after a version bump)
//   node scripts/native-packages.mjs build             cargo build --release for this machine, then copy
//   node scripts/native-packages.mjs copy <triple>     copy target/<triple>/release binaries (CI cross builds)
import { execFileSync } from "node:child_process";
import {
  chmodSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  readFileSync,
  writeFileSync,
} from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");

/** The binaries, the crates that build them, and the package whose version they share. */
const BINARIES = [
  {
    prefix: "vignette-obs",
    crate: "vignette-obs-cli",
    executable: "vignette-obs",
    owner: "packages/vignette",
  },
  {
    prefix: "vignette-moq-obs",
    crate: "vignette-moq-obs",
    executable: "vignette-moq-obs",
    owner: "packages/moq",
  },
];

/** Rust target triples and the Node platform and architecture they run on. */
const TARGETS = new Map([
  ["aarch64-apple-darwin", ["darwin", "arm64"]],
  ["x86_64-apple-darwin", ["darwin", "x64"]],
  ["x86_64-unknown-linux-gnu", ["linux", "x64"]],
  ["aarch64-unknown-linux-gnu", ["linux", "arm64"]],
  ["x86_64-pc-windows-msvc", ["win32", "x64"]],
]);

function directory(prefix, os, cpu) {
  return join(root, "npm", `${prefix}-${os}-${cpu}`);
}

function manifests() {
  for (const binary of BINARIES) {
    const owner = JSON.parse(readFileSync(join(root, binary.owner, "package.json"), "utf8"));
    for (const [os, cpu] of TARGETS.values()) {
      const name = `@strangecyan/${binary.prefix}-${os}-${cpu}`;
      const dir = directory(binary.prefix, os, cpu);
      mkdirSync(join(dir, "bin"), { recursive: true });
      const manifest = {
        name,
        version: owner.version,
        description: `${binary.executable} for ${os} ${cpu}, run by ${owner.name}.`,
        license: owner.license,
        repository: { ...owner.repository, directory: `npm/${binary.prefix}-${os}-${cpu}` },
        os: [os],
        cpu: [cpu],
        files: ["bin"],
        publishConfig: { access: "public" },
      };
      writeFileSync(join(dir, "package.json"), `${JSON.stringify(manifest, null, 2)}\n`);
      writeFileSync(
        join(dir, "README.md"),
        `# ${name}\n\nThe \`${binary.executable}\` binary for ${os} ${cpu}. ${owner.name} depends on it as an optional dependency; install that instead.\n`,
      );
    }
  }
}

/** Copies each binary built for `triple` into its platform package; a missing one is an error. */
function copy(triple, targetDirectory) {
  const target = TARGETS.get(triple);
  if (target === undefined)
    throw new Error(`Unknown target ${triple}; targets: ${[...TARGETS.keys()].join(", ")}`);
  const [os, cpu] = target;
  for (const binary of BINARIES) {
    const file = os === "win32" ? `${binary.executable}.exe` : binary.executable;
    const source = join(targetDirectory, file);
    if (!existsSync(source))
      throw new Error(`${source} is missing; build ${binary.crate} for ${triple} first.`);
    const destination = join(directory(binary.prefix, os, cpu), "bin", file);
    mkdirSync(dirname(destination), { recursive: true });
    copyFileSync(source, destination);
    chmodSync(destination, 0o755);
    process.stdout.write(`${destination}\n`);
  }
}

/** This machine's target triple, from rustc. */
function hostTriple() {
  const info = execFileSync("rustc", ["-vV"], { encoding: "utf8" });
  const host = /^host: (.+)$/mu.exec(info)?.[1];
  if (host === undefined) throw new Error("rustc did not report its host triple.");
  // The MSVC and GNU Windows builds run on the same Node platform.
  return host === "x86_64-pc-windows-gnu" ? "x86_64-pc-windows-msvc" : host;
}

const [command, triple] = process.argv.slice(2);
switch (command) {
  case "manifests":
    manifests();
    break;
  case "build": {
    const crates = BINARIES.flatMap((binary) => ["-p", binary.crate]);
    execFileSync("cargo", ["build", "--release", ...crates], { cwd: root, stdio: "inherit" });
    copy(hostTriple(), join(root, "target", "release"));
    break;
  }
  case "copy":
    copy(triple ?? "", join(root, "target", triple ?? "", "release"));
    break;
  default:
    process.stderr.write("Usage: native-packages.mjs manifests | build | copy <triple>\n");
    process.exit(1);
}
