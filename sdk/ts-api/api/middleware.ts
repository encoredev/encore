import type {IncomingMessage, ServerResponse} from 'node:http';
import type {APICallMeta} from './req_meta';
import type {StreamIn, StreamInOut, StreamOut} from './stream';

/** Configures which endpoints a middleware applies to. All specified conditions must match. */
export interface MiddlewareOptions {
  target?: {
    /** Match only exposed endpoints (`true`) or only internal endpoints (`false`). */
    expose?: boolean;
    /** Match only raw endpoints (`true`) or only the others (`false`). */
    isRaw?: boolean;
    /** Match only stream endpoints (`true`) or only the others (`false`). */
    isStream?: boolean;
    /**
     * Match endpoints whose effective tags satisfy every entry: a string matches
     * `ep.tags[key] === value`; `true` matches any endpoint where `key` is set.
     * Empty or omitted matches all endpoints.
     */
    tags?: Record<string, string | true>;
  };
}

/** A stream endpoint's stream, of whichever direction. */
export type MiddlewareStream =
  StreamIn<any> | StreamOut<any> | StreamInOut<any, any>;

/** Request object passed to middleware functions. */
export class MiddlewareRequest {
  private readonly meta: APICallMeta;
  private readonly rawReq?: IncomingMessage;
  private readonly rawResp?: ServerResponse;
  private readonly streamed?: MiddlewareStream;

  /** @internal Constructed by Encore. */
  constructor(
    meta: APICallMeta,
    rawReq?: IncomingMessage,
    rawResp?: ServerResponse,
    streamed?: MiddlewareStream,
  ) {
    this.meta = meta;
    this.rawReq = rawReq;
    this.rawResp = rawResp;
    this.streamed = streamed;
  }

  /**
   * Metadata for the API call, including endpoint info, method, path, headers,
   * and (for typed endpoints) the decoded payload.
   */
  get requestMeta(): APICallMeta {
    return this.meta;
  }

  /**
   * The stream for stream endpoints; `undefined` for the others. The client's
   * connection is accepted when the handler is called, or the stream is first
   * used: an `APIError` thrown before then is answered as any request's is, and
   * one thrown after closes the stream.
   */
  get stream(): MiddlewareStream | undefined {
    return this.streamed;
  }

  /** Node's `IncomingMessage` for raw endpoints; `undefined` for typed endpoints. */
  get rawRequest(): IncomingMessage | undefined {
    return this.rawReq;
  }

  /** Node's `ServerResponse` for raw endpoints; `undefined` for typed endpoints. */
  get rawResponse(): ServerResponse | undefined {
    return this.rawResp;
  }

  /**
   * Mutable map for passing data to downstream middleware and handlers
   * (accessible via `currentRequest()?.middlewareData`).
   */
  get data(): Record<string, any> {
    return (this.meta.middlewareData ??= {});
  }
}

/** Mutable response headers set by middleware. */
export class ResponseHeader {
  headers: Record<string, string | string[]> = {};

  /** Sets header `key`, replacing any previously set value (case-insensitive). */
  set(key: string, value: string | string[]): void {
    this.delete(key);
    this.headers[key] = value;
  }

  /** Appends a value to header `key` without overwriting existing values. */
  add(key: string, value: string | string[]): void {
    const existing = this.find(key);
    const prev = existing === undefined ? undefined : this.headers[existing];
    if (prev === undefined) {
      this.headers[key] = value;
    } else {
      this.headers[existing!] = [prev, value].flat();
    }
  }

  /** Removes header `key` (case-insensitive). */
  delete(key: string): void {
    const existing = this.find(key);
    if (existing !== undefined) delete this.headers[existing];
  }

  /** Finds the stored key name for a header, ignoring case. */
  private find(key: string): string | undefined {
    const lower = key.toLowerCase();
    return Object.keys(this.headers).find(k => k.toLowerCase() === lower);
  }
}

/** Response returned by `next()` or constructed directly by middleware. */
export class HandlerResponse {
  /** The handler's return value, or `undefined` for raw endpoints. */
  payload: any;

  private headerSet?: ResponseHeader;
  private statusCode?: number;

  constructor(payload: any) {
    this.payload = payload;
  }

  /**
   * Additional HTTP headers to send with the response. For raw endpoints,
   * these are applied only if headers have not already been sent on
   * `rawResponse`, and for stream endpoints only if the stream was never
   * accepted.
   */
  get header(): ResponseHeader {
    return (this.headerSet ??= new ResponseHeader());
  }

  /** HTTP status code for a typed endpoint's response (defaults to `200`). */
  get status(): number | undefined {
    return this.statusCode;
  }
  set status(s: number | undefined) {
    this.statusCode = s;
  }

  /** @internal Returns headers set by middleware, if any. */
  __internalHeaders(): Record<string, string | string[]> | undefined {
    return this.headerSet?.headers;
  }
}

/** Invokes the next middleware in the chain, or the endpoint handler. */
export type Next = (req: MiddlewareRequest) => Promise<HandlerResponse>;

/** Middleware function that wraps an endpoint handler. */
export type MiddlewareFn = (
  req: MiddlewareRequest,
  next: Next,
) => Promise<HandlerResponse>;

/** A middleware function with its attached options. */
export interface Middleware extends MiddlewareFn {
  readonly options?: Readonly<MiddlewareOptions>;
}

/**
 * Creates a middleware for use in a service's `middlewares` list. Middleware
 * executes in order (the first listed is outermost) for endpoints matching
 * `options.target`:
 *
 * ```ts
 * const served = middleware({ target: { isRaw: false } }, async (req, next) => {
 *   const resp = await next(req);
 *   resp.header.set("X-Served-By", "users");
 *   return resp;
 * });
 * ```
 *
 * A middleware can short-circuit without calling `next` by returning a
 * `new HandlerResponse(payload)` or throwing an `APIError`.
 */
export function middleware(fn: MiddlewareFn): Middleware;
export function middleware(
  options: MiddlewareOptions,
  fn: MiddlewareFn,
): Middleware;
export function middleware(
  a: MiddlewareFn | MiddlewareOptions,
  b?: MiddlewareFn,
): Middleware {
  if (b === undefined) {
    if (typeof a !== 'function') {
      throw new TypeError('middleware: the middleware must be a function');
    }
    return a as Middleware;
  }
  if (typeof b !== 'function') {
    throw new TypeError('middleware: the middleware must be a function');
  }
  const mw = ((req: MiddlewareRequest, next: Next) => b(req, next)) as {
    -readonly [K in keyof Middleware]: Middleware[K];
  } & MiddlewareFn;
  mw.options = Object.freeze({...(a as MiddlewareOptions)});
  return mw as Middleware;
}

/** Reports whether `mw` applies to the given endpoint. */
export function targets(
  mw: Middleware,
  ep: {
    expose: boolean;
    raw: boolean;
    stream?: boolean;
    tags: Record<string, string>;
  },
): boolean {
  const t = mw.options?.target;
  if (!t) return true;
  if (t.expose !== undefined && t.expose !== ep.expose) return false;
  if (t.isRaw !== undefined && t.isRaw !== ep.raw) return false;
  if (t.isStream !== undefined && t.isStream !== !!ep.stream) return false;
  if (t.tags) {
    for (const [key, expected] of Object.entries(t.tags)) {
      if (!Object.prototype.hasOwnProperty.call(ep.tags, key)) {
        return false;
      }
      if (expected !== true && ep.tags[key] !== expected) {
        return false;
      }
    }
  }
  return true;
}
