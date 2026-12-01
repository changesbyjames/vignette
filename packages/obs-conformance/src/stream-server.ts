/**
 * What a show's host serves, for the runtime under test: the stream as server-sent events at
 * `/stream` (replaying setup and the latest update to every new connection), the case assets at
 * `/assets/`, and a placeholder frame page at `/frames.html`.
 *
 * @module
 */
import { readFile } from "node:fs/promises";
import { createServer, type IncomingMessage, type Server, type ServerResponse } from "node:http";
import type { AddressInfo } from "node:net";
import { join, normalize, sep } from "node:path";

import {
  encodeStreamMessageSse,
  StreamHub,
  type Serve,
  type StreamMessage,
} from "@strangecyan/vignette";

/** The stream, assets and frame page on a free local port. */
export class StreamServer {
  private readonly hub = new StreamHub();
  private readonly http: Server;

  private constructor(private readonly assetsDir: string) {
    this.http = createServer((request, response) => {
      void this.handle(request, response);
    });
  }

  static async start(assetsDir: string): Promise<StreamServer> {
    const server = new StreamServer(assetsDir);
    await new Promise<void>((resolve) => {
      server.http.listen(0, "127.0.0.1", resolve);
    });
    return server;
  }

  /** `http://127.0.0.1:<port>`. */
  get origin(): string {
    // SAFETY: A server listening on a TCP port reports an AddressInfo.
    return `http://127.0.0.1:${String((this.http.address() as AddressInfo).port)}`;
  }

  /** The locations a setup publishes for this server. */
  get serve(): Serve {
    return {
      stream: `${this.origin}/stream`,
      assets: `${this.origin}/assets/`,
      frames: `${this.origin}/frames.html`,
    };
  }

  publish(message: StreamMessage): void {
    this.hub.publish(message);
  }

  async close(): Promise<void> {
    this.hub.close();
    this.http.closeAllConnections();
    await new Promise<void>((resolve) => {
      this.http.close(() => {
        resolve();
      });
    });
  }

  /** Routes by path: the stream, an asset, the frame page, or nothing. */
  private async handle(request: IncomingMessage, response: ServerResponse): Promise<void> {
    const path = new URL(request.url ?? "/", this.origin).pathname;
    if (path === "/stream") {
      await this.stream(request, response);
    } else if (path.startsWith("/assets/")) {
      await this.asset(decodeURIComponent(path.slice("/assets/".length)), response);
    } else if (path === "/frames.html") {
      response.writeHead(200, { "content-type": "text/html" }).end("<!doctype html>");
    } else {
      response.writeHead(404).end();
    }
  }

  private async stream(request: IncomingMessage, response: ServerResponse): Promise<void> {
    response.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-cache" });
    const abort = new AbortController();
    request.on("close", () => {
      abort.abort();
    });
    for await (const message of this.hub.subscribe(abort.signal)) {
      response.write(encodeStreamMessageSse(message));
    }
    response.end();
  }

  private async asset(name: string, response: ServerResponse): Promise<void> {
    const file = normalize(join(this.assetsDir, name));
    if (!file.startsWith(`${this.assetsDir}${sep}`)) {
      response.writeHead(404).end();
      return;
    }
    try {
      const bytes = await readFile(file);
      response.writeHead(200, { "content-type": "application/octet-stream" }).end(bytes);
    } catch {
      response.writeHead(404).end();
    }
  }
}
