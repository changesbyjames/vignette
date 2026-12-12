/**
 * `FakeObs` behind a real obs-websocket v5 server (JSON or MessagePack, no authentication), so any
 * runtime, in any language, connects to it as it would to OBS. Like OBS, it sends every client an
 * event for each change a request makes. Operators and the state dump connect on `/operator`;
 * everything else is the runtime, whose requests are logged and whose connections an outage drops.
 *
 * @module
 */
import { createServer, type Server } from "node:http";
import type { AddressInfo } from "node:net";

import { decode, encode } from "@msgpack/msgpack";
import { FakeObs } from "@strangecyan/vignette/obs/testing";
import { WebSocketServer, type RawData, type WebSocket } from "ws";
import { z } from "zod";

import {
  JsonObjectSchema,
  type FakeObsOptions,
  type InjectedFailure,
  type JsonObject,
} from "./fixture.js";

/** Who sent a request: the runtime under test, or the harness acting as operator. */
export type ConnectionRole = "runtime" | "operator";

/** One request the server answered. */
export interface LoggedRequest {
  readonly role: ConnectionRole;
  readonly requestType: string;
  readonly requestData: JsonObject;
  readonly ok: boolean;
  /** `performance.now()` when it was answered. */
  readonly at: number;
}

/** obs-websocket's WebSocket subprotocols: JSON text or MessagePack binary messages. */
const JSON_PROTOCOL = "obswebsocket.json";
const MSGPACK_PROTOCOL = "obswebsocket.msgpack";
const OPERATOR_PATH = "/operator";

/** A request. MessagePack clients send an absent `requestData` as nil. */
const RequestBodySchema = z.object({
  requestType: z.string(),
  requestId: z.string().optional(),
  requestData: JsonObjectSchema.nullish(),
});
type RequestBody = z.output<typeof RequestBodySchema>;

/** The client messages obs-websocket answers: Identify, Reidentify, Request, RequestBatch. */
const ClientMessageSchema = z.discriminatedUnion("op", [
  z.object({ op: z.literal(1), d: z.looseObject({ rpcVersion: z.number() }) }),
  z.object({ op: z.literal(3), d: z.looseObject({}) }),
  z.object({ op: z.literal(6), d: RequestBodySchema }),
  z.object({
    op: z.literal(8),
    d: z.object({
      requestId: z.string(),
      haltOnFailure: z.boolean().nullish(),
      requests: z.array(RequestBodySchema),
    }),
  }),
]);
type ClientMessage = z.output<typeof ClientMessageSchema>;

/** The status code an error carries, as `ObsRequestError` and injected failures do. */
const ErrorCodeSchema = z.object({ code: z.number() });
type ErrorCode = z.output<typeof ErrorCodeSchema>;

/** A request's outcome: whether it succeeded, and its `requestStatus` and `responseData` fields. */
interface RequestOutcome {
  readonly ok: boolean;
  readonly fields: JsonObject;
  readonly responseData: JsonObject;
}

/** The events OBS sends for a successful request, by request type. */
const EVENTS_FOR_REQUEST: ReadonlyMap<string, readonly string[]> = new Map([
  ["CreateScene", ["SceneCreated"]],
  ["RemoveScene", ["SceneRemoved"]],
  ["CreateInput", ["InputCreated", "SceneItemCreated"]],
  ["RemoveInput", ["InputRemoved"]],
  ["SetInputSettings", ["InputSettingsChanged"]],
  ["CreateSceneItem", ["SceneItemCreated"]],
  ["RemoveSceneItem", ["SceneItemRemoved"]],
  ["SetSceneItemIndex", ["SceneItemListReindexed"]],
  ["SetSceneItemEnabled", ["SceneItemEnableStateChanged"]],
  ["SetSceneItemTransform", ["SceneItemTransformChanged"]],
  ["SetCurrentProgramScene", ["CurrentProgramSceneChanged"]],
]);

/** An injected failure, with the status code the server answers. */
class InjectedRequestError extends Error {
  readonly code: number;

  constructor(failure: InjectedFailure) {
    super(failure.comment ?? `Injected failure of ${failure.requestType}.`);
    this.code = failure.code;
  }
}

interface Session {
  readonly socket: WebSocket;
  readonly role: ConnectionRole;
  readonly msgpack: boolean;
  identified: boolean;
  /** Messages are answered in order, one at a time, as OBS does per connection. */
  queue: Promise<void>;
}

/** A fake OBS on a local port, speaking obs-websocket v5. */
export class FakeObsServer {
  readonly fake = new FakeObs();
  readonly log: LoggedRequest[] = [];
  private readonly http: Server;
  private readonly sockets: WebSocketServer;
  private readonly sessions = new Set<Session>();
  private down = false;

  private constructor(options: FakeObsOptions = {}) {
    if (options.obsWebSocketVersion !== undefined) {
      this.fake.obsWebSocketVersion = options.obsWebSocketVersion;
    }
    if (options.inputKinds !== undefined) this.fake.inputKinds = [...options.inputKinds];
    const without = new Set(options.withoutRequests);
    this.fake.availableRequests = this.fake.availableRequests.filter((name) => !without.has(name));
    this.http = createServer((_request, response) => {
      response.writeHead(426).end();
    });
    this.sockets = new WebSocketServer({
      server: this.http,
      handleProtocols: (protocols) => {
        if (protocols.has(JSON_PROTOCOL)) return JSON_PROTOCOL;
        return protocols.has(MSGPACK_PROTOCOL) ? MSGPACK_PROTOCOL : false;
      },
    });
    this.sockets.on("connection", (socket, request) => {
      // The path tells the harness's own connections from the runtime's.
      this.accept(socket, request.url === OPERATOR_PATH ? "operator" : "runtime");
    });
  }

  /** Starts a fake OBS on a free local port. */
  static async start(options?: FakeObsOptions): Promise<FakeObsServer> {
    const server = new FakeObsServer(options);
    // The fake answers requests only while "connected"; the server gates connections itself.
    await server.fake.connect({ url: "fake" });
    await new Promise<void>((resolve) => {
      server.http.listen(0, "127.0.0.1", resolve);
    });
    return server;
  }

  /** The URL the runtime connects to. */
  get url(): string {
    return `ws://127.0.0.1:${String(this.port)}`;
  }

  /** The URL operators and the state dump connect to. */
  get operatorUrl(): string {
    return `${this.url}${OPERATOR_PATH}`;
  }

  /** Makes the runtime's next requests of a type fail. */
  fail(failure: InjectedFailure): void {
    this.fake.fail(failure.requestType, new InjectedRequestError(failure), failure.count);
  }

  /** While down, the runtime's connections are dropped and new ones refused, as if OBS quit. */
  setDown(down: boolean): void {
    this.down = down;
    if (!down) return;
    for (const session of this.sessions) {
      if (session.role === "runtime") session.socket.terminate();
    }
  }

  /** How many runtime connections are open. */
  get runtimeConnections(): number {
    return [...this.sessions].filter((session) => session.role === "runtime").length;
  }

  async close(): Promise<void> {
    for (const session of this.sessions) session.socket.terminate();
    await new Promise<void>((resolve) => {
      this.sockets.close(() => {
        resolve();
      });
    });
    this.http.closeAllConnections();
    await new Promise<void>((resolve) => {
      this.http.close(() => {
        resolve();
      });
    });
  }

  private get port(): number {
    // SAFETY: A server listening on a TCP port reports an AddressInfo.
    return (this.http.address() as AddressInfo).port;
  }

  private accept(socket: WebSocket, role: ConnectionRole): void {
    if (this.down && role === "runtime") {
      socket.terminate();
      return;
    }
    const session: Session = {
      socket,
      role,
      msgpack: socket.protocol === MSGPACK_PROTOCOL,
      identified: false,
      queue: Promise.resolve(),
    };
    this.sessions.add(session);
    socket.on("close", () => {
      this.sessions.delete(session);
    });
    socket.on("message", (data) => {
      session.queue = session.queue.then(() => this.receive(session, data));
    });
    send(session, 0, { obsWebSocketVersion: this.fake.obsWebSocketVersion, rpcVersion: 1 });
  }

  /** Answers one client message; a malformed one closes the connection, as OBS does. */
  private async receive(session: Session, data: RawData): Promise<void> {
    const parsed = ClientMessageSchema.safeParse(decodeMessage(data, session.msgpack));
    if (!parsed.success) {
      session.socket.close(4007, "Malformed message.");
      return;
    }
    await this.answer(session, parsed.data);
  }

  /** Identify and Reidentify are acknowledged; requests and batches are answered in order. */
  private async answer(session: Session, message: ClientMessage): Promise<void> {
    switch (message.op) {
      case 1:
      case 3:
        session.identified = true;
        send(session, 2, { negotiatedRpcVersion: 1 });
        return;
      case 6: {
        const outcome = await this.request(session, message.d);
        send(session, 7, {
          requestType: message.d.requestType,
          requestId: message.d.requestId ?? "",
          ...outcome.fields,
        });
        return;
      }
      case 8: {
        const results = await this.batch(session, message.d.requests, message.d.haltOnFailure);
        send(session, 9, { requestId: message.d.requestId, results });
        return;
      }
    }
  }

  /** Runs requests in order; with `haltOnFailure`, stops at the first failure. */
  private async batch(
    session: Session,
    requests: readonly RequestBody[],
    haltOnFailure: boolean | null | undefined,
  ): Promise<JsonObject[]> {
    const results: JsonObject[] = [];
    for (const request of requests) {
      const outcome = await this.request(session, request);
      results.push({
        requestType: request.requestType,
        requestId: request.requestId ?? "",
        ...outcome.fields,
      });
      if (haltOnFailure === true && !outcome.ok) break;
    }
    return results;
  }

  /** Applies one request to the fake, logs it, and tells every client what changed. */
  private async request(session: Session, request: RequestBody): Promise<RequestOutcome> {
    const requestData = request.requestData ?? {};
    const outcome = await this.call(request.requestType, requestData);
    this.log.push({
      role: session.role,
      requestType: request.requestType,
      requestData,
      ok: outcome.ok,
      at: performance.now(),
    });
    if (outcome.ok) {
      for (const eventType of EVENTS_FOR_REQUEST.get(request.requestType) ?? []) {
        this.broadcast(eventType, { ...requestData, ...outcome.responseData });
      }
    }
    return outcome;
  }

  private async call(requestType: string, requestData: JsonObject): Promise<RequestOutcome> {
    try {
      const responseData = JsonObjectSchema.parse(await this.fake.call(requestType, requestData));
      return {
        ok: true,
        fields: { requestStatus: { result: true, code: 100 }, responseData },
        responseData,
      };
    } catch (cause) {
      return { ok: false, fields: { requestStatus: failureStatus(cause) }, responseData: {} };
    }
  }

  private broadcast(eventType: string, eventData: JsonObject): void {
    for (const session of this.sessions) {
      if (session.identified) send(session, 5, { eventType, eventIntent: 1, eventData });
    }
  }
}

function failureStatus(cause: unknown): JsonObject {
  const parsed = ErrorCodeSchema.safeParse(cause);
  const code: ErrorCode["code"] = parsed.success ? parsed.data.code : 500;
  return { result: false, code, comment: cause instanceof Error ? cause.message : String(cause) };
}

/** Sends one message in the session's encoding. */
function send(session: Session, op: number, d: JsonObject): void {
  const message = { op, d };
  session.socket.send(session.msgpack ? encode(message) : JSON.stringify(message));
}

/** One client message, decoded; undefined when it is not a JSON object. */
function decodeMessage(data: RawData, msgpack: boolean): JsonObject | undefined {
  const bytes = Array.isArray(data)
    ? Buffer.concat(data)
    : data instanceof ArrayBuffer
      ? Buffer.from(data)
      : data;
  try {
    const value: unknown = msgpack ? decode(bytes) : JSON.parse(bytes.toString("utf8"));
    return JsonObjectSchema.parse(value);
  } catch {
    return undefined;
  }
}
