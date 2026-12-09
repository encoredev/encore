import {activeCtxBytes} from '../../internal/otel/index';
import type * as runtime from '../../internal/runtime/mod';
import {StringLiteral} from '../../internal/utils/constraints';
import {
  commandGroups,
  queueGroups,
  readCommandGroups,
  type CommandGroups,
  type QueueGroups,
  type ReadCommandGroups,
} from './commands';
import {
  CommandInvocation,
  QueuedCommandInvocation,
  rawCommand,
} from './command';
import {BatchError, Reply} from './reply';
import {Invocation, QueuedInvocation, Script} from './script';
import {ConnTarget, PoolTarget, type Target} from './target';
import {encodeList, type Cmd, type Value} from './wire';

/**
 * Configuration options for a Redis database. Encore reads this statically
 * from the declaration, so all fields must be literals.
 */
export interface DatabaseConfig {
  /**
   * Whether data must survive restarts and never be evicted. When omitted or
   * `false`, the database acts as a cache and its data may be lost or evicted.
   */
  persistent?: boolean;

  /**
   * Tags that classify the database for policy evaluation, written as string
   * literals (for example, `{data: "pci"}`). Keys and values may contain
   * lowercase letters, digits, `_`, and `-`, up to 63 characters. Keys must
   * start with a letter and cannot start with the reserved prefix `encore`.
   * At most 32 tags are allowed.
   */
  tags?: Record<string, string>;
}

/** The replies of a batch, or the error some of its commands failed with. */
function batchReplies(values: Value[]): Reply[] {
  const replies = values.map(v => new Reply(v));
  const failed = replies.find(r => r.error);
  if (failed) throw new BatchError(replies, failed.error!);
  return replies;
}

/**
 * A read-only handle to a {@link Database}, created by {@link Database.read}
 * or {@link Database.readPrimary}. Safe to pass to other code.
 *
 * Its command groups expose only read-only commands.
 */
// The command groups are assigned in the constructor; this declares them.
// eslint-disable-next-line @typescript-eslint/no-empty-object-type, @typescript-eslint/no-unsafe-declaration-merging
export interface ReadOnlyDatabaseRef extends ReadCommandGroups {}
// eslint-disable-next-line @typescript-eslint/no-unsafe-declaration-merging
export class ReadOnlyDatabaseRef {
  /** @internal */
  constructor(
    private readonly t: PoolTarget,
    groups: ReadCommandGroups,
  ) {
    Object.assign(this, groups);
  }

  /**
   * Prepares an invocation of `script`, which must have been created with
   * {@link Script.readOnly}.
   */
  script(script: Script): Invocation {
    return new Invocation(this.t, script, true);
  }

  /**
   * Prepares an arbitrary Redis command that is not covered by the typed
   * command groups, as described in {@link DatabaseRef.command}. Only commands
   * that Redis marks as read-only are allowed.
   */
  command<N extends string>(name: StringLiteral<N>): CommandInvocation {
    return new CommandInvocation(this.t, rawCommand(name, true));
  }
}

/**
 * A read-write handle to a {@link Database}, created by
 * {@link Database.write}. Safe to pass to other code.
 */
// The command groups are assigned in the constructor; this declares them.
// eslint-disable-next-line @typescript-eslint/no-empty-object-type, @typescript-eslint/no-unsafe-declaration-merging
export interface DatabaseRef extends CommandGroups {}
// eslint-disable-next-line @typescript-eslint/no-unsafe-declaration-merging
export class DatabaseRef {
  /** @internal */
  constructor(
    /** @internal */
    protected readonly t: PoolTarget,
    /** @internal */
    protected readonly groups: CommandGroups,
  ) {
    Object.assign(this, groups);
  }

  /**
   * Creates a pipeline that sends a batch of commands in a single round trip.
   * A pipeline is not a transaction: commands from other clients may run
   * between queued commands, and one failing command does not stop the rest.
   *
   * ```ts
   * const pipe = SESSIONS.pipeline();
   * pipe.string.get("name:1");
   * pipe.string.get("name:2");
   * const [first, second] = await pipe.exec();
   * ```
   */
  pipeline(): Pipeline {
    return new Pipeline(this.t);
  }

  /**
   * Creates a transaction (`MULTI`/`EXEC`) whose queued commands run together
   * without commands from other clients interleaving between them.
   *
   * Nothing is sent until {@link Transaction.exec} is called, so a transaction
   * is never held open while your code awaits other work.
   *
   * ```ts
   * const tx = LEDGER.transaction();
   * tx.string.incr("hits", 1);
   * tx.hash.hset("user:1", "seen", Date.now());
   * const [hits] = await tx.exec();
   * ```
   */
  transaction(): Transaction {
    return new Transaction(this.t);
  }

  /**
   * Acquires a dedicated connection from the pool for operations that must run
   * on the same connection, such as watching keys before a transaction. Return
   * it with {@link Connection.close}, or manage it with `await using`.
   */
  async acquire(): Promise<Connection> {
    const impl = await this.t.database().acquire(activeCtxBytes());
    return new Connection(impl, this.t);
  }

  /**
   * Runs `body` as an optimistic transaction watching `keys`. `body` reads
   * values through the connection and queues writes on the transaction; the
   * transaction commits only if none of `keys` changed in the meantime. If a
   * watched key changes, `body` is retried.
   *
   * ```ts
   * const left = await LEDGER.watch(["balance"], async (conn, tx) => {
   *   const balance = (await conn.string.get("balance").number()) ?? 0;
   *   tx.string.set("balance", balance - 10);
   *   return balance - 10;
   * });
   * ```
   */
  async watch<T>(
    keys: string[],
    body: (conn: Connection, tx: WatchedTransaction) => Promise<T>,
  ): Promise<T> {
    // A key changing this many times in a row is not contention that another
    // attempt will get past.
    const attempts = 64;

    const conn = await this.acquire();
    try {
      for (let i = 0; i < attempts; i++) {
        await conn.watch(...keys);
        const tx = conn.transaction();
        const out = await body(conn, tx);
        if ((await tx.exec()) !== null) return out;
      }
      throw new Error(
        `redis: watched keys kept changing; gave up after ${attempts} attempts`,
      );
    } finally {
      await conn.close();
    }
  }

  /**
   * Prepares an invocation of `script` so you can attach its keys and
   * arguments and then invoke it.
   */
  script(script: Script): Invocation {
    return new Invocation(this.t, script, false);
  }

  /**
   * Prepares an arbitrary Redis command that is not covered by the typed
   * command groups. Pass the command name as a string literal, add its
   * arguments in order (marking keys with `key()`), and then call `invoke()`.
   *
   * ```ts
   * const freq = await SESSIONS.command("OBJECT").arg("FREQ").key("hot").invoke().number();
   * ```
   *
   * Encore reads the command name statically to grant the required access.
   * Before sending the command, the runtime checks it against Redis's command
   * table and throws a `TypeError` if a required key argument was not passed
   * with `key()` (which applies the database's key prefix), or if the command
   * reaches outside the database, modifies a shared connection, or already has
   * a dedicated API (`MULTI`, `SUBSCRIBE`, `EVAL`, `SCAN`, `FLUSHALL`, …).
   * Unknown commands, such as module commands, are sent with their keys as
   * marked.
   */
  command<N extends string>(name: StringLiteral<N>): CommandInvocation {
    return new CommandInvocation(this.t, rawCommand(name, false));
  }

  /**
   * The connection string for connecting to this database from an external
   * client.
   *
   * Note that external clients connect without the database's key prefix, so
   * keys stored by an external client will not match keys read by this SDK
   * under the same names.
   */
  get connectionString(): string {
    return this.t.database().connectionUrl();
  }
}

/**
 * A Redis database backed by a connection pool created on first use.
 *
 * Declare databases at module scope and run commands through their command
 * groups:
 *
 * ```ts
 * import { Database } from "@encore.dev/sdk/storage/redis";
 *
 * const SESSIONS = new Database("sessions");
 *
 * await SESSIONS.string.incr("visits:1", 1);
 * const name = await SESSIONS.string.get("name:1").text();
 * ```
 */
export class Database extends DatabaseRef {
  private reader?: ReadOnlyDatabaseRef;
  private primaryReader?: ReadOnlyDatabaseRef;

  /**
   * Declares a Redis database.
   *
   * Encore reads the name and configuration statically from the declaration, so
   * both must be literals and the database must be declared at module scope.
   *
   * The name must be unique within the Encore application and use kebab-case.
   * Once deployed, never rename it — doing so creates a new database under the
   * new name.
   */
  // eslint-disable-next-line @typescript-eslint/no-unused-vars
  constructor(name: string, cfg?: DatabaseConfig) {
    const t = new PoolTarget(name);
    super(t, commandGroups(t));
  }

  /**
   * References an existing database by name. To declare a new database, use
   * `new Database(...)` instead.
   *
   * The name must be a string literal so Encore can resolve it statically. A
   * referenced database takes no configuration; it is configured where it is
   * declared.
   */
  static named<Name extends string>(name: StringLiteral<Name>): Database {
    return new Database(name);
  }

  /** Returns a read-write handle to the database. */
  write(): DatabaseRef {
    return new DatabaseRef(this.t, this.groups);
  }

  /**
   * Returns a read-only handle to the database. Reads from a read replica when
   * a read-only connection pool is configured, and from the primary server
   * otherwise. Write commands are rejected before being sent. To always read
   * from the primary server, use {@link Database.readPrimary}.
   */
  read(): ReadOnlyDatabaseRef {
    return (this.reader ??= readOnlyRef(this.t.reader(false)));
  }

  /**
   * Returns a read-only handle to the database that always reads from the
   * primary server, even when read replicas are available. Write commands are
   * rejected before being sent.
   */
  readPrimary(): ReadOnlyDatabaseRef {
    return (this.primaryReader ??= readOnlyRef(this.t.reader(true)));
  }
}

function readOnlyRef(t: PoolTarget): ReadOnlyDatabaseRef {
  return new ReadOnlyDatabaseRef(t, readCommandGroups(t));
}

/**
 * A batch of commands sent in a single round trip, created by
 * {@link DatabaseRef.pipeline}. Not a transaction. Queue commands through its
 * command groups (for example, `pipe.string.get(...)`).
 */
// The command groups are assigned in the constructor; this declares them.
// eslint-disable-next-line @typescript-eslint/no-empty-object-type, @typescript-eslint/no-unsafe-declaration-merging
export interface Pipeline extends QueueGroups {}
// eslint-disable-next-line @typescript-eslint/no-unsafe-declaration-merging
export class Pipeline {
  private readonly queued: Cmd[] = [];

  /** @internal */
  constructor(private readonly t: Target) {
    Object.assign(this, queueGroups(this.queued));
  }

  /** The number of commands currently queued. */
  get length(): number {
    return this.queued.length;
  }

  /**
   * Prepares a call to `script` to be queued on this pipeline. Call
   * {@link QueuedInvocation.queue} to append it.
   */
  script(script: Script): QueuedInvocation {
    return new QueuedInvocation(this.queued, script);
  }

  /**
   * Prepares an arbitrary Redis command (see {@link DatabaseRef.command}) to
   * be queued on this pipeline. Call {@link QueuedCommandInvocation.queue} to
   * append it. Blocking commands cannot be queued and will fail the batch.
   */
  command<N extends string>(name: StringLiteral<N>): QueuedCommandInvocation {
    return new QueuedCommandInvocation(this.queued, rawCommand(name, false));
  }

  /**
   * Sends all queued commands and returns their replies in order. If the server
   * rejects any command, throws a {@link BatchError} containing all replies.
   * Clears the pipeline afterwards.
   */
  async exec(): Promise<Reply[]> {
    const values = await this.t.runAll(this.queued.splice(0), false);
    return batchReplies(values ?? []);
  }
}

/**
 * A transaction created by {@link DatabaseRef.transaction}. Commands queued
 * through its command groups execute together without commands from other
 * clients interleaving between them.
 */
// The command groups are assigned in the constructor; this declares them.
// eslint-disable-next-line @typescript-eslint/no-empty-object-type, @typescript-eslint/no-unsafe-declaration-merging
export interface Transaction extends QueueGroups {}
// eslint-disable-next-line @typescript-eslint/no-unsafe-declaration-merging
export class Transaction {
  private readonly queued: Cmd[] = [];

  /** @internal */
  constructor(private readonly t: Target) {
    Object.assign(this, queueGroups(this.queued));
  }

  /** The number of commands currently queued. */
  get length(): number {
    return this.queued.length;
  }

  /**
   * Prepares a call to `script` to be queued on this transaction. Call
   * {@link QueuedInvocation.queue} to append it.
   */
  script(script: Script): QueuedInvocation {
    return new QueuedInvocation(this.queued, script);
  }

  /**
   * Prepares an arbitrary Redis command (see {@link DatabaseRef.command}) to
   * be queued on this transaction. Call {@link QueuedCommandInvocation.queue}
   * to append it. Blocking commands cannot be queued and will fail the batch.
   */
  command<N extends string>(name: StringLiteral<N>): QueuedCommandInvocation {
    return new QueuedCommandInvocation(this.queued, rawCommand(name, false));
  }

  /**
   * Runs all queued commands as a single transaction and returns their replies,
   * matching {@link Pipeline.exec}. If the server rejects a command during
   * execution, the remaining commands still run — Redis does not support
   * rollbacks.
   */
  async exec(): Promise<Reply[]> {
    const values = await this.t.runAll(this.queued.splice(0), true);
    return batchReplies(values ?? []);
  }

  /**
   * Discards the transaction by clearing its queue. Because nothing has been
   * sent yet, there is nothing to undo on the server.
   */
  discard(): void {
    this.queued.splice(0);
  }
}

/**
 * A transaction on a {@link Connection}, created by
 * {@link Connection.transaction}. It aborts without running if any key watched
 * by the connection has changed.
 */
// The command groups are assigned in the constructor; this declares them.
// eslint-disable-next-line @typescript-eslint/no-empty-object-type, @typescript-eslint/no-unsafe-declaration-merging
export interface WatchedTransaction extends QueueGroups {}
// eslint-disable-next-line @typescript-eslint/no-unsafe-declaration-merging
export class WatchedTransaction {
  private readonly queued: Cmd[] = [];

  /** @internal */
  constructor(private readonly t: ConnTarget) {
    Object.assign(this, queueGroups(this.queued));
  }

  /** The number of commands currently queued. */
  get length(): number {
    return this.queued.length;
  }

  /**
   * Prepares a call to `script` to be queued on this transaction. Call
   * {@link QueuedInvocation.queue} to append it.
   */
  script(script: Script): QueuedInvocation {
    return new QueuedInvocation(this.queued, script);
  }

  /**
   * Prepares an arbitrary Redis command (see {@link DatabaseRef.command}) to
   * be queued on this transaction. Call {@link QueuedCommandInvocation.queue}
   * to append it. Blocking commands cannot be queued and will fail the batch.
   */
  command<N extends string>(name: StringLiteral<N>): QueuedCommandInvocation {
    return new QueuedCommandInvocation(this.queued, rawCommand(name, false));
  }

  /**
   * Runs all queued commands as a single transaction and returns their replies
   * (as in {@link Transaction.exec}), or `null` if a watched key changed (in
   * which case none of the commands ran). Either way, all watches on the
   * connection are cleared afterwards.
   */
  async exec(): Promise<Reply[] | null> {
    const values = await this.t.runAll(this.queued.splice(0), true);
    return values === null ? null : batchReplies(values);
  }
}

/**
 * A dedicated connection acquired from a database's pool via
 * {@link DatabaseRef.acquire}. Commands run sequentially through its command
 * groups. Return it to the pool with {@link Connection.close}.
 */
// The command groups are assigned in the constructor; this declares them.
// eslint-disable-next-line @typescript-eslint/no-empty-object-type, @typescript-eslint/no-unsafe-declaration-merging
export interface Connection extends CommandGroups {}
// eslint-disable-next-line @typescript-eslint/no-unsafe-declaration-merging
export class Connection implements AsyncDisposable {
  private readonly t: ConnTarget;

  /** @internal */
  constructor(
    private readonly impl: runtime.RedisConnection,
    pool: PoolTarget,
  ) {
    this.t = new ConnTarget(impl, pool);
    Object.assign(this, commandGroups(this.t));
  }

  /**
   * Watches `keys` for changes. A subsequent {@link Connection.transaction}
   * will abort without running if any watched key changes before `exec()`.
   */
  async watch(...keys: string[]): Promise<void> {
    await this.impl.watch(encodeList(keys), activeCtxBytes());
  }

  /** Stops watching all keys on this connection. */
  async unwatch(): Promise<void> {
    await this.impl.unwatch(activeCtxBytes());
  }

  /**
   * Creates a transaction on this connection that depends on its watched keys.
   */
  transaction(): WatchedTransaction {
    return new WatchedTransaction(this.t);
  }

  /**
   * Creates a pipeline that sends a batch of commands in a single round trip
   * on this connection.
   */
  pipeline(): Pipeline {
    return new Pipeline(this.t);
  }

  /** Prepares an invocation of `script` on this connection. */
  script(script: Script): Invocation {
    return new Invocation(this.t, script, false);
  }

  /**
   * Prepares an arbitrary Redis command on this connection (see
   * {@link DatabaseRef.command}). Blocking commands are not allowed on an
   * acquired connection.
   */
  command<N extends string>(name: StringLiteral<N>): CommandInvocation {
    return new CommandInvocation(this.t, rawCommand(name, false));
  }

  /**
   * Returns the connection to its pool, automatically unwatching any keys that
   * are still watched.
   */
  async close(): Promise<void> {
    await this.impl.release();
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.close();
  }
}
