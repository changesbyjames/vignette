import type { ConnectionPhase } from "../stream/sse.js";

/**
 * Where a target is in its lifecycle. `connecting` and `disconnected` apply to targets that own a
 * connection (OBS); every target passes through `downloading-assets` after each setup (when the
 * setup names assets it keeps), then alternates between `synchronising` and `settled` as updates
 * arrive.
 */
export type TargetPhase =
  | "idle"
  | "connecting"
  | "downloading-assets"
  | "synchronising"
  | "settled"
  | "error"
  | "disconnected"
  | "disposed";

/** The newest revision a target was asked for and the newest it has fully applied. */
export interface TargetRevision {
  readonly desired?: number;
  readonly settled?: number;
}

/**
 * Progress of the asset stage that follows each setup, or of the refresh after a setup that
 * changed only its assets. `failed` lists asset names.
 */
export interface TargetAssetProgress {
  readonly done: number;
  readonly total: number;
  readonly failed: readonly string[];
}

/**
 * The state of a target's connection to its medium or its stream: OBS's websocket, a page's SSE
 * connection. Reported by the medium through `CreateTargetOptions.connection`.
 */
export interface TargetConnection {
  readonly phase: ConnectionPhase;
  /** Why the last attempt failed, while `retry-wait` or `closed`. */
  readonly error?: Error;
}

/**
 * A target's sound: whether it plays (`blocked` while a browser waits for a user gesture before
 * it may, `unavailable` where the medium has no audio), and what of the snapshot's audio it
 * cannot apply.
 */
export interface TargetAudio {
  readonly state: "running" | "blocked" | "unavailable";
  /** Per source ID, the channel fields and filter IDs this target cannot apply. */
  readonly unsupported: Readonly<Record<string, readonly string[]>>;
  /** The master bus settings this target cannot apply. */
  readonly mix: readonly string[];
}

/** Lifetime state of one source's plugin handle. */
export type SourceStatus = "preparing" | "live" | "error";

/**
 * Observable state of a target, read through `status` and watched through `subscribe`.
 * Failures are reported here, never thrown into the composer or the page.
 */
export interface TargetStatus {
  readonly phase: TargetPhase;
  readonly revision: TargetRevision;
  readonly assets?: TargetAssetProgress;
  /** Handle state per source ID. */
  readonly sources: Readonly<Record<string, SourceStatus>>;
  /**
   * Whether the medium has drawn each source a `<Pending>` boundary waits on, by source ID: later
   * than `live`, which only says the handle exists. Only the content of boundaries is listed.
   */
  readonly ready: Readonly<Record<string, boolean>>;
  /** Why each `error` source failed: its plugin's `create` or `update` rejected. */
  readonly sourceErrors: Readonly<Record<string, Error>>;
  readonly error?: Error;
  /** The connection, for targets whose medium reports one. */
  readonly connection?: TargetConnection;
  /** The audio, for targets whose medium plays it. */
  readonly audio?: TargetAudio;
}
