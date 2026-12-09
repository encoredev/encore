/**
 * Redis databases. Declare a database at module scope; its connection pool
 * is created on first use and reused thereafter.
 *
 * ```ts
 * import { Database } from "@encore.dev/sdk/storage/redis";
 *
 * const SESSIONS = new Database("sessions");
 *
 * export async function touch(user: string): Promise<string | null> {
 *   await SESSIONS.string.incr(`visits:${user}`, 1);
 *   return SESSIONS.string.get(`name:${user}`).text();
 * }
 * ```
 *
 * Each database is a standalone resource with no clusters or keyspaces to
 * declare; keys are arbitrary strings passed by your code.
 *
 * ## Commands
 *
 * Commands are grouped by data type as properties on the database: `string`,
 * `hash`, `list`, `set`, `sortedSet`, `stream`, `geo`, `bitmap`,
 * `hyperloglog`, `pubsub`, and `generic` (for commands that work on any key).
 * Within each group, methods are named after the underlying Redis command —
 * `get`, `hset`, `zadd`, `xadd` — with descriptive names for variants such as
 * `setEx` and `zrangeWithscores`.
 *
 * Commands with a fixed reply type return it directly (`strlen` returns a
 * number; `sismember` returns a boolean). Commands whose reply format depends
 * on the caller return a {@link ReplyPromise}, which you can decode into the
 * desired type:
 *
 * ```ts
 * const name = await SESSIONS.string.get("name:1").text();
 * const visits = await SESSIONS.string.get("visits:1").number();
 * const fields = await SESSIONS.hash.hgetall("user:1").textMap();
 * ```
 *
 * A missing key decodes as `null`.
 *
 * Always call a command in the same expression that accesses its group. This
 * makes the command visible at the call site so Encore's parser can statically
 * grant each service only the access it uses. Storing or passing a command
 * group obscures how it will be used and results in a compile error — to pass
 * database access around, create a handle instead.
 *
 * Blocking commands — such as `list.blpop`, `sortedSet.bzpopmin`, and
 * `stream.xreadBlock` — run on a dedicated connection so they do not block
 * other calls. A timeout resolves to `null`. Blocking commands cannot be
 * queued in pipelines or transactions, and cannot run on an acquired
 * connection.
 *
 * ## Any command
 *
 * {@link DatabaseRef.command} sends a command that is not covered by the typed
 * command groups, by specifying its name and marking any key arguments:
 *
 * ```ts
 * const freq = await SESSIONS.command("OBJECT").arg("FREQ").key("hot").invoke().number();
 * ```
 *
 * The command name must be a string literal so Encore can statically grant the
 * required access. Before sending the command, the runtime validates it against
 * Redis's command table: every key argument must be passed with `key()`, and
 * commands that reach outside the database, alter a shared connection, or
 * already have dedicated APIs (`MULTI`, `SUBSCRIBE`, `EVAL`, `SCAN`,
 * `FLUSHALL`, …) fail with a `TypeError`. A read-only handle only allows
 * commands that Redis marks as read-only.
 *
 * ## Handles
 *
 * A {@link Database} instance cannot be passed around as a value. To pass
 * database access to other code, create a handle with the permissions that
 * code needs — {@link Database.write}, {@link Database.read}, or
 * {@link Database.readPrimary}. Creating a handle grants the calling service
 * full access at that permission level:
 *
 * ```ts
 * // Library code takes a handle and can only perform the operations it allows.
 * function nameOf(db: ReadOnlyDatabaseRef, user: string) {
 *   return db.string.get(`name:${user}`).text();
 * }
 *
 * export function greet(user: string) {
 *   return nameOf(SESSIONS.read(), user);
 * }
 * ```
 *
 * ## Keys
 *
 * Every key is automatically stored under a database-specific prefix to isolate
 * databases sharing a server. The SDK applies the prefix to every key passed to
 * a command and strips it from every key returned, so application code never
 * sees it. Keep two caveats in mind:
 *
 * - A {@link Script}'s `KEYS` are prefixed automatically, but nothing else in
 *   the script is. Any key referenced directly in script source or `ARGV` is
 *   accessed unprefixed, outside the database's isolation, so always pass keys
 *   through `KEYS`.
 * - {@link DatabaseRef.connectionString} connects without key prefixing, so
 *   external clients will not see keys written by this SDK under the same
 *   names.
 *
 * @module
 */

export {
  Database,
  DatabaseRef,
  ReadOnlyDatabaseRef,
  Pipeline,
  Transaction,
  WatchedTransaction,
  Connection,
} from './database';
export type {DatabaseConfig} from './database';
export type {
  BitmapCommands,
  CommandGroups,
  Commands,
  GenericCommands,
  GeoCommands,
  HashCommands,
  HyperLogLogCommands,
  ListCommands,
  PubsubCommands,
  Queue,
  QueueGroups,
  ReadCommandGroups,
  ReadCommands,
  ScoreBound,
  SetCommands,
  SortedSetCommands,
  StreamCommands,
  StringCommands,
} from './commands';
export type {
  Direction,
  Expiry,
  RadiusOptions,
  ScanOptions,
  SetExpiry,
  SetOptions,
  StreamMaxlen,
  Unit,
} from './options';
export {BatchError, Reply, ReplyPromise} from './reply';
export type {
  FieldValue,
  GeoPosition,
  GeoRadiusResult,
  RedisValue,
  ScoredMember,
  Stream,
  StreamAutoClaim,
  StreamEntry,
  StreamInfo,
  StreamPending,
  Popped,
  PoppedMany,
  PoppedScored,
  PoppedScoredMany,
} from './reply';
export {Script, Invocation, QueuedInvocation} from './script';
export {CommandInvocation, QueuedCommandInvocation} from './command';
export {
  Bitfield,
  BitfieldRo,
  QueuedBitfield,
  QueuedBitfieldRo,
} from './bitfield';
export type {BitOffset, BitfieldType, Overflow} from './bitfield';
export {Message, Subscription} from './pubsub';
export {ServerError} from './wire';
export type {Pairs, RedisArg} from './wire';
