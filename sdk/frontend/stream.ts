/**
 * The streams of generated Gateway Clients: stream endpoints of the API
 * Framework, whose messages are JSON values sent over a WebSocket.
 */

/** The WebSocket subprotocol of Encore's streams. */
export const STREAM_PROTOCOL = "encore-ws";

/**
 * Opens the WebSocket of a stream. Replaces the global `WebSocket`, e.g. where
 * there is none.
 */
export type WebSocketFactory = (url: string, protocols: string[]) => WebSocket;

/** Error of a stream that could not be opened, or that failed. */
export class StreamError extends Error {
  constructor(
    /**
     * The error code the endpoint failed with, such as `not_found`, or
     * `unavailable` when the stream could not be opened or its connection was
     * lost. A browser does not tell why a handshake was refused.
     */
    public readonly code: string,
    message: string,
  ) {
    super(message);
    this.name = "StreamError";
  }
}

/** A stream of messages from the service. */
export interface StreamIn<Message> extends AsyncIterable<Message> {
  /**
   * Resolves with the next message, and with `undefined` once the stream is
   * closed. Rejects with a {@link StreamError} if it failed. Iterating over
   * the stream ends with it, and throws if it failed.
   */
  next(): Promise<Message | undefined>;
  /** Closes the stream. Breaking out of a loop over it does too. */
  close(): void;
  /** The underlying connection. */
  readonly socket: WebSocket;
}

/** A stream of messages both to and from the service. */
export interface StreamInOut<Request, Response> extends StreamIn<Response> {
  /** Sends the service a message. Throws a {@link StreamError} if the stream
   * is closed. */
  send(msg: Request): Promise<void>;
}

/** A stream of messages to the service. */
export interface StreamOut<Request, Response = void> {
  /** Sends the service a message. Throws a {@link StreamError} if the stream
   * is closed. */
  send(msg: Request): Promise<void>;
  /**
   * Resolves with the endpoint's response, once it returns. Rejects with a
   * {@link StreamError} if it fails.
   */
  response(): Promise<Response>;
  /** Closes the stream, giving up its response. */
  close(): void;
  /** The underlying connection. */
  readonly socket: WebSocket;
}

/**
 * The subprotocols a stream's handshake offers: Encore's own, and `headers`,
 * which a browser lets no page set, packed into another. The gateway unpacks
 * them.
 */
export function streamProtocols(headers: Headers): string[] {
  const packing: Record<string, string> = {};
  headers.forEach((value, name) => (packing[name] = value));
  if (Object.keys(packing).length === 0) return [STREAM_PROTOCOL];
  const json = new TextEncoder().encode(JSON.stringify(packing));
  let binary = "";
  for (const byte of json) binary += String.fromCharCode(byte);
  const packed = btoa(binary).replace(/=/g, "").replace(/\+/g, "-").replace(/\//g, "_");
  return [STREAM_PROTOCOL, `encore.dev.headers.${packed}`];
}

/** Opens `socket`'s stream, resolving once it is connected. */
export async function openStream(socket: WebSocket): Promise<StreamConnection> {
  const conn = new StreamConnection(socket);
  await conn.opened;
  return conn;
}

/** A stream's connection, shared by the stream types. */
export class StreamConnection implements StreamInOut<any, any>, StreamOut<any, any> {
  readonly opened: Promise<void>;
  readonly #queue: unknown[] = [];
  readonly #waiting: {
    resolve: (msg: any) => void;
    reject: (err: unknown) => void;
  }[] = [];
  #closing = false;
  #ended: { error?: StreamError } | undefined;
  #response: Promise<any> | undefined;
  /** Whether the stream's last message is the endpoint's response. */
  expectsResponse = false;

  constructor(readonly socket: WebSocket) {
    this.opened = new Promise((resolve, reject) => {
      socket.addEventListener("open", () => resolve());
      socket.addEventListener("close", (ev: CloseEvent) => {
        this.#end(closeError(ev.code, ev.reason));
        reject(new StreamError("unavailable", "the stream could not be opened"));
      });
      // The close that follows says what it can.
      socket.addEventListener("error", () => {});
      socket.addEventListener("message", (ev: MessageEvent) => this.#receive(String(ev.data)));
    });
  }

  async send(msg: unknown): Promise<void> {
    if (this.#ended !== undefined || this.#closing) {
      throw this.#ended?.error ?? new StreamError("canceled", "the stream is closed");
    }
    const text = JSON.stringify(msg);
    if (text === undefined) throw new TypeError("a stream's message must have a JSON form");
    this.socket.send(text);
  }

  next(): Promise<any> {
    if (!this.#closing && this.#queue.length > 0) return Promise.resolve(this.#queue.shift());
    if (this.#ended?.error !== undefined && !this.#closing) {
      return Promise.reject(this.#ended.error);
    }
    if (this.#ended !== undefined || this.#closing) return Promise.resolve(undefined);
    return new Promise((resolve, reject) => this.#waiting.push({ resolve, reject }));
  }

  async *[Symbol.asyncIterator](): AsyncGenerator<any, undefined, undefined> {
    try {
      for (;;) {
        const msg = await this.next();
        if (msg === undefined) return;
        yield msg;
      }
    } finally {
      this.close();
    }
  }

  response(): Promise<any> {
    return (this.#response ??= (async () => {
      let msg = await this.next();
      // One that has no response is not waited for, but its end is.
      while (!this.expectsResponse && msg !== undefined) msg = await this.next();
      if (msg === undefined && (this.expectsResponse || this.#closing)) {
        throw new StreamError(
          this.#closing ? "canceled" : "unavailable",
          "the stream was closed without a response",
        );
      }
      this.close();
      return msg;
    })());
  }

  close(): void {
    if (this.#closing || this.#ended !== undefined) return;
    this.#closing = true;
    this.socket.close(1000);
    for (const w of this.#waiting.splice(0)) w.resolve(undefined);
  }

  #receive(text: string): void {
    if (this.#closing || this.#ended !== undefined) return;
    let msg: unknown;
    try {
      msg = JSON.parse(text);
    } catch {
      this.#end(new StreamError("internal", "a message is not valid JSON"));
      this.socket.close();
      return;
    }
    const waiter = this.#waiting.shift();
    if (waiter !== undefined) waiter.resolve(msg);
    else this.#queue.push(msg);
  }

  #end(error: StreamError | undefined): void {
    if (this.#ended !== undefined) return;
    this.#ended = { error };
    for (const w of this.#waiting.splice(0)) {
      if (error !== undefined && !this.#closing) w.reject(error);
      else w.resolve(undefined);
    }
  }
}

/** The error a stream closed with `code` and `reason` failed with, if it did:
 * the endpoint's, which the reason says as `<code>: <message>`. */
function closeError(code: number, reason: string): StreamError | undefined {
  if (code === 1000 || code === 1005) return undefined;
  const m = /^([a-z_]+): ([^]*)$/.exec(reason);
  if ((code === 1008 || code === 1011) && m !== null) return new StreamError(m[1]!, m[2]!);
  // The service shutting down is no end of its messages.
  return new StreamError(
    "unavailable",
    code === 1006 ? "the stream's connection was lost" : `the stream was closed: ${reason || code}`,
  );
}
