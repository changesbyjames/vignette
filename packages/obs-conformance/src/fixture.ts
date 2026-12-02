/**
 * The conformance fixture format, the only thing a runtime under test is measured against. A
 * fixture is two JSON files per case, both committed:
 *
 * - `case.json`, generated from a TSX case by `obs-conformance generate`: the setup and, per step,
 *   the snapshot to publish or the action to take. It is the input, independent of the composer.
 * - `expected.json`, written by `obs-conformance record` from a reference runtime and reviewed by
 *   hand: per step, the normalized OBS state, the one-shot commands, and the runtime's status.
 *
 * @module
 */
import { ShowEventSchema, SetupMessageSchema, SnapshotSchema } from "@strangecyan/vignette";
import { z } from "zod";

/** Any JSON value. */
export const JsonSchema = z.json();
/** Any JSON value. */
export type Json = z.output<typeof JsonSchema>;

/** A JSON object, such as obs-websocket request data or input settings. */
export const JsonObjectSchema = z.record(z.string(), z.json());
/** A JSON object, such as obs-websocket request data or input settings. */
export type JsonObject = z.output<typeof JsonObjectSchema>;

/** One obs-websocket request an operator sends, e.g. to make a scene of their own. */
export const OperatorRequestSchema = z
  .object({ requestType: z.string().min(1), requestData: JsonObjectSchema.optional() })
  .readonly();
/** One obs-websocket request an operator sends. */
export type OperatorRequest = z.output<typeof OperatorRequestSchema>;

/** The next `count` runtime requests of `requestType` fail with obs-websocket status `code`. */
export const InjectedFailureSchema = z
  .object({
    requestType: z.string().min(1),
    code: z.number().int(),
    comment: z.string().optional(),
    count: z.number().int().positive().default(1),
  })
  .readonly();
/** The next `count` runtime requests of `requestType` fail with obs-websocket status `code`. */
export type InjectedFailure = z.output<typeof InjectedFailureSchema>;
/** An injected failure as a case writes it. */
export type InjectedFailureInput = z.input<typeof InjectedFailureSchema>;

/**
 * How the fake OBS differs from its defaults (obs-websocket 5.5.0, every request, the color,
 * image, media and browser input kinds). A case that sets any of these runs only against the fake.
 */
export const FakeObsOptionsSchema = z
  .object({
    obsWebSocketVersion: z.string().optional(),
    inputKinds: z.array(z.string()).readonly().optional(),
    withoutRequests: z.array(z.string()).readonly().optional(),
  })
  .readonly();
/** How the fake OBS differs from its defaults. */
export type FakeObsOptions = z.output<typeof FakeObsOptionsSchema>;

/** What a step does, for the reader. */
const NoteSchema = z.string().optional();
/** What a step does, for the reader. */
export type Note = z.output<typeof NoteSchema>;

/** One step of a case fixture; see `case.ts` for what each kind does. */
export const StepFixtureSchema = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("update"), note: NoteSchema, snapshot: SnapshotSchema }).readonly(),
  z.object({ kind: z.literal("event"), note: NoteSchema, event: ShowEventSchema }).readonly(),
  z
    .object({
      kind: z.literal("operator"),
      note: NoteSchema,
      requests: z.array(OperatorRequestSchema).readonly(),
    })
    .readonly(),
  z
    .object({ kind: z.literal("restart"), note: NoteSchema, snapshot: SnapshotSchema.optional() })
    .readonly(),
  z
    .object({ kind: z.literal("outage"), note: NoteSchema, snapshot: SnapshotSchema.optional() })
    .readonly(),
  z
    .object({
      kind: z.literal("fail"),
      note: NoteSchema,
      failures: z.array(InjectedFailureSchema).readonly(),
      snapshot: SnapshotSchema,
    })
    .readonly(),
]);
/** One step of a case fixture. */
export type StepFixture = z.output<typeof StepFixtureSchema>;

/** `case.json`: what to publish and do, step by step. `setup.serve` is filled in by the runner. */
export const CaseFixtureSchema = z
  .object({
    description: z.string(),
    fake: FakeObsOptionsSchema.optional(),
    /** Source plugins the runtime loads besides its built-ins, by name (see `plugins.ts`). */
    plugins: z.array(z.string()).readonly().optional(),
    /** Why the case runs only against the fake OBS, besides fake settings and fake-only steps. */
    fakeOnly: z.string().optional(),
    setup: SetupMessageSchema,
    steps: z.array(StepFixtureSchema).readonly(),
  })
  .readonly();
/** `case.json`: what to publish and do, step by step. */
export type CaseFixture = z.output<typeof CaseFixtureSchema>;

/** One scene item, in stacking order (bottom first). */
export const ItemStateSchema = z
  .object({ source: z.string(), enabled: z.boolean(), transform: JsonObjectSchema })
  .readonly();
/** One scene item, in stacking order (bottom first). */
export type ItemState = z.output<typeof ItemStateSchema>;

/**
 * One scene and its items: in stacking order, except in a show's registry scene (`vignette/<show>`),
 * whose disabled items are sorted by source name.
 */
export const SceneStateSchema = z.object({ items: z.array(ItemStateSchema).readonly() }).readonly();
/** One scene and its items. */
export type SceneState = z.output<typeof SceneStateSchema>;

/** An input's audio, as obs-websocket reports it. */
export const AudioStateSchema = z
  .object({
    muted: z.boolean(),
    volumeDb: z.number(),
    balance: z.number(),
    syncOffsetMs: z.number(),
    monitorType: z.string(),
    tracks: JsonObjectSchema,
  })
  .readonly();
/** An input's audio, as obs-websocket reports it. */
export type AudioState = z.output<typeof AudioStateSchema>;

/** One filter on an input, in order. */
export const FilterStateSchema = z
  .object({ name: z.string(), kind: z.string(), enabled: z.boolean(), settings: JsonObjectSchema })
  .readonly();
/** One filter on an input, in order. */
export type FilterState = z.output<typeof FilterStateSchema>;

/** One input. `audio` is absent for inputs without audio. */
export const InputStateSchema = z
  .object({
    kind: z.string(),
    settings: JsonObjectSchema,
    audio: AudioStateSchema.optional(),
    filters: z.array(FilterStateSchema).readonly(),
  })
  .readonly();
/** One input. */
export type InputState = z.output<typeof InputStateSchema>;

/**
 * The OBS state a step leaves, normalized: every `vignette/…` and `operator/…` scene and input by
 * name, without UUIDs or scene item IDs; the harness's origin as `{origin}` (`{origin:encoded}` when
 * URL-encoded) and the runtime's directory as `{dir}`; and the SHA-256 of every file under `{dir}`
 * an input's settings name, so a page the runtime writes is compared by content.
 */
export const ObsStateSchema = z
  .object({
    /** The program scene when it is in scope; `null` when there is none or it is someone else's. */
    programScene: z.string().nullable(),
    scenes: z.record(z.string(), SceneStateSchema),
    inputs: z.record(z.string(), InputStateSchema),
    files: z.record(z.string(), z.string()),
  })
  .readonly();
/** The normalized OBS state a step leaves. */
export type ObsState = z.output<typeof ObsStateSchema>;

/**
 * A one-shot request the runtime sent during a step: a media action, a properties button, a
 * vendor request. They change no state the dump sees, so they are compared as a sorted list.
 */
export const CommandSchema = z
  .object({ requestType: z.string(), inputName: z.string(), requestData: JsonObjectSchema })
  .readonly();
/** A one-shot request the runtime sent during a step. */
export type Command = z.output<typeof CommandSchema>;

/** The runtime's status after a step, without error messages, which are its own wording. */
export const StatusExpectationSchema = z
  .object({
    phase: z.string(),
    sources: z.record(z.string(), z.string()),
    sourceErrors: z.array(z.string()).readonly(),
    error: z.boolean(),
    connection: z.string().optional(),
  })
  .readonly();
/** The runtime's status after a step. */
export type StatusExpectation = z.output<typeof StatusExpectationSchema>;

/** What one step should leave. */
export const StepExpectationSchema = z
  .object({
    state: ObsStateSchema,
    commands: z.array(CommandSchema).readonly(),
    status: StatusExpectationSchema,
  })
  .readonly();
/** What one step should leave. */
export type StepExpectation = z.output<typeof StepExpectationSchema>;

/** `expected.json`: what each step of a case should leave. */
export const ExpectedFixtureSchema = z
  .object({
    /** The runtime it was recorded from, for the reader. */
    recordedWith: z.string(),
    steps: z.array(StepExpectationSchema).readonly(),
  })
  .readonly();
/** `expected.json`: what each step of a case should leave. */
export type ExpectedFixture = z.output<typeof ExpectedFixtureSchema>;
