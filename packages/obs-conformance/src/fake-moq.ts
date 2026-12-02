#!/usr/bin/env node
/**
 * A stand-in for the `moq` CLI, for cases with `moq` sources: it accepts TCP connections where
 * `--listen <address>` says, as the real relay's RTMP listener does, logs its arguments to stderr,
 * and runs until it is stopped. The harness points `VIGNETTE_MOQ_CLI` at it.
 *
 * @module
 */
import { createServer } from "node:net";

const args = process.argv.slice(2);
const address = args[args.indexOf("--listen") + 1] ?? "127.0.0.1:0";
const separator = address.lastIndexOf(":");
const server = createServer((socket) => {
  socket.end();
});
server.listen(Number(address.slice(separator + 1)), address.slice(0, separator));
process.stderr.write(`fake moq ${args.join(" ")}\n`);
process.on("SIGTERM", () => {
  server.close();
  process.exit(0);
});
