/**
 * How a conformance case is written: a show, as TSX, at each step of a scenario, and what happens
 * between steps. `obs-conformance generate` composes each show into a snapshot and writes the case
 * as `fixtures/<name>/case.json`, so runtimes are measured against data, never against the composer.
 *
 * @module
 */
import type { ShowEvent } from "@strangecyan/vignette";
import type { ReactElement } from "react";

import type { FakeObsOptions, InjectedFailureInput, OperatorRequest } from "./fixture.js";

/** Publishes the show's next snapshot and waits for the runtime to settle it. */
export interface UpdateStep {
  readonly kind: "update";
  readonly show: ReactElement;
  readonly note?: string;
}

/** Publishes a one-shot show event, e.g. `{ kind: "media:restart", sourceId }`. */
export interface EventStep {
  readonly kind: "event";
  readonly event: ShowEvent;
  readonly note?: string;
}

/**
 * Sends obs-websocket requests as an operator would, on a connection of its own. Leading operator
 * steps prepare OBS before the runtime first connects. Operator resources must be named
 * `operator/…`, so the harness can tell them apart and clean them from a real OBS.
 */
export interface OperatorStep {
  readonly kind: "operator";
  readonly requests: readonly OperatorRequest[];
  readonly note?: string;
}

/**
 * Stops the runtime process, publishes `show` (if given) while it is down, and starts a new one,
 * which must adopt what the old one left.
 */
export interface RestartStep {
  readonly kind: "restart";
  readonly show?: ReactElement;
  readonly note?: string;
}

/**
 * Drops the runtime's OBS connection and refuses new ones, publishes `show` (if given) while OBS
 * is unreachable, then lets the runtime reconnect.
 */
export interface OutageStep {
  readonly kind: "outage";
  readonly show?: ReactElement;
  readonly note?: string;
}

/** Makes the fake OBS fail the runtime's next requests, then publishes `show`. Fake OBS only. */
export interface FailStep {
  readonly kind: "fail";
  readonly failures: readonly InjectedFailureInput[];
  readonly show: ReactElement;
  readonly note?: string;
}

/** One step of a case. */
export type CaseStep = UpdateStep | EventStep | OperatorStep | RestartStep | OutageStep | FailStep;

/** A scenario: what it shows, the fake OBS it needs, and its steps in order. */
export interface ConformanceCase {
  readonly description: string;
  readonly fake?: FakeObsOptions;
  /** Source plugins the runtime loads besides its built-ins, by name (see `plugins.ts`). */
  readonly plugins?: readonly string[];
  /** Why the case runs only against the fake OBS, besides fake settings and fake-only steps. */
  readonly fakeOnly?: string;
  readonly steps: readonly CaseStep[];
}

/** Publishes `show` as the next snapshot. */
export function update(show: ReactElement, note?: string): UpdateStep {
  return { kind: "update", show, note };
}

/** Publishes a one-shot event. */
export function event(showEvent: ShowEvent, note?: string): EventStep {
  return { kind: "event", event: showEvent, note };
}

/** Sends obs-websocket requests as an operator. */
export function operator(requests: readonly OperatorRequest[], note?: string): OperatorStep {
  return { kind: "operator", requests, note };
}

/** Restarts the runtime, publishing `show` while it is down. */
export function restart(show?: ReactElement, note?: string): RestartStep {
  return { kind: "restart", show, note };
}

/** Takes OBS away from the runtime, publishing `show` meanwhile. */
export function outage(show?: ReactElement, note?: string): OutageStep {
  return { kind: "outage", show, note };
}

/** Fails the runtime's next requests, then publishes `show`. */
export function failing(
  failures: readonly InjectedFailureInput[],
  show: ReactElement,
  note?: string,
): FailStep {
  return { kind: "fail", failures, show, note };
}
