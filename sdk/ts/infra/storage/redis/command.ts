import {Reply, ReplyPromise} from './reply';
import type {Target} from './target';
import {Cmd, type RedisArg} from './wire';

/**
 * The command an app names itself: checked by the runtime against Redis's
 * command table before it is sent.
 *
 * @internal
 */
export function rawCommand(name: string, readOnly: boolean): Cmd {
  const c = new Cmd('', name, !readOnly);
  c.raw = true;
  c.readOnly = readOnly;
  return c;
}

/**
 * Builder for an arbitrary Redis command not covered by the typed command
 * groups, created by `command()`. Pass arguments in order with
 * {@link CommandInvocation.key} and {@link CommandInvocation.arg}, then execute
 * with {@link CommandInvocation.invoke}.
 */
export class CommandInvocation {
  /** @internal */
  constructor(
    private readonly t: Target,
    private readonly c: Cmd,
  ) {}

  /** Appends a key argument, automatically applying the database's key prefix. */
  key(key: string): this {
    this.c.key(key);
    return this;
  }

  /** Appends a non-key argument as-is. */
  arg(arg: RedisArg): this {
    this.c.arg(arg);
    return this;
  }

  /**
   * Sends the command and returns the server's reply. Note that keys returned
   * by pop and stream-read commands have the database's key prefix stripped.
   * Throws a `TypeError` with an explanation if the runtime rejects the
   * command.
   */
  invoke(): ReplyPromise {
    return new ReplyPromise(
      (async () => {
        try {
          return new Reply(await this.t.run(this.c));
        } catch (err) {
          return Reply.failed(err);
        }
      })(),
    );
  }
}

/**
 * Builder for queueing an arbitrary Redis command on a pipeline or transaction.
 */
export class QueuedCommandInvocation {
  /** @internal */
  constructor(
    private readonly queued: Cmd[],
    private readonly c: Cmd,
  ) {}

  /** Appends a key argument, automatically applying the database's key prefix. */
  key(key: string): this {
    this.c.key(key);
    return this;
  }

  /** Appends a non-key argument as-is. */
  arg(arg: RedisArg): this {
    this.c.arg(arg);
    return this;
  }

  /** Appends the command to the pipeline or transaction queue. */
  queue(): void {
    this.queued.push(this.c);
  }
}
