// Measures how the native runtime scales: many sources of each kind, resolutions, frame rates and
// bitrates. Each scenario is a show streamed to the runtime on stdin, encoded to a file; the
// runtime's `--stats` lines, its process tree's CPU time and memory, and the time the show takes
// to settle are recorded, one JSON line per scenario.
//
//   node scripts/native-bench.mjs <vignette-native executable> [options]
//     --suite <name>    color, image, video, video1080, browser, text, resolution, framerate,
//                       bitrate, or all (default all); several with commas. `churn` (not in all)
//                       adds and removes real sources for minutes, sampling threads, memory and
//                       Chromium's processes, to find leaks
//     --seconds <n>     measured seconds per scenario, after a warm-up (default 15)
//     --out <file>      results, as JSON lines (default bench-results.jsonl)
//
// Needs the ffmpeg CLI, to make the media. The executable must be able to run Chromium (on macOS
// the bundle's, `vignette-native.app/Contents/MacOS/vignette-native`).
import { execFileSync, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import {
  appendFileSync,
  existsSync,
  mkdirSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { extname, join } from "node:path";
import { parseArgs } from "node:util";

const { values: options, positionals } = parseArgs({
  allowPositionals: true,
  options: {
    suite: { type: "string", default: "all" },
    seconds: { type: "string", default: "15" },
    out: { type: "string", default: "bench-results.jsonl" },
    "churn-kinds": { type: "string", default: "video,browser,text" },
    "churn-cycles": { type: "string", default: "120" },
  },
});
const runtime = positionals[0];
if (!runtime || !existsSync(runtime)) {
  process.stderr.write(
    "Usage: native-bench.mjs <vignette-native executable> [--suite …] [--seconds n] [--out file]\n",
  );
  process.exit(1);
}
const measureSeconds = Number(options.seconds);
const warmupSeconds = 5;

// The media, made once.
const media = join(tmpdir(), "vignette-native-bench-media");
function makeMedia() {
  mkdirSync(media, { recursive: true });
  const ffmpeg = (args, file) => {
    if (!existsSync(join(media, file)))
      execFileSync("ffmpeg", ["-loglevel", "error", "-y", ...args, join(media, file)]);
  };
  // 10 s of moving 1080p30 with a tone: H.264 High, as cameras and screen recordings are.
  ffmpeg(
    [
      "-f",
      "lavfi",
      "-i",
      "testsrc2=size=1920x1080:rate=30",
      "-f",
      "lavfi",
      "-i",
      "sine=frequency=440:sample_rate=48000",
      "-t",
      "10",
      "-c:v",
      "libx264",
      "-preset",
      "veryfast",
      "-b:v",
      "8M",
      "-pix_fmt",
      "yuv420p",
      "-c:a",
      "aac",
      "-b:a",
      "128k",
    ],
    "clip1080.mp4",
  );
  ffmpeg(
    [
      "-f",
      "lavfi",
      "-i",
      "testsrc2=size=1280x720:rate=30",
      "-f",
      "lavfi",
      "-i",
      "sine=frequency=330:sample_rate=48000",
      "-t",
      "10",
      "-c:v",
      "libx264",
      "-preset",
      "veryfast",
      "-b:v",
      "4M",
      "-pix_fmt",
      "yuv420p",
      "-c:a",
      "aac",
      "-b:a",
      "128k",
    ],
    "clip720.mp4",
  );
  ffmpeg(["-f", "lavfi", "-i", "testsrc=size=512x512", "-frames:v", "1"], "image.png");
  // A page that repaints every frame: a canvas drawn each animation frame, and CSS animation.
  writeFileSync(
    join(media, "anim.html"),
    `<!doctype html><html><body style="margin:0;background:#123;overflow:hidden">
<canvas id="c" style="width:100vw;height:100vh"></canvas>
<div style="position:absolute;top:10%;left:10%;font:bold 48px sans-serif;color:#fff;animation:spin 2s linear infinite">Vignette</div>
<style>@keyframes spin{to{transform:rotate(360deg)}}</style>
<script>
const c = document.getElementById("c"), g = c.getContext("2d");
function frame(t) {
  c.width = innerWidth; c.height = innerHeight;
  for (let i = 0; i < 40; i++) {
    g.fillStyle = "hsl(" + ((t / 10 + i * 9) % 360) + ",80%,55%)";
    g.fillRect((Math.sin(t / 700 + i) * 0.5 + 0.5) * c.width, (Math.cos(t / 900 + i * 1.3) * 0.5 + 0.5) * c.height, 60, 60);
  }
  requestAnimationFrame(frame);
}
requestAnimationFrame(frame);
</script></body></html>`,
  );
}

const assetNames = ["clip1080.mp4", "clip720.mp4", "image.png", "anim.html"];
function assetEntries() {
  return assetNames
    .filter((name) => !name.endsWith(".html"))
    .map((name) => ({
      name,
      hash: `sha256-${createHash("sha256")
        .update(readFileSync(join(media, name)))
        .digest("base64")}`,
    }));
}

function serve() {
  const types = { ".mp4": "video/mp4", ".png": "image/png", ".html": "text/html" };
  const server = createServer((request, response) => {
    const name = decodeURIComponent(new URL(request.url, "http://x").pathname.slice(1));
    if (!assetNames.includes(name)) {
      response.writeHead(404).end();
      return;
    }
    response.writeHead(200, { "content-type": types[extname(name)] ?? "application/octet-stream" });
    response.end(readFileSync(join(media, name)));
  });
  return new Promise((done) => server.listen(0, "127.0.0.1", () => done(server)));
}

const channel = {
  volumeDb: -12,
  muted: false,
  balance: 0,
  mono: false,
  syncOffsetMs: 0,
  monitor: "monitor-and-output",
  tracks: [1],
  filters: [
    {
      kind: "compressor",
      id: "comp",
      attackMs: 6,
      releaseMs: 60,
      ratio: 4,
      thresholdDb: -18,
      outputDb: 0,
    },
  ],
};

/** One source of `kind`, number `index`, sized `size`. */
function source(kind, index, size, base) {
  const id = `${kind}-${index}`;
  switch (kind) {
    case "color": {
      const rgb = (Math.imul(index + 1, 2654435761) >>> 8) & 0xffffff;
      return { id, kind, props: { color: `#${rgb.toString(16).padStart(6, "0")}` }, size };
    }
    case "image":
      return { id, kind, props: { src: "image.png" }, size };
    case "video":
      return {
        id,
        kind,
        props: { src: "clip720.mp4", loop: true, restartOnShow: false },
        size: { width: 1280, height: 720 },
        audio: channel,
      };
    case "video1080":
      return {
        id,
        kind: "video",
        props: { src: "clip1080.mp4", loop: true, restartOnShow: false },
        size: { width: 1920, height: 1080 },
        audio: channel,
      };
    case "browser":
      return {
        id,
        kind,
        props: { url: `${base}anim.html?page=${index}` },
        size: { width: 640, height: 360 },
      };
    case "text":
      return {
        id,
        kind,
        props: {
          text: `Source ${index}\nsecond line`,
          style: { fontSize: 28, color: "#ffffff", fontWeight: "bold" },
        },
        size,
      };
    default:
      throw new Error(`unknown kind ${kind}`);
  }
}

/** A typical broadcast: full-screen video, an animated overlay page, a lower third, logos. */
function mixedScene(width, height, base) {
  const logos = Array.from({ length: 8 }, (_, index) => index);
  return {
    sources: [
      source("video1080", 0, null, base),
      source("browser", 1, null, base),
      source("text", 2, { width: width / 2, height: height / 10 }, base),
      ...logos.map((index) => source("color", index + 3, { width: 64, height: 64 }, base)),
    ],
    rects: [
      { x: 0, y: 0, width, height },
      { x: width * 0.6, y: height * 0.05, width: width * 0.35, height: height * 0.35 },
      { x: width * 0.05, y: height * 0.8, width: width / 2, height: height / 10 },
      ...logos.map((index) => ({
        x: width * (0.05 + index * 0.05),
        y: height * 0.05,
        width: width * 0.04,
        height: width * 0.04,
      })),
    ],
  };
}

/** `count` sources of `kind` in a grid over the canvas. */
function gridScene(kind, count, width, height, base) {
  const columns = Math.ceil(Math.sqrt((count * width) / height));
  const rows = Math.ceil(count / columns);
  const cell = { width: width / columns, height: height / rows };
  const rects = Array.from({ length: count }, (_, index) => ({
    x: (index % columns) * cell.width,
    y: Math.floor(index / columns) * cell.height,
    width: cell.width,
    height: cell.height,
  }));
  return {
    sources: rects.map((rect, index) =>
      source(kind, index, { width: rect.width, height: rect.height }, base),
    ),
    rects,
  };
}

/** The setup and first update of a scenario's show. */
function show({ kind, count, width, height, fps }, base) {
  const canvas = { width, height, frameRate: fps };
  const { sources, rects } =
    kind === "mixed"
      ? mixedScene(width, height, base)
      : gridScene(kind, count, width, height, base);
  const items = sources.map((source, index) => ({
    id: `item-${index}`,
    sourceId: source.id,
    frame: rects[index],
    placement: {
      destination: rects[index],
      sourceCrop: { top: 0, right: 0, bottom: 0, left: 0 },
      alignment: { horizontal: "center", vertical: "center" },
      fit: "stretch",
    },
    visible: true,
    opacity: 1,
    rotation: 0,
  }));
  const setup = {
    kind: "setup",
    id: "bench",
    canvas,
    assets: { version: "bench", entries: assetEntries() },
    serve: { assets: base },
  };
  const update = {
    kind: "update",
    snapshot: {
      id: "bench",
      revision: 1,
      canvas,
      activeScene: "main",
      scenes: [{ id: "main", items, audio: [] }],
      sources,
      mix: { volumeDb: 0, limiter: { thresholdDb: -1, releaseMs: 60 } },
    },
  };
  return [setup, update];
}

/** The video's average and largest one-second bitrate in `file` after `skip` seconds, in Mb/s. */
function videoBitrates(file, skip) {
  try {
    const packets = execFileSync(
      "ffprobe",
      [
        "-v",
        "error",
        "-select_streams",
        "v",
        "-show_entries",
        "packet=pts_time,size",
        "-of",
        "csv=p=0",
        file,
      ],
      { encoding: "utf8", maxBuffer: 1 << 28 },
    )
      .trim()
      .split("\n")
      .map((line) => line.split(",").map(Number))
      .filter(([time]) => time >= skip);
    if (packets.length < 2) return { videoMbps: null, peakMbps: null };
    const seconds = new Map();
    for (const [time, size] of packets)
      seconds.set(Math.floor(time), (seconds.get(Math.floor(time)) ?? 0) + size);
    const whole = [...seconds.entries()].slice(1, -1).map(([, bytes]) => (bytes * 8) / 1e6);
    return { videoMbps: round(mean(whole)), peakMbps: round(Math.max(...whole)) };
  } catch {
    return { videoMbps: null, peakMbps: null };
  }
}

/** CPU seconds and resident memory of `pid` and its descendants (Chromium's helpers). */
function processTree(pid) {
  const rows = execFileSync("ps", ["-A", "-o", "pid=,ppid=,time=,rss="], { encoding: "utf8" })
    .trim()
    .split("\n")
    .map((line) => line.trim().split(/\s+/u));
  const children = new Map();
  for (const [child, parent] of rows)
    children.set(parent, [...(children.get(parent) ?? []), child]);
  const tree = new Set();
  const visit = (id) => {
    tree.add(id);
    for (const child of children.get(id) ?? []) visit(child);
  };
  visit(String(pid));
  const seconds = (time) => time.split(":").reduce((total, part) => total * 60 + Number(part), 0);
  let cpu = 0;
  let rss = 0;
  let own = 0;
  for (const [id, , time, kilobytes] of rows) {
    if (!tree.has(id)) continue;
    cpu += seconds(time);
    rss += Number(kilobytes);
    if (id === String(pid)) own = Number(kilobytes);
  }
  return {
    cpu,
    rssMb: Math.round(rss / 1024),
    ownRssMb: Math.round(own / 1024),
    processes: tree.size,
  };
}

const sleep = (ms) => new Promise((done) => setTimeout(done, ms));

/** Calls `line` with each complete line `stream` writes. */
function eachLine(stream, line) {
  let buffered = "";
  stream.setEncoding("utf8");
  stream.on("data", (text) => {
    const lines = (buffered + text).split("\n");
    buffered = lines.pop();
    lines.forEach(line);
  });
}

/** A JSON line, or undefined for anything else the runtime printed. */
function parseJson(line) {
  try {
    return JSON.parse(line);
  } catch {
    return undefined;
  }
}

/** Whether `child` exits within `ms`; killed if not. */
async function exits(child, ms) {
  const exited = await Promise.race([
    new Promise((done) => child.on("exit", () => done(true))),
    sleep(ms).then(() => false),
  ]);
  if (!exited) child.kill("SIGKILL");
  return exited;
}

/** One scenario's result from its statistics lines in the measured window. */
function summarize(spec, window, extra) {
  const sum = (key) => window.reduce((total, line) => total + line[key], 0);
  const average = (key) => round(mean(window.map((line) => line[key])));
  const longest = (key) => round(Math.max(0, ...window.map((line) => line[key])));
  return {
    ...spec,
    fps: average("fps"),
    targetFps: spec.fps,
    lateFrames: sum("lateFrames"),
    drawMs: average("drawMs"),
    drawMaxMs: longest("drawMaxMs"),
    readbackMs: average("readbackMs"),
    encodedFps: average("encodedFps"),
    encodeMs: average("encodeMs"),
    encodeMaxMs: longest("encodeMaxMs"),
    videoDropped: sum("droppedFrames"),
    audioDropped: sum("audioDropped"),
    audioLateBlocks: sum("audioLateBlocks"),
    // Each line's per-source frame rates, summed: what every source presented a second.
    sourceFps: round(
      mean(
        window.map((line) =>
          Object.values(line.sources ?? {}).reduce((total, source) => total + source.fps, 0),
        ),
      ) / (spec.kind === "mixed" ? 1 : spec.count),
    ),
    items: window.at(-1)?.items ?? null,
    audible: window.at(-1)?.audible ?? null,
    ...extra,
  };
}

function describe(result) {
  const pad = (value, width) => String(value).padStart(width);
  return `${result.name.padEnd(28)} settle ${pad(result.settleMs, 6)} ms  fps ${pad(result.fps, 6)}/${result.targetFps}  late ${pad(result.lateFrames, 5)}  draw ${pad(result.drawMs, 6)} ms  readback ${pad(result.readbackMs, 5)} ms  encode ${pad(result.encodeMs, 5)} ms  drop ${result.videoDropped}/${result.audioDropped}  src ${pad(result.sourceFps, 5)} fps  cpu ${pad(result.cpuCores, 5)} cores  rss ${result.rssMb} MB\n`;
}
const mean = (values) => (values.length ? values.reduce((a, b) => a + b, 0) / values.length : 0);
const round = (value, places = 2) => Math.round(value * 10 ** places) / 10 ** places;

/**
 * Runs one scenario: the runtime started, the show streamed, the time it takes to settle, a
 * warm-up, then the measured window (statistics, CPU time, memory, output size), then shutdown.
 */
async function scenario(name, spec, server) {
  const base = `http://127.0.0.1:${server.address().port}/`;
  const output = join(tmpdir(), `vignette-native-bench-${process.pid}.ts`);
  rmSync(output, { force: true });
  const dir = join(tmpdir(), "vignette-native-bench-dir");
  const args = [
    "-",
    "--output",
    output,
    "--status-json",
    "--quiet",
    "--stats",
    "1",
    "--dir",
    dir,
    "--video-bitrate",
    String(spec.bitrate ?? 6000),
  ];
  const child = spawn(runtime, args, { stdio: ["pipe", "pipe", "pipe"] });
  const stats = [];
  const state = { settledAt: null, stderrTail: "" };
  const started = performance.now();
  eachLine(child.stdout, (line) => {
    // The first status line with a settled revision: the show is composited.
    const settled = parseJson(line)?.revision?.settled ?? 0;
    if (state.settledAt === null && settled >= 1) state.settledAt = performance.now();
  });
  eachLine(child.stderr, (line) => {
    const report = line.startsWith('{"stats"') ? parseJson(line) : undefined;
    if (report) stats.push({ at: performance.now(), ...report.stats });
    else state.stderrTail = `${state.stderrTail}${line}\n`.slice(-2000);
  });
  for (const message of show(spec, base)) child.stdin.write(`${JSON.stringify(message)}\n`);
  const deadline = performance.now() + 90_000;
  while (state.settledAt === null && performance.now() < deadline && child.exitCode === null)
    await sleep(50);
  await sleep(warmupSeconds * 1000);
  const size = () => (existsSync(output) ? statSync(output).size : 0);
  const before = { tree: processTree(child.pid), at: performance.now(), size: size() };
  await sleep(measureSeconds * 1000);
  const after = { tree: processTree(child.pid), at: performance.now(), size: size() };
  child.stdin.end();
  const exitedCleanly = await exits(child, 30_000);
  const bitrates = videoBitrates(output, warmupSeconds + 2);
  rmSync(output, { force: true });

  const windowSeconds = (after.at - before.at) / 1000;
  const result = summarize(
    { name, ...spec },
    stats.filter((line) => line.at >= before.at),
    {
      settleMs: state.settledAt === null ? null : Math.round(state.settledAt - started),
      cpuCores: round((after.tree.cpu - before.tree.cpu) / windowSeconds),
      rssMb: after.tree.rssMb,
      runtimeRssMb: after.tree.ownRssMb,
      processes: after.tree.processes,
      outputMbps: round(((after.size - before.size) * 8) / windowSeconds / 1e6),
      ...bitrates,
      exitedCleanly,
      errors: state.stderrTail
        .split("\n")
        .filter((line) => /ERROR|error|panicked/u.test(line))
        .slice(-3),
    },
  );
  appendFileSync(options.out, `${JSON.stringify(result)}\n`);
  process.stdout.write(describe(result));
  return result;
}

/** Threads of `pid` (macOS `ps -M` lists one line per thread). */
function threads(pid) {
  return (
    execFileSync("ps", ["-M", "-p", String(pid)], { encoding: "utf8" })
      .trim()
      .split("\n").length - 1
  );
}

/**
 * Leak hunting: alternates between an empty scene and one with 8 videos, 4 animated pages and 10
 * texts, every `period` ms, for `cycles` cycles; samples the runtime's threads, its memory and the
 * process tree after every empty scene settles.
 */
async function churn(server, kinds, cycles = 120, period = 1000) {
  const base = `http://127.0.0.1:${server.address().port}/`;
  const output = join(tmpdir(), `vignette-native-churn-${process.pid}.ts`);
  const child = spawn(
    runtime,
    [
      "-",
      "--output",
      output,
      "--status-json",
      "--quiet",
      "--dir",
      join(tmpdir(), "vignette-native-bench-dir"),
    ],
    {
      stdio: ["pipe", "pipe", "inherit"],
    },
  );
  let settled = 0;
  eachLine(child.stdout, (line) => {
    settled = Math.max(settled, parseJson(line)?.revision?.settled ?? 0);
  });
  const spec = { width: 1920, height: 1080, fps: 30 };
  const counts = { video: 8, browser: 4, text: 10, image: 10, color: 10 };
  const scenes = kinds.map((kind) => show({ kind, count: counts[kind], ...spec }, base));
  const [setup, full] = scenes[0];
  for (const [index, [, more]] of scenes.slice(1).entries()) {
    full.snapshot.sources.push(...more.snapshot.sources);
    full.snapshot.scenes[0].items.push(
      ...more.snapshot.scenes[0].items.map((item) => ({ ...item, id: `${index}-${item.id}` })),
    );
  }
  const empty = {
    kind: "update",
    snapshot: { ...full.snapshot, scenes: [{ id: "main", items: [], audio: [] }], sources: [] },
  };
  child.stdin.write(`${JSON.stringify(setup)}\n`);
  const samples = [];
  for (let cycle = 0; cycle < cycles; cycle++) {
    const revision = cycle * 2 + 1;
    child.stdin.write(`${JSON.stringify({ ...full, snapshot: { ...full.snapshot, revision } })}\n`);
    await sleep(period / 2);
    child.stdin.write(
      `${JSON.stringify({ ...empty, snapshot: { ...empty.snapshot, revision: revision + 1 } })}\n`,
    );
    await sleep(period / 2);
    if (cycle % 10 === 9) {
      const deadline = performance.now() + 10_000;
      while (settled < revision + 1 && performance.now() < deadline) await sleep(50);
      await sleep(1500);
      const tree = processTree(child.pid);
      const sample = {
        pid: child.pid,
        cycle: cycle + 1,
        settled,
        threads: threads(child.pid),
        runtimeRssMb: tree.ownRssMb,
        treeRssMb: tree.rssMb,
        processes: tree.processes,
      };
      samples.push(sample);
      process.stdout.write(`churn ${JSON.stringify(sample)}\n`);
    }
  }
  child.stdin.end();
  await Promise.race([new Promise((done) => child.on("exit", done)), sleep(30_000)]);
  rmSync(output, { force: true });
  appendFileSync(
    options.out,
    `${JSON.stringify({ name: "churn", kinds, cycles, period, samples })}\n`,
  );
}

const p1080 = { width: 1920, height: 1080, fps: 30 };
const suites = {
  color: [1, 100, 500, 1000, 2000, 5000, 10000].map((count) => [
    `color x${count}`,
    { kind: "color", count, ...p1080 },
  ]),
  image: [1, 50, 100, 250, 500, 1000].map((count) => [
    `image x${count}`,
    { kind: "image", count, ...p1080 },
  ]),
  video: [1, 2, 4, 8, 12, 16, 24, 32].map((count) => [
    `video720 x${count}`,
    { kind: "video", count, ...p1080 },
  ]),
  video1080: [1, 2, 4, 8, 12, 16].map((count) => [
    `video1080 x${count}`,
    { kind: "video1080", count, ...p1080 },
  ]),
  video60: [1, 4, 8, 12, 16, 24].map((count) => [
    `video1080 x${count} @60`,
    { kind: "video1080", count, width: 1920, height: 1080, fps: 60 },
  ]),
  browser: [1, 2, 4, 8, 12, 16, 24, 32].map((count) => [
    `browser x${count}`,
    { kind: "browser", count, ...p1080 },
  ]),
  text: [1, 10, 25, 50, 100].map((count) => [`text x${count}`, { kind: "text", count, ...p1080 }]),
  resolution: [
    [1280, 720],
    [1920, 1080],
    [2560, 1440],
    [3840, 2160],
    [7680, 4320],
  ].map(([width, height]) => [
    `mixed ${width}x${height}`,
    { kind: "mixed", count: 11, width, height, fps: 30 },
  ]),
  framerate: [24, 30, 60, 120, 240].map((fps) => [
    `mixed 1080p${fps}`,
    { kind: "mixed", count: 11, width: 1920, height: 1080, fps },
  ]),
  bitrate: [1000, 3000, 6000, 12000, 25000, 50000].map((bitrate) => [
    `mixed 1080p60 ${bitrate / 1000} Mb/s`,
    { kind: "mixed", count: 11, width: 1920, height: 1080, fps: 60, bitrate },
  ]),
};

makeMedia();
const server = await serve();
const chosen = options.suite === "all" ? Object.keys(suites) : options.suite.split(",");
if (chosen.includes("churn")) {
  await churn(server, options["churn-kinds"].split(","), Number(options["churn-cycles"]));
  chosen.splice(chosen.indexOf("churn"), 1);
}
process.stdout.write(
  `${execFileSync("sysctl", ["-n", "machdep.cpu.brand_string"], { encoding: "utf8" }).trim()}, measuring ${measureSeconds} s after ${warmupSeconds} s\n`,
);
for (const suite of chosen) {
  if (!suites[suite]) throw new Error(`unknown suite ${suite}`);
  for (const [name, spec] of suites[suite]) await scenario(name, { suite, ...spec }, server);
}
server.close();
