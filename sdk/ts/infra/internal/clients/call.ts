/**
 * The errors and options of the service clients Encore generates, which
 * `@encore.dev/sdk/clients` exports, and what the clients' calls share to
 * make and limit one.
 *
 * @module
 */

import {contextualFetch} from '../fetch';

/** The code of a failed call: what went wrong, as Encore's errors say. */
export type ErrCode =
  | 'canceled'
  | 'unknown'
  | 'invalid_argument'
  | 'deadline_exceeded'
  | 'not_found'
  | 'already_exists'
  | 'permission_denied'
  | 'resource_exhausted'
  | 'failed_precondition'
  | 'aborted'
  | 'out_of_range'
  | 'unimplemented'
  | 'internal'
  | 'unavailable'
  | 'data_loss'
  | 'unauthenticated';

/** Each code, with the HTTP status Encore answers it with. */
const STATUS: Record<ErrCode, number> = {
  canceled: 499,
  unknown: 500,
  invalid_argument: 400,
  deadline_exceeded: 504,
  not_found: 404,
  already_exists: 409,
  permission_denied: 403,
  resource_exhausted: 429,
  failed_precondition: 400,
  aborted: 409,
  out_of_range: 400,
  unimplemented: 501,
  internal: 500,
  unavailable: 503,
  data_loss: 500,
  unauthenticated: 401,
};

/** The HTTP status Encore answers `code` with: 404 for `not_found`. */
export function httpStatus(code: ErrCode): number {
  return STATUS[code];
}

/** Whether `code` is one of the codes. */
export function isErrCode(code: unknown): code is ErrCode {
  return typeof code === 'string' && Object.hasOwn(STATUS, code);
}

/** One error of a GraphQL answer, as the service sent it. */
export interface GraphQLError {
  message: string;
  path?: (string | number)[];
  locations?: {line: number; column: number}[];
  extensions?: Record<string, unknown>;
}

/**
 * A detail of a gRPC error answer's status: a protobuf-es message, of the
 * type its `$typeName` names, which `isMessage` of the generated schema
 * tells: `if (isMessage(d, ReasonSchema)) use(d.why)`. One of a type the
 * client's generated files lack is the `google.protobuf.Any` it came in,
 * with its `typeUrl` and `value`.
 */
export interface GrpcDetail {
  readonly $typeName: string;
}

/**
 * A call to another service that failed: an error answer, or none at all.
 *
 * `err instanceof CallError` knows one from any copy of this package, as a
 * monorepo with two versions of it installed has, not only from its own.
 */
export class CallError extends Error {
  /**
   * The failure's code: the one the service answered with, in Encore's
   * error body or as its gRPC status; `unavailable` when no answer came;
   * `deadline_exceeded` when the call took longer than its timeout;
   * `canceled` when its signal aborted it; else the one the answer's HTTP
   * status means, as `not_found` for 404.
   */
  readonly code: ErrCode;
  /**
   * The HTTP status of the service's answer: the answer's own, when it was
   * an error status, else (a gRPC or GraphQL error) the one Encore answers
   * {@link code} with. 0 when the call got no answer, or failed before it
   * was sent.
   */
  readonly status: number;
  /**
   * A GraphQL answer's errors, as it sent them. Empty for any other
   * failure. Its code is the first error's `extensions.code` when that is
   * one of Encore's codes, and `unknown` otherwise.
   */
  readonly graphqlErrors: GraphQLError[];
  /**
   * A gRPC error answer's status details, as it sent them, decoded. Empty
   * for any other failure.
   */
  readonly grpcDetails: GrpcDetail[];

  /**
   * The service's answer with `code` and `message`, and the HTTP status
   * Encore answers `code` with unless `options` says another: as a mock of
   * a call throws one.
   */
  constructor(
    code: ErrCode,
    message: string,
    options?: {
      status?: number;
      graphqlErrors?: GraphQLError[];
      grpcDetails?: GrpcDetail[];
      cause?: unknown;
    },
  ) {
    super(
      message,
      options?.cause === undefined ? undefined : {cause: options.cause},
    );
    this.code = code;
    this.status = options?.status ?? httpStatus(code);
    this.graphqlErrors = options?.graphqlErrors ?? [];
    this.grpcDetails = options?.grpcDetails ?? [];
    // Not enumerable, as an Error's own name.
    Object.defineProperty(this, 'name', {
      value: 'CallError',
      enumerable: false,
      configurable: true,
    });
  }

  /**
   * Whether `value` is a CallError: one of this copy of the package, or of
   * another, known by its name and code.
   */
  static [Symbol.hasInstance](value: unknown): value is CallError {
    if (Function.prototype[Symbol.hasInstance].call(this, value)) return true;
    return (
      this === CallError &&
      value instanceof Error &&
      value.name === 'CallError' &&
      isErrCode((value as {code?: unknown}).code)
    );
  }
}

/**
 * The error of a call that failed before or without an answer: with `code`
 * and `message`, what the client saw, and no status.
 */
export function failure(
  code: ErrCode,
  message: string,
  cause?: unknown,
): CallError {
  return new CallError(code, message, {status: 0, cause});
}

/**
 * The headers of a call made with `client` and `options`, the call's over
 * its client's, and `more` over both. Throws an `invalid_argument`
 * {@link CallError} for one no request can carry.
 */
export function callHeaders(
  client: ClientOptions,
  options: CallOptions | undefined,
  more: Iterable<[string, string]> = [],
): Headers {
  const headers = new Headers();
  try {
    for (const [name, value] of Object.entries(client.headers ?? {})) {
      headers.set(name, value);
    }
    for (const [name, value] of Object.entries(options?.headers ?? {})) {
      headers.set(name, value);
    }
    for (const [name, value] of more) headers.set(name, value);
  } catch (err) {
    throw failure('invalid_argument', `invalid header: ${errorText(err)}`, err);
  }
  return headers;
}

/**
 * Response metadata captured from a service call when passed via
 * {@link CallOptions.responseInfo}.
 *
 * For unary HTTP, GraphQL, and gRPC calls, `status` and `headers` are populated
 * before the call resolves or rejects (including on error responses); `trailers`
 * is populated for gRPC calls and remains empty for HTTP and GraphQL calls.
 * For streaming calls, `status` and `headers` are populated once response
 * headers arrive, and `trailers` is populated once a gRPC stream ends.
 * `status` is `0` when no response was received.
 *
 * A `ResponseInfo` instance is mutated in place for a single call and must not
 * be shared concurrently across in-flight calls; allocate a fresh instance per
 * concurrent call.
 */
export class ResponseInfo {
  /** HTTP status code of the response, or `0` if no response was received. */
  status = 0;
  /** Response headers (initial metadata for gRPC calls, or error metadata on a non-wire proxy error). */
  headers: Headers = new Headers();
  /** Response trailers (trailing metadata for gRPC calls; empty for HTTP and GraphQL calls). */
  trailers: Headers = new Headers();
}

/** Resets `options.responseInfo` at the start of a call. */
export function resetResponseInfo(options: CallOptions | undefined): void {
  const info = options?.responseInfo;
  if (info === undefined) return;
  info.status = 0;
  info.headers = new Headers();
  info.trailers = new Headers();
}

/** Records HTTP status and response headers onto `options.responseInfo`. */
export function recordResponseHeaders(
  options: CallOptions | undefined,
  status: number,
  headers: Headers,
): void {
  const info = options?.responseInfo;
  if (info === undefined) return;
  info.status = status;
  info.headers = cloneHeaders(headers);
}

/** Records response trailers onto `options.responseInfo`. */
export function recordResponseTrailers(
  options: CallOptions | undefined,
  trailers: Headers,
): void {
  const info = options?.responseInfo;
  if (info === undefined) return;
  info.trailers = cloneHeaders(trailers);
}

/** Clones `src`, preserving multiple `Set-Cookie` headers when supported. */
function cloneHeaders(src: Headers): Headers {
  const out = new Headers();
  for (const [k, v] of src) {
    if (k.toLowerCase() === 'set-cookie') continue;
    out.append(k, v);
  }
  const cookies =
    typeof src.getSetCookie === 'function' ? src.getSetCookie() : [];
  if (cookies.length > 0) {
    for (const c of cookies) out.append('set-cookie', c);
  } else {
    const raw = src.get('set-cookie');
    if (raw !== null) out.append('set-cookie', raw);
  }
  return out;
}

/** The settings of one call, which go over its client's. */
export interface CallOptions {
  /** A limit on the call, in milliseconds, in place of its client's: `null`
   * lifts the client's, leaving the call no limit but its signal. */
  timeout?: number | null;
  /** Headers sent with the call, over its client's. */
  headers?: Record<string, string>;
  /** Aborts the call: it then fails with `canceled`. */
  signal?: AbortSignal;
  /** Captures the response's HTTP status code, headers, and trailers. */
  responseInfo?: ResponseInfo;
}

/** The settings of a client, for every call made with it. */
export interface ClientOptions {
  /**
   * In place of the base URL Encore gives the service, as a mock server's.
   * A client with one never looks the service up. Its calls carry the
   * Request Context only to the origin the app's services are reached at,
   * where Encore serves nothing else: a mock server's carry none.
   */
  baseUrl?: string;
  /** A limit on each call, in milliseconds, unless the call sets its own. */
  timeout?: number;
  /** Sent with every call, under the call's own. */
  headers?: Record<string, string>;
  /**
   * Sends the calls in place of the global `fetch`, as an instrumented or
   * retrying one: it is wrapped as `@encore.dev/sdk/clients`' `wrapFetch`
   * wraps it, so the calls still carry their context. A gRPC client's calls
   * are not sent with it, nor with any fetch: they speak HTTP/2 of their
   * own, which fetch cannot. Point `baseUrl` at a mock gRPC server instead.
   */
  fetch?: typeof globalThis.fetch;
}

/**
 * What `call` resolves to, or `undefined` when it fails with a
 * {@link CallError} whose code is `not_found`: for a call for something that
 * may not be there. Any other failure is thrown as it is.
 *
 * ```ts
 * const product = await unlessNotFound(catalog.openapi.getProduct("xyz"));
 * ```
 */
export async function unlessNotFound<T>(
  call: Promise<T>,
): Promise<T | undefined> {
  try {
    return await call;
  } catch (err) {
    if (err instanceof CallError && err.code === 'not_found') return undefined;
    throw err;
  }
}

/** Each `fetch` of a client's, wrapped. */
const defaultFetch = contextualFetch();
const wrapped = new WeakMap<
  typeof globalThis.fetch,
  ReturnType<typeof contextualFetch>
>();

/** The `fetch` `client`'s calls are sent with: its own, or the global
 * one, wrapped to carry the context. */
export function fetchFor(
  client: ClientOptions,
): ReturnType<typeof contextualFetch> {
  if (client.fetch === undefined) return defaultFetch;
  let fetch = wrapped.get(client.fetch);
  if (fetch === undefined) {
    fetch = contextualFetch(client.fetch);
    wrapped.set(client.fetch, fetch);
  }
  return fetch;
}

/**
 * The limits of one call: its timeout and its signal, and the error a call
 * they ended failed with.
 */
export interface Deadline {
  /** Aborts the call: undefined when nothing limits it. */
  readonly signal: AbortSignal | undefined;
  /** The call's timeout, in milliseconds, if it has one. */
  readonly timeout: number | undefined;
  /** Whether the timeout has run out: its timer may not have fired yet,
   * when what ended the call came first, as a service ending it at the
   * same deadline does. */
  expired(): boolean;
  /** The error `err`, which the call failed with doing `what`, is: the
   * timeout's or the signal's when either ended it, else `code`'s. */
  error(err: unknown, what: string, code: ErrCode): CallError;
  /** Ends the timeout. */
  done(): void;
}

/** The limits of a call made with `client` and `options`. */
export function deadline(
  client: ClientOptions,
  options: CallOptions | undefined,
): Deadline {
  const timeout =
    options?.timeout === null
      ? undefined
      : (options?.timeout ?? client.timeout);
  const user = options?.signal;
  const start = performance.now();
  const timer = timeout === undefined ? undefined : new AbortController();
  const expired = () =>
    timer?.signal.aborted === true ||
    (timeout !== undefined && performance.now() - start >= timeout);
  const handle =
    timer === undefined || timeout === undefined
      ? undefined
      : setTimeout(
          () => timer.abort(failure('deadline_exceeded', timedOut(timeout))),
          timeout,
        );
  let signal = user;
  if (timer !== undefined) {
    signal = user === undefined ? timer.signal : anySignal(user, timer.signal);
  }
  return {
    signal,
    timeout,
    expired,
    error(err, what, code) {
      if (err instanceof CallError) return err;
      if (expired() && timeout !== undefined) {
        return failure('deadline_exceeded', timedOut(timeout), err);
      }
      if (user?.aborted === true) {
        return failure('canceled', `${what}: the call was aborted`, err);
      }
      return failure(code, `${what}: ${errorText(err)}`, err);
    },
    done() {
      if (handle !== undefined) clearTimeout(handle);
    },
  };
}

function timedOut(timeout: number): string {
  return `the call took longer than its timeout of ${timeout}ms`;
}

/** A signal aborted when either `a` or `b` is, with its reason. */
export function anySignal(a: AbortSignal, b: AbortSignal): AbortSignal {
  if (typeof AbortSignal.any === 'function') return AbortSignal.any([a, b]);
  const both = new AbortController();
  for (const s of [a, b]) {
    if (s.aborted) {
      both.abort(s.reason);
      return both.signal;
    }
    s.addEventListener('abort', () => both.abort(s.reason), {once: true});
  }
  return both.signal;
}

export function errorText(err: unknown): string {
  if (err instanceof Error) {
    // Node's fetch says only "fetch failed", and why in its cause.
    const cause = err.cause instanceof Error ? `: ${err.cause.message}` : '';
    return err.message + cause;
  }
  return String(err);
}

/**
 * The error an error answer with body `text` is: the code and message of
 * Encore's error body, else those its status means.
 */
export function errorBody(res: Response, text: string): CallError {
  let parsed: {code?: unknown; message?: unknown} | undefined;
  try {
    const value: unknown = JSON.parse(text);
    if (typeof value === 'object' && value !== null) {
      parsed = value as {code?: unknown; message?: unknown};
    }
  } catch {
    parsed = undefined;
  }
  // In either case, as Go's client reads it.
  const named =
    typeof parsed?.code === 'string' ? parsed.code.toLowerCase() : undefined;
  const code = isErrCode(named) ? named : statusCode(res.status);
  const message =
    typeof parsed?.message === 'string'
      ? parsed.message
      : text !== ''
        ? text
        : res.statusText;
  return new CallError(code, message, {
    status: res.status >= 400 ? res.status : httpStatus(code),
  });
}

/** The code an error answer without Encore's error body means: as the
 * other SDKs' generated clients read it. */
function statusCode(status: number): ErrCode {
  switch (status) {
    case 400:
      return 'invalid_argument';
    case 401:
      return 'unauthenticated';
    case 403:
      return 'permission_denied';
    case 404:
      return 'not_found';
    case 408:
    case 504:
      return 'deadline_exceeded';
    case 409:
      return 'already_exists';
    case 429:
      return 'resource_exhausted';
    case 499:
      return 'canceled';
    case 500:
      return 'internal';
    case 501:
      return 'unimplemented';
    case 502:
    case 503:
      return 'unavailable';
    default:
      return 'unknown';
  }
}
