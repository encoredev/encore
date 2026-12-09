import {activeCtxBytes} from '../../internal/otel/index';
import type * as runtime from '../../internal/runtime/mod';
import {openDatabase, testDatabase} from './native';
import {Cmd, decodeReply, encodeBatch, encodeCommand, type Value} from './wire';

/**
 * Where a command runs: on a connection from the database's pool, or on one
 * taken out of it.
 *
 * @internal
 */
export interface Target {
  /**
   * Runs `cmd`, resolving to its reply: the error the server rejected it
   * with, if it did. Rejects if it could not be sent.
   */
  run(cmd: Cmd): Promise<Value>;
  /**
   * Runs `cmds` in one round trip — as a transaction, if `atomic` — resolving
   * to each one's reply. A command the server rejects fails alone. `null` for
   * a transaction that did not run because a watched key changed.
   */
  runAll(cmds: readonly Cmd[], atomic: boolean): Promise<Value[] | null>;
  /** The prefix every key of the database is stored under. */
  prefix(): string | undefined;
  /** The database's native handle. */
  database(): runtime.RedisDatabase;
}

/**
 * The replies of a batch, one per command.
 */
function replies(out: Buffer, cmds: readonly Cmd[]): Value[] {
  const v = decodeReply(out);
  if (!Array.isArray(v) || v.length !== cmds.length) {
    // The batch as a whole was rejected, as a transaction is for a command
    // that could not be queued.
    if (v instanceof Error) throw v;
    throw new Error(
      `redis: ${cmds.length} commands got a reply of another shape`,
    );
  }
  return v;
}

/** A database's pool, its native handle made on first use: in a test, the
 * test's instance of the database. */
export class PoolTarget implements Target {
  private impl?: runtime.RedisDatabase;
  /** Each native handle's key prefix: `null` once known to have none. */
  private readonly keyPrefixes = new WeakMap<
    runtime.RedisDatabase,
    string | null
  >();
  /** A reading target's native handles, by the database's own each was
   * made from. */
  private readonly readers = new WeakMap<
    runtime.RedisDatabase,
    runtime.RedisDatabase
  >();

  /**
   * @param readerOf The target a reading one reads through. Unset, the
   * target reads and writes.
   * @param primary Whether a reading target reads from the primary.
   */
  constructor(
    readonly name: string,
    private readonly readerOf?: PoolTarget,
    private readonly primary = false,
  ) {}

  /**
   * A target on the database for a handle that only reads: from the primary
   * if `primary`, and otherwise from a read replica where the database has a
   * read-only pool on one. The runtime refuses its commands that write.
   */
  reader(primary: boolean): PoolTarget {
    return new PoolTarget(this.name, this, primary);
  }

  database(): runtime.RedisDatabase {
    if (this.readerOf) {
      const own = this.readerOf.database();
      let reader = this.readers.get(own);
      if (!reader) {
        reader = own.reader(this.primary);
        this.readers.set(own, reader);
      }
      return reader;
    }
    return testDatabase(this.name) ?? (this.impl ??= openDatabase(this.name));
  }

  prefix(): string | undefined {
    const db = this.database();
    let prefix = this.keyPrefixes.get(db);
    if (prefix === undefined) {
      prefix = db.keyPrefix() ?? null;
      this.keyPrefixes.set(db, prefix);
    }
    return prefix ?? undefined;
  }

  async run(cmd: Cmd): Promise<Value> {
    const out = await refused(
      this.database().execute(encodeCommand(cmd), activeCtxBytes()),
    );
    return decodeReply(out);
  }

  async runAll(cmds: readonly Cmd[], atomic: boolean): Promise<Value[]> {
    if (cmds.length === 0) return [];
    const out = await refused(
      this.database().executeEach(encodeBatch(cmds), atomic, activeCtxBytes()),
    );
    return replies(out, cmds);
  }
}

/** A connection taken out of a database's pool. */
export class ConnTarget implements Target {
  constructor(
    readonly conn: runtime.RedisConnection,
    private readonly pool: PoolTarget,
  ) {}

  database(): runtime.RedisDatabase {
    return this.pool.database();
  }

  prefix(): string | undefined {
    return this.pool.prefix();
  }

  async run(cmd: Cmd): Promise<Value> {
    const out = await refused(
      this.conn.execute(encodeCommand(cmd), activeCtxBytes()),
    );
    return decodeReply(out);
  }

  async runAll(cmds: readonly Cmd[], atomic: boolean): Promise<Value[] | null> {
    const out = await refused(
      this.conn.executeEach(encodeBatch(cmds), atomic, activeCtxBytes()),
    );
    if (out === null) return null;
    return replies(out, cmds);
  }
}

/**
 * `p`, but a command the runtime refused before sending it rejects with a
 * `TypeError` saying why: one the app named itself that Redis's command table
 * says it may not send as it is, or one that blocks where it would hold up a
 * connection. The runtime reports those as invalid arguments.
 */
async function refused<T>(p: Promise<T>): Promise<T> {
  try {
    return await p;
  } catch (err) {
    if ((err as {code?: unknown})?.code === 'InvalidArg') {
      throw new TypeError(`redis: ${(err as Error).message}`, {cause: err});
    }
    throw err;
  }
}
