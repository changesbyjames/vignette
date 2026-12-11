/**
 * An in-memory OBS for tests and tools: it keeps scenes, inputs, items and the program scene, and
 * answers the obs-websocket requests an OBS runtime sends. The OBS conformance harness serves it
 * over obs-websocket to measure runtimes against.
 *
 * @module
 */
import { z } from "zod";

import type { Size } from "../core/geometry.js";

/** A JSON value as obs-websocket carries it. */
export type ObsJsonValue =
  | string
  | number
  | boolean
  | null
  | ObsJsonObject
  | readonly ObsJsonValue[];
/** A JSON object as obs-websocket carries it. */
export interface ObsJsonObject {
  readonly [key: string]: ObsJsonValue;
}

/** A JSON object decoded at the obs-websocket boundary. */
const JsonObjectSchema = z.record(z.string(), z.json());
/** A JSON object decoded at the obs-websocket boundary. */
type JsonObject = z.output<typeof JsonObjectSchema>;

/** The obs-websocket requests an OBS runtime needs; the fake advertises them all. */
const REQUIRED_OBS_REQUESTS: readonly string[] = [
  "GetVersion",
  "GetInputKindList",
  "GetSceneList",
  "GetCurrentProgramScene",
  "GetInputList",
  "GetInputSettings",
  "GetInputMute",
  "GetInputVolume",
  "GetInputAudioBalance",
  "GetInputAudioSyncOffset",
  "GetInputAudioMonitorType",
  "GetInputAudioTracks",
  "GetSourceFilterList",
  "GetSceneItemList",
  "CreateScene",
  "RemoveScene",
  "CreateInput",
  "RemoveInput",
  "SetInputSettings",
  "SetInputMute",
  "SetInputVolume",
  "SetInputAudioBalance",
  "SetInputAudioSyncOffset",
  "SetInputAudioMonitorType",
  "SetInputAudioTracks",
  "CreateSourceFilter",
  "RemoveSourceFilter",
  "SetSourceFilterIndex",
  "SetSourceFilterSettings",
  "CreateSceneItem",
  "RemoveSceneItem",
  "SetSceneItemTransform",
  "SetSceneItemIndex",
  "SetSceneItemEnabled",
  "SetCurrentProgramScene",
];

/** Whether an obs-websocket version takes `cropToBounds` in scene item transforms (5.5.0+). */
function takesCropToBounds(version: string): boolean {
  const match = /^(\d+)\.(\d+)/u.exec(version);
  if (match === null) return false;
  const major = Number(match[1]);
  const minor = Number(match[2]);
  return major > 5 || (major === 5 && minor >= 5);
}

/** A request the fake answered with an unsuccessful obs-websocket status. */
export class ObsRequestError extends Error {
  readonly code: number;

  constructor(requestType: string, code: number, comment?: string) {
    super(
      `OBS request '${requestType}' failed with code ${String(code)}${comment === undefined ? "." : `: ${comment}`}`,
    );
    this.name = "ObsRequestError";
    this.code = code;
  }
}

/** What `connect` takes. */
export interface FakeObsConnectOptions {
  readonly url: string;
  readonly password?: string;
}

/** What `connect` answers. */
export interface FakeObsConnectionInfo {
  readonly obsWebSocketVersion: string;
  readonly negotiatedRpcVersion: number;
}

/** One request of a batch. */
export interface FakeObsBatchRequest {
  readonly requestType: string;
  readonly requestData?: ObsJsonObject;
}

/** One response of a batch, in request order. */
export interface FakeObsBatchResponse {
  readonly requestType: string;
  readonly ok: boolean;
  readonly code: number;
  readonly comment?: string;
  readonly responseData?: ObsJsonObject;
}

/** Receives an event the fake emits. */
export type FakeObsEventListener = (payload: ObsJsonObject | Error | undefined) => void;

/** One request the fake received. */
export interface FakeObsRequest {
  readonly requestType: string;
  readonly requestData?: ObsJsonObject;
}

/** A scene in the fake OBS; its items are in stacking order, bottom first. */
export interface FakeObsScene {
  readonly sceneName: string;
  readonly sceneUuid: string;
  items: FakeObsSceneItem[];
}

/** A scene item in the fake OBS. */
export interface FakeObsSceneItem {
  readonly sceneItemId: number;
  readonly sourceName: string;
  readonly sourceUuid: string;
  sceneItemEnabled: boolean;
  sceneItemTransform: ObsJsonObject;
}

/** An input's audio in the fake OBS, as obs-websocket reports it. */
export interface FakeObsAudio {
  inputMuted: boolean;
  inputVolumeDb: number;
  /** From 0 (left) to 1 (right). */
  inputAudioBalance: number;
  inputAudioSyncOffset: number;
  monitorType: string;
  inputAudioTracks: ObsJsonObject;
}

/** A filter on an input in the fake OBS. */
export interface FakeObsFilter {
  readonly filterName: string;
  readonly filterKind: string;
  filterSettings: ObsJsonObject;
}

/** An input in the fake OBS. `audio` is undefined for inputs without audio. */
export interface FakeObsInput {
  readonly inputName: string;
  readonly inputUuid: string;
  readonly inputKind: string;
  inputSettings: ObsJsonObject;
  audio?: FakeObsAudio;
  /** In order, first applied first. */
  filters: FakeObsFilter[];
  /**
   * The picture size OBS reports for the input, as `sourceWidth` and `sourceHeight` of its scene
   * items: 0 until it has drawn. An `ffmpeg_source` starts at 0, like an asynchronous video
   * input that has not decoded a frame; set it with {@link FakeObs.draw}.
   */
  size: Size;
}

/** A new input's picture size: none for a media input, which has decoded nothing yet. */
function initialSize(inputKind: string): Size {
  return inputKind === "ffmpeg_source" ? { width: 0, height: 0 } : { width: 1, height: 1 };
}

/** A new input's audio, as OBS starts it. */
function defaultAudio(): FakeObsAudio {
  return {
    inputMuted: false,
    inputVolumeDb: 0,
    inputAudioBalance: 0.5,
    inputAudioSyncOffset: 0,
    monitorType: "OBS_MONITORING_TYPE_NONE",
    inputAudioTracks: { "1": true, "2": true, "3": true, "4": true, "5": true, "6": true },
  };
}

/** Input kinds the fake advertises unless a test changes them. */
const DEFAULT_INPUT_KINDS = ["color_source_v3", "image_source", "ffmpeg_source", "browser_source"];

/** Inputs of these kinds have audio, so they answer `GetInputMute` and the other audio reads. */
const AUDIO_KINDS = new Set(["ffmpeg_source", "browser_source"]);

/**
 * An in-memory OBS. It keeps scenes, inputs, items and the
 * program scene, applies the requests the OBS target sends, and records every request. Like OBS
 * 33, it frees an input once no scene item shows it, and `RemoveInput` keeps an input that scene
 * items still show. It emits no events by itself; call `emit` to simulate one.
 */
export class FakeObs {
  readonly requests: FakeObsRequest[] = [];
  readonly scenes: FakeObsScene[] = [];
  readonly inputs: FakeObsInput[] = [];
  inputKinds: string[] = [...DEFAULT_INPUT_KINDS];
  /**
   * What `GetVersion` reports. From 5.5.0 item transforms report `cropToBounds` (off until set);
   * below it, OBS neither reports nor takes it.
   */
  obsWebSocketVersion = "5.5.0";
  availableRequests: string[] = [...REQUIRED_OBS_REQUESTS, "TriggerMediaInputAction"];
  programSceneName: string | undefined = undefined;
  connected = false;
  connections = 0;
  private readonly failures = new Map<string, Error[]>();
  private readonly listeners = new Map<string, Set<FakeObsEventListener>>();
  private nextId = 1;

  /** Makes the next `count` calls of `requestType` (or `connect`) fail with `error`. */
  fail(requestType: string, error: Error, count = 1): this {
    const queue = this.failures.get(requestType) ?? [];
    for (let index = 0; index < count; index += 1) queue.push(error);
    this.failures.set(requestType, queue);
    return this;
  }

  /** A scene an operator made, outside any show's namespace. */
  addScene(sceneName: string): FakeObsScene {
    const scene: FakeObsScene = { sceneName, sceneUuid: this.uuid("scene"), items: [] };
    this.scenes.push(scene);
    return scene;
  }

  /** Gives an input a picture size, as OBS does once it decodes a frame; 0 undoes it. */
  draw(inputName: string, width = 1920, height = 1080): this {
    this.input({ inputName }).size = { width, height };
    return this;
  }

  /** Requests of one type, in order. */
  calls(requestType: string): readonly FakeObsRequest[] {
    return this.requests.filter((request) => request.requestType === requestType);
  }

  connect(options: FakeObsConnectOptions): Promise<FakeObsConnectionInfo> {
    const failure = this.failures.get("connect")?.shift();
    if (failure !== undefined) return Promise.reject(failure);
    this.connections += 1;
    this.connected = options.url !== "";
    return Promise.resolve({ obsWebSocketVersion: "5.fake", negotiatedRpcVersion: 1 });
  }

  disconnect(): Promise<void> {
    this.connected = false;
    return Promise.resolve();
  }

  call(requestType: string, requestData?: ObsJsonObject): Promise<ObsJsonObject> {
    try {
      return Promise.resolve(this.handle(requestType, requestData));
    } catch (cause) {
      return Promise.reject(cause instanceof Error ? cause : new Error(String(cause)));
    }
  }

  /** Runs each request in order and reports each outcome, as obs-websocket batches do. */
  async callBatch(
    requests: readonly FakeObsBatchRequest[],
  ): Promise<readonly FakeObsBatchResponse[]> {
    const responses: FakeObsBatchResponse[] = [];
    for (const request of requests) {
      // Like OBS without `haltOnFailure`: every request runs, and failures become responses.
      try {
        const responseData = await this.call(request.requestType, request.requestData);
        responses.push({ requestType: request.requestType, ok: true, code: 100, responseData });
      } catch (cause) {
        // Request errors keep their OBS status code; anything else is a generic failure.
        const error = cause instanceof ObsRequestError ? cause : undefined;
        responses.push({
          requestType: request.requestType,
          ok: false,
          code: error?.code ?? 500,
          comment: cause instanceof Error ? cause.message : "Fake failure.",
        });
      }
    }
    return responses;
  }

  on(event: string, listener: FakeObsEventListener): () => void {
    const listeners = this.listeners.get(event) ?? new Set();
    listeners.add(listener);
    this.listeners.set(event, listeners);
    return () => {
      listeners.delete(listener);
    };
  }

  /** Delivers an obs-websocket event; `ConnectionClosed` also drops the connection. */
  emit(event: string, payload?: ObsJsonObject | Error): void {
    if (event === "ConnectionClosed") this.connected = false;
    for (const listener of this.listeners.get(event) ?? []) listener(payload);
  }

  /** Records a request and applies it, throwing as OBS would answer with a failure. */
  private handle(requestType: string, data: ObsJsonObject = {}): ObsJsonObject {
    if (!this.connected) throw new Error("Fake OBS is not connected.");
    this.requests.push({ requestType, requestData: data });
    const failure = this.failures.get(requestType)?.shift();
    if (failure !== undefined) throw failure;
    return (
      this.readScenes(requestType, data) ??
      this.readInputs(requestType, data) ??
      this.audioRequest(requestType, data) ??
      this.filterRequest(requestType, data) ??
      this.writeResources(requestType, data) ??
      this.writeItem(requestType, data)
    );
  }

  /** Requests that read capabilities and scenes; undefined for any other request. */
  private readScenes(requestType: string, data: ObsJsonObject): ObsJsonObject | undefined {
    switch (requestType) {
      case "GetVersion":
        return {
          obsVersion: "31.0.0",
          obsWebSocketVersion: this.obsWebSocketVersion,
          availableRequests: this.availableRequests,
        };
      case "GetInputKindList":
        return { inputKinds: this.inputKinds };
      case "GetSceneList":
        return {
          scenes: this.scenes.map((scene) => ({
            sceneName: scene.sceneName,
            sceneUuid: scene.sceneUuid,
          })),
        };
      case "GetCurrentProgramScene":
        return this.programSceneName === undefined
          ? {}
          : { currentProgramSceneName: this.programSceneName };
      case "GetSceneItemList":
        return {
          sceneItems: this.scene(data).items.map((item, index) => ({
            sceneItemId: item.sceneItemId,
            sceneItemIndex: index,
            sourceName: item.sourceName,
            sourceUuid: item.sourceUuid,
            sceneItemEnabled: item.sceneItemEnabled,
            sceneItemTransform: takesCropToBounds(this.obsWebSocketVersion)
              ? { cropToBounds: false, ...item.sceneItemTransform }
              : item.sceneItemTransform,
          })),
        };
      default:
        return this.readItem(requestType, data);
    }
  }

  /** Requests that read one scene item; undefined for any other request. */
  private readItem(requestType: string, data: ObsJsonObject): ObsJsonObject | undefined {
    if (requestType === "GetSceneItemId") {
      const sourceName = data.sourceName;
      const item = this.scene(data).items.find((entry) => entry.sourceName === sourceName);
      if (item === undefined) throw new ObsRequestError(requestType, 600, "No such item.");
      return { sceneItemId: item.sceneItemId };
    }
    if (requestType !== "GetSceneItemTransform") return undefined;
    // The transform as set, plus the size OBS reports for the item's source: 0 for a scene.
    const item = this.item(this.scene(data), data);
    const size = this.inputs.find((input) => input.inputUuid === item.sourceUuid)?.size;
    return {
      sceneItemTransform: {
        ...item.sceneItemTransform,
        sourceWidth: size?.width ?? 0,
        sourceHeight: size?.height ?? 0,
      },
    };
  }

  /** Requests that read inputs; undefined for any other request. */
  private readInputs(requestType: string, data: ObsJsonObject): ObsJsonObject | undefined {
    switch (requestType) {
      case "GetInputList":
        return {
          inputs: this.inputs.map((input) => ({
            inputName: input.inputName,
            inputUuid: input.inputUuid,
            inputKind: input.inputKind,
          })),
        };
      case "GetInputSettings": {
        const input = this.input(data);
        return { inputKind: input.inputKind, inputSettings: input.inputSettings };
      }
      default:
        return undefined;
    }
  }

  /** Requests that read or set an input's audio; undefined for any other request. */
  private audioRequest(requestType: string, data: ObsJsonObject): ObsJsonObject | undefined {
    const field = AUDIO_FIELDS.get(requestType.replace(/^[GS]et/u, ""));
    if (field === undefined) return undefined;
    const audio = this.input(data).audio;
    if (audio === undefined) throw new ObsRequestError(requestType, 604, "No audio.");
    if (requestType.startsWith("Get")) return { [field]: audio[field] };
    if (field === "inputAudioTracks") {
      audio.inputAudioTracks = { ...audio.inputAudioTracks, ...object(data, field) };
    } else if (field === "inputMuted") {
      audio.inputMuted = flag(data, field);
    } else if (field === "monitorType") {
      audio.monitorType = text(data, field);
    } else {
      audio[field] = count(data, field);
    }
    return {};
  }

  /** Requests about a source's filters; undefined for any other request. */
  private filterRequest(requestType: string, data: ObsJsonObject): ObsJsonObject | undefined {
    if (!requestType.includes("SourceFilter")) return undefined;
    const input = this.input({ inputName: text(data, "sourceName") });
    if (requestType === "GetSourceFilterList") {
      return {
        filters: input.filters.map((filter, filterIndex) => ({
          filterEnabled: true,
          filterIndex,
          filterKind: filter.filterKind,
          filterName: filter.filterName,
          filterSettings: filter.filterSettings,
        })),
      };
    }
    const filterName = text(data, "filterName");
    const existing = input.filters.find((filter) => filter.filterName === filterName);
    if (requestType === "CreateSourceFilter") {
      if (existing !== undefined) throw new ObsRequestError(requestType, 601, "Name taken.");
      const filterKind = text(data, "filterKind");
      input.filters.push({
        filterName,
        filterKind,
        filterSettings: object(data, "filterSettings"),
      });
      return {};
    }
    if (existing === undefined) throw new ObsRequestError(requestType, 600, "No such filter.");
    if (requestType === "RemoveSourceFilter") remove(input.filters, existing);
    else if (requestType === "SetSourceFilterSettings") {
      existing.filterSettings = object(data, "filterSettings");
    } else if (requestType === "SetSourceFilterIndex") {
      remove(input.filters, existing);
      input.filters.splice(count(data, "filterIndex"), 0, existing);
    } else throw new ObsRequestError(requestType, 204, "Unknown request type.");
    return {};
  }

  /** Requests that create or remove scenes and inputs; undefined for any other request. */
  private writeResources(requestType: string, data: ObsJsonObject): ObsJsonObject | undefined {
    switch (requestType) {
      case "CreateScene":
        return { sceneUuid: this.createScene(text(data, "sceneName")) };
      case "RemoveScene":
        this.removeScene(this.scene(data));
        return {};
      case "CreateInput":
        return this.createInput(data);
      case "RemoveInput": {
        // OBS 33 answers success but keeps an input that scene items still show; it goes with
        // the last of them.
        const input = this.input(data);
        if (!this.placed(input)) this.removeSource(this.inputs, input);
        return {};
      }
      default:
        return this.writeInput(requestType, data);
    }
  }

  /** Requests that change an input or the program scene; undefined for any other request. */
  private writeInput(requestType: string, data: ObsJsonObject): ObsJsonObject | undefined {
    switch (requestType) {
      case "SetInputSettings":
        this.input(data).inputSettings = object(data, "inputSettings");
        return {};
      case "SetCurrentProgramScene":
        this.programSceneName = this.scene(data).sceneName;
        return {};
      case "TriggerMediaInputAction":
      case "PressInputPropertiesButton":
        this.input(data);
        return {};
      // A vendor request about an input, such as obs-browser's `emit_event` for a text page.
      case "CallVendorRequest":
        this.input(data);
        return { vendorName: data.vendorName ?? null, requestType: data.requestType ?? null };
      default:
        return undefined;
    }
  }

  private removeScene(scene: FakeObsScene): void {
    this.removeSource(this.scenes, scene);
    if (this.programSceneName === scene.sceneName) this.programSceneName = undefined;
    this.freeUnplacedInputs();
  }

  private placed(input: FakeObsInput): boolean {
    return this.scenes.some((scene) =>
      scene.items.some((item) => item.sourceUuid === input.inputUuid),
    );
  }

  /** OBS frees an input when the last scene item showing it goes, as scene items own inputs. */
  private freeUnplacedInputs(): void {
    const placed = new Set(
      this.scenes.flatMap((scene) => scene.items.map((item) => item.sourceUuid)),
    );
    for (const input of this.inputs.filter((candidate) => !placed.has(candidate.inputUuid))) {
      remove(this.inputs, input);
    }
  }

  /** Removes a scene or input and every item that shows it. */
  private removeSource<T extends FakeObsScene | FakeObsInput>(list: T[], resource: T): void {
    remove(list, resource);
    const uuid = "sceneUuid" in resource ? resource.sceneUuid : resource.inputUuid;
    for (const scene of this.scenes) {
      scene.items = scene.items.filter((item) => item.sourceUuid !== uuid);
    }
  }

  /** Requests that change scene items. */
  private writeItem(requestType: string, data: ObsJsonObject): ObsJsonObject {
    const scene = this.scene(data);
    switch (requestType) {
      case "CreateSceneItem": {
        const source = this.source(text(data, "sourceName"));
        return { sceneItemId: this.place(scene, source, flag(data, "sceneItemEnabled")) };
      }
      case "RemoveSceneItem":
        remove(scene.items, this.item(scene, data));
        this.freeUnplacedInputs();
        return {};
      case "SetSceneItemTransform": {
        const item = this.item(scene, data);
        const written = object(data, "sceneItemTransform");
        // An OBS before obs-websocket 5.5.0 ignores `cropToBounds`.
        const { cropToBounds: _ignored, ...older } = written;
        const taken = takesCropToBounds(this.obsWebSocketVersion) ? written : older;
        item.sceneItemTransform = { ...item.sceneItemTransform, ...taken };
        return {};
      }
      case "SetSceneItemIndex": {
        const item = this.item(scene, data);
        remove(scene.items, item);
        scene.items.splice(count(data, "sceneItemIndex"), 0, item);
        return {};
      }
      case "SetSceneItemEnabled":
        this.item(scene, data).sceneItemEnabled = flag(data, "sceneItemEnabled");
        return {};
      default:
        throw new ObsRequestError(requestType, 204, "Unknown request type.");
    }
  }

  private createScene(sceneName: string): string {
    if (this.taken(sceneName)) throw new ObsRequestError("CreateScene", 601, "Name taken.");
    const scene: FakeObsScene = { sceneName, sceneUuid: this.uuid("scene"), items: [] };
    this.scenes.push(scene);
    return scene.sceneUuid;
  }

  private createInput(data: ObsJsonObject): ObsJsonObject {
    const inputName = text(data, "inputName");
    const inputKind = text(data, "inputKind");
    if (this.taken(inputName)) throw new ObsRequestError("CreateInput", 601, "Name taken.");
    if (!this.inputKinds.includes(inputKind)) {
      throw new ObsRequestError("CreateInput", 605, `Unknown input kind '${inputKind}'.`);
    }
    const input: FakeObsInput = {
      inputName,
      inputUuid: this.uuid("input"),
      inputKind,
      inputSettings: object(data, "inputSettings"),
      filters: [],
      audio: AUDIO_KINDS.has(inputKind) ? defaultAudio() : undefined,
      size: initialSize(inputKind),
    };
    this.inputs.push(input);
    const source: FakeSource = { name: inputName, uuid: input.inputUuid };
    const sceneItemId = this.place(this.scene(data), source, flag(data, "sceneItemEnabled"));
    return { inputUuid: input.inputUuid, sceneItemId };
  }

  private place(scene: FakeObsScene, source: FakeSource, enabled: boolean): number {
    const sceneItemId = this.nextId++;
    scene.items.push({
      sceneItemId,
      sourceName: source.name,
      sourceUuid: source.uuid,
      sceneItemEnabled: enabled,
      sceneItemTransform: {},
    });
    return sceneItemId;
  }

  private taken(name: string): boolean {
    return (
      this.scenes.some((scene) => scene.sceneName === name) ||
      this.inputs.some((input) => input.inputName === name)
    );
  }

  private scene(data: ObsJsonObject): FakeObsScene {
    const scene = this.scenes.find(
      (candidate) =>
        candidate.sceneUuid === data.sceneUuid || candidate.sceneName === data.sceneName,
    );
    if (scene === undefined) throw new ObsRequestError("scene", 600, "No such scene.");
    return scene;
  }

  private input(data: ObsJsonObject): FakeObsInput {
    const input = this.inputs.find(
      (candidate) =>
        candidate.inputUuid === data.inputUuid || candidate.inputName === data.inputName,
    );
    if (input === undefined) throw new ObsRequestError("input", 600, "No such input.");
    return input;
  }

  private source(name: string): FakeSource {
    const input = this.inputs.find((candidate) => candidate.inputName === name);
    if (input !== undefined) return { name, uuid: input.inputUuid };
    const scene = this.scenes.find((candidate) => candidate.sceneName === name);
    if (scene !== undefined) return { name, uuid: scene.sceneUuid };
    throw new ObsRequestError("source", 600, "No such source.");
  }

  private item(scene: FakeObsScene, data: ObsJsonObject): FakeObsSceneItem {
    const id = count(data, "sceneItemId");
    const item = scene.items.find((candidate) => candidate.sceneItemId === id);
    if (item === undefined) throw new ObsRequestError("item", 600, "No such scene item.");
    return item;
  }

  private uuid(kind: string): string {
    return `${kind}-${String(this.nextId++)}`;
  }
}

/** The field of `FakeObsAudio` each audio request reads or sets, by request name minus Get/Set. */
const AUDIO_FIELDS = new Map<string, keyof FakeObsAudio>([
  ["InputMute", "inputMuted"],
  ["InputVolume", "inputVolumeDb"],
  ["InputAudioBalance", "inputAudioBalance"],
  ["InputAudioSyncOffset", "inputAudioSyncOffset"],
  ["InputAudioMonitorType", "monitorType"],
  ["InputAudioTracks", "inputAudioTracks"],
]);

/** A scene or input as something a scene item can show. */
interface FakeSource {
  readonly name: string;
  readonly uuid: string;
}

function remove<T>(values: T[], value: T): void {
  const index = values.indexOf(value);
  if (index >= 0) values.splice(index, 1);
}

function text(data: ObsJsonObject, key: string): string {
  const parsed = z.string().safeParse(data[key]);
  if (!parsed.success) throw new ObsRequestError(key, 300, `Missing string '${key}'.`);
  return parsed.data;
}

function count(data: ObsJsonObject, key: string): number {
  const parsed = z.number().safeParse(data[key]);
  if (!parsed.success) throw new ObsRequestError(key, 300, `Missing number '${key}'.`);
  return parsed.data;
}

function flag(data: ObsJsonObject, key: string): boolean {
  return data[key] === true;
}

function object(data: ObsJsonObject, key: string): ObsJsonObject {
  const parsed: JsonObject = JsonObjectSchema.safeParse(data[key]).data ?? {};
  return parsed;
}
