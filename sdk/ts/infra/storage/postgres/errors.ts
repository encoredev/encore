/**
 * Normalized PostgreSQL error categories mapped from SQLSTATE codes for common
 * application error handling. Unmapped SQLSTATEs use `other` (inspect
 * {@link DatabaseError.sqlState} for the exact code).
 *
 * @example
 * try {
 *   await db.exec`INSERT INTO users (email) VALUES (${email})`;
 * } catch (err) {
 *   if (err instanceof DatabaseError && err.code === ErrorCode.UniqueViolation) {
 *     return {taken: true};
 *   }
 *   throw err;
 * }
 */
export const ErrorCode = {
  /** Any other SQLSTATE; see `DatabaseError.sqlState` for details. */
  Other: 'other',
  /** A `NOT NULL` constraint was violated (SQLSTATE 23502). */
  NotNullViolation: 'not_null_violation',
  /** A foreign key constraint was violated (SQLSTATE 23503). */
  ForeignKeyViolation: 'foreign_key_violation',
  /** A unique constraint was violated (SQLSTATE 23505). */
  UniqueViolation: 'unique_violation',
  /** A check constraint was violated (SQLSTATE 23514). */
  CheckViolation: 'check_violation',
  /** An exclusion constraint was violated (SQLSTATE 23P01). */
  ExcludeViolation: 'exclude_violation',
  /** A statement ran in a transaction aborted by an earlier error (SQLSTATE 25P02). */
  TransactionFailed: 'transaction_failed',
  /** A deadlock was detected (SQLSTATE 40P01). */
  DeadlockDetected: 'deadlock_detected',
  /** The server rejected the connection due to its connection limit (SQLSTATE 53300). */
  TooManyConnections: 'too_many_connections',
  /**
   * A serializable or repeatable-read transaction conflicted with a concurrent
   * transaction (SQLSTATE 40001); retrying the transaction may succeed.
   */
  SerializationFailure: 'serialization_failure',
  /** A write was attempted in a read-only transaction (SQLSTATE 25006), such as via a read handle. */
  ReadOnlyTransaction: 'read_only_transaction',
  /**
   * A lock could not be acquired without waiting (SQLSTATE 55P03), such as
   * with `FOR UPDATE NOWAIT` or `lock_timeout`.
   */
  LockNotAvailable: 'lock_not_available',
  /** The statement was canceled by timeout or explicit request (SQLSTATE 57014). */
  QueryCanceled: 'query_canceled',
  /** The database could not be reached or the connection was lost (SQLSTATE class 08). */
  ConnectionFailure: 'connection_failure',
} as const;

/** Union of {@link ErrorCode} string values (e.g. `'unique_violation'`). */
export type ErrorCode = (typeof ErrorCode)[keyof typeof ErrorCode];

/**
 * Error reported by PostgreSQL or caused by a connection failure.
 *
 * Connection failures (which do not originate from the server) have `sqlState`
 * `"08001"`, `code` `"connection_failure"`, the client error message, and no
 * optional fields. Caller mistakes (such as invalid parameter types or using a
 * closed handle) throw standard `Error`/`TypeError` instances instead.
 *
 * Optional diagnostic fields are populated only when sent by PostgreSQL (see
 * https://www.postgresql.org/docs/current/protocol-error-fields.html).
 *
 * `message` is formatted like `ERROR: duplicate key value violates unique
 * constraint "users_pkey" (Code unique_violation: SQLSTATE 23505)`.
 */
export class DatabaseError extends Error {
  declare readonly name: 'DatabaseError';
  /** Normalized error category derived from `sqlState`. */
  readonly code: ErrorCode;
  /** Five-character PostgreSQL SQLSTATE code (e.g. `"23505"`). */
  readonly sqlState: string;
  /** PostgreSQL severity (`ERROR`, `FATAL`, or `PANIC`). */
  readonly severity: string;
  /** Optional secondary detail message (e.g. the conflicting key in a unique violation). */
  readonly detail?: string;
  /** Optional PostgreSQL hint suggesting how to resolve the error. */
  readonly hint?: string;
  /** Schema name associated with the error, if provided. */
  readonly schemaName?: string;
  /** Table name associated with the error, if provided. */
  readonly tableName?: string;
  /** Column name associated with the error, if provided. */
  readonly columnName?: string;
  /** Data type name associated with the error, if provided. */
  readonly dataTypeName?: string;
  /** Constraint or index name associated with the error, if provided. */
  readonly constraintName?: string;

  constructor(fields: {
    message: string;
    code: ErrorCode;
    sqlState: string;
    severity: string;
    detail?: string;
    hint?: string;
    schemaName?: string;
    tableName?: string;
    columnName?: string;
    dataTypeName?: string;
    constraintName?: string;
  }) {
    super(fields.message);
    Object.defineProperty(this, 'name', {
      value: 'DatabaseError',
      enumerable: false,
      configurable: true,
    });
    this.code = fields.code;
    this.sqlState = fields.sqlState;
    this.severity = fields.severity;
    this.detail = fields.detail;
    this.hint = fields.hint;
    this.schemaName = fields.schemaName;
    this.tableName = fields.tableName;
    this.columnName = fields.columnName;
    this.dataTypeName = fields.dataTypeName;
    this.constraintName = fields.constraintName;
  }
}

/** Thrown by `queryRow` and `rawQueryRow` when a query returns more than one row. */
export class TooManyRowsError extends Error {
  declare readonly name: 'TooManyRowsError';

  constructor() {
    super('query returned more than one row');
    Object.defineProperty(this, 'name', {
      value: 'TooManyRowsError',
      enumerable: false,
      configurable: true,
    });
  }
}

/**
 * Prefix for JSON-encoded `DatabaseError` messages from the native module.
 * Must match `DATABASE_ERROR_PREFIX` in `sdk/ts/src/postgres.rs`.
 */
const DATABASE_ERROR_PREFIX = 'encore:postgres.DatabaseError:';

/**
 * Awaits a native database call and converts encoded native errors into
 * {@link DatabaseError}.
 */
export async function native<T>(call: Promise<T>): Promise<T> {
  try {
    return await call;
  } catch (err) {
    throw fromNative(err);
  }
}

/** Converts an encoded native error into a {@link DatabaseError}, passing other errors through. */
function fromNative(err: unknown): unknown {
  if (
    !(err instanceof Error) ||
    !err.message.startsWith(DATABASE_ERROR_PREFIX)
  ) {
    return err;
  }
  const f = JSON.parse(err.message.slice(DATABASE_ERROR_PREFIX.length));
  return new DatabaseError({
    message: f.message,
    code: f.code,
    sqlState: f.sqlState,
    severity: f.severity,
    detail: f.detail ?? undefined,
    hint: f.hint ?? undefined,
    schemaName: f.schemaName ?? undefined,
    tableName: f.tableName ?? undefined,
    columnName: f.columnName ?? undefined,
    dataTypeName: f.dataTypeName ?? undefined,
    constraintName: f.constraintName ?? undefined,
  });
}
