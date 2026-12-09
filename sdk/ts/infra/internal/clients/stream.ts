/**
 * The streams of the generated service clients: what a client has of a stream
 * endpoint of the API Framework (`@encore.dev/framework`). For the generated
 * code: it may change with the generator.
 *
 * Messages are JSON values sent over a WebSocket. It needs `ws`, an optional
 * peer dependency of the SDK that a service with clients of streams installs
 * (Bun has one of its own), as no other WebSocket tells why a service refused
 * its handshake. It is loaded by the first stream: a module importing the
 * generated clients loads without it.
 *
 * A stream carries the trace and Request Context of the context it is
 * connected in, as a call does, and holds a connection until either side
 * closes it or its signal aborts it. A call's timeout limits connecting alone.
 *
 * Every failure is a {@link CallError}: the answer refusing the handshake; the
 * error the endpoint failed with, which closed the stream; `unavailable` when
 * the connection was lost or the service shut down; `canceled` when the signal
 * aborted it, or this side closed it.
 *
 * @hidden
 * @module
 */

import type {RawData, WebSocket} from 'ws';
import {setContextHeaders} from '../fetch';
import {activeContext} from '../otel/context';
import {
  CallError,
  callHeaders,
  deadline,
  errorBody,
  errorText,
  failure,
  isErrCode,
  recordResponseHeaders,
  resetResponseInfo,
  type CallOptions,
  type ClientOptions,
} from './call';

/** A stream of messages from a service: of an `api.streamOut` endpoint. */
export interface StreamIn<Message> extends AsyncIterable<Message> {
  /**
   * Resolves with the next message the service sends. Rejects with a
   * {@link CallError} once the stream has ended. Iterating over the stream
   * instead ends with it, and throws only if it failed.
   */
  recv(): Promise<Message>;
  /** Closes the stream. Breaking out of a loop over it does too. */
  close(): Promise<void>;
}

/** A stream of messages both to and from a service: of an `api.streamInOut`
 * endpoint. */
export interface StreamInOut<Request, Response> extends StreamIn<Response> {
  /** Sends the service a message. Rejects with a {@link CallError} if the
   * stream has ended, saying why. */
  send(msg: Request): Promise<void>;
}

/** A stream of messages to a service: of an `api.streamIn` endpoint. */
export interface StreamOut<Request, Response = void> {
  /** Sends the service a message, as {@link StreamInOut.send} does. */
  send(msg: Request): Promise<void>;
  /**
   * Resolves with what the endpoint returns, once it has, and rejects with the
   * error it failed with. The service learns that there are no more messages
   * from one: a WebSocket cannot be closed one way.
   */
  response(): Promise<Response>;
  /** Closes the stream, giving up its response. */
  close(): Promise<void>;
}

/**
 * A stream of a generated client. For the generated code: it may change with
 * the generator.
 *
 * @hidden
 */
export interface StreamCall {
  /** The path, already encoded, starting with `/`. */
  path: string;
  /** Query parameters; one `undefined` or `null` is left out, an array is
   * sent once per element. */
  query?: [string, unknown][];
  /** Header parameters; one `undefined` or `null` is left out. */
  headers?: [string, unknown][];
  /** Whether the stream's last message is the endpoint's response. */
  response?: boolean;
}

/** The WebSocket subprotocol of Encore's streams. */
const PROTOCOL = 'encore-ws';

/** The WebSocket subprotocol of GraphQL subscriptions (`graphql-ws`). */
export const GRAPHQL_WS_PROTOCOL = 'graphql-transport-ws';

/** How many messages are kept to be received before the service is read no
 * further. */
const HIGH_WATER = 16;

/** How long the service has to answer the stream's close, in milliseconds. */
const CLOSE_TIMEOUT = 5000;
const GRAPHQL_WS_MAX_PAYLOAD = 64 * 1024 * 1024; // 64 MiB
const GRAPHQL_WS_MAX_QUEUE = 1024;
const GRAPHQL_WS_MAX_QUEUE_BYTES = 64 * 1024 * 1024; // 64 MiB

let loading: Promise<typeof import('ws')> | undefined;

/** The `ws` package: a failed load is tried again by the next stream. */
function load(): Promise<typeof import('ws')> {
  loading ??= import('ws').catch((err: unknown) => {
    loading = undefined;
    throw failure(
      'unavailable',
      'encore: the generated clients of streams need ws, which is not installed: npm install ws',
      err,
    );
  });
  return loading;
}

/** Connects to a stream at `url`, sending `params` among its headers. */
export async function connect(
  client: ClientOptions,
  options: CallOptions | undefined,
  url: string,
  shown: string,
  params: [string, string][],
  protocol: string = PROTOCOL,
  maxPayload = 0,
  maxQueue?: number,
  maxQueueBytes?: number,
): Promise<Connection> {
  resetResponseInfo(options);
  const limit = deadline(client, options);
  try {
    const headers = callHeaders(client, options, params);
    setContextHeaders(url, headers, activeContext());
    const {WebSocket} = await load();
    if (limit.signal?.aborted === true) {
      throw limit.error(limit.signal.reason, shown, 'canceled');
    }
    const wsUrl = url.replace(/^http/, 'ws');
    const ws = new WebSocket(wsUrl, [protocol], {
      headers: Object.fromEntries(headers),
      // What a service sends is not the client's to limit unless bounded by protocol.
      maxPayload,
      perMessageDeflate: false,
    });
    const conn = new Connection(ws, options?.signal, maxQueue, maxQueueBytes);
    await new Promise<void>((resolve, reject) => {
      const abort = () => {
        reject(limit.error(limit.signal?.reason, shown, 'canceled'));
        ws.terminate();
      };
      ws.once('upgrade', res => {
        recordResponseHeaders(
          options,
          res.statusCode ?? 101,
          nodeHeaders(res.headers),
        );
      });
      ws.once('open', () => {
        limit.signal?.removeEventListener('abort', abort);
        resolve();
      });
      ws.once('unexpected-response', (_req, res) => {
        recordResponseHeaders(
          options,
          res.statusCode ?? 0,
          nodeHeaders(res.headers),
        );
        let text = '';
        res.setEncoding('utf8');
        res.on('data', (chunk: string) => (text += chunk));
        res.on('error', err =>
          reject(limit.error(err, 'reading the answer', 'unavailable')),
        );
        res.on('end', () => {
          const status = res.statusCode ?? 0;
          // One it has no Response for is no answer either.
          reject(
            status < 200 || status > 599
              ? failure('unavailable', `${shown}: answered ${status}`)
              : errorBody(
                  // A 204 takes no body, not even an empty one.
                  new Response(null, {status, statusText: res.statusMessage}),
                  text,
                ),
          );
          ws.terminate();
        });
      });
      // Bun's `ws` gives an ErrorEvent, whose message names the URL in full.
      ws.once('error', err => {
        const message = err.message.replaceAll(wsUrl, 'the URL');
        reject(limit.error(new Error(message), shown, 'unavailable'));
      });
      ws.once('close', () =>
        reject(
          limit.error(
            new Error('the connection was closed'),
            shown,
            'unavailable',
          ),
        ),
      );
      limit.signal?.addEventListener('abort', abort, {once: true});
    });
    return conn;
  } catch (err) {
    throw limit.error(err, shown, 'unavailable');
  } finally {
    limit.done();
  }
}

/** A stream's connection. */
export class Connection {
  private readonly queue: {value: unknown; bytes: number}[] = [];
  private queuedBytes = 0;
  private readonly waiting: {
    resolve: (msg: any) => void;
    reject: (err: CallError) => void;
  }[] = [];
  private paused = false;
  private closing = false;
  /** Whether the stream has ended, and the error it failed with, if it did. */
  private ended: {error?: CallError} | undefined;
  private readonly abort = () => {
    this.end(failure('canceled', 'the stream was aborted'));
    this.ws.terminate();
  };

  constructor(
    private readonly ws: WebSocket,
    private readonly signal: AbortSignal | undefined,
    private readonly maxQueue?: number,
    private readonly maxQueueBytes?: number,
  ) {
    ws.on('message', data => this.receive(data));
    ws.on('close', (code, reason) => {
      this.signal?.removeEventListener('abort', this.abort);
      this.end(closeError(code, reason.toString()));
    });
    // A protocol error or a lost connection, which close follows.
    ws.on('error', () => {});
    signal?.addEventListener('abort', this.abort, {once: true});
  }

  async send(msg: unknown): Promise<void> {
    let text: string | undefined;
    try {
      text = JSON.stringify(msg);
    } catch (err) {
      throw failure(
        'invalid_argument',
        `encoding the message: ${errorText(err)}`,
        err,
      );
    }
    if (text === undefined) {
      throw failure('invalid_argument', 'the message has no JSON form');
    }
    const data = text;
    if (this.ended !== undefined || this.closing) throw this.over();
    await new Promise<void>((resolve, reject) => {
      this.ws.send(data, err => {
        if (err) reject(this.over());
        else resolve();
      });
    });
  }

  /** The next message. */
  recv(): Promise<unknown> {
    const i = this.take();
    if (i !== undefined) return Promise.resolve(i.value);
    if (this.ended !== undefined || this.closing) {
      return Promise.reject(this.over());
    }
    return new Promise((resolve, reject) => {
      this.waiting.push({resolve, reject});
    });
  }

  async *messages(): AsyncGenerator<any, undefined, undefined> {
    try {
      for (;;) {
        let msg;
        try {
          msg = await this.recv();
        } catch (err) {
          if (this.closing || this.ended?.error === undefined) return;
          throw err;
        }
        yield msg;
      }
    } finally {
      this.close();
    }
  }

  /** The stream's response: its last message, or that there is none. */
  async response(expected: boolean): Promise<unknown> {
    try {
      const msg = await this.recv();
      // One of no response is not waited for, but its end is.
      return expected ? msg : this.response(false);
    } catch (err) {
      const failed = this.ended?.error !== undefined || this.closing;
      if (failed) throw err;
      if (!expected) return undefined;
      throw failure(
        'unavailable',
        'the stream was closed without a response',
        err,
      );
    }
  }

  /** Closes the stream, once. */
  close(): void {
    if (this.closing || this.ended !== undefined) return;
    this.closing = true;
    this.ws.close(1000);
    const timer = setTimeout(() => this.ws.terminate(), CLOSE_TIMEOUT);
    this.ws.once('close', () => clearTimeout(timer));
    this.rejectAll();
    // Read on, for the service's close.
    this.resume();
  }

  private take(): {value: unknown} | undefined {
    if (this.closing || this.queue.length === 0) return undefined;
    const item = this.queue.shift()!;
    this.queuedBytes -= item.bytes;
    if (this.queue.length === 0) this.resume();
    return {value: item.value};
  }

  private receive(data: RawData): void {
    if (this.closing || this.ended !== undefined) return;
    const bytes = rawDataByteLength(data);
    let msg: unknown;
    try {
      msg = JSON.parse(data.toString());
    } catch (err) {
      this.end(
        failure('internal', `decoding a message: ${errorText(err)}`, err),
      );
      this.ws.close(1007);
      return;
    }
    const waiter = this.waiting.shift();
    if (waiter) {
      waiter.resolve(msg);
      return;
    }
    if (
      (this.maxQueue !== undefined && this.queue.length >= this.maxQueue) ||
      (this.maxQueueBytes !== undefined &&
        this.queuedBytes + bytes > this.maxQueueBytes)
    ) {
      this.queue.length = 0;
      this.queuedBytes = 0;
      this.end(
        failure(
          'resource_exhausted',
          'the subscription receive buffer exceeded its limit',
        ),
      );
      this.ws.close(1008, 'message queue overflow');
      return;
    }
    this.queue.push({value: msg, bytes});
    this.queuedBytes += bytes;
    // Bun's `ws` cannot pause.
    if (
      this.queue.length >= HIGH_WATER &&
      typeof this.ws.pause === 'function'
    ) {
      this.paused = true;
      this.ws.pause();
    }
  }

  private resume(): void {
    if (!this.paused) return;
    this.paused = false;
    this.ws.resume();
  }

  private end(error: CallError | undefined): void {
    this.ended ??= {error};
    this.rejectAll();
  }

  private rejectAll(): void {
    for (const w of this.waiting.splice(0)) w.reject(this.over());
  }

  /** The error of using a stream that is over. */
  private over(): CallError {
    if (this.closing) return failure('canceled', 'the stream was closed');
    return (
      this.ended?.error ??
      failure('canceled', 'the stream was closed by the service')
    );
  }
}

function rawDataByteLength(data: RawData): number {
  if (Array.isArray(data)) {
    let total = 0;
    for (const buf of data) total += buf.byteLength;
    return total;
  }
  return data.byteLength;
}

/** The error a stream closed with `code` and `reason` failed with, if it
 * did: the endpoint's, which the reason says as `<code>: <message>`. */
function closeError(code: number, reason: string): CallError | undefined {
  if (code === 1000 || code === 1005) return undefined;
  if (code === 1008 || code === 1011) {
    const m = /^([a-z_]+): (.*)$/s.exec(reason);
    if (m && isErrCode(m[1])) return new CallError(m[1], m[2]!);
  }
  // The service shutting down is no end of its messages.
  if (code === 1006) {
    return failure('unavailable', "the stream's connection was lost");
  }
  return failure(
    'unavailable',
    `the service closed the stream${reason === '' ? ` (${code})` : `: ${reason}`}`,
  );
}

/** Converts Node's IncomingHttpHeaders into a Web Headers object. */
function nodeHeaders(
  raw: Record<string, string | string[] | undefined>,
): Headers {
  const out = new Headers();
  for (const [k, v] of Object.entries(raw)) {
    if (v === undefined) continue;
    if (Array.isArray(v)) {
      for (const item of v) out.append(k, item);
    } else {
      out.append(k, v);
    }
  }
  return out;
}

/** `conn` as the client of an `api.streamInOut` endpoint. */
export function inOut<Req, Res>(conn: Connection): StreamInOut<Req, Res> {
  return {
    send: msg => conn.send(msg),
    recv: () => conn.recv() as Promise<Res>,
    close: async () => conn.close(),
    [Symbol.asyncIterator]: () => conn.messages(),
  };
}

/** `conn` as the client of an `api.streamOut` endpoint. */
export function receiver<Msg>(conn: Connection): StreamIn<Msg> {
  return {
    recv: () => conn.recv() as Promise<Msg>,
    close: async () => conn.close(),
    [Symbol.asyncIterator]: () => conn.messages(),
  };
}

/** `conn` as the client of an `api.streamIn` endpoint, with a response if
 * `expected`. */
export function sender<Req, Res>(
  conn: Connection,
  expected: boolean,
): StreamOut<Req, Res> {
  let response: Promise<unknown> | undefined;
  return {
    send: msg => conn.send(msg),
    response: () =>
      (response ??= conn
        .response(expected)
        .finally(() => conn.close())) as Promise<Res>,
    close: async () => conn.close(),
  };
}

interface GraphQLWSMessage {
  type?: unknown;
  id?: unknown;
  payload?: unknown;
}

/**
 * Connects a `graphql-transport-ws` subscription at `url`, performs the
 * `connection_init` / `connection_ack` handshake, sends `subscribe`, and
 * returns a {@link StreamIn} yielding each `next` message's `data`.
 */
export async function graphqlSubscribe<T>(
  client: ClientOptions,
  options: CallOptions | undefined,
  url: string,
  shown: string,
  document: string,
  variables: Record<string, unknown>,
  makeGraphQLError: (errors: unknown, status: number) => CallError,
): Promise<StreamIn<T>> {
  const conn = await connect(
    client,
    options,
    url,
    shown,
    [],
    GRAPHQL_WS_PROTOCOL,
    GRAPHQL_WS_MAX_PAYLOAD,
    GRAPHQL_WS_MAX_QUEUE,
    GRAPHQL_WS_MAX_QUEUE_BYTES,
  );
  const id = '1';
  const limit = deadline(client, options);
  try {
    const handshake = async () => {
      await conn.send({type: 'connection_init'});
      for (;;) {
        const raw = (await conn.recv()) as GraphQLWSMessage;
        if (raw.type === 'connection_ack') break;
        if (raw.type === 'ping') {
          await conn.send({type: 'pong'});
        }
      }
      await conn.send({
        type: 'subscribe',
        id,
        payload: {query: document, variables},
      });
    };
    const sig = limit.signal;
    if (sig !== undefined) {
      if (sig.aborted) {
        throw limit.error(sig.reason, shown, 'canceled');
      }
      await new Promise<void>((resolve, reject) => {
        const onAbort = () => {
          conn.close();
          reject(limit.error(sig.reason, shown, 'canceled'));
        };
        sig.addEventListener('abort', onAbort, {once: true});
        handshake().then(
          () => {
            sig.removeEventListener('abort', onAbort);
            resolve();
          },
          err => {
            sig.removeEventListener('abort', onAbort);
            reject(err);
          },
        );
      });
    } else {
      await handshake();
    }
  } catch (err) {
    conn.close();
    throw limit.error(err, shown, 'unavailable');
  } finally {
    limit.done();
  }

  let completed = false;
  let closedByClient = false;
  let terminalError: CallError | undefined;

  const close = async (): Promise<void> => {
    if (closedByClient) return;
    closedByClient = true;
    if (!completed && terminalError === undefined) {
      try {
        await conn.send({type: 'complete', id});
      } catch {
        // Socket may already be closed; proceed to close it.
      }
    }
    conn.close();
  };

  const recv = async (): Promise<T> => {
    if (terminalError !== undefined) throw terminalError;
    if (completed) {
      throw failure('canceled', 'the subscription has completed');
    }
    if (closedByClient) {
      throw failure('canceled', 'the subscription was closed');
    }
    for (;;) {
      let raw: GraphQLWSMessage;
      try {
        raw = (await conn.recv()) as GraphQLWSMessage;
      } catch (err) {
        if (completed || closedByClient) {
          throw err;
        }
        const callErr =
          err instanceof CallError
            ? err
            : failure('unavailable', errorText(err), err);
        terminalError = callErr;
        throw callErr;
      }
      switch (raw.type) {
        case 'next': {
          if (raw.id !== id) continue;
          const payload =
            typeof raw.payload === 'object' && raw.payload !== null
              ? (raw.payload as {data?: unknown; errors?: unknown})
              : undefined;
          const errors = payload?.errors;
          if (
            errors !== undefined &&
            errors !== null &&
            !(Array.isArray(errors) && errors.length === 0)
          ) {
            terminalError = makeGraphQLError(errors, 0);
            conn.close();
            throw terminalError;
          }
          if (payload?.data === undefined || payload.data === null) {
            terminalError = failure(
              'unknown',
              'graphql: subscription next message has neither data nor errors',
            );
            conn.close();
            throw terminalError;
          }
          return payload.data as T;
        }
        case 'error': {
          if (raw.id !== id) continue;
          terminalError = makeGraphQLError(raw.payload, 0);
          conn.close();
          throw terminalError;
        }
        case 'complete': {
          if (raw.id !== id) continue;
          completed = true;
          conn.close();
          throw failure('canceled', 'the subscription has completed');
        }
        case 'ping': {
          await conn.send({type: 'pong'});
          break;
        }
        default:
          break;
      }
    }
  };

  async function* messages(): AsyncGenerator<T, undefined, undefined> {
    try {
      for (;;) {
        let item: T;
        try {
          item = await recv();
        } catch (err) {
          if (completed || closedByClient) return;
          throw err;
        }
        yield item;
      }
    } finally {
      await close();
    }
  }

  return {
    recv,
    close,
    [Symbol.asyncIterator]: messages,
  };
}
