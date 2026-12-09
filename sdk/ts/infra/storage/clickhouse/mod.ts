/**
 * ClickHouse databases. Declare a database at module scope with its migrations
 * directory; Encore provisions it, runs migrations, and grants each service
 * the access level its code uses.
 *
 * ```ts
 * import { Database } from "@encore.dev/sdk/storage/clickhouse";
 *
 * const EVENTS = new Database("events", { migrations: "./migrations" });
 *
 * await EVENTS.insert("events", [{ id: 1, name: "signup", at: new Date() }]);
 * const counts = await EVENTS.read().queryAll<{ name: string; n: number }>`
 *   SELECT name, count() AS n FROM events WHERE at > ${since} GROUP BY name`;
 * ```
 *
 * Parameters are always bound on the server rather than interpolated into SQL:
 * tagged-template `${value}` placeholders become `{p0:Type}` using the inferred
 * ClickHouse type (override with {@link typed}), while the `raw*` methods take
 * SQL with named typed placeholders (e.g. `{id:UInt64}`) and a params object.
 *
 * ClickHouse calls are stateless — there are no transactions or sessions, so
 * temporary tables and `SET` do not persist across calls. Pass per-query
 * settings via {@link QueryOptions.settings} instead.
 *
 * @module
 */
export {Database, DatabaseRef, Queryable, Typed, typed} from './database';
export {DatabaseError, TooManyRowsError} from './errors';
export type {
  DatabaseConfig,
  ExecResult,
  Param,
  QueryOptions,
  Row,
  SettingValue,
} from './database';
export type {ErrorKind} from './errors';
