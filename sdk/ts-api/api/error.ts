/**
 * Error codes for {@link APIError}, mapping directly to HTTP status codes
 * across Encore's frameworks.
 */
export enum ErrCode {
  /** The operation succeeded (HTTP 200). */
  OK = 'ok',
  /** The operation was canceled, typically by the caller (HTTP 499). */
  Canceled = 'canceled',
  /** An unknown error occurred (HTTP 500). */
  Unknown = 'unknown',
  /**
   * The client provided an invalid argument, regardless of system state. Also
   * returned automatically when request decoding or validation fails (HTTP 400).
   */
  InvalidArgument = 'invalid_argument',
  /** The operation timed out before completing (HTTP 504). */
  DeadlineExceeded = 'deadline_exceeded',
  /** The requested entity was not found (HTTP 404). */
  NotFound = 'not_found',
  /** The entity the client tried to create already exists (HTTP 409). */
  AlreadyExists = 'already_exists',
  /** The caller does not have permission to perform this operation (HTTP 403). */
  PermissionDenied = 'permission_denied',
  /** A resource such as a rate limit or quota has been exhausted (HTTP 429). */
  ResourceExhausted = 'resource_exhausted',
  /**
   * The system is not in the required state for this operation; the client
   * should not retry until the state changes (HTTP 400).
   */
  FailedPrecondition = 'failed_precondition',
  /** The operation was aborted, typically due to a concurrency conflict (HTTP 409). */
  Aborted = 'aborted',
  /** The operation was attempted past the valid range (HTTP 400). */
  OutOfRange = 'out_of_range',
  /** The operation is not implemented or not supported (HTTP 501). */
  Unimplemented = 'unimplemented',
  /** An internal system error occurred (HTTP 500). */
  Internal = 'internal',
  /** The service is currently unavailable (HTTP 503). */
  Unavailable = 'unavailable',
  /** Unrecoverable data loss or corruption occurred (HTTP 500). */
  DataLoss = 'data_loss',
  /** The request lacks valid authentication credentials (HTTP 401). */
  Unauthenticated = 'unauthenticated',
}

const STATUS: Record<ErrCode, number> = {
  [ErrCode.OK]: 200,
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

/** Returns the HTTP status code corresponding to `code`. */
export function httpStatus(code: ErrCode): number {
  return STATUS[code] ?? 500;
}

/** Structured error details attached to an {@link APIError} and sent to the client. */
export type ErrDetails = Record<string, any>;

/**
 * Error returned by an endpoint handler or middleware. Responds with the
 * error code's HTTP status and a JSON body containing `code`, `message`,
 * and `details`:
 *
 * ```json
 * {"code": "not_found", "message": "no such user", "details": null}
 * ```
 *
 * Any other error thrown by a handler is logged and returned to the client
 * as an `internal` (HTTP 500) error without exposing its message.
 */
export class APIError extends Error {
  /** The error code. */
  readonly code: ErrCode;
  /** Structured details sent to the client. */
  readonly details?: ErrDetails;

  constructor(code: ErrCode, msg: string, cause?: Error, details?: ErrDetails) {
    super(msg, cause === undefined ? undefined : {cause});
    this.code = code;
    this.details = details;
    // Not enumerable, as an Error's own name.
    Object.defineProperty(this, 'name', {
      value: 'APIError',
      enumerable: false,
      configurable: true,
    });
  }

  /** Returns a copy of this error with structured `details` attached. */
  withDetails(details: ErrDetails): APIError {
    return new APIError(
      this.code,
      this.message,
      this.cause as Error | undefined,
      details,
    );
  }

  /** The HTTP status code for this error. */
  get status(): number {
    return httpStatus(this.code);
  }

  /** Serializes this error to the JSON payload sent to clients. */
  toJSON(): {code: ErrCode; message: string; details: ErrDetails | null} {
    return {
      code: this.code,
      message: this.message,
      details: this.details ?? null,
    };
  }

  /** Creates an error with code `Canceled`. */
  static canceled(msg: string, cause?: Error): APIError {
    return new APIError(ErrCode.Canceled, msg, cause);
  }
  /** Creates an error with code `Unknown`. */
  static unknown(msg: string, cause?: Error): APIError {
    return new APIError(ErrCode.Unknown, msg, cause);
  }
  /** Creates an error with code `InvalidArgument`. */
  static invalidArgument(msg: string, cause?: Error): APIError {
    return new APIError(ErrCode.InvalidArgument, msg, cause);
  }
  /** Creates an error with code `DeadlineExceeded`. */
  static deadlineExceeded(msg: string, cause?: Error): APIError {
    return new APIError(ErrCode.DeadlineExceeded, msg, cause);
  }
  /** Creates an error with code `NotFound`. */
  static notFound(msg: string, cause?: Error): APIError {
    return new APIError(ErrCode.NotFound, msg, cause);
  }
  /** Creates an error with code `AlreadyExists`. */
  static alreadyExists(msg: string, cause?: Error): APIError {
    return new APIError(ErrCode.AlreadyExists, msg, cause);
  }
  /** Creates an error with code `PermissionDenied`. */
  static permissionDenied(msg: string, cause?: Error): APIError {
    return new APIError(ErrCode.PermissionDenied, msg, cause);
  }
  /** Creates an error with code `ResourceExhausted`. */
  static resourceExhausted(msg: string, cause?: Error): APIError {
    return new APIError(ErrCode.ResourceExhausted, msg, cause);
  }
  /** Creates an error with code `FailedPrecondition`. */
  static failedPrecondition(msg: string, cause?: Error): APIError {
    return new APIError(ErrCode.FailedPrecondition, msg, cause);
  }
  /** Creates an error with code `Aborted`. */
  static aborted(msg: string, cause?: Error): APIError {
    return new APIError(ErrCode.Aborted, msg, cause);
  }
  /** Creates an error with code `OutOfRange`. */
  static outOfRange(msg: string, cause?: Error): APIError {
    return new APIError(ErrCode.OutOfRange, msg, cause);
  }
  /** Creates an error with code `Unimplemented`. */
  static unimplemented(msg: string, cause?: Error): APIError {
    return new APIError(ErrCode.Unimplemented, msg, cause);
  }
  /** Creates an error with code `Internal`. */
  static internal(msg: string, cause?: Error): APIError {
    return new APIError(ErrCode.Internal, msg, cause);
  }
  /** Creates an error with code `Unavailable`. */
  static unavailable(msg: string, cause?: Error): APIError {
    return new APIError(ErrCode.Unavailable, msg, cause);
  }
  /** Creates an error with code `DataLoss`. */
  static dataLoss(msg: string, cause?: Error): APIError {
    return new APIError(ErrCode.DataLoss, msg, cause);
  }
  /** Creates an error with code `Unauthenticated`. */
  static unauthenticated(msg: string, cause?: Error): APIError {
    return new APIError(ErrCode.Unauthenticated, msg, cause);
  }
}
