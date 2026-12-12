// Builds a self-contained distribution of the native runtime (`crates/vignette-native`, plan 019)
// for one platform: `vignette-native` and `vignette-native-moq`, Chromium (CEF) and FFmpeg's LGPL
// shared libraries beside them, licences, archived as
// `dist/vignette-native-<version>-<target>.tar.gz` (`.zip` on Windows) with a `.sha256`.
//
//   node scripts/native-dist.mjs                        this machine's target
//   node scripts/native-dist.mjs --target <triple>      another target this machine can build:
//                                                       either macOS architecture on a Mac
//   node scripts/native-dist.mjs --docker [--target …]  a Linux target, inside the pinned build image
//                                                       (crates/vignette-native/packaging/linux.Dockerfile)
//   --out <dir>       where archives go (default dist)
//   --no-x86-asm      macOS x86_64 without nasm: FFmpeg without its x86 assembly (slower; local
//                     checks only, never for release)
//
// Every input is pinned: the Rust toolchain (rust-toolchain.toml), crates (Cargo.lock, --locked),
// CEF (the `cef` crate's version, checked by its build script), FFmpeg (crates/vignette-native/
// packaging/deps.json, by SHA-256: BtbN's LGPL builds on Linux and Windows, built here from source on
// macOS) and, on Linux, the build image. Downloads are cached in target/native-deps/<target>.
//
// macOS builds are signed ad hoc, or with Developer ID when APPLE_SIGNING_IDENTITY names an
// identity in the keychain; then also notarized and stapled when APPLE_API_KEY (a .p8 file's
// path), APPLE_API_KEY_ID and APPLE_API_ISSUER are set.
//
// Needs, besides Rust and Node: CMake and Ninja (CEF's wrapper library), libclang (FFmpeg's
// bindings), and on macOS Xcode's command line tools (plus nasm for x86_64); on Windows, the MSVC
// environment (a Developer prompt, or vcvars64).
import { execFileSync, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  closeSync,
  copyFileSync,
  cpSync,
  createReadStream,
  existsSync,
  mkdirSync,
  openSync,
  readdirSync,
  readFileSync,
  readSync,
  renameSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { availableParallelism, tmpdir } from "node:os";
import { basename, dirname, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const packaging = join(root, "crates", "vignette-native", "packaging");
const pins = JSON.parse(readFileSync(join(packaging, "deps.json"), "utf8"));

/** The runtime's executables, as `vignette-native-bundle` lays them out; the first names the app. */
const EXECUTABLES = ["vignette-native", "vignette-native-moq"];

/** The targets, as Rust names them, and what they run on. */
const TARGETS = new Map([
  ["aarch64-apple-darwin", { os: "macos", arch: "arm64" }],
  ["x86_64-apple-darwin", { os: "macos", arch: "x86_64" }],
  ["x86_64-unknown-linux-gnu", { os: "linux", arch: "x86_64", platform: "linux/amd64" }],
  ["aarch64-unknown-linux-gnu", { os: "linux", arch: "aarch64", platform: "linux/arm64" }],
  ["x86_64-pc-windows-msvc", { os: "windows", arch: "x86_64" }],
]);

const { values: options } = parseArgs({
  options: {
    target: { type: "string" },
    out: { type: "string", default: "dist" },
    docker: { type: "boolean", default: false },
    "no-x86-asm": { type: "boolean", default: false },
  },
});

function log(message) {
  process.stderr.write(`native-dist: ${message}\n`);
}

function fail(message) {
  process.stderr.write(`native-dist: ${message}\n`);
  process.exit(1);
}

/** Runs a command, inheriting stdio; a failure ends the script. */
function run(command, args, { env, cwd } = {}) {
  const result = spawnSync(command, args, {
    cwd: cwd ?? root,
    env: env ?? process.env,
    stdio: "inherit",
  });
  if (result.error) fail(`${command}: ${result.error.message}`);
  if (result.status !== 0) fail(`${command} ${args.join(" ")} exited with ${result.status}`);
}

/** Runs a command and returns its stdout. */
function output(command, args, { env } = {}) {
  return execFileSync(command, args, { cwd: root, env: env ?? process.env, encoding: "utf8" });
}

function hostTriple() {
  const host = /^host: (.+)$/mu.exec(output("rustc", ["-vV"]))?.[1];
  if (host === undefined) fail("rustc did not report its host triple.");
  return host;
}

/** Windows' own bsdtar, which extracts zip files; Git's GNU tar may come first on PATH. */
function tar() {
  return process.platform === "win32"
    ? join(process.env.SystemRoot ?? "C:\\Windows", "System32", "tar.exe")
    : "tar";
}

function sha256(file) {
  return new Promise((done, failed) => {
    const hash = createHash("sha256");
    createReadStream(file)
      .on("data", (chunk) => hash.update(chunk))
      .on("end", () => done(hash.digest("hex")))
      .on("error", failed);
  });
}

/** Downloads `url` into `dir` once, checked against `expected` (SHA-256, hex). */
async function download(url, expected, dir) {
  mkdirSync(dir, { recursive: true });
  const file = join(dir, basename(new URL(url).pathname));
  if (existsSync(file) && (await sha256(file)) === expected) return file;
  log(`downloading ${url}`);
  const response = await fetch(url);
  if (!response.ok) fail(`${url}: HTTP ${response.status}`);
  writeFileSync(file, Buffer.from(await response.arrayBuffer()));
  const actual = await sha256(file);
  if (actual !== expected) {
    rmSync(file);
    fail(`${url}: SHA-256 ${actual}, expected ${expected}`);
  }
  return file;
}

/** Extracts `archive` into a fresh `into`, and returns its one top-level directory. */
function extract(archive, into) {
  rmSync(into, { recursive: true, force: true });
  mkdirSync(into, { recursive: true });
  run(tar(), ["-xf", archive, "-C", into]);
  const entries = readdirSync(into);
  return entries.length === 1 ? join(into, entries[0]) : into;
}

/** A file recording what a directory was made from, so a changed pin remakes it. */
function stamped(dir, key) {
  const stamp = join(dir, ".native-dist");
  return existsSync(stamp) && readFileSync(stamp, "utf8") === key;
}

function stamp(dir, key) {
  writeFileSync(join(dir, ".native-dist"), key);
}

/** FFmpeg's shared libraries and headers for `target`: BtbN's build, or built here on macOS. */
function ffmpeg(target, info, deps) {
  const dir = join(deps, `ffmpeg-${pins.ffmpeg.version}`);
  return info.os === "macos"
    ? builtFfmpeg(target, info, deps, dir)
    : prebuiltFfmpeg(target, deps, dir);
}

async function prebuiltFfmpeg(target, deps, dir) {
  const prebuilt = pins.ffmpeg.prebuilt[target];
  const key = JSON.stringify(prebuilt);
  if (stamped(dir, key)) return dir;
  const archive = await download(prebuilt.url, prebuilt.sha256, join(deps, "downloads"));
  const extracted = extract(archive, join(deps, "extract"));
  rmSync(dir, { recursive: true, force: true });
  renameSync(extracted, dir);
  rmSync(join(deps, "extract"), { recursive: true, force: true });
  stamp(dir, key);
  return dir;
}

/** FFmpeg's configure arguments for a macOS build installing into `prefix`. */
function ffmpegConfigure(info, prefix) {
  const cross = (process.arch === "arm64" ? "arm64" : "x86_64") !== info.arch;
  const minimum = pins.macos.deploymentTarget;
  return [
    `--prefix=${prefix}`,
    "--enable-shared",
    "--disable-static",
    "--disable-programs",
    "--disable-doc",
    "--disable-debug",
    // Only the system's libraries, never whatever else (Homebrew's) the machine has.
    "--disable-autodetect",
    "--enable-videotoolbox",
    "--enable-audiotoolbox",
    "--enable-securetransport",
    "--enable-zlib",
    "--enable-bzlib",
    "--install-name-dir=@rpath",
    `--arch=${info.arch}`,
    `--cc=clang -arch ${info.arch}`,
    `--extra-cflags=-mmacosx-version-min=${minimum}`,
    `--extra-ldflags=-mmacosx-version-min=${minimum}`,
    ...(cross ? ["--enable-cross-compile", "--target-os=darwin"] : []),
    ...(info.arch === "x86_64" && options["no-x86-asm"] ? ["--disable-x86asm"] : []),
  ];
}

/** FFmpeg built from its pinned source tarball, for macOS: only the system's libraries. */
async function builtFfmpeg(target, info, deps, dir) {
  const pin = pins.ffmpeg;
  // FFmpeg's build cannot take a path with spaces: it builds and installs in a temporary
  // directory, then moves into `dir`. (The libraries name each other by @rpath, not by path.)
  const work = join(tmpdir(), `vignette-native-ffmpeg-${target}`);
  if (/\s/u.test(work))
    fail(`FFmpeg cannot build in ${work}: set TMPDIR to a path without spaces.`);
  const prefix = join(work, "install");
  const configure = ffmpegConfigure(info, prefix);
  const key = JSON.stringify({ source: pin.source, configure: configure.slice(1) });
  if (stamped(dir, key)) return dir;
  if (configure.includes("--arch=x86_64") && !configure.includes("--disable-x86asm"))
    requireTool(
      "nasm",
      "FFmpeg's x86_64 build needs nasm (brew install nasm), or pass --no-x86-asm for a local check.",
    );
  const archive = await download(pin.source.url, pin.source.sha256, join(deps, "downloads"));
  const source = extract(archive, join(work, "source"));
  log(`building FFmpeg ${pin.version} for ${target}`);
  run("./configure", configure, { cwd: source });
  run("make", [`-j${availableParallelism()}`], { cwd: source });
  run("make", ["install"], { cwd: source });
  for (const licence of ["LICENSE.md", "COPYING.LGPLv2.1", "COPYING.LGPLv3"])
    if (existsSync(join(source, licence)))
      copyFileSync(join(source, licence), join(prefix, licence));
  rmSync(dir, { recursive: true, force: true });
  mkdirSync(dirname(dir), { recursive: true });
  // A move across volumes is a copy.
  cpSync(prefix, dir, { recursive: true, verbatimSymlinks: true });
  rmSync(work, { recursive: true, force: true });
  stamp(dir, key);
  return dir;
}

function requireTool(command, message) {
  const result = spawnSync(command, ["-v"]);
  if (result.error || result.status !== 0) fail(message);
}

function targetDir() {
  return process.env.CARGO_TARGET_DIR
    ? resolve(root, process.env.CARGO_TARGET_DIR)
    : join(root, "target");
}

/** Builds the executables, the helper and the bundler for `target`. */
function build(target, info, ffmpegDir, cefDir) {
  const env = { ...process.env, FFMPEG_DIR: ffmpegDir, CEF_PATH: cefDir };
  // Where the executables find FFmpeg's libraries: beside them on Linux (and Windows, which looks
  // there anyway); in the bundle's Frameworks on macOS, from the main executables and from the
  // helper apps inside Frameworks.
  const rpaths = {
    macos: ["@executable_path/../Frameworks", "@executable_path/../../.."],
    linux: ["$ORIGIN"],
    windows: [],
  }[info.os];
  const flags = rpaths.flatMap((path) => ["-C", `link-arg=-Wl,-rpath,${path}`]);
  if (info.os === "linux") flags.push("-C", "link-arg=-Wl,--disable-new-dtags");
  if (flags.length > 0)
    env[`CARGO_TARGET_${target.toUpperCase().replaceAll("-", "_")}_RUSTFLAGS`] = flags.join(" ");
  if (info.os === "macos") env.MACOSX_DEPLOYMENT_TARGET = pins.macos.deploymentTarget;
  log(`building for ${target}`);
  run(
    "cargo",
    [
      "build",
      "--release",
      "--locked",
      "--target",
      target,
      "-p",
      "vignette-native",
      "--bins",
      "-p",
      "vignette-moq-native",
    ],
    { env },
  );
  return env;
}

function version() {
  const metadata = JSON.parse(
    output("cargo", ["metadata", "--no-deps", "--format-version", "1", "--locked"]),
  );
  const crate = metadata.packages.find((candidate) => candidate.name === "vignette-native");
  if (!crate) fail("cargo metadata has no vignette-native.");
  return crate.version;
}

/** The first file named `name` under `dir`, a few levels down. */
function find(dir, name, depth = 3) {
  if (!existsSync(dir) || depth < 0) return undefined;
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const path = join(dir, entry.name);
    if (entry.name === name) return path;
    if (entry.isDirectory()) {
      const found = find(path, name, depth - 1);
      if (found) return found;
    }
  }
  return undefined;
}

/** FFmpeg's libraries, as the executables load them (by major version). */
function ffmpegLibraries(info, ffmpegDir) {
  const pattern = {
    macos: /^lib[a-z]+\.\d+\.dylib$/u,
    linux: /^lib[a-z]+\.so\.\d+$/u,
    windows: /^[a-z]+-\d+\.dll$/u,
  }[info.os];
  const dir = join(ffmpegDir, info.os === "windows" ? "bin" : "lib");
  const libraries = readdirSync(dir).filter((name) => pattern.test(name));
  if (libraries.length === 0) fail(`no FFmpeg libraries in ${dir}`);
  return libraries.map((name) => join(dir, name));
}

/** Lays out the distribution in a fresh `stage`; returns where the executables are. */
function assemble(target, info, env, ffmpegDir, cefDir, stage, name) {
  rmSync(stage, { recursive: true, force: true });
  mkdirSync(stage, { recursive: true });
  const release = join(targetDir(), target, "release");
  const suffix = info.os === "windows" ? ".exe" : "";
  const bundler = join(release, `vignette-native-bundle${suffix}`);
  const executables = output(bundler, ["--out", stage, ...EXECUTABLES], { env })
    .trim()
    .split(/\r?\n/u);

  const libraries =
    info.os === "macos" ? join(stage, `${EXECUTABLES[0]}.app`, "Contents", "Frameworks") : stage;
  for (const library of ffmpegLibraries(info, ffmpegDir))
    // Copied through any symlink, under the name the executables ask for.
    copyFileSync(library, join(libraries, basename(library)));

  const licences = join(stage, "LICENSES");
  mkdirSync(licences, { recursive: true });
  copyFileSync(join(root, "LICENSE"), join(licences, "vignette-LICENSE"));
  for (const licence of ["LICENSE.txt", "LICENSE.md", "COPYING.LGPLv2.1", "COPYING.LGPLv3"])
    if (existsSync(join(ffmpegDir, licence)))
      copyFileSync(join(ffmpegDir, licence), join(licences, `ffmpeg-${licence}`));
  const credits = find(cefDir, "CREDITS.html");
  if (credits) copyFileSync(credits, join(licences, "chromium-CREDITS.html"));
  const ffmpegSource =
    info.os === "macos"
      ? `${pins.ffmpeg.source.url} (built with --disable-autodetect, VideoToolbox and AudioToolbox; no GPL parts)`
      : `${pins.ffmpeg.sourceOfPrebuilt} (BtbN/FFmpeg-Builds, ${pins.ffmpeg.prebuilt[target].url})`;
  writeFileSync(
    join(stage, "NOTICE.md"),
    `# ${name}

The Vignette native runtime (MIT; see LICENSES/vignette-LICENSE), built for ${target}.

It includes:

- **FFmpeg ${pins.ffmpeg.version}**, as shared libraries, under the ${pins.ffmpeg.license}
  (LICENSES/ffmpeg-*). Source: ${ffmpegSource}. You may replace the libraries with your own build of
  the same major versions.
- **Chromium Embedded Framework** (BSD-3-Clause) and Chromium, whose components' licences are in
  LICENSES/chromium-CREDITS.html.

Run \`${info.os === "macos" ? `${EXECUTABLES[0]}.app/Contents/MacOS/vignette-native` : "vignette-native"} --help\`.
\`vignette-native-moq\` is the runtime with the \`moq\` source kind; it runs the \`moq\` CLI (moq-cli),
from PATH or VIGNETTE_MOQ_CLI.
`,
  );
  return executables;
}

/** The files in `dir` whose names end with `extension`, as paths. */
function entries(dir, extension) {
  if (!existsSync(dir)) return [];
  return readdirSync(dir)
    .filter((entry) => entry.endsWith(extension))
    .map((entry) => join(dir, entry));
}

/** A codesign call for `identity` ("-" is ad hoc): executables get the hardened runtime. */
function codesigner(identity) {
  if (identity === "-") return (path) => run("codesign", ["--force", "--sign", "-", path]);
  const entitlements = join(packaging, "entitlements.plist");
  const hardened = ["--options", "runtime", "--entitlements", entitlements];
  return (path, executable) =>
    run("codesign", [
      "--force",
      "--sign",
      identity,
      "--timestamp",
      ...(executable ? hardened : []),
      path,
    ]);
}

/** Signs the app bundle, innermost code first: ad hoc, or with Developer ID and notarized. */
function signMac(stage) {
  const app = join(stage, `${EXECUTABLES[0]}.app`);
  const identity = process.env.APPLE_SIGNING_IDENTITY || "-";
  const sign = codesigner(identity);
  const frameworks = join(app, "Contents", "Frameworks");
  const framework = join(frameworks, "Chromium Embedded Framework.framework");
  for (const library of entries(frameworks, ".dylib")) sign(library, false);
  for (const library of entries(join(framework, "Libraries"), ".dylib")) sign(library, false);
  sign(framework, false);
  for (const helper of entries(frameworks, ".app")) sign(helper, true);
  for (const executable of EXECUTABLES.slice(1))
    sign(join(app, "Contents", "MacOS", executable), true);
  sign(app, true);
  run("codesign", ["--verify", "--deep", "--strict", app]);
  log(identity === "-" ? "signed ad hoc" : `signed with ${identity}`);
  if (identity !== "-") notarize(app, stage);
}

/** Notarizes and staples `app`, when the App Store Connect API key's variables are set. */
function notarize(app, stage) {
  const { APPLE_API_KEY: key, APPLE_API_KEY_ID: keyId, APPLE_API_ISSUER: issuer } = process.env;
  if (!key || !keyId || !issuer) return;
  const zip = join(tmpdir(), `${basename(stage)}-notarize.zip`);
  run("ditto", ["-c", "-k", "--keepParent", app, zip]);
  const credentials = ["--key", key, "--key-id", keyId, "--issuer", issuer];
  run("xcrun", ["notarytool", "submit", zip, ...credentials, "--wait"]);
  run("xcrun", ["stapler", "staple", app]);
  rmSync(zip, { force: true });
  log("notarized and stapled");
}

/** Whether `path` is an ELF file (its first four bytes). */
function isElf(path) {
  const magic = Buffer.alloc(4);
  const file = openSync(path, "r");
  try {
    readSync(file, magic, 0, 4, 0);
  } finally {
    closeSync(file);
  }
  return magic.equals(Buffer.from([0x7f, 0x45, 0x4c, 0x46]));
}

/** Strips debug information from the stage's ELF files: CEF's libcef.so ships with it (2.5 GB). */
function stripLinux(stage) {
  for (const entry of readdirSync(stage, { withFileTypes: true })) {
    const path = join(stage, entry.name);
    if (entry.isFile() && isElf(path)) run("strip", ["--strip-debug", path]);
  }
}

/** Libraries a macOS binary may load from outside the bundle: the system's only. */
const SYSTEM_LIBRARY = /^(\/usr\/lib\/|\/System\/|@rpath\/|@executable_path\/|@loader_path\/)/u;

/** Fails if any of the bundle's own binaries links a library outside the bundle and the system. */
function checkMacLinks(stage) {
  const app = join(stage, `${EXECUTABLES[0]}.app`);
  const frameworks = join(app, "Contents", "Frameworks");
  const binaries = [
    ...EXECUTABLES.map((executable) => join(app, "Contents", "MacOS", executable)),
    // The base helper: its variants ("Helper (GPU)" and so on) are copies, and otool reads a path
    // ending in parentheses as an archive's member.
    ...entries(frameworks, " Helper.app").map((helper) =>
      join(helper, "Contents", "MacOS", basename(helper, ".app")),
    ),
    ...entries(frameworks, ".dylib"),
  ];
  for (const binary of binaries) {
    const linked = output("otool", ["-L", binary])
      .split("\n")
      .slice(1)
      .map((line) => line.trim().split(" (")[0])
      .filter(Boolean);
    const foreign = linked.filter((library) => !SYSTEM_LIBRARY.test(library));
    if (foreign.length > 0)
      fail(`${relative(stage, binary)} links outside the bundle: ${foreign.join(", ")}`);
  }
}

/** Fails if the dynamic loader cannot find a library an executable needs. */
function checkLinuxLinks(executables) {
  for (const executable of executables) {
    const missing = output("ldd", [executable])
      .split("\n")
      .filter((line) => line.includes("not found"));
    if (missing.length > 0) fail(`${basename(executable)}: ${missing.join("; ")}`);
  }
}

/** Checks every executable starts (its libraries resolve) and links nothing from the build machine. */
function verify(info, stage, executables) {
  if (info.os === "macos") checkMacLinks(stage);
  if (info.os === "linux") checkLinuxLinks(executables);
  for (const executable of executables) {
    const result = spawnSync(executable, ["--version"], { encoding: "utf8" });
    const why = result.status ?? result.error?.message;
    if (result.status !== 0)
      fail(`${relative(stage, executable)} --version failed (${why}): ${result.stderr}`);
    log(result.stdout.trim());
  }
}

function archive(info, stage, out) {
  mkdirSync(out, { recursive: true });
  const name = basename(stage);
  const file = join(out, `${name}${info.os === "windows" ? ".zip" : ".tar.gz"}`);
  rmSync(file, { force: true });
  const args = info.os === "windows" ? ["-a", "-cf", file] : ["-czf", file];
  // No AppleDouble files for extended attributes in a macOS archive.
  run(tar(), [...args, "-C", dirname(stage), name], {
    env: { ...process.env, COPYFILE_DISABLE: "1" },
  });
  return file;
}

/** Runs this script for a Linux target in the pinned build image. */
function dockerBuild(target, info) {
  const toolchain = /^channel\s*=\s*"([^"]+)"/mu.exec(
    readFileSync(join(root, "rust-toolchain.toml"), "utf8"),
  )?.[1];
  if (!toolchain) fail("rust-toolchain.toml names no channel.");
  const dockerfile = join(packaging, "linux.Dockerfile");
  const digest = createHash("sha256")
    .update(readFileSync(dockerfile))
    .update(toolchain)
    .digest("hex")
    .slice(0, 12);
  const image = `vignette-native-dist:${info.arch}-${digest}`;
  run("docker", [
    "build",
    "--platform",
    info.platform,
    "--build-arg",
    `RUST_TOOLCHAIN=${toolchain}`,
    "-t",
    image,
    "-f",
    dockerfile,
    packaging,
  ]);
  const out = resolve(root, options.out);
  if (relative(root, out).startsWith(".."))
    fail("--out must be inside the repository with --docker.");
  run("docker", [
    "run",
    "--rm",
    "--platform",
    info.platform,
    "-v",
    `${root}:/work`,
    "-w",
    "/work",
    // Cargo's downloads persist between runs; the build has its own target directory, apart from
    // the host's.
    "-v",
    `vignette-native-dist-cargo-${info.arch}:/usr/local/cargo/registry`,
    "-e",
    `CARGO_TARGET_DIR=target/docker-${info.arch}`,
    image,
    "node",
    "scripts/native-dist.mjs",
    "--target",
    target,
    "--out",
    relative(root, out).replaceAll("\\", "/"),
  ]);
}

/** Fails unless this machine builds `target`: any macOS target on a Mac, else only its own. */
function checkHost(host, target, info) {
  const hostOs = TARGETS.get(host)?.os ?? process.platform;
  if (info.os === hostOs && (info.os === "macos" || target === host)) return;
  const advice = info.os === "linux" ? "use --docker." : "build it on that platform (CI does).";
  fail(`${target} cannot be built on ${host}; ${advice}`);
}

/**
 * Builds `--target` (default this machine's): a Linux target with `--docker` reruns this script in
 * the build image; otherwise FFmpeg, then the executables, then the staged layout, signed (macOS),
 * checked, archived and hashed.
 */
async function main() {
  const host = hostTriple();
  const target = options.target ?? host;
  const info = TARGETS.get(target);
  if (!info) fail(`unknown target ${target}; targets: ${[...TARGETS.keys()].join(", ")}`);
  if (options.docker) {
    if (info.os !== "linux") fail("--docker builds Linux targets.");
    dockerBuild(target, info);
    return;
  }
  checkHost(host, target, info);

  const deps = join(root, "target", "native-deps", target);
  const cefDir = join(deps, "cef");
  const ffmpegDir = await ffmpeg(target, info, deps);
  const env = build(target, info, ffmpegDir, cefDir);
  const name = `vignette-native-${version()}-${target}`;
  const stage = join(targetDir(), "native-dist", target, name);
  const executables = assemble(target, info, env, ffmpegDir, cefDir, stage, name);
  if (info.os === "macos") signMac(stage);
  if (info.os === "linux") stripLinux(stage);
  verify(info, stage, executables);
  const file = archive(info, stage, resolve(root, options.out));
  const hash = await sha256(file);
  writeFileSync(`${file}.sha256`, `${hash}  ${basename(file)}\n`);
  const megabytes = (statSync(file).size / 1024 / 1024).toFixed(0);
  log(`${relative(root, file)} (${megabytes} MB, sha256 ${hash})`);
}

await main();
