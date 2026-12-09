import type {IncomingMessage, ServerResponse} from 'node:http';
import type {
  StreamDirection,
  StreamIn,
  StreamInHandlerFn,
  StreamInOut,
  StreamInOutHandlerFn,
  StreamOut,
  StreamOutHandlerFn,
} from './stream';

/** HTTP methods supported by an endpoint. */
export type Method =
  | 'GET'
  | 'POST'
  | 'PUT'
  | 'DELETE'
  | 'PATCH'
  | 'HEAD'
  | 'OPTIONS'
  | 'TRACE'
  | 'CONNECT';

/**
 * Endpoint configuration options. Because Encore parses these statically from
 * source code, values must be written as literals.
 */
export interface APIOptions {
  /**
   * HTTP method(s) accepted by the endpoint: a single method, an array of
   * methods, or `"*"` for all methods. Defaults to `POST` for endpoints with a
   * request payload, `["GET", "POST"]` for endpoints without one, and `"*"`
   * for raw endpoints.
   */
  method?: Method | Method[] | '*';

  /**
   * URL path for the endpoint using `/`-separated literal segments and
   * parameters (`:id` or `{id}`). Defaults to `/<service>.<endpoint>`.
   */
  path?: string;

  /**
   * Must not be set to `true` (`ENC0028`), because apps have no default
   * gateway. To expose an endpoint externally, add a route under `api.expose`
   * in the service's `encore.service.json` (for example,
   * `{ "gateway": "api", "path": "/users/{id}" }`). Endpoints are internal by
   * default.
   */
  expose?: boolean;

  /** Key/value tags for policy evaluation and targeting middleware (ADR 0023). */
  tags?: Record<string, string>;

  /** When `true`, omits request and response payloads from traces. */
  sensitive?: boolean;

  /**
   * Maximum request body size in bytes (defaults to 2 MiB; set `null` for no
   * limit). Oversized requests return `413` (`invalid_argument`). For raw
   * endpoints, bytes are counted as they arrive and reading past the limit
   * fails.
   */
  bodyLimit?: number | null;
}

/**
 * Stream endpoint configuration options. A client connects to a stream with a
 * WebSocket handshake, a GET request without a body, so a stream takes neither
 * `method` nor `bodyLimit`.
 */
export type StreamOptions = Omit<APIOptions, 'method' | 'bodyLimit'>;

/**
 * Handler function for a raw endpoint, working directly with Node's
 * `IncomingMessage` and `ServerResponse`.
 */
export type RawHandler = (
  req: IncomingMessage,
  resp: ServerResponse,
) => void | Promise<void>;

/** Callable signature of a typed endpoint (always returns a Promise). */
export type HandlerFn<Params, Response> = Params extends void
  ? () => Promise<Response>
  : (params: Params) => Promise<Response>;

/** Metadata attached to an endpoint created by `api()`, `api.raw()`, or one of
 * the `api.stream…()` functions. */
export interface EndpointInfo {
  readonly kind: 'typed' | 'raw' | 'stream';
  /** Which way a stream's messages travel. */
  readonly direction?: StreamDirection;
  readonly options: Readonly<APIOptions>;
  readonly handler: (...args: any[]) => unknown;
}

/**
 * Symbol property storing an endpoint's {@link EndpointInfo}. Uses
 * `Symbol.for` so multiple copies of this package share the same key.
 */
export const ENDPOINT: unique symbol = Symbol.for(
  'encore.dev/api.endpoint',
) as any;

/**
 * Returns the {@link EndpointInfo} for a value created by `api()`, `api.raw()`,
 * or one of the `api.stream…()` functions, or `undefined` otherwise.
 */
export function endpointInfo(value: unknown): EndpointInfo | undefined {
  if (typeof value !== 'function') return undefined;
  return (value as any)[ENDPOINT] as EndpointInfo | undefined;
}

function check(what: string, options: unknown, handler: unknown): void {
  if (options === null || typeof options !== 'object') {
    throw new TypeError(`${what}: the options must be an object`);
  }
  if (typeof handler !== 'function') {
    throw new TypeError(`${what}: the handler must be a function`);
  }
}

function mark<F extends (...args: any[]) => unknown>(
  fn: F,
  info: EndpointInfo,
): F {
  Object.defineProperty(fn, ENDPOINT, {value: info});
  return fn;
}

/**
 * Declares a typed API endpoint. Export the returned function from a module in
 * your service; the export name becomes the endpoint name.
 *
 * ```ts
 * export const get = api(
 *   { method: "GET", path: "/users/:id" },
 *   async (p: { id: number }): Promise<User> => { … },
 * );
 * ```
 *
 * The returned function can be called directly in tests. At runtime, Encore
 * decodes and validates incoming requests before invoking the handler.
 */
export function api<
  Params extends object | void = void,
  Response extends object | void = void,
>(
  options: APIOptions,
  fn: (params: Params) => Promise<Response>,
): HandlerFn<Params, Response>;
export function api<
  Params extends object | void = void,
  Response extends object | void = void,
>(
  options: APIOptions,
  fn: (params: Params) => Response,
): HandlerFn<Params, Response>;
export function api(
  options: APIOptions,
  fn: (...args: any[]) => unknown,
): (...args: any[]) => Promise<unknown> {
  check('api', options, fn);
  const call = async (...args: any[]) => fn(...args);
  return mark(call, {
    kind: 'typed',
    options: Object.freeze({...options}),
    handler: fn,
  });
}

/**
 * Declares a raw HTTP endpoint that handles Node's `IncomingMessage` and
 * `ServerResponse` directly.
 *
 * ```ts
 * export const hook = api.raw(
 *   { method: "POST", path: "/hook" },
 *   async (req, resp) => { resp.end("ok"); },
 * );
 * ```
 */
api.raw = function raw(options: APIOptions, fn: RawHandler): RawHandler {
  check('api.raw', options, fn);
  const call = async (req: IncomingMessage, resp: ServerResponse) =>
    fn(req, resp);
  return mark(call, {
    kind: 'raw',
    options: Object.freeze({...options}),
    handler: fn,
  });
};

function stream(
  what: string,
  direction: StreamDirection,
  options: StreamOptions,
  fn: (...args: any[]) => unknown,
): any {
  check(what, options, fn);
  const call = async (...args: any[]) => fn(...args);
  return mark(call, {
    kind: 'stream',
    direction,
    options: Object.freeze({...options}),
    handler: fn,
  });
}

function streamInOut<HandshakeData, Request, Response>(
  options: StreamOptions,
  fn: (
    data: HandshakeData,
    stream: StreamInOut<Request, Response>,
  ) => Promise<void>,
): StreamInOutHandlerFn<HandshakeData, Request, Response>;
function streamInOut<Request, Response>(
  options: StreamOptions,
  fn: (stream: StreamInOut<Request, Response>) => Promise<void>,
): StreamInOutHandlerFn<void, Request, Response>;
function streamInOut(
  options: StreamOptions,
  fn: (...args: any[]) => Promise<void>,
): unknown {
  return stream('api.streamInOut', 'inout', options, fn);
}

function streamIn<Request>(
  options: StreamOptions,
  fn: (stream: StreamIn<Request>) => Promise<void>,
): StreamInHandlerFn<void, Request, void>;
function streamIn<Request, Response>(
  options: StreamOptions,
  fn: (stream: StreamIn<Request>) => Promise<Response>,
): StreamInHandlerFn<void, Request, Response>;
function streamIn<HandshakeData, Request>(
  options: StreamOptions,
  fn: (data: HandshakeData, stream: StreamIn<Request>) => Promise<void>,
): StreamInHandlerFn<HandshakeData, Request, void>;
function streamIn<HandshakeData, Request, Response>(
  options: StreamOptions,
  fn: (data: HandshakeData, stream: StreamIn<Request>) => Promise<Response>,
): StreamInHandlerFn<HandshakeData, Request, Response>;
function streamIn(
  options: StreamOptions,
  fn: (...args: any[]) => Promise<unknown>,
): unknown {
  return stream('api.streamIn', 'in', options, fn);
}

function streamOut<HandshakeData, Response>(
  options: StreamOptions,
  fn: (data: HandshakeData, stream: StreamOut<Response>) => Promise<void>,
): StreamOutHandlerFn<HandshakeData, Response>;
function streamOut<Response>(
  options: StreamOptions,
  fn: (stream: StreamOut<Response>) => Promise<void>,
): StreamOutHandlerFn<void, Response>;
function streamOut(
  options: StreamOptions,
  fn: (...args: any[]) => Promise<void>,
): unknown {
  return stream('api.streamOut', 'out', options, fn);
}

/**
 * Declares an endpoint that streams messages both from and to its client, over
 * a WebSocket. The stream is closed when the handler returns, and the
 * handshake type may be left out.
 *
 * ```ts
 * export const chat = api.streamInOut<Handshake, ClientMessage, ServerMessage>(
 *   { path: "/chat/:room" },
 *   async (handshake, stream) => {
 *     for await (const msg of stream) {
 *       await stream.send({ from: handshake.name, text: msg.text });
 *     }
 *   },
 * );
 * ```
 */
api.streamInOut = streamInOut;

/**
 * Declares an endpoint that streams messages from its client, over a
 * WebSocket. What the handler returns, if anything, is sent as the stream's
 * last message. The handshake and response types may be left out.
 *
 * ```ts
 * export const upload = api.streamIn<Handshake, Chunk, Response>(
 *   { path: "/upload" },
 *   async (handshake, stream) => {
 *     for await (const chunk of stream) {
 *       if (chunk.done) break;
 *     }
 *     return { success: true };
 *   },
 * );
 * ```
 */
api.streamIn = streamIn;

/**
 * Declares an endpoint that streams messages to its client, over a WebSocket.
 * The stream is closed when the handler returns, and the handshake type may be
 * left out.
 *
 * ```ts
 * export const logs = api.streamOut<Handshake, LogLine>(
 *   { path: "/logs" },
 *   async (handshake, stream) => {
 *     for await (const line of tail(handshake.rows)) {
 *       await stream.send(line);
 *     }
 *   },
 * );
 * ```
 */
api.streamOut = streamOut;
