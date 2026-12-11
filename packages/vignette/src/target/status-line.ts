import { z } from "zod";

import type { TargetStatus } from "./status.js";

// The status a Rust runtime (`vignette-obs`, `vignette-native`) writes as one JSON line, as its
// child-process drivers read it: `TargetStatus` with each error as its message.

/** One status line the runtime writes, as `TargetStatus` with errors as their messages. */
export const StatusLineSchema = z.object({
  phase: z.enum(["idle", "downloading-assets", "synchronising", "settled", "error", "disposed"]),
  revision: z.object({ desired: z.number().optional(), settled: z.number().optional() }),
  assets: z.object({ done: z.number(), total: z.number(), failed: z.array(z.string()) }).optional(),
  sources: z.record(z.string(), z.enum(["preparing", "live", "error"])),
  sourceErrors: z.record(z.string(), z.string()),
  /** Whether the runtime has drawn each source a `<Pending>` boundary waits on. */
  ready: z.record(z.string(), z.boolean()).default({}),
  error: z.string().optional(),
  connection: z
    .object({
      phase: z.enum(["connecting", "open", "retry-wait", "closed"]),
      error: z.string().optional(),
    })
    .optional(),
});
/** One status line the runtime writes. */
export type StatusLine = z.output<typeof StatusLineSchema>;

const JsonSchema = z.json();
/** Any JSON value. */
export type Json = z.output<typeof JsonSchema>;

/** A status line as `TargetStatus`, with each error message as an `Error`. */
export function toStatus(line: StatusLine, errorOf: (message: string) => Error): TargetStatus {
  const { connection } = line;
  return {
    phase: line.phase,
    revision: line.revision,
    assets: line.assets,
    sources: line.sources,
    ready: line.ready,
    sourceErrors: Object.fromEntries(
      Object.entries(line.sourceErrors).map(([id, message]) => [id, errorOf(message)]),
    ),
    error: line.error === undefined ? undefined : errorOf(line.error),
    connection:
      connection === undefined
        ? undefined
        : {
            phase: connection.phase,
            error: connection.error === undefined ? undefined : errorOf(connection.error),
          },
  };
}

/**
 * Resolves once `revision` (default: the latest desired one) is settled; rejects when it failed or
 * the target stopped first.
 */
export function settledFor(
  revision: number | undefined,
  current: () => TargetStatus,
  listeners: Set<() => void>,
): Promise<void> {
  const wanted = revision ?? current().revision.desired;
  return new Promise((resolve, reject) => {
    const check = (): boolean => {
      // Settled at or past the revision; failed at it; or gone for good.
      const status = current();
      const settled = status.revision.settled;
      if (settled !== undefined && (wanted === undefined || settled >= wanted)) {
        resolve();
        return true;
      }
      const failed = status.phase === "error" && status.revision.desired === wanted;
      if (failed || status.phase === "disposed") {
        reject(status.error ?? new Error(`Revision ${String(wanted)} did not settle.`));
        return true;
      }
      return false;
    };
    if (check()) return;
    const listener = () => {
      if (check()) listeners.delete(listener);
    };
    listeners.add(listener);
  });
}

export function parseJson(line: string): Json | undefined {
  try {
    return JsonSchema.parse(JSON.parse(line));
  } catch {
    return undefined;
  }
}
