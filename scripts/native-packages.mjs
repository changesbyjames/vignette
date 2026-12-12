// Build this host's OBS executables into the same locations used by the published packages.
// The release workflow gathers the other hosts' directories before packing on Linux.
import { execFileSync } from "node:child_process";
import { chmodSync, copyFileSync, mkdirSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const binaries = [
  ["vignette", "vignette-obs-cli", "vignette-obs"],
  ["moq", "vignette-moq-obs", "vignette-moq-obs"],
];

if (process.argv[2] !== "build") throw new Error("Usage: native-packages.mjs build");
const rust = execFileSync("rustc", ["-vV"], { encoding: "utf8" });
const host = /^host: (.+)$/mu.exec(rust)?.[1];
const platform = new Map([
  ["aarch64-apple-darwin", "darwin-arm64"],
  ["x86_64-apple-darwin", "darwin-x64"],
  ["aarch64-unknown-linux-gnu", "linux-arm64"],
  ["x86_64-unknown-linux-gnu", "linux-x64"],
  ["x86_64-pc-windows-msvc", "win32-x64"],
  ["x86_64-pc-windows-gnu", "win32-x64"],
]).get(host);
if (!platform) throw new Error(`Unsupported Rust host: ${host}`);

const crates = binaries.flatMap(([, crate]) => ["-p", crate]);
execFileSync("cargo", ["build", "--locked", "--release", ...crates], {
  cwd: root,
  stdio: "inherit",
});
for (const [owner, , executable] of binaries) {
  const file = platform.startsWith("win32-") ? `${executable}.exe` : executable;
  const source = join(process.env.CARGO_TARGET_DIR || join(root, "target"), "release", file);
  const destination = join(root, "packages", owner, "bin", platform, file);
  mkdirSync(dirname(destination), { recursive: true });
  copyFileSync(source, destination);
  chmodSync(destination, 0o755);
  process.stdout.write(`${destination}\n`);
}
