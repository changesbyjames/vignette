/**
 * Hosts JavaScript OBS source plugins for an OBS runtime in another process, such as the Rust
 * `vignette-obs`: `node plugin-host.js <module>` loads every `ObsSourcePlugin` the module exports
 * (as `--source` does) and serves them as newline-delimited JSON-RPC 2.0 on stdio. The protocol is
 * documented in the `vignette-obs` crate (`process_plugin.rs`).
 *
 * stdout carries the protocol, so the host sends `console.log` and `console.info` to stderr.
 *
 * Published as `@strangecyan/vignette/obs/plugin-host`; importing it runs the host.
 *
 * @module
 */
import { createInterface } from "node:readline";

import { z } from "zod";

import { CanvasSchema, SourceSchema, type Source } from "../core/snapshot.js";
import { ServeSchema, ShowEventSchema, type SetupMessage } from "../stream/messages.js";
import type { ObsHandle, ObsInput, ObsPluginContext, ObsSourcePlugin } from "../obs/plugin.js";
import { freePort } from "../obs/port.js";
import { frameUrl } from "../target/plugins.js";
import { loadPlugins } from "./load-plugins.js";

/** A JSON value from the runtime. */
const JsonSchema = z.json();
/** A JSON value from the runtime. */
type Json = z.output<typeof JsonSchema>;

/** A JSON object from the runtime. */
const JsonObjectSchema = z.record(z.string(), z.json());
/** A JSON object from the runtime. */
type JsonObject = z.output<typeof JsonObjectSchema>;

/** What `create` gives the plugin context. */
const CreateContextSchema = z.object({
  canvas: CanvasSchema,
  inputKinds: z.array(z.string()),
  serve: ServeSchema,
  show: z.string().nullable().optional(),
});
/** What `create` gives the plugin context. */
type CreateContext = z.output<typeof CreateContextSchema>;

/** A request from the runtime, or a response to one of the host's own requests. */
const IncomingSchema = z.union([
  z.object({
    jsonrpc: z.literal("2.0"),
    id: z.union([z.number(), z.string()]),
    method: z.string(),
    params: z.json().optional(),
  }),
  z.object({
    jsonrpc: z.literal("2.0"),
    id: z.union([z.number(), z.string()]),
    result: z.json().optional(),
    error: z.object({ message: z.string() }).optional(),
  }),
]);
/** A request from the runtime, or a response. */
type Incoming = z.output<typeof IncomingSchema>;

const KindParamsSchema = z.object({ kind: z.string() });
type KindParams = z.output<typeof KindParamsSchema>;

const CreateParamsSchema = z.object({
  kind: z.string(),
  handle: z.string(),
  source: SourceSchema,
  context: CreateContextSchema,
});
type CreateParams = z.output<typeof CreateParamsSchema>;

const UpdateParamsSchema = z.object({ handle: z.string(), source: SourceSchema });
type UpdateParams = z.output<typeof UpdateParamsSchema>;

const EventParamsSchema = z.object({ handle: z.string(), event: ShowEventSchema });
type EventParams = z.output<typeof EventParamsSchema>;

const HandleParamsSchema = z.object({ handle: z.string() });
type HandleParams = z.output<typeof HandleParamsSchema>;

const PathResultSchema = z.string();
type PathResult = z.output<typeof PathResultSchema>;

/** A pending request the host sent the runtime. */
interface Waiter {
  readonly resolve: (value: Json) => void;
  readonly reject: (error: Error) => void;
}

/** The live handles, by the runtime's name for them. */
const handles = new Map<string, ObsHandle>();
const waiters = new Map<number, Waiter>();
const abort = new AbortController();
let nextId = 1;

function write(message: JsonObject): void {
  process.stdout.write(`${JSON.stringify(message)}\n`);
}

/** Sends a request to the runtime and resolves with its result. */
function call(method: string, params: JsonObject): Promise<Json> {
  const id = nextId++;
  return new Promise((resolve, reject) => {
    waiters.set(id, { resolve, reject });
    write({ jsonrpc: "2.0", id, method, params });
  });
}

/** The context a plugin's `create` receives, its services reached through the runtime. */
function pluginContext(handle: string, context: CreateContext): ObsPluginContext {
  const setup: SetupMessage = {
    kind: "setup",
    id: context.show ?? "",
    canvas: context.canvas,
    assets: { version: "", entries: [] },
    serve: context.serve,
  };
  return {
    canvas: context.canvas,
    signal: abort.signal,
    assets: {
      resolve: async (name) => PathResultSchema.parse(await call("resolveAsset", { handle, name })),
    },
    frames: (frame, sourceId, build) => frameUrl(setup, frame, sourceId, build),
    inputKinds: new Set(context.inputKinds),
    port: freePort,
    async sourceFile(sourceId, extension): Promise<PathResult> {
      return PathResultSchema.parse(await call("sourceFile", { handle, sourceId, extension }));
    },
    async request(sourceId, requestType, requestData = {}) {
      const data: JsonObject = JsonObjectSchema.parse(requestData);
      return JsonObjectSchema.parse(
        await call("request", { handle, sourceId, requestType, requestData: data }),
      );
    },
  };
}

function inputJson(input: ObsInput): JsonObject {
  const settings: JsonObject = JsonObjectSchema.parse(input.settings);
  return { kind: input.kind, settings, audio: input.audio === true };
}

/** Handles one request method's params; each method has one. */
type MethodHandler = (
  plugins: ReadonlyMap<string, ObsSourcePlugin>,
  params: Json | undefined,
) => Promise<Json>;

/** What each method the runtime calls does. */
const METHODS: ReadonlyMap<string, MethodHandler> = new Map<string, MethodHandler>([
  ["initialize", (plugins) => Promise.resolve({ kinds: [...plugins.keys()] })],
  [
    "load",
    async (plugins, params) => {
      const { kind }: KindParams = KindParamsSchema.parse(params);
      await plugins.get(kind)?.load?.();
      return null;
    },
  ],
  ["create", (plugins, params) => create(plugins, CreateParamsSchema.parse(params))],
  ["update", (_plugins, params) => update(UpdateParamsSchema.parse(params))],
  [
    "event",
    async (_plugins, params) => {
      const { handle, event }: EventParams = EventParamsSchema.parse(params);
      await handles.get(handle)?.event?.(event);
      return null;
    },
  ],
  [
    "dispose",
    async (_plugins, params) => {
      const { handle }: HandleParams = HandleParamsSchema.parse(params);
      const live = handles.get(handle);
      handles.delete(handle);
      await live?.dispose?.();
      return null;
    },
  ],
]);

/** Answers one request from the runtime. */
function answer(
  plugins: ReadonlyMap<string, ObsSourcePlugin>,
  method: string,
  params: Json | undefined,
): Promise<Json> {
  const handler = METHODS.get(method);
  if (handler === undefined) return Promise.reject(new Error(`Unknown method '${method}'.`));
  return handler(plugins, params);
}

async function create(
  plugins: ReadonlyMap<string, ObsSourcePlugin>,
  params: CreateParams,
): Promise<Json> {
  const plugin = plugins.get(params.kind);
  if (plugin === undefined) throw new Error(`No plugin for kind "${params.kind}".`);
  const source: Source = params.source;
  const handle = await plugin.create(source, pluginContext(params.handle, params.context));
  handles.set(params.handle, handle);
  return { input: inputJson(handle.input) };
}

/** A handle without `update` asks the runtime to re-create it. */
async function update({ handle, source }: UpdateParams): Promise<Json> {
  const live = handles.get(handle);
  if (live === undefined) throw new Error(`No handle '${handle}'.`);
  if (live.update === undefined) return { recreate: true };
  await live.update(source);
  return { input: inputJson(live.input) };
}

/** Routes one message: a request is answered, a response settles the host's own request. */
function receive(plugins: ReadonlyMap<string, ObsSourcePlugin>, message: Incoming): void {
  if ("method" in message) {
    const { id, method, params } = message;
    answer(plugins, method, params).then(
      (result) => {
        write({ jsonrpc: "2.0", id, result });
      },
      (cause: unknown) => {
        const reason = cause instanceof Error ? cause.message : String(cause);
        write({ jsonrpc: "2.0", id, error: { code: -32000, message: reason } });
      },
    );
    return;
  }
  const waiter = waiters.get(Number(message.id));
  if (waiter === undefined) return;
  waiters.delete(Number(message.id));
  if (message.error === undefined) waiter.resolve(message.result ?? null);
  else waiter.reject(new Error(message.error.message));
}

async function main(): Promise<void> {
  // The protocol owns stdout; anything a plugin logs goes to stderr.
  console.log = console.error;
  console.info = console.error;
  const specifier = process.argv[2];
  if (specifier === undefined) throw new Error("Usage: plugin-host <module>");
  const loaded = await loadPlugins([specifier], process.cwd());
  const plugins = new Map(loaded.map((plugin) => [plugin.kind, plugin]));
  const lines = createInterface({ input: process.stdin });
  lines.on("line", (line) => {
    const parsed = IncomingSchema.safeParse(JsonSchema.safeParse(JSON.parse(line)).data);
    if (parsed.success) receive(plugins, parsed.data);
  });
  lines.on("close", () => {
    // The runtime went away: dispose what is left, then exit.
    abort.abort();
    void Promise.allSettled([...handles.values()].map(async (handle) => handle.dispose?.())).then(
      () => process.exit(0),
    );
  });
}

main().catch((cause: unknown) => {
  process.stderr.write(`${cause instanceof Error ? cause.message : String(cause)}\n`);
  process.exit(1);
});
