import {activeCtxBytes} from '../../internal/otel/index';
import * as runtime from '../../internal/runtime/mod';
import {currentScope, testMode} from '../../internal/testing/scope';
import {StringLiteral} from '../../internal/utils/constraints';
import {native, TooManyRowsError} from './errors';
import type {Interval} from './interval';

/**
 * Configures how database migrations are managed for a {@link Database}.
 */
export interface MigrationsConfig {
  path: string;
  source?: 'prisma' | 'drizzle' | 'drizzle/v1';
}

/**
 * Configuration options for declaring a PostgreSQL {@link Database}.
 */
export interface DatabaseConfig {
  migrations?: string | MigrationsConfig;

  /**
   * Static string-literal tags that classify the database for policy checks
   * (e.g. `{data: "pci"}`). Keys and values may contain lowercase letters,
   * digits, `_`, and `-`, up to 63 characters. Keys must start with a letter
   * and cannot start with the reserved prefix `encore`. At most 32 tags.
   */
  tags?: Record<string, string>;
}

/**
 * A single query result row, keyed by column name.
 *
 * Column types map to JavaScript values as follows:
 * - Integers and floats decode to `number`, except `int8` values outside the
 *   safe integer range (±(2^53−1)), which decode to `bigint` to avoid
 *   precision loss.
 * - `numeric` decodes to `Decimal`, `interval` to an ISO 8601 string (e.g.
 *   `'P1Y2M3DT4H5M6.5S'`; see {@link Interval}), `timestamp`/`timestamptz` to
 *   `Date`, and `bytea` to `ArrayBuffer`.
 * - Types without a dedicated decoder (`money`, `timetz`, ranges, `bit`,
 *   `xml`, `tsvector`, and extension types) decode to PostgreSQL text strings
 *   (or string arrays for array columns) and accept string parameters.
 */
export type Row = Record<string, any>;

/** Parameter value accepted in query template literals and raw queries. */
export type Primitive =
  | string
  | string[]
  | number
  | number[]
  | boolean
  | boolean[]
  | Buffer
  | Date
  | Date[]
  | Interval
  | Interval[]
  | Record<string, any>
  | Record<string, any>[]
  // Preserve the existing public input type during the style migration.
  // eslint-disable-next-line @typescript-eslint/no-wrapper-object-types
  | BigInt
  // eslint-disable-next-line @typescript-eslint/no-wrapper-object-types
  | BigInt[]
  | null
  | undefined;

type SQLQueryExecutor =
  runtime.SQLConn | runtime.SQLDatabase | runtime.Transaction;

/** Result of an `exec` statement, with an exact affected-row count even beyond `Number.MAX_SAFE_INTEGER`. */
export interface ExecResult {
  rowsAffected: bigint;
}

/** Base class containing shared query and execution methods. */
class BaseQueryExecutor<I extends SQLQueryExecutor = SQLQueryExecutor> {
  /** Native handle or lazy per-test resolver. @internal */
  constructor(private readonly handle: I | (() => I)) {}

  /** Native handle on which statements execute. */
  protected get impl(): I {
    return typeof this.handle === 'function' ? this.handle() : this.handle;
  }

  /**
   * Streams rows from a parameterized tagged-template SQL query, replacing
   * `${value}` placeholders with `$1`, `$2`, ... to prevent SQL injection.
   * Iterate over results with `for await`.
   *
   * @example
   * const email = "foo@example.com";
   * const result = database.query`SELECT id FROM users WHERE email=${email}`;
   * // Executes: "SELECT id FROM users WHERE email=$1"
   */
  async *query<T extends Row = Record<string, any>>(
    strings: TemplateStringsArray,
    ...params: Primitive[]
  ): AsyncGenerator<T> {
    yield* this.rawQuery<T>(buildQuery(strings, params), ...params);
  }

  /**
   * Streams rows from a raw parameterized SQL query using `$1`, `$2`, ...
   * placeholders. Iterate over results with `for await`.
   *
   * @example
   * const query = "SELECT id FROM users WHERE email=$1";
   * const email = "foo@example.com";
   * for await (const row of database.rawQuery(query, email)) {
   *   console.log(row);
   * }
   *
   * @param query - The raw SQL query string.
   * @param params - Positional parameters for the query.
   * @returns An async generator yielding rows from the query result.
   */
  async *rawQuery<T extends Row = Record<string, any>>(
    query: string,
    ...params: Primitive[]
  ): AsyncGenerator<T> {
    const cursor = await native(
      this.impl.query(query, buildQueryArgs(params), activeCtxBytes()),
    );
    try {
      while (true) {
        const batch = await native(cursor.nextBatch());
        if (batch === null) break;
        for (let row = batch.next(); row !== null; row = batch.next()) {
          yield row as T;
        }
      }
    } finally {
      await native(cursor.close());
    }
  }

  /**
   * Executes a parameterized tagged-template SQL query and collects all rows
   * into an array.
   *
   * @example
   * const email = "foo@example.com";
   * const rows = await database.queryAll`SELECT id FROM users WHERE email=${email}`;
   */
  async queryAll<T extends Row = Record<string, any>>(
    strings: TemplateStringsArray,
    ...params: Primitive[]
  ): Promise<T[]> {
    return this.rawQueryAll<T>(buildQuery(strings, params), ...params);
  }

  /**
   * Executes a raw parameterized SQL query and collects all rows into an array.
   *
   * @example
   * const query = "SELECT id FROM users WHERE email=$1";
   * const email = "foo@example.com";
   * const rows = await database.rawQueryAll(query, email);
   */
  async rawQueryAll<T extends Row = Record<string, any>>(
    query: string,
    ...params: Primitive[]
  ): Promise<T[]> {
    const rows: T[] = [];
    for await (const row of this.rawQuery<T>(query, ...params)) rows.push(row);
    return rows;
  }

  /**
   * Executes a parameterized tagged-template SQL query expecting at most one
   * row. Returns `null` if no rows match, or throws {@link TooManyRowsError}
   * if more than one row matches.
   *
   * @example
   * const email = "foo@example.com";
   * const row = await database.queryRow`SELECT id FROM users WHERE email=${email}`;
   */
  async queryRow<T extends Row = Record<string, any>>(
    strings: TemplateStringsArray,
    ...params: Primitive[]
  ): Promise<T | null> {
    return this.rawQueryRow<T>(buildQuery(strings, params), ...params);
  }

  /**
   * Executes a raw parameterized SQL query expecting at most one row. Returns
   * `null` if no rows match, or throws {@link TooManyRowsError} if more than
   * one row matches.
   *
   * @example
   * const query = "SELECT id FROM users WHERE email=$1";
   * const email = "foo@example.com";
   * const result = await database.rawQueryRow(query, email);
   *
   * @param query - The raw SQL query string.
   * @param params - Positional parameters for the query.
   * @returns A promise resolving to the single matching row or `null`.
   */
  async rawQueryRow<T extends Row = Record<string, any>>(
    query: string,
    ...params: Primitive[]
  ): Promise<T | null> {
    let first: T | null = null;
    for await (const row of this.rawQuery<T>(query, ...params)) {
      if (first !== null) throw new TooManyRowsError();
      first = row;
    }
    return first;
  }

  /**
   * Executes a parameterized tagged-template statement and returns the
   * affected row count.
   *
   * @example
   * const email = "foo@example.com";
   * const result = await database.exec`DELETE FROM users WHERE email=${email}`;
   */
  async exec(
    strings: TemplateStringsArray,
    ...params: Primitive[]
  ): Promise<ExecResult> {
    return this.rawExec(buildQuery(strings, params), ...params);
  }

  /**
   * Executes a raw parameterized statement and returns the affected row count.
   *
   * @example
   * const query = "DELETE FROM users WHERE email=$1";
   * const email = "foo@example.com";
   * await database.rawExec(query, email);
   *
   * @param query - The raw SQL query string.
   * @param params - Positional parameters for the statement.
   * @returns The affected row count after the statement completes.
   */
  async rawExec(query: string, ...params: Primitive[]): Promise<ExecResult> {
    const cursor = await native(
      this.impl.query(query, buildQueryArgs(params), activeCtxBytes()),
    );
    try {
      return {rowsAffected: await native(cursor.drain())};
    } finally {
      await native(cursor.close());
    }
  }
}

/** PostgreSQL transaction isolation level. */
export type IsolationLevel =
  'read_committed' | 'repeatable_read' | 'serializable';

/**
 * Options for starting a PostgreSQL transaction. Unspecified options use the
 * database defaults (`read_committed`, read-write — or read-only on a read
 * handle — and non-deferrable).
 */
export interface TransactionOptions {
  isolation?: IsolationLevel;
  /**
   * Starts the transaction as `READ ONLY` (`true`) or `READ WRITE` (`false`).
   * Passing `false` on a read handle throws a `TypeError`.
   */
  readOnly?: boolean;
  /**
   * Starts the transaction as `DEFERRABLE` (`true`) or `NOT DEFERRABLE`
   * (`false`). Applies only to serializable read-only transactions, allowing
   * them to wait for a safe snapshot instead of failing with serialization
   * errors.
   */
  deferrable?: boolean;
}

const isolationLevels: Record<IsolationLevel, runtime.SQLIsolationLevel> = {
  read_committed: runtime.SQLIsolationLevel.ReadCommitted,
  repeatable_read: runtime.SQLIsolationLevel.RepeatableRead,
  serializable: runtime.SQLIsolationLevel.Serializable,
};

/**
 * Starts a transaction on `impl` with validated `options`. Throws `TypeError`
 * for unknown isolation levels or `readOnly: false` on a read-only handle.
 */
async function beginOn(
  impl: runtime.SQLDatabase | runtime.SQLConn,
  options: TransactionOptions | undefined,
): Promise<Transaction> {
  let opts: runtime.SQLTransactionOptions | undefined;
  if (options !== undefined) {
    const {isolation, readOnly, deferrable} = options;
    if (
      isolation !== undefined &&
      !Object.prototype.hasOwnProperty.call(isolationLevels, isolation)
    ) {
      throw new TypeError(
        `unknown isolation level ${JSON.stringify(isolation)}: ` +
          `expected one of ${Object.keys(isolationLevels).join(', ')}`,
      );
    }
    if (readOnly === false && impl.isReadOnly()) {
      throw new TypeError(
        'read-only database handles cannot start read-write transactions (readOnly cannot be false)',
      );
    }
    opts = {
      isolation:
        isolation === undefined ? undefined : isolationLevels[isolation],
      readOnly,
      deferrable,
    };
  }
  return new Transaction(await native(impl.begin(opts, activeCtxBytes())));
}

/**
 * A scoped query handle safe to pass into application or library code. Obtain
 * one with `read()`, `write()`, `admin()`, `acquire()`, or `begin()`.
 * {@link Database} deliberately does not extend `Queryable`.
 */
export abstract class Queryable<
  I extends SQLQueryExecutor = SQLQueryExecutor,
> extends BaseQueryExecutor<I> {
  private readonly queryableBrand = true;
}

/** Options for {@link Database.read}. */
export interface ReadOptions {
  /**
   * Route reads to the primary instance instead of a read replica. When
   * omitted, Encore uses a read-replica pool if one is configured.
   */
  primary?: boolean;
}

/**
 * A database handle with an access level recorded statically by Encore at its
 * creation site (`read()`, `write()`, or `admin()`).
 *
 * Read handles execute on read-only connections where writes fail with a
 * `DatabaseError` (`code: "read_only_transaction"`, SQLSTATE 25006), and any
 * transactions or connections they create are also read-only. Write and admin
 * handles execute read-write.
 *
 * When no dedicated read-only pool is configured, read handles share the
 * primary pool with `default_transaction_read_only = on` (which guards against
 * accidental writes, though explicit `SET default_transaction_read_only = off`
 * would lift it); with a dedicated read-only pool, the database role itself
 * enforces read-only permissions.
 */
export class DatabaseRef extends Queryable<runtime.SQLDatabase> {
  /** @internal */
  constructor(impl: runtime.SQLDatabase | (() => runtime.SQLDatabase)) {
    super(impl);
  }

  /**
   * PostgreSQL connection string for connecting with an external client using
   * this handle's access level. Write/admin handles connect read-write; read
   * handles connect to the read-only replica pool if configured (unless
   * `primary: true` was passed) with `default_transaction_read_only` enabled.
   */
  get connectionString(): string {
    return this.impl.connString();
  }

  /**
   * Acquires a dedicated connection from the pool with this handle's access
   * level. See {@link Database.acquire}.
   */
  async acquire(): Promise<Connection> {
    return new Connection(await native(this.impl.acquire(activeCtxBytes())));
  }

  /**
   * Begins a transaction with this handle's access level (always read-only for
   * read handles). See {@link Database.begin}.
   */
  async begin(options?: TransactionOptions): Promise<Transaction> {
    return beginOn(this.impl, options);
  }
}

/**
 * Declares a PostgreSQL database. Encore provisions the database, runs its
 * migrations, and returns this handle.
 *
 * To reference an existing database without declaring a duplicate, use
 * {@link Database.named}.
 */
export class Database extends BaseQueryExecutor<runtime.SQLDatabase> {
  /** Cached read handles, created on first use. */
  private reader?: DatabaseRef;
  private primaryReader?: DatabaseRef;
  private readonly dbName: string;

  constructor(name: string, _cfg?: DatabaseConfig) {
    super(testMode ? testHandle(name) : runtime.RT.sqlDatabase(name));
    this.dbName = name;
  }

  /**
   * References an existing database by name. Use `new Database(name)` to
   * declare a new database.
   */
  static named<name extends string>(name: StringLiteral<name>): Database {
    return new Database(name);
  }

  /**
   * Returns a read-only handle. Queries run on read-only connections (routed
   * to a read replica when available unless `options.primary` is `true`), and
   * write statements fail.
   */
  read(options: ReadOptions = {}): DatabaseRef {
    if (options.primary) {
      return (this.primaryReader ??= this.ref(runtime.SQLAccess.ReadPrimary));
    }
    return (this.reader ??= this.ref(runtime.SQLAccess.Read));
  }

  /** Returns a read-write handle. */
  write(): DatabaseRef {
    return new DatabaseRef(testMode ? () => this.impl : this.impl);
  }

  /** Returns an admin handle with read, write, and admin access. */
  admin(): DatabaseRef {
    return this.write();
  }

  private ref(access: runtime.SQLAccess): DatabaseRef {
    if (!testMode) return new DatabaseRef(this.impl.withAccess(access));
    // The current test's instance, for each call.
    let own: runtime.SQLDatabase | undefined;
    return new DatabaseRef(() => {
      const scope = currentScope();
      if (scope !== null) return scope.sqlDatabase(this.dbName, access);
      return (own ??= this.impl.withAccess(access));
    });
  }

  /**
   * Returns a read-write PostgreSQL connection string for external clients.
   * For a read-only connection string, use {@link DatabaseRef.connectionString}.
   */
  get connectionString(): string {
    return this.impl.connString();
  }

  /**
   * Acquires a dedicated connection from the pool.
   *
   * When closed or garbage-collected, the connection is returned to the pool.
   * Session settings and roles changed directly via `SET`, `set_config`, or
   * `SET ROLE` are reset before reuse (changes made inside stored functions or
   * procedures are not tracked automatically). To scope a setting such as a
   * tenant ID for row-level security to one unit of work, use
   * `set_config(name, value, true)` inside a transaction.
   *
   * @returns A dedicated {@link Connection} implementing `AsyncDisposable`.
   */
  async acquire(): Promise<Connection> {
    const impl = await native(this.impl.acquire(activeCtxBytes()));
    return new Connection(impl);
  }

  /**
   * Begins a database transaction.
   *
   * Prefer `await using`, which automatically rolls back the transaction if
   * neither `commit()` nor `rollback()` is called before leaving the scope:
   *
   * ```ts
   * await using tx = await db.begin();
   * await tx.exec`INSERT INTO ...`;
   * await tx.commit();
   * ```
   *
   * Otherwise, always call `commit()` or `rollback()` explicitly to avoid
   * leaked transactions. Pass `options` to configure isolation level,
   * read-only mode, or deferrability:
   *
   * ```ts
   * await using tx = await db.begin({isolation: 'serializable'});
   * ```
   *
   * @returns A {@link Transaction} implementing `AsyncDisposable`.
   */
  async begin(options?: TransactionOptions): Promise<Transaction> {
    return beginOn(this.impl, options);
  }
}

/**
 * Represents an active database transaction.
 *
 * Implements `AsyncDisposable` for use with `await using`, automatically
 * rolling back if neither `commit()` nor `rollback()` is called before leaving
 * the scope:
 *
 * ```ts
 * await using tx = await db.begin();
 * await tx.exec`INSERT INTO ...`;
 * await tx.commit();
 * ```
 */
export class Transaction
  extends Queryable<runtime.Transaction>
  implements AsyncDisposable
{
  private done: boolean = false;

  /** @internal */
  constructor(impl: runtime.Transaction) {
    super(impl);
  }

  /**
   * Commits the transaction.
   */
  async commit() {
    try {
      await native(this.impl.commit());
    } finally {
      this.done = this.impl.isClosed();
    }
  }

  /**
   * Rolls back the transaction.
   */
  async rollback() {
    try {
      await native(this.impl.rollback());
    } finally {
      this.done = this.impl.isClosed();
    }
  }

  async [Symbol.asyncDispose]() {
    if (!this.done) {
      await this.rollback();
    }
  }
}

/**
 * Represents a dedicated PostgreSQL connection acquired from the pool.
 */
export class Connection
  extends Queryable<runtime.SQLConn>
  implements AsyncDisposable
{
  /** @internal */
  constructor(impl: runtime.SQLConn) {
    super(impl);
  }

  /**
   * Begins a transaction that exclusively borrows this connection until it
   * completes (always read-only on connections acquired from a read handle).
   * See {@link Database.begin}.
   */
  async begin(options?: TransactionOptions): Promise<Transaction> {
    return beginOn(this.impl, options);
  }

  async [Symbol.asyncDispose]() {
    await this.close();
  }

  /**
   * Returns the connection to the database pool.
   */
  async close() {
    await native(this.impl.close());
  }
}

/** Resolves the database handle for `name` in test mode (per-test or process fallback). */
function testHandle(name: string): () => runtime.SQLDatabase {
  let own: runtime.SQLDatabase | undefined;
  return () =>
    currentScope()?.sqlDatabase(name) ?? (own ??= runtime.RT.sqlDatabase(name));
}

function buildQuery(strings: TemplateStringsArray, expr: Primitive[]): string {
  let query = '';
  for (let i = 0; i < strings.length; i++) {
    query += strings[i];

    if (i < expr.length) {
      query += '$' + (i + 1);
    }
  }

  return query;
}

function buildQueryArgs(params: Primitive[]): runtime.QueryArgs {
  return new runtime.QueryArgs(
    params.map(p => (Array.isArray(p) ? p.map(param) : param(p as Primitive))),
  );
}

/** Converts `undefined` to `null` and `Temporal.Duration` to ISO 8601 strings for PostgreSQL. */
function param(p: Primitive): Primitive {
  if (p === undefined) return null;
  if (isTemporalDuration(p)) return durationText(p.toString());
  return p;
}

/**
 * PostgreSQL has no leading sign in ISO 8601 intervals, which is how Temporal
 * writes a negative duration: `-P1DT2H` must go as `P-1DT-2H`.
 */
function durationText(iso: string): string {
  return iso.startsWith('-') ? iso.slice(1).replace(/[\d.]+/g, '-$&') : iso;
}

/** Detects `Temporal.Duration` instances when the runtime supports Temporal. */
function isTemporalDuration(p: unknown): p is {toString(): string} {
  return (
    typeof p === 'object' &&
    p !== null &&
    Object.prototype.toString.call(p) === '[object Temporal.Duration]'
  );
}
