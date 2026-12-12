// Build both tarballs and inspect their contents before either package can go to npm.
// In Actions, only the separate --publish-packed job receives an OIDC token.
import { execFileSync } from "node:child_process";
import {
  copyFileSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
  statSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const output = join(root, "dist", "npm");
const platforms = ["darwin-arm64", "darwin-x64", "linux-arm64", "linux-x64", "win32-x64"];
const packages = [
  { directory: "vignette", name: "vignette", executable: "vignette-obs" },
  { directory: "moq", name: "vignette-moq", executable: "vignette-moq-obs" },
];
const mode = process.argv[2];
if (!["--pack-only", "--publish-packed", "--dry-run"].includes(mode)) {
  throw new Error("Expected --pack-only, --publish-packed or --dry-run");
}

if (mode !== "--publish-packed") {
  mkdirSync(output, { recursive: true });
  for (const pkg of packages) pack(pkg);
}
if (mode !== "--pack-only") {
  // The MoQ peer range asks for the version published by the first command.
  for (const { name } of packages) {
    const args = ["publish", join(output, `${name}.tgz`), "--access", "public"];
    if (mode === "--dry-run") args.push("--dry-run");
    execFileSync("npm", args, { stdio: "inherit" });
  }
}

/** Validate the packed files before making the archive available to the publishing job. */
function pack({ directory, name, executable }) {
  const cwd = join(root, "packages", directory);
  const files = platforms.map((platform) =>
    join("bin", platform, platform === "win32-x64" ? `${executable}.exe` : executable),
  );
  const work = mkdtempSync(join(tmpdir(), "vignette-npm-"));
  try {
    execFileSync("pnpm", ["pack", "--pack-destination", work], { cwd, stdio: "inherit" });
    const archives = readdirSync(work).filter((file) => file.endsWith(".tgz"));
    if (archives.length !== 1)
      throw new Error(`${directory} produced ${archives.length} npm tarballs`);
    const archive = join(work, archives[0]);
    execFileSync("tar", ["-xzf", archive, "-C", work]);
    for (const file of files) checkExecutable(join(work, "package", file), join(cwd, file));
    copyFileSync(archive, join(output, `${name}.tgz`));
  } finally {
    rmSync(work, { force: true, recursive: true });
  }
}

/** pnpm strips execute bits from files outside the bin map unless executableFiles lists them. */
function checkExecutable(packed, original) {
  const info = statSync(packed);
  if (!info.size || !(info.mode & 0o111) || !readFileSync(packed).equals(readFileSync(original))) {
    throw new Error(`Missing or invalid packed executable: ${packed}`);
  }
}
