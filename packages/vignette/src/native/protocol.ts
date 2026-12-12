import { z } from "zod";

import { StatusLineSchema } from "../target/status-line.js";

// The native runtime's control protocol (`vignette-native - --control`; the Rust side is
// `vignette_native_process::protocol`): one JSON message per line, configuration and stream
// messages in, `hello`, status, output states and statistics out.

/** The protocol version this driver speaks. */
export const PROTOCOL = 2;

/**
 * How the program is encoded: H.264 at a constant bitrate, AAC-LC at 48 kHz stereo. Without a
 * size or frame rate, the canvas's.
 */
export interface Encoding {
  /** The frame size; the canvas is scaled to it. Both or neither. */
  readonly width?: number;
  readonly height?: number;
  /** Frames a second. */
  readonly frameRate?: number;
  /** kb/s. Default 6000. */
  readonly videoKbps?: number;
  /** kb/s. Default 160. */
  readonly audioKbps?: number;
  /** Default 2. */
  readonly keyframeSeconds?: number;
  /** FFmpeg's name for the H.264 encoder, such as `h264_nvenc`; by default the platform's hardware encoders first. */
  readonly encoder?: string;
}

/**
 * An output published to `url` (`rtmp://`, `rtsp://`, `srt://`, or a file), reconnecting after a
 * failure. `id` is the application's name for it.
 */
export interface StreamOutputConfig {
  readonly id: string;
  readonly kind: "stream";
  readonly url: string;
}

/**
 * An output recorded to a new fragmented MP4 file in `directory` each time it starts, named by the
 * time it started (UTC).
 */
export interface RecordOutputConfig {
  readonly id: string;
  readonly kind: "record";
  readonly directory: string;
}

/** One place the program goes. */
export type OutputConfig = StreamOutputConfig | RecordOutputConfig;

/** How the program is encoded, and where it goes. */
export interface ProgramConfig {
  readonly encoding?: Encoding;
  readonly outputs: readonly OutputConfig[];
}

/** The `configure` message: the program's configuration, and how often to report statistics. */
export interface ConfigureMessage extends ProgramConfig {
  readonly type: "configure";
  /** Seconds between statistics reports; without it, none. */
  readonly statsSeconds?: number;
}

const OutputPhaseSchema = z.enum(["connecting", "open", "retry-wait", "closed"]);
/** Where an output is. */
export type OutputPhase = z.output<typeof OutputPhaseSchema>;

const OutputStateSchema = z.object({
  phase: OutputPhaseSchema,
  error: z.string().optional(),
  file: z.string().optional(),
});
/**
 * An output's state: `connecting` (opening, and waiting for a keyframe), `open` (writing),
 * `retry-wait` (failed, opening again shortly) or `closed`; why it last failed; a recording's
 * current file.
 */
export type OutputState = z.output<typeof OutputStateSchema>;

const StatsReportSchema = z.object({
  seconds: z.number(),
  frame: z.object({ width: z.number(), height: z.number(), rate: z.number() }),
  encoder: z.string().optional(),
  fps: z.number(),
  lateFrames: z.number(),
  droppedFrames: z.number(),
  encodedFps: z.number(),
  drawMs: z.number(),
  drawMaxMs: z.number(),
  readbackMs: z.number(),
  readbackMaxMs: z.number(),
  encodeMs: z.number(),
  encodeMaxMs: z.number(),
  audioBlocksPerSecond: z.number(),
  audioLateBlocks: z.number(),
  audioDropped: z.number(),
  items: z.number(),
  audible: z.number(),
  outputs: z.record(
    z.string(),
    z.object({
      bytes: z.number(),
      bitrate: z.number(),
      congestion: z.number(),
      dropped: z.number(),
    }),
  ),
  sources: z.record(z.string(), z.object({ fps: z.number() })),
});
/**
 * What the runtime did over one interval: frames composited a second (`fps`), skipped because
 * compositing fell behind (`lateFrames`) or dropped before encoding (`droppedFrames`), encoding
 * and drawing times; per output its bytes, bitrate, congestion (its queue's fill, 0 to 1) and
 * packets dropped; per source the frames it presented a second. Counts are since the last report.
 */
export type StatsReport = z.output<typeof StatsReportSchema>;

const HelloSchema = z.object({
  protocol: z.number(),
  version: z.string(),
  gpu: z.object({ name: z.string(), backend: z.string() }).optional(),
  kinds: z.array(z.string()).default([]),
});
/** What the runtime says of itself: its protocol and version, its GPU, the source kinds it renders. */
export type Hello = z.output<typeof HelloSchema>;

/** One line the runtime writes. */
export const OutboundSchema = z.discriminatedUnion("type", [
  HelloSchema.extend({ type: z.literal("hello") }),
  z.object({ type: z.literal("status"), status: StatusLineSchema, layer: z.string().optional() }),
  z.object({ type: z.literal("outputs"), outputs: z.record(z.string(), OutputStateSchema) }),
  z.object({ type: z.literal("stats"), stats: StatsReportSchema }),
]);
export type Outbound = z.output<typeof OutboundSchema>;
