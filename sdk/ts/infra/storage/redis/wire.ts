/**
 * Commands as they cross to the native runtime, and replies as they come back:
 * the encoding `encore_sdk_core::cache::wire` documents. A command marks which
 * of its arguments are keys, which is what lets the runtime prefix them with
 * the database's own.
 *
 * @internal
 * @module
 */

/** A value that can be passed to Redis as an argument: text, bytes, or a number. */
export type RedisArg = string | number | bigint | Buffer | Uint8Array;

/** Key-value or field-value pairs passed as a plain object or a `ReadonlyMap`. */
export type Pairs<V> = Record<string, V> | ReadonlyMap<string, V>;

/** One argument of a command. */
interface Arg {
  key: boolean;
  value: Buffer;
}

/** A command being built: the arguments in order, the keys among them marked. */
export class Cmd {
  readonly args: Arg[] = [];
  /**
   * Whether the app named the command itself, with `command()`: the runtime
   * then checks it against Redis's command table before sending it.
   */
  raw = false;
  /** Whether it is sent through a handle that can only read. */
  readOnly = false;

  /** A command Redis calls `name`, traced as `operation`. */
  constructor(
    readonly operation: string,
    readonly name: string,
    readonly write: boolean,
  ) {}

  /** Appends a key: an argument the database's key prefix applies to. */
  key(key: string): this {
    this.args.push({key: true, value: Buffer.from(key, 'utf8')});
    return this;
  }

  /** Appends several keys. */
  keys(keys: readonly string[]): this {
    for (const key of keys) this.key(key);
    return this;
  }

  /**
   * Appends keys preceded by how many there are, as the commands that take a
   * variable number of keys before their other arguments want them.
   */
  numkeys(keys: readonly string[]): this {
    return this.arg(keys.length).keys(keys);
  }

  /** Appends an argument that is not a key. */
  arg(value: RedisArg): this {
    this.args.push({key: false, value: toArg(value, this.operation)});
    return this;
  }

  /** Appends several arguments that are not keys. */
  argsOf(values: readonly RedisArg[]): this {
    for (const value of values) this.arg(value);
    return this;
  }

  /** Appends each key and its value: `MSET`'s. */
  pairs(items: Pairs<RedisArg>): this {
    for (const [key, value] of entries(items)) this.key(key).arg(value);
    return this;
  }

  /** Appends each field and its value, neither a key. */
  fields(items: Pairs<RedisArg>): this {
    for (const [field, value] of entries(items)) this.arg(field).arg(value);
    return this;
  }

  /** Appends each member's score, then the member: `ZADD`'s. */
  scores(items: Pairs<number>): this {
    for (const [member, score] of entries(items)) this.arg(score).arg(member);
    return this;
  }

  /** A copy, to append more arguments to. */
  clone(): Cmd {
    const out = new Cmd(this.operation, this.name, this.write);
    out.args.push(...this.args);
    out.raw = this.raw;
    out.readOnly = this.readOnly;
    return out;
  }
}

function entries<V>(items: Pairs<V>): Iterable<[string, V]> {
  return items instanceof Map ? items : Object.entries(items);
}

/**
 * `value` as the bytes Redis is sent. Bytes are copied: a queued command is
 * encoded only when its batch runs, and must send what it was given.
 */
export function toArg(value: unknown, operation: string): Buffer {
  if (typeof value === 'string') return Buffer.from(value, 'utf8');
  if (value instanceof Uint8Array) return Buffer.from(value);
  if (typeof value === 'bigint') return Buffer.from(value.toString(), 'ascii');
  if (typeof value === 'number') {
    // Redis spells the infinities its own way, and has no NaN.
    if (value === Infinity) return Buffer.from('+inf');
    if (value === -Infinity) return Buffer.from('-inf');
    if (Number.isNaN(value)) {
      throw new TypeError(
        `redis: ${operation}: cannot send NaN as an argument`,
      );
    }
    return Buffer.from(String(value), 'ascii');
  }
  throw new TypeError(
    `redis: ${operation}: cannot send ${describe(value)} as an argument; ` +
      `expected a string, number, bigint, or Buffer`,
  );
}

function describe(value: unknown): string {
  if (value === null) return 'null';
  if (Array.isArray(value)) return 'an array';
  return `a ${typeof value}`;
}

/** Writes the encodings, sized ahead so that each is one allocation. */
class Writer {
  private buf: Buffer;
  private at = 0;

  constructor(size: number) {
    this.buf = Buffer.allocUnsafe(size);
  }

  u8(n: number) {
    this.buf.writeUInt8(n, this.at);
    this.at += 1;
  }

  u32(n: number) {
    this.buf.writeUInt32LE(n, this.at);
    this.at += 4;
  }

  bytes(b: Buffer) {
    this.u32(b.length);
    b.copy(this.buf, this.at);
    this.at += b.length;
  }

  done(): Buffer {
    return this.buf;
  }
}

function commandSize(cmd: Cmd): number {
  let size =
    1 +
    4 +
    Buffer.byteLength(cmd.operation) +
    4 +
    Buffer.byteLength(cmd.name) +
    4;
  for (const arg of cmd.args) size += 1 + 4 + arg.value.length;
  return size;
}

function writeCommand(w: Writer, cmd: Cmd) {
  w.u8((cmd.write ? 1 : 0) | (cmd.raw ? 2 : 0) | (cmd.readOnly ? 4 : 0));
  w.bytes(Buffer.from(cmd.operation, 'utf8'));
  w.bytes(Buffer.from(cmd.name, 'utf8'));
  w.u32(cmd.args.length);
  for (const arg of cmd.args) {
    w.u8(arg.key ? 1 : 0);
    w.bytes(arg.value);
  }
}

/** The encoding of one command. */
export function encodeCommand(cmd: Cmd): Buffer {
  const w = new Writer(commandSize(cmd));
  writeCommand(w, cmd);
  return w.done();
}

/** The encoding of a batch of commands. */
export function encodeBatch(cmds: readonly Cmd[]): Buffer {
  let size = 4;
  for (const cmd of cmds) size += commandSize(cmd);
  const w = new Writer(size);
  w.u32(cmds.length);
  for (const cmd of cmds) writeCommand(w, cmd);
  return w.done();
}

/** The encoding of a list of keys or channels. */
export function encodeList(items: readonly string[]): Buffer {
  const bufs = items.map(item => Buffer.from(item, 'utf8'));
  const w = new Writer(4 + bufs.reduce((n, b) => n + 4 + b.length, 0));
  w.u32(bufs.length);
  for (const b of bufs) w.bytes(b);
  return w.done();
}

/**
 * Error returned when the Redis server rejects a command.
 */
export class ServerError extends Error {
  /**
   * The raw error message returned by Redis (for example,
   * `WRONGTYPE Operation against a key holding the wrong kind of value`).
   */
  readonly serverMessage: string;

  constructor(message: string) {
    super(`redis: ${message}`);
    this.serverMessage = message;
    Object.defineProperty(this, 'name', {
      value: 'ServerError',
      enumerable: false,
      configurable: true,
    });
    Object.setPrototypeOf(this, ServerError.prototype);
  }

  /** The Redis error code: the first word of `serverMessage` (for example, `WRONGTYPE`). */
  get code(): string {
    const space = this.serverMessage.indexOf(' ');
    return space < 0 ? this.serverMessage : this.serverMessage.slice(0, space);
  }
}

/** A map reply, its keys and values in the order the server sent them. */
export class MapReply {
  constructor(readonly entries: [Value, Value][]) {}
}

/** A simple string reply, `OK` among them. */
export class Status {
  constructor(readonly text: string) {}
}

/**
 * A reply as it was decoded: `null` (nil), a `bigint` (an integer, or a big
 * number), a `number` (a double), a `boolean`, a `Buffer` (a bulk string), a
 * {@link Status}, an array (an array or a set), {@link MapReply} (a map), or a
 * {@link ServerError}.
 */
export type Value =
  | null
  | bigint
  | number
  | boolean
  | Buffer
  | Status
  | Value[]
  | MapReply
  | ServerError;

const malformed = () => new Error('redis: malformed reply');

/** Decodes an encoded reply. */
export function decodeReply(buf: Buffer): Value {
  let at = 0;
  const need = (n: number) => {
    if (at + n > buf.length) throw malformed();
  };
  const u32 = () => {
    need(4);
    const n = buf.readUInt32LE(at);
    at += 4;
    return n;
  };
  const bytes = () => {
    const n = u32();
    need(n);
    // A copy: the reply's buffer is not the caller's to keep alive.
    const out = Buffer.from(buf.subarray(at, at + n));
    at += n;
    return out;
  };
  const value = (): Value => {
    need(1);
    const tag = buf.readUInt8(at);
    at += 1;
    switch (tag) {
      case 0:
        return null;
      case 1: {
        need(8);
        const n = buf.readBigInt64LE(at);
        at += 8;
        return n;
      }
      case 2:
        return bytes();
      case 3:
        return new Status(bytes().toString('utf8'));
      case 4:
      case 6: {
        const n = u32();
        const items: Value[] = [];
        for (let i = 0; i < n; i++) items.push(value());
        return items;
      }
      case 5: {
        const n = u32();
        const pairs: [Value, Value][] = [];
        for (let i = 0; i < n; i++) pairs.push([value(), value()]);
        return new MapReply(pairs);
      }
      case 7: {
        need(8);
        const n = buf.readDoubleLE(at);
        at += 8;
        return n;
      }
      case 8: {
        need(1);
        const b = buf.readUInt8(at) !== 0;
        at += 1;
        return b;
      }
      case 9:
        return new ServerError(bytes().toString('utf8'));
      case 10:
        return BigInt(bytes().toString('ascii'));
      default:
        throw malformed();
    }
  };
  const out = value();
  if (at !== buf.length) throw malformed();
  return out;
}
