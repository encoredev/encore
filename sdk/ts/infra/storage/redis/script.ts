import {createHash} from 'node:crypto';

import {Reply, ReplyPromise} from './reply';
import type {Target} from './target';
import {Cmd, ServerError, type RedisArg} from './wire';

/**
 * A Lua script executed on a Redis database, declared at module scope.
 *
 * ```ts
 * import { Database, Script } from "@encore.dev/sdk/storage/redis";
 *
 * const LOCKS = new Database("locks");
 *
 * const RELEASE = new Script(`
 *   if redis.call("get", KEYS[1]) == ARGV[1] then
 *     return redis.call("del", KEYS[1])
 *   end
 *   return 0
 * `);
 *
 * async function release(job: string, token: string): Promise<boolean> {
 *   const released = await LOCKS.script(RELEASE).key(`lock:${job}`).arg(token).invoke().bool();
 *   return released === true;
 * }
 * ```
 *
 * Only keys passed through `KEYS` via {@link Invocation.key} receive the
 * database's key prefix. The script's source and `ARGV` are sent unmodified,
 * and Redis does not restrict scripts to `KEYS`: any key referenced in another
 * way accesses the server's unprefixed keyspace outside this database's
 * isolation (potentially colliding with another database on the same server).
 * Always pass every key a script accesses through `KEYS`.
 */
export class Script {
  /** The Lua source code of the script. */
  readonly source: string;
  /** Whether the script is read-only (see {@link Script.readOnly}). */
  readonly isReadOnly: boolean = false;
  /** The source's SHA-1, which the server caches the script under. */
  private readonly hash: string;

  /** Declares a Redis Lua script. */
  constructor(source: string) {
    this.source = source;
    this.hash = createHash('sha1').update(source).digest('hex');
  }

  /**
   * Declares a read-only Lua script. Redis rejects any write attempts during
   * execution, which allows the script to run on read-only database handles.
   */
  static readOnly(source: string): Script {
    const script = new Script(source);
    (script as {isReadOnly: boolean}).isReadOnly = true;
    return script;
  }

  /**
   * The command that runs the script: by its hash, which the server has if
   * it has run it before, or by its source.
   *
   * @internal
   */
  command(
    byHash: boolean,
    keys: readonly string[],
    args: readonly RedisArg[],
  ): Cmd {
    const name = (byHash ? 'EVALSHA' : 'EVAL') + (this.isReadOnly ? '_RO' : '');
    return new Cmd('script', name, !this.isReadOnly)
      .arg(byHash ? this.hash : this.source)
      .arg(keys.length)
      .keys(keys)
      .argsOf(args);
  }
}

/**
 * Builder for invoking a {@link Script}. Attach keys and arguments, then call
 * {@link Invocation.invoke}.
 */
export class Invocation {
  private readonly keys: string[] = [];
  private readonly args: RedisArg[] = [];

  /** @internal */
  constructor(
    private readonly t: Target,
    private readonly script: Script,
    /** Whether the handle it was made from can only read. */
    private readonly readOnly: boolean,
  ) {}

  /** Appends a key to the script's `KEYS` array, applying the database's key prefix. */
  key(key: string): this {
    this.keys.push(key);
    return this;
  }

  /** Appends an argument to the script's `ARGV` array. */
  arg(arg: RedisArg): this {
    this.args.push(arg);
    return this;
  }

  /** Executes the script and returns its reply. */
  invoke(): ReplyPromise {
    return new ReplyPromise(this.run());
  }

  private async run(): Promise<Reply> {
    try {
      if (this.readOnly && !this.script.isReadOnly) {
        throw new Error(
          'redis: read-only handles can only run scripts declared with Script.readOnly',
        );
      }
      const reply = await this.t.run(
        this.script.command(true, this.keys, this.args),
      );
      // The server has not seen the script: send it, which also caches it.
      if (reply instanceof ServerError && reply.code === 'NOSCRIPT') {
        return new Reply(
          await this.t.run(this.script.command(false, this.keys, this.args)),
        );
      }
      return new Reply(reply);
    } catch (err) {
      return Reply.failed(err);
    }
  }
}

/**
 * Builder for queueing a {@link Script} invocation on a pipeline or
 * transaction.
 */
export class QueuedInvocation {
  private readonly keys: string[] = [];
  private readonly args: RedisArg[] = [];

  /** @internal */
  constructor(
    private readonly queued: Cmd[],
    private readonly script: Script,
  ) {}

  /** Appends a key to the script's `KEYS` array, applying the database's key prefix. */
  key(key: string): this {
    this.keys.push(key);
    return this;
  }

  /** Appends an argument to the script's `ARGV` array. */
  arg(arg: RedisArg): this {
    this.args.push(arg);
    return this;
  }

  /**
   * Appends the script invocation to the pipeline or transaction queue. Queued
   * scripts are sent by source rather than hash, because a batch cannot pause
   * midway to upload a script the server has not cached.
   */
  queue(): void {
    this.queued.push(this.script.command(false, this.keys, this.args));
  }
}
