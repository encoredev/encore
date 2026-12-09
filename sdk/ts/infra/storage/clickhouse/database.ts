import {activeCtxBytes} from '../../internal/otel/index';
import * as runtime from '../../internal/runtime/mod';
import {currentScope, testMode} from '../../internal/testing/scope';
import {StringLiteral} from '../../internal/utils/constraints';
import {Decimal} from '../../types/mod';
import {native, nativeSync, TooManyRowsError} from './errors';

/**
 * Configuration for a ClickHouse {@link Database}.
 */
export interface DatabaseConfig {
  /**
   * Path to the migrations directory relative to the declaring file (containing
   * files such as `1_create_events.up.sql` and optional `.down.sql` files).
   * Statements in each file run sequentially; because ClickHouse cannot roll
   * back DDL, a failed migration leaves the schema version dirty.
   */
  migrations?: string;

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
 * - Integers and floats decode to `number`, except 64-bit integers outside the
 *   safe integer range (±(2^53−1)) and `Int128`/`UInt128`/`Int256`/`UInt256`,
 *   which decode to `bigint` to avoid precision loss.
 * - `Decimal` decodes to its exact string representation (e.g. `'12.30'`).
 * - `String` decodes to `string` (invalid UTF-8 replaced); non-UTF-8
 *   `FixedString` decodes to `Buffer`.
 * - `UUID`, `Enum`, `IPv4`, and `IPv6` decode to `string`.
 * - `Date`/`Date32` decode to `'YYYY-MM-DD'`, `DateTime`/`DateTime64` to
 *   `Date` (millisecond precision), and `Time`/`Time64` to seconds (`number`).
 * - `Array` and `Tuple` decode to arrays; `Map` with string keys decodes to a
 *   plain object (other key types decode to `Map`); `JSON` decodes to its
 *   parsed value.
 * - `NULL` decodes to `null`.
 */
export type Row = Record<string, any>;

/**
 * A value accepted as a query parameter or inserted column. In tagged-template
 * queries, the ClickHouse parameter type is inferred automatically:
 *
 * - `boolean` → `Bool`
 * - safe integer `number` → `Int64`; other `number` → `Float64`
 * - `bigint` → `Int64`, or `UInt64` (and wider types up to 256 bits) as needed
 * - `string`, `Buffer`, `Uint8Array` → `String`
 * - `Date` → `DateTime64(6, 'UTC')`
 * - `Decimal` → `Decimal(76, s)` where `s` is the decimal scale
 * - array → `Array(T)` inferred from the first non-null element (`Nullable(T)`
 *   if the array contains `null`)
 * - plain object or `Map` → `Map(K, V)`
 * - `null`/`undefined` → `Nullable(String)` (`NULL`)
 *
 * Wrap a value with {@link typed} to specify an explicit ClickHouse type.
 */
export type Param =
  | string
  | number
  | bigint
  | boolean
  | Date
  | Buffer
  | Uint8Array
  | Decimal
  | Typed
  | null
  | undefined
  | readonly Param[]
  | Map<Param, Param>
  | {[key: string]: Param};

/** ClickHouse query setting value (booleans are sent as `1` or `0`). */
export type SettingValue = string | number | boolean;

/** Per-call options for ClickHouse queries and statements. */
export interface QueryOptions {
  /**
   * ClickHouse settings applied only to this call (e.g.
   * `{max_execution_time: 5}` or `{async_insert: true}`). Because calls are
   * stateless, `SET` does not carry over between calls. Unknown settings cause
   * a server error.
   */
  settings?: Record<string, SettingValue>;
  /** Custom server query ID for `system.query_log` (auto-generated if omitted). */
  queryId?: string;
}

/** Execution statistics returned by ClickHouse for a statement or insert. */
export interface ExecResult {
  /** Number of rows written. */
  rowsWritten: number;
  /** Number of uncompressed bytes written. */
  bytesWritten: number;
  /** Number of rows read. */
  rowsRead: number;
  /** Server-assigned or caller-provided query ID. */
  queryId: string;
}

/** Prototype marker used by the native module to identify {@link Typed} wrappers. */
const TYPED_MARKER = '__encore_clickhouse_type';

/**
 * Wraps a query parameter value with an explicit ClickHouse type (see
 * {@link typed}).
 */
export class Typed<T = unknown> {
  /** @internal */
  constructor(
    /** The parameter value. */
    readonly value: T,
    /** Explicit ClickHouse type name (e.g. `'UUID'` or `'Array(UInt32)'`). */
    readonly type: string,
  ) {}
}
Object.defineProperty(Typed.prototype, TYPED_MARKER, {value: true});

/**
 * Binds `value` as the explicit ClickHouse type `type` instead of inferring
 * one in tagged-template queries (e.g. `` ${typed(id, 'UUID')} `` emits
 * `{p0:UUID}`). A `Date` bound as `DateTime` truncates to whole seconds; bound
 * as `Date` or `Date32`, it uses the UTC calendar date.
 *
 * @example
 * await db.queryAll`SELECT * FROM events WHERE user_id = ${typed(userId, 'UUID')}`;
 */
export function typed<T>(value: T, type: string): Typed<T> {
  return new Typed(value, type);
}

/** Native ClickHouse handle or lazy test-scoped resolver. */
type Handle = runtime.ClickHouseDatabase | (() => runtime.ClickHouseDatabase);

/** Base class providing shared ClickHouse query and execution methods. */
class BaseQueryExecutor {
  /** @internal */
  constructor(
    private readonly handle: Handle,
    private readonly access: runtime.ClickHouseAccess,
  ) {}

  /** Native database handle (resolves to the current test's instance in test mode). */
  protected get impl(): runtime.ClickHouseDatabase {
    return typeof this.handle === 'function' ? this.handle() : this.handle;
  }

  /**
   * HTTP connection string (`http://user:password@host:port/database`) scoped
   * to this handle's access level, compatible with `@clickhouse/client`'s `url`
   * option.
   */
  get connectionString(): string {
    return nativeSync(() => this.impl.connectionString(this.access));
  }

  /**
   * Streams rows from a tagged-template query, binding each `${value}` as a
   * typed server parameter (see {@link Param}). For example,
   * `` query`SELECT * FROM events WHERE id = ${id}` `` sends
   * `SELECT * FROM events WHERE id = {p0:Int64}`. Use {@link typed} to
   * override the inferred type. Iterate results with `for await`.
   */
  async *query<T extends Row = Record<string, any>>(
    strings: TemplateStringsArray,
    ...params: Param[]
  ): AsyncGenerator<T> {
    const {sql, args} = buildQuery(strings, params);
    yield* this.rows<T>(sql, args, undefined);
  }

  /**
   * Streams rows from a raw SQL query with named typed placeholders (such as
   * `{id:UInt64}`) and matching entries in `params`. Iterate results with
   * `for await`.
   *
   * ```ts
   * db.rawQuery('SELECT * FROM events WHERE id = {id:UInt64}', {id: 5});
   * ```
   */
  async *rawQuery<T extends Row = Record<string, any>>(
    sql: string,
    params?: Record<string, Param>,
    options?: QueryOptions,
  ): AsyncGenerator<T> {
    yield* this.rows<T>(sql, namedParams(params), options);
  }

  /** Runs a tagged-template query (like {@link query}) and collects all rows into an array. */
  async queryAll<T extends Row = Record<string, any>>(
    strings: TemplateStringsArray,
    ...params: Param[]
  ): Promise<T[]> {
    const {sql, args} = buildQuery(strings, params);
    return this.all<T>(sql, args, undefined);
  }

  /** Runs a raw query (like {@link rawQuery}) and collects all rows into an array. */
  async rawQueryAll<T extends Row = Record<string, any>>(
    sql: string,
    params?: Record<string, Param>,
    options?: QueryOptions,
  ): Promise<T[]> {
    return this.all<T>(sql, namedParams(params), options);
  }

  /**
   * Runs a tagged-template query (like {@link query}) expecting at most one
   * row. Returns `null` if no rows match, or throws {@link TooManyRowsError}
   * if more than one row is returned.
   */
  async queryRow<T extends Row = Record<string, any>>(
    strings: TemplateStringsArray,
    ...params: Param[]
  ): Promise<T | null> {
    const {sql, args} = buildQuery(strings, params);
    return this.one<T>(sql, args, undefined);
  }

  /**
   * Runs a raw query (like {@link rawQuery}) expecting at most one row.
   * Returns `null` if no rows match, or throws {@link TooManyRowsError} if
   * more than one row is returned.
   */
  async rawQueryRow<T extends Row = Record<string, any>>(
    sql: string,
    params?: Record<string, Param>,
    options?: QueryOptions,
  ): Promise<T | null> {
    return this.one<T>(sql, namedParams(params), options);
  }

  /**
   * Executes a tagged-template statement (binding `${value}` placeholders like
   * {@link query}) and discards any returned rows.
   *
   * @example
   * await db.exec`ALTER TABLE events DELETE WHERE user_id = ${id}`;
   */
  async exec(
    strings: TemplateStringsArray,
    ...params: Param[]
  ): Promise<ExecResult> {
    const {sql, args} = buildQuery(strings, params);
    return this.run(sql, args, undefined);
  }

  /**
   * Executes a raw statement with named typed parameters (like
   * {@link rawQuery}) and discards any returned rows.
   */
  async rawExec(
    sql: string,
    params?: Record<string, Param>,
    options?: QueryOptions,
  ): Promise<ExecResult> {
    return this.run(sql, namedParams(params), options);
  }

  /**
   * Bulk-inserts `rows` into `table` (`table` or `database.table`). Each row
   * is an object or `Map` keyed by column name. Omitted or `undefined` fields
   * use the column's default; `null` inserts `NULL` (or the column default for
   * non-`Nullable` columns).
   *
   * Rows are serialized as JSON, so non-UTF-8 binary strings are not preserved
   * — use a parameterized `INSERT ... VALUES` statement for binary data.
   *
   * @example
   * await db.insert('events', [
   *   {id: 1, name: 'signup', at: new Date()},
   *   {id: 2, name: 'login', at: new Date()},
   * ]);
   */
  async insert<T extends object = Row>(
    table: string,
    rows: readonly T[],
    options?: QueryOptions,
  ): Promise<ExecResult> {
    if (rows.length === 0) {
      return {rowsWritten: 0, bytesWritten: 0, rowsRead: 0, queryId: ''};
    }
    const prepared = rows.map(row =>
      row instanceof Map
        ? new Map([...row].map(([k, v]) => [k, prepare(v)]))
        : Object.fromEntries(
            Object.entries(row).map(([k, v]) => [k, prepare(v)]),
          ),
    );
    const native_ = nativeSync(
      () => new runtime.ClickHouseInsertRows(prepared),
    );
    const summary = await native(
      this.impl.insert(
        this.access,
        table,
        native_,
        settingsOf(options),
        options?.queryId,
        activeCtxBytes(),
      ),
    );
    return execResult(summary);
  }

  private async cursor(
    sql: string,
    args: runtime.ClickHouseParams,
    options: QueryOptions | undefined,
  ): Promise<runtime.ClickHouseCursor> {
    return native(
      this.impl.query(
        this.access,
        sql,
        args,
        settingsOf(options),
        options?.queryId,
        activeCtxBytes(),
      ),
    );
  }

  private async *rows<T>(
    sql: string,
    args: runtime.ClickHouseParams,
    options: QueryOptions | undefined,
  ): AsyncGenerator<T> {
    const cursor = await this.cursor(sql, args, options);
    try {
      while (true) {
        const batch = await native(cursor.next());
        if (batch === null) break;
        for (const row of batch) yield row as T;
      }
    } finally {
      await cursor.close();
    }
  }

  private async all<T>(
    sql: string,
    args: runtime.ClickHouseParams,
    options: QueryOptions | undefined,
  ): Promise<T[]> {
    const cursor = await this.cursor(sql, args, options);
    try {
      const rows: T[] = [];
      while (true) {
        const batch = await native(cursor.next());
        if (batch === null) return rows;
        for (const row of batch) rows.push(row as T);
      }
    } finally {
      await cursor.close();
    }
  }

  private async one<T>(
    sql: string,
    args: runtime.ClickHouseParams,
    options: QueryOptions | undefined,
  ): Promise<T | null> {
    const cursor = await this.cursor(sql, args, options);
    try {
      let first: T | null = null;
      while (true) {
        // Two rows are enough to know there are too many.
        const batch = await native(cursor.next(2));
        if (batch === null) return first;
        for (const row of batch) {
          if (first !== null) throw new TooManyRowsError();
          first = row as T;
        }
      }
    } finally {
      await cursor.close();
    }
  }

  private async run(
    sql: string,
    args: runtime.ClickHouseParams,
    options: QueryOptions | undefined,
  ): Promise<ExecResult> {
    const summary = await native(
      this.impl.exec(
        this.access,
        sql,
        args,
        settingsOf(options),
        options?.queryId,
        activeCtxBytes(),
      ),
    );
    return execResult(summary);
  }
}

/**
 * A scoped query handle safe to pass into application or library code. Obtain
 * one with `read()`, `write()`, or `admin()`. {@link Database} deliberately
 * does not extend `Queryable`.
 */
export abstract class Queryable extends BaseQueryExecutor {
  private readonly queryableBrand = true;
}

/**
 * A ClickHouse database handle scoped to a specific access level recorded by
 * Encore's parser where it is created:
 *
 * - `read()`: `SELECT` and `SHOW` only (writes are rejected by the user's
 *   grants or the `readonly` setting).
 * - `write()`: reads plus `INSERT`, `ALTER ... UPDATE/DELETE`, and lightweight
 *   `DELETE`.
 * - `admin()`: full access including DDL, `TRUNCATE`, and `OPTIMIZE`.
 *
 * Each access level uses its own ClickHouse user, so `connectionString`
 * connects with matching grants.
 */
export class DatabaseRef extends Queryable {
  /** @internal */
  constructor(handle: Handle, access: runtime.ClickHouseAccess) {
    super(handle, access);
  }
}

/**
 * Declares a ClickHouse database. Encore provisions the database, runs its
 * migrations, and returns this handle. Methods called directly on `Database`
 * run with write access; call `read()`, `write()`, or `admin()` to obtain a
 * handle with a specific access level.
 *
 * To reference an existing database without declaring a duplicate, use
 * {@link Database.named}.
 *
 * @example
 * import { Database } from "@encore.dev/sdk/storage/clickhouse";
 *
 * const events = new Database("events", { migrations: "./migrations" });
 *
 * const rows = await events.queryAll`
 *   SELECT name, count() AS n FROM events WHERE at > ${since} GROUP BY name`;
 */
export class Database extends BaseQueryExecutor {
  private readonly handles: Handle;
  private readonly refs = new Map<runtime.ClickHouseAccess, DatabaseRef>();

  constructor(name: string, _cfg?: DatabaseConfig) {
    const handle: Handle = testMode
      ? testHandle(name)
      : runtime.RT.clickhouseDatabase(name);
    super(handle, runtime.ClickHouseAccess.Write);
    this.handles = handle;
  }

  /**
   * References an existing ClickHouse database by name. Use
   * `new Database(name)` to declare a new database.
   */
  static named<name extends string>(name: StringLiteral<name>): Database {
    return new Database(name);
  }

  /** Returns a read-only handle (`SELECT` and `SHOW`). */
  read(): DatabaseRef {
    return this.ref(runtime.ClickHouseAccess.Read);
  }

  /** Returns a read-write handle (`SELECT`, `INSERT`, and mutations). */
  write(): DatabaseRef {
    return this.ref(runtime.ClickHouseAccess.Write);
  }

  /** Returns an admin handle with full access (including DDL). */
  admin(): DatabaseRef {
    return this.ref(runtime.ClickHouseAccess.Admin);
  }

  private ref(access: runtime.ClickHouseAccess): DatabaseRef {
    let ref = this.refs.get(access);
    if (ref === undefined) {
      ref = new DatabaseRef(this.handles, access);
      this.refs.set(access, ref);
    }
    return ref;
  }
}

/** Resolves the ClickHouse handle for `name` in test mode (per-test or process fallback). */
function testHandle(name: string): () => runtime.ClickHouseDatabase {
  let own: runtime.ClickHouseDatabase | undefined;
  return () =>
    currentScope()?.clickhouseDatabase(name) ??
    (own ??= runtime.RT.clickhouseDatabase(name));
}

/** Compiles a tagged template into SQL with `{pN:Type}` placeholders and bound native params. */
function buildQuery(
  strings: TemplateStringsArray,
  params: Param[],
): {sql: string; args: runtime.ClickHouseParams} {
  const names = params.map((_, i) => `p${i}`);
  const args = nativeSync(
    () => new runtime.ClickHouseParams(names, params.map(prepare)),
  );
  const types = args.types();
  let sql = '';
  for (let i = 0; i < strings.length; i++) {
    sql += strings[i];
    if (i < params.length) sql += `{${names[i]}:${types[i]}}`;
  }
  return {sql, args};
}

function namedParams(
  params: Record<string, Param> | undefined,
): runtime.ClickHouseParams {
  const entries = Object.entries(params ?? {});
  return nativeSync(
    () =>
      new runtime.ClickHouseParams(
        entries.map(([name]) => name),
        entries.map(([, value]) => prepare(value)),
      ),
  );
}

/** Converts `Decimal` values (including inside arrays) into explicit `Typed` values for the native layer. */
function prepare(value: unknown): unknown {
  if (value instanceof Decimal) {
    const text = value.toString();
    const dot = text.indexOf('.');
    const scale = dot < 0 ? 0 : Math.min(text.length - dot - 1, 76);
    return new Typed(text, `Decimal(76, ${scale})`);
  }
  if (Array.isArray(value) && value.some(v => v instanceof Decimal)) {
    return value.map(prepare);
  }
  return value;
}

function settingsOf(
  options: QueryOptions | undefined,
): Record<string, string> | undefined {
  const settings = options?.settings;
  if (settings === undefined) return undefined;
  const out: Record<string, string> = {};
  for (const [name, value] of Object.entries(settings)) {
    out[name] =
      typeof value === 'boolean' ? (value ? '1' : '0') : String(value);
  }
  return out;
}

function execResult(s: runtime.ClickHouseSummary): ExecResult {
  return {
    rowsWritten: s.rowsWritten,
    bytesWritten: s.bytesWritten,
    rowsRead: s.rowsRead,
    queryId: s.queryId,
  };
}
