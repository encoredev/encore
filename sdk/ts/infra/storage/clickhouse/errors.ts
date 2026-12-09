/**
 * Category of failure for a {@link DatabaseError}.
 *
 * - `server`: ClickHouse rejected or failed the query (`code` and `codeName`
 *   contain the ClickHouse exception details).
 * - `unavailable`: the server could not be reached, or the database is not
 *   configured for this process.
 * - `canceled`: the call was canceled.
 * - `decode`: the SDK could not decode a response column (for example,
 *   unsupported types like `Dynamic` or `AggregateFunction` — cast them in SQL).
 * - `invalid_argument`: invalid call argument, such as an unsupported parameter
 *   type or invalid table name.
 * - `too_many_rows`: `queryRow` or `rawQueryRow` returned more than one row
 *   ({@link TooManyRowsError}).
 * - `no_rows`: reserved for parity with other Encore SDKs (`queryRow` returns
 *   `null` when no rows match).
 */
export type ErrorKind =
  | 'server'
  | 'unavailable'
  | 'canceled'
  | 'decode'
  | 'invalid_argument'
  | 'no_rows'
  | 'too_many_rows';

/**
 * Error returned when a ClickHouse operation fails (either on the server or in
 * the SDK).
 *
 * For `kind === 'server'`, `code` (e.g. `60`) and `codeName` (e.g.
 * `'UNKNOWN_TABLE'`) hold the ClickHouse exception code and name; for all other
 * kinds, `code` is `0` and `codeName` is `''`.
 *
 * @example
 * try {
 *   await db.exec`INSERT INTO events (id) VALUES (${id})`;
 * } catch (err) {
 *   if (err instanceof DatabaseError && err.codeName === 'UNKNOWN_TABLE') {
 *     // ...
 *   }
 *   throw err;
 * }
 */
export class DatabaseError extends Error {
  declare readonly name: 'DatabaseError' | 'TooManyRowsError';
  /** Category of error. */
  readonly kind: ErrorKind;
  /** ClickHouse exception code (e.g. `60`), or `0` for non-server errors. */
  readonly code: number;
  /** ClickHouse exception name (e.g. `'UNKNOWN_TABLE'`), or `''` for non-server errors. */
  readonly codeName: string;

  constructor(fields: {
    message: string;
    kind: ErrorKind;
    code?: number;
    codeName?: string;
  }) {
    super(fields.message);
    Object.defineProperty(this, 'name', {
      value: 'DatabaseError',
      enumerable: false,
      configurable: true,
    });
    this.kind = fields.kind;
    this.code = fields.code ?? 0;
    this.codeName = fields.codeName ?? '';
  }
}

/**
 * Thrown by `queryRow` and `rawQueryRow` when a query returns more than one
 * row. Subclass of {@link DatabaseError} with `kind === 'too_many_rows'`.
 */
export class TooManyRowsError extends DatabaseError {
  declare readonly name: 'TooManyRowsError';

  constructor() {
    super({message: 'query returned more than one row', kind: 'too_many_rows'});
    Object.defineProperty(this, 'name', {
      value: 'TooManyRowsError',
      enumerable: false,
      configurable: true,
    });
  }
}

/**
 * Prefix for JSON-encoded `DatabaseError` messages from the native module.
 * Must match `DATABASE_ERROR_PREFIX` in `sdk/ts/src/clickhouse.rs`.
 */
const DATABASE_ERROR_PREFIX = 'encore:clickhouse.DatabaseError:';

/** Awaits a native call and converts encoded native errors into {@link DatabaseError}. */
export async function native<T>(call: Promise<T>): Promise<T> {
  try {
    return await call;
  } catch (err) {
    throw fromNative(err);
  }
}

/** Runs a synchronous native call and converts encoded native errors into {@link DatabaseError}. */
export function nativeSync<T>(call: () => T): T {
  try {
    return call();
  } catch (err) {
    throw fromNative(err);
  }
}

/** Converts an encoded native error into a {@link DatabaseError}, passing other errors through. */
export function fromNative(err: unknown): unknown {
  if (
    !(err instanceof Error) ||
    !err.message.startsWith(DATABASE_ERROR_PREFIX)
  ) {
    return err;
  }
  const f = JSON.parse(err.message.slice(DATABASE_ERROR_PREFIX.length));
  return new DatabaseError({
    message: f.message,
    kind: f.kind,
    code: f.code,
    codeName: f.codeName,
  });
}
