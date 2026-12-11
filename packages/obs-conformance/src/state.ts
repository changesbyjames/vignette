/**
 * Reads the OBS state a step left, through obs-websocket, so the same dump works against the fake
 * and a real OBS. Only `vignette/…` and `operator/…` scenes and inputs are read; everything else in
 * a real OBS belongs to someone else.
 *
 * @module
 */
import { createHash } from "node:crypto";
import { readFile } from "node:fs/promises";

import { OBSWebSocket, type OBSRequestTypes } from "obs-websocket-js";
import { z } from "zod";

import {
  JsonObjectSchema,
  type AudioState,
  type FilterState,
  type InputState,
  type Json,
  type JsonObject,
  type ObsState,
  type SceneState,
} from "./fixture.js";

/** Names the harness reads, and cleans from a real OBS: the runtime's and the operator's. */
const SCOPES = ["vignette/", "operator/"];

/** Whether a scene or input name is in the harness's scope. */
export function inScope(name: string): boolean {
  return SCOPES.some((prefix) => name.startsWith(prefix));
}

/** What normalization replaces: the harness's origin and the runtime's directory. */
export interface DumpContext {
  readonly origin: string;
  readonly dir: string;
}

/** Connects an operator client. */
export async function connectClient(url: string, password?: string): Promise<OBSWebSocket> {
  const client = new OBSWebSocket();
  await client.connect(url, password, { rpcVersion: 1 });
  return client;
}

/** Sends one request and returns its response data as JSON. */
export async function request(
  client: OBSWebSocket,
  requestType: string,
  requestData?: JsonObject,
): Promise<JsonObject> {
  // SAFETY: Request names and data come from the harness or a case; obs-websocket-js forwards
  // them without checking, as OBS checks them.
  const type = requestType as keyof OBSRequestTypes;
  // SAFETY: As above; the payload belongs to the request type.
  const data = requestData as OBSRequestTypes[typeof type];
  const response = await client.call(type, data);
  return JsonObjectSchema.parse(response ?? {});
}

const SceneListSchema = z.object({ scenes: z.array(z.looseObject({ sceneName: z.string() })) });
type SceneList = z.output<typeof SceneListSchema>;
const InputListSchema = z.object({
  inputs: z.array(z.looseObject({ inputName: z.string(), inputKind: z.string() })),
});
type InputList = z.output<typeof InputListSchema>;
const SceneItemListSchema = z.object({
  sceneItems: z.array(
    z.looseObject({
      sourceName: z.string(),
      sceneItemIndex: z.number(),
      sceneItemEnabled: z.boolean(),
      sceneItemTransform: JsonObjectSchema,
    }),
  ),
});
type SceneItemList = z.output<typeof SceneItemListSchema>;
const FilterListSchema = z.object({
  filters: z.array(
    z.looseObject({
      filterName: z.string(),
      filterKind: z.string(),
      filterEnabled: z.boolean().default(true),
      filterSettings: JsonObjectSchema.default({}),
    }),
  ),
});
type FilterList = z.output<typeof FilterListSchema>;
const ProgramSceneSchema = z.looseObject({ currentProgramSceneName: z.string().optional() });
type ProgramScene = z.output<typeof ProgramSceneSchema>;

/** Reads and normalizes the state in scope. */
export async function dumpObs(client: OBSWebSocket, context: DumpContext): Promise<ObsState> {
  const sceneList: SceneList = SceneListSchema.parse(await request(client, "GetSceneList"));
  const sceneNames = sceneList.scenes.map((scene) => scene.sceneName).filter(inScope);
  const inputList: InputList = InputListSchema.parse(await request(client, "GetInputList"));
  const inputs = inputList.inputs.filter((input) => inScope(input.inputName));
  const program: ProgramScene = ProgramSceneSchema.parse(
    await request(client, "GetCurrentProgramScene"),
  );
  const programName = program.currentProgramSceneName;

  const scenes: [string, SceneState][] = [];
  for (const sceneName of sceneNames.toSorted()) {
    scenes.push([sceneName, await readScene(client, sceneName, context)]);
  }
  const inputStates: [string, InputState][] = [];
  for (const input of inputs.toSorted((a, b) => a.inputName.localeCompare(b.inputName))) {
    inputStates.push([input.inputName, await readInput(client, input, context)]);
  }
  return {
    programScene: programName === undefined || !inScope(programName) ? null : programName,
    scenes: Object.fromEntries(scenes),
    inputs: Object.fromEntries(inputStates),
    files: await hashFiles(inputStates, context),
  };
}

async function readScene(
  client: OBSWebSocket,
  sceneName: string,
  context: DumpContext,
): Promise<SceneState> {
  const list: SceneItemList = SceneItemListSchema.parse(
    await request(client, "GetSceneItemList", { sceneName }),
  );
  const items = list.sceneItems.toSorted((a, b) =>
    // A registry scene's disabled items only keep inputs alive; they land in the order plugins
    // finish creating, which is not behaviour, so they are compared by name.
    isRegistryScene(sceneName)
      ? a.sourceName.localeCompare(b.sourceName)
      : a.sceneItemIndex - b.sceneItemIndex,
  );
  return {
    items: items.map((item) => ({
      source: item.sourceName,
      enabled: item.sceneItemEnabled,
      transform: normalizeObject(item.sceneItemTransform, context),
    })),
  };
}

/** A show's registry scene, `vignette/<show>`, which holds every managed input. */
function isRegistryScene(sceneName: string): boolean {
  return /^vignette\/[^/]+$/u.test(sceneName);
}

interface InputHeader {
  readonly inputName: string;
  readonly inputKind: string;
}

async function readInput(
  client: OBSWebSocket,
  input: InputHeader,
  context: DumpContext,
): Promise<InputState> {
  const { inputName } = input;
  const settings = await request(client, "GetInputSettings", { inputName });
  const filters: FilterList = FilterListSchema.parse(
    await request(client, "GetSourceFilterList", { sourceName: inputName }),
  );
  return {
    kind: input.inputKind,
    settings: normalizeObject(JsonObjectSchema.parse(settings.inputSettings ?? {}), context),
    audio: await readAudio(client, inputName),
    filters: filters.filters.map((filter): FilterState => ({
      name: filter.filterName,
      kind: filter.filterKind,
      enabled: filter.filterEnabled,
      settings: normalizeObject(filter.filterSettings, context),
    })),
  };
}

const AudioReportSchema = z.object({
  inputMuted: z.boolean(),
  inputVolumeDb: z.number(),
  inputAudioBalance: z.number(),
  inputAudioSyncOffset: z.number(),
  monitorType: z.string(),
  inputAudioTracks: JsonObjectSchema,
});
type AudioReport = z.output<typeof AudioReportSchema>;

const AUDIO_REQUESTS = [
  "GetInputMute",
  "GetInputVolume",
  "GetInputAudioBalance",
  "GetInputAudioSyncOffset",
  "GetInputAudioMonitorType",
  "GetInputAudioTracks",
];

/** An input's audio; undefined when OBS refuses audio requests for it (it has none). */
async function readAudio(client: OBSWebSocket, inputName: string): Promise<AudioState | undefined> {
  const responses: JsonObject[] = [];
  try {
    for (const requestType of AUDIO_REQUESTS) {
      responses.push(await request(client, requestType, { inputName }));
    }
  } catch {
    return undefined;
  }
  const audio: AudioReport = AudioReportSchema.parse(Object.assign({}, ...responses));
  return {
    muted: audio.inputMuted,
    volumeDb: audio.inputVolumeDb,
    balance: audio.inputAudioBalance,
    syncOffsetMs: audio.inputAudioSyncOffset,
    monitorType: audio.monitorType,
    tracks: audio.inputAudioTracks,
  };
}

/** The content hash of every file under `{dir}` an input's settings name. */
async function hashFiles(
  inputs: readonly (readonly [string, InputState])[],
  context: DumpContext,
): Promise<Record<string, string>> {
  const paths = new Set(
    inputs.flatMap(([, input]) =>
      Object.values(input.settings).flatMap((value) => {
        const text = JsonStringSchema.safeParse(value);
        return text.success && isDirPath(text.data) ? [text.data] : [];
      }),
    ),
  );
  const hashes: [string, string][] = [];
  for (const path of [...paths].toSorted()) {
    hashes.push([path, await hashFile(context.dir + path.slice(DIR_TOKEN.length))]);
  }
  return Object.fromEntries(hashes);
}

const DIR_TOKEN = "{dir}";

function isDirPath(value: string): boolean {
  return value.startsWith(`${DIR_TOKEN}/`) || value.startsWith(`${DIR_TOKEN}\\`);
}

async function hashFile(path: string): Promise<string> {
  try {
    return `sha256-${createHash("sha256")
      .update(await readFile(path))
      .digest("base64")}`;
  } catch {
    return "missing";
  }
}

/** Replaces the run-specific origin and directory in every string. */
export function normalizeObject(value: JsonObject, context: DumpContext): JsonObject {
  return Object.fromEntries(
    Object.entries(value).map(([key, entry]) => [key, normalizeJson(entry, context)]),
  );
}

const JsonStringSchema = z.string();
type JsonString = z.output<typeof JsonStringSchema>;
const JsonListSchema = z.array(z.json());
type JsonList = z.output<typeof JsonListSchema>;

function normalizeJson(value: Json, context: DumpContext): Json {
  const text = JsonStringSchema.safeParse(value);
  if (text.success) return normalizeString(text.data, context);
  const list = JsonListSchema.safeParse(value);
  if (list.success) return normalizeList(list.data, context);
  const object = JsonObjectSchema.safeParse(value);
  if (object.success) return normalizeObject(object.data, context);
  return value;
}

function normalizeList(value: JsonList, context: DumpContext): Json[] {
  return value.map((entry) => normalizeJson(entry, context));
}

function normalizeString(value: JsonString, context: DumpContext): string {
  const normalized = value
    .replaceAll(encodeURIComponent(context.origin), "{origin:encoded}")
    .replaceAll(context.origin, "{origin}")
    .replaceAll(context.dir, DIR_TOKEN);
  // A path under the runtime's directory is compared with forward slashes, whatever the platform.
  const pathed = normalized.startsWith(DIR_TOKEN) ? normalized.replaceAll("\\", "/") : normalized;
  // Plugins listen on free local ports, which differ by run.
  return pathed.replaceAll(/127\.0\.0\.1:\d+/gu, "127.0.0.1:{port}");
}
