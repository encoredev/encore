/**
 * Standard Encore error codes used with {@link reject}, matching the error
 * codes returned by Encore services and their corresponding HTTP status codes.
 */
export enum ErrCode {
  /** 499. */
  Canceled = 'canceled',
  /** 500. */
  Unknown = 'unknown',
  /** 400. */
  InvalidArgument = 'invalid_argument',
  /** 504. */
  DeadlineExceeded = 'deadline_exceeded',
  /** 404. */
  NotFound = 'not_found',
  /** 409. */
  AlreadyExists = 'already_exists',
  /** 403. */
  PermissionDenied = 'permission_denied',
  /** 429. */
  ResourceExhausted = 'resource_exhausted',
  /** 400. */
  FailedPrecondition = 'failed_precondition',
  /** 409. */
  Aborted = 'aborted',
  /** 400. */
  OutOfRange = 'out_of_range',
  /** 501. */
  Unimplemented = 'unimplemented',
  /** 500. */
  Internal = 'internal',
  /** 503. */
  Unavailable = 'unavailable',
  /** 500. */
  DataLoss = 'data_loss',
  /** 401. */
  Unauthenticated = 'unauthenticated',
}

const STATUS: Record<ErrCode, number> = {
  [ErrCode.Canceled]: 499,
  [ErrCode.Unknown]: 500,
  [ErrCode.InvalidArgument]: 400,
  [ErrCode.DeadlineExceeded]: 504,
  [ErrCode.NotFound]: 404,
  [ErrCode.AlreadyExists]: 409,
  [ErrCode.PermissionDenied]: 403,
  [ErrCode.ResourceExhausted]: 429,
  [ErrCode.FailedPrecondition]: 400,
  [ErrCode.Aborted]: 409,
  [ErrCode.OutOfRange]: 400,
  [ErrCode.Unimplemented]: 501,
  [ErrCode.Internal]: 500,
  [ErrCode.Unavailable]: 503,
  [ErrCode.DataLoss]: 500,
  [ErrCode.Unauthenticated]: 401,
};

/**
 * Returns the HTTP status code corresponding to `code` (e.g. 401 for
 * {@link ErrCode.Unauthenticated}, 404 for {@link ErrCode.NotFound}).
 */
export function httpStatus(code: ErrCode): number {
  return STATUS[code];
}

/** Response headers, either as a record or as name-value pairs for repeated headers. */
export type Headers = Record<string, string> | ReadonlyArray<[string, string]>;

/**
 * A middleware response that short-circuits a request in `onRequest`. Return
 * or throw a `Rejection` to have the gateway respond directly to the client
 * (including the gateway's CORS headers) without forwarding the request.
 *
 * Create one with {@link reject} for a standard Encore error response, or
 * {@link respond} for a custom HTTP response such as a redirect.
 */
export class Rejection extends Error {
  override name = 'Rejection';

  /** The HTTP status code sent to the client. */
  readonly status: number;
  /** The Encore error code (set for {@link reject}, undefined for {@link respond}). */
  readonly code: ErrCode | undefined;
  /** The error message (set for {@link reject}, empty for {@link respond}). */
  readonly errorMessage: string;
  /** The response headers as `[name, value]` pairs. */
  readonly headers: Array<[string, string]>;
  /** The raw response body (set for {@link respond}). */
  readonly body: Uint8Array | undefined;

  /** @internal Created by {@link reject} and {@link respond}. */
  constructor(
    status: number,
    code: ErrCode | undefined,
    message: string,
    headers: Array<[string, string]>,
    body: Uint8Array | undefined,
  ) {
    super(
      `rejected with ${status}` +
        (code !== undefined ? ` ${code}: ${message}` : ''),
    );
    this.status = status;
    this.code = code;
    this.errorMessage = message;
    this.headers = headers;
    this.body = body;
  }

  /** Appends a header (such as `Retry-After` on a 429) and returns `this`. */
  withHeader(name: string, value: string): this {
    this.headers.push([name, value]);
    return this;
  }
}

/**
 * Creates a {@link Rejection} that responds with a standard Encore error
 * containing `code` and `message`, using the HTTP status mapped from `code`
 * (e.g. 401 for {@link ErrCode.Unauthenticated}, 403 for
 * {@link ErrCode.PermissionDenied}, 429 for {@link ErrCode.ResourceExhausted}).
 *
 * ```typescript
 * return gateway.reject(ErrCode.Unauthenticated, "missing token");
 * ```
 */
export function reject(code: ErrCode, message: string): Rejection {
  if (!(code in REVERSE)) {
    throw new TypeError(`${String(code)} is not a valid ErrCode`);
  }
  return new Rejection(STATUS[code], code, message, [], undefined);
}

const REVERSE: Record<string, true> = Object.fromEntries(
  Object.values(ErrCode).map(c => [c, true]),
);

/**
 * Creates a {@link Rejection} that responds directly with `status`, `headers`,
 * and `body`, for example to issue a redirect:
 *
 * ```typescript
 * return gateway.respond(302, { location: "/login" });
 * ```
 */
export function respond(
  status: number,
  headers: Headers = [],
  body: Uint8Array | string = new Uint8Array(),
): Rejection {
  if (!Number.isInteger(status) || status < 100 || status > 599) {
    throw new RangeError(`status ${status} is not a valid HTTP status code`);
  }
  const pairs: Array<[string, string]> = Array.isArray(headers)
    ? headers.map(([n, v]) => [n, v])
    : Object.entries(headers as Record<string, string>);
  const bytes =
    typeof body === 'string' ? new TextEncoder().encode(body) : body;
  return new Rejection(status, undefined, '', pairs, bytes);
}

/**
 * Thrown when the gateway cannot be started — for example, when a middleware
 * definition is invalid, the process is not running as an Encore gateway, or
 * `serve` has already been called.
 */
export class GatewayError extends Error {
  override name = 'GatewayError';
}
