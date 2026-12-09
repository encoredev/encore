/**
 * Minimal `graphql-transport-ws` client used by generated GraphQL subscription
 * methods. Opens one WebSocket per subscription with zero external dependencies.
 */

import type { GraphQLError } from "./graphql.js";
import type { WebSocketFactory } from "./stream.js";

/** A GraphQL request payload. */
export interface GraphQLRequest {
  query: string;
  variables?: Record<string, unknown>;
  operationName?: string;
}

/** Error thrown when a GraphQL subscription fails or receives server-side errors. */
export class GraphQLSubscriptionError extends Error {
  constructor(public readonly errors: GraphQLError[]) {
    super(errors.map((e) => e.message).join("; ") || "subscription error");
    this.name = "GraphQLSubscriptionError";
  }
}

export interface SubscribeOptions {
  /** The WebSocket URL of the GraphQL endpoint (`ws://` or `wss://`). */
  url: string;
  /** Payload sent with `connection_init` (such as auth credentials), evaluated per connection. */
  connectionParams?: () =>
    | Record<string, unknown>
    | Promise<Record<string, unknown>>;
  /** Overrides the WebSocket implementation (defaults to the global `WebSocket`). */
  webSocket?: typeof WebSocket;
  /** Factory opening the WebSocket (takes precedence over `webSocket`). */
  webSocketFactory?: WebSocketFactory;
}

/** The `graphql-transport-ws` subprotocol name. */
export const GRAPHQL_TRANSPORT_WS = "graphql-transport-ws";

/** Maximum single WebSocket message size (16 MiB) accepted by `graphqlSubscribe`. */
const MAX_MESSAGE_SIZE = 16 * 1024 * 1024;
/** Maximum buffered unread server messages before failing the subscription. */
const MAX_QUEUE_LENGTH = 256;
/** Maximum total raw bytes buffered across unread server messages (16 MiB). */
const MAX_QUEUE_BYTES = 16 * 1024 * 1024;

type ServerMessage =
  | { type: "connection_ack" }
  | { type: "ping"; payload?: unknown }
  | { type: "pong" }
  | { type: "next"; id: string; payload: { data?: unknown; errors?: GraphQLError[] } }
  | { type: "error"; id: string; payload: GraphQLError[] }
  | { type: "complete"; id: string };

/**
 * Executes `request` as a GraphQL subscription over `graphql-transport-ws`,
 * yielding `data` from each `next` message. Completes when the server ends the
 * subscription, and throws `GraphQLSubscriptionError` on GraphQL or protocol
 * errors. Breaking out of the loop sends `complete` and closes the socket.
 */
export async function* graphqlSubscribe<T = unknown>(
  opts: SubscribeOptions,
  request: GraphQLRequest,
): AsyncGenerator<T, void, undefined> {
  const socket =
    opts.webSocketFactory !== undefined
      ? opts.webSocketFactory(opts.url, [GRAPHQL_TRANSPORT_WS])
      : (() => {
          const WS = opts.webSocket ?? globalThis.WebSocket;
          if (WS === undefined) {
            throw new Error("no WebSocket implementation available; pass webSocket in the options");
          }
          return new WS(opts.url, GRAPHQL_TRANSPORT_WS);
        })();
  const id = "1"; // one subscription per socket

  // Pump socket events into a pull queue so the generator can await them.
  const queue: { msg: ServerMessage; bytes: number }[] = [];
  let queuedBytes = 0;
  let notify: (() => void) | undefined;
  let closed: { code: number; reason: string } | undefined;
  let socketError: Error | undefined;
  const wake = () => {
    notify?.();
    notify = undefined;
  };
  socket.onmessage = (ev: MessageEvent) => {
    if (socketError !== undefined) return;
    const raw = String(ev.data);
    const bytes = raw.length;
    if (bytes > MAX_MESSAGE_SIZE) {
      queue.length = 0;
      queuedBytes = 0;
      socketError = new Error(`WebSocket message exceeds maximum size (${MAX_MESSAGE_SIZE} bytes)`);
      closed = { code: 1009, reason: "message too big" };
      socket.close(1009, "message too big");
      wake();
      return;
    }
    if (queue.length >= MAX_QUEUE_LENGTH || queuedBytes + bytes > MAX_QUEUE_BYTES) {
      queue.length = 0;
      queuedBytes = 0;
      socketError = new Error(
        `WebSocket subscription buffer exceeded maximum size (${MAX_QUEUE_LENGTH} messages / ${MAX_QUEUE_BYTES} bytes)`,
      );
      closed = { code: 1008, reason: "buffer overflow" };
      socket.close(1008, "buffer overflow");
      wake();
      return;
    }
    queue.push({ msg: JSON.parse(raw) as ServerMessage, bytes });
    queuedBytes += bytes;
    wake();
  };
  socket.onerror = () => {
    socketError = new Error("WebSocket error");
    wake();
  };
  socket.onclose = (ev: CloseEvent) => {
    closed = { code: ev.code, reason: ev.reason };
    wake();
  };

  const next = async (): Promise<ServerMessage> => {
    for (;;) {
      const entry = queue.shift();
      if (entry !== undefined) {
        queuedBytes -= entry.bytes;
        return entry.msg;
      }
      if (socketError !== undefined) throw socketError;
      if (closed !== undefined) {
        throw new Error(
          `WebSocket closed (${closed.code}${closed.reason ? `: ${closed.reason}` : ""})`,
        );
      }
      await new Promise<void>((resolve) => {
        notify = resolve;
      });
    }
  };
  const send = (msg: unknown) => socket.send(JSON.stringify(msg));

  try {
    await new Promise<void>((resolve, reject) => {
      socket.onopen = () => resolve();
      const prevError = socket.onerror;
      socket.onerror = (ev) => {
        reject(new Error("WebSocket connection failed"));
        prevError?.call(socket, ev);
      };
    });

    const payload = opts.connectionParams === undefined ? undefined : await opts.connectionParams();
    send({ type: "connection_init", ...(payload !== undefined ? { payload } : {}) });
    for (;;) {
      const msg = await next();
      if (msg.type === "connection_ack") break;
      if (msg.type === "ping") send({ type: "pong" });
    }

    send({ type: "subscribe", id, payload: request });
    for (;;) {
      const msg = await next();
      switch (msg.type) {
        case "next":
          if (msg.id !== id) continue;
          if (msg.payload.errors !== undefined && msg.payload.errors.length > 0) {
            throw new GraphQLSubscriptionError(msg.payload.errors);
          }
          yield msg.payload.data as T;
          break;
        case "error":
          if (msg.id !== id) continue;
          throw new GraphQLSubscriptionError(msg.payload);
        case "complete":
          if (msg.id !== id) continue;
          return;
        case "ping":
          send({ type: "pong" });
          break;
        default:
          break;
      }
    }
  } finally {
    if (closed === undefined) {
      try {
        send({ type: "complete", id });
      } catch {
        // Socket already failed; closing is all that's left.
      }
      socket.close(1000, "done");
    }
  }
}

/** Derives the WebSocket URL for a gateway path from an HTTP base URL. */
export function websocketURL(baseURL: string, path: string): string {
  const url = new URL(baseURL.replace(/\/+$/, "") + path);
  url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
  return url.toString();
}
