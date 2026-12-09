import {MapReply, ServerError, Status, Value} from './wire';

/**
 * A Redis reply decoded into plain JavaScript values, as returned by
 * {@link Reply.value}. Strings decode to UTF-8 text, integers decode to
 * `number` (or `bigint` when outside the safe integer range), and maps decode
 * to prototype-less objects keyed by their string keys.
 */
export type RedisValue =
  | null
  | string
  | number
  | bigint
  | boolean
  | RedisValue[]
  | {[key: string]: RedisValue};

/** A sorted set member along with its score. */
export interface ScoredMember {
  member: string;
  score: number;
}

/** A hash field along with its value. */
export interface FieldValue {
  field: string;
  value: string;
}

/** A stream entry containing its ID and field-value pairs. */
export interface StreamEntry {
  id: string;
  fields: Record<string, string>;
}

/** Entries read from a single stream. */
export interface Stream {
  key: string;
  entries: StreamEntry[];
}

/**
 * Summary of pending (unacknowledged) entries for a consumer group, as
 * returned by `xpending`.
 */
export interface StreamPending {
  /** Number of pending entries. */
  count: number;
  /** Lowest pending entry ID, or `null` if no entries are pending. */
  lowest: string | null;
  /** Highest pending entry ID, or `null` if no entries are pending. */
  highest: string | null;
  /** Consumers with pending entries and the pending count for each. */
  consumers: {name: string; pending: number}[];
}

/** Metadata about a stream, as returned by `xinfoStream`. */
export interface StreamInfo {
  length: number;
  radixTreeKeys: number;
  radixTreeNodes: number;
  groups: number;
  lastGeneratedId: string;
  /** The first entry in the stream, or `null` if the stream is empty. */
  firstEntry: StreamEntry | null;
  /** The last entry in the stream, or `null` if the stream is empty. */
  lastEntry: StreamEntry | null;
}

/** Result of an `xautoclaim` command. */
export interface StreamAutoClaim {
  /**
   * The cursor ID to pass as the starting point for the next call, or `"0-0"`
   * when the pending entries scan is complete.
   */
  next: string;
  /** The entries successfully claimed by the consumer. */
  claimed: StreamEntry[];
  /** IDs of pending entries that no longer exist in the stream. */
  deleted: string[];
}

/**
 * Result of a blocking pop of a single element: the source key (with the
 * database's prefix stripped) and the popped element.
 */
export interface Popped {
  key: string;
  value: Reply;
}

/** Result of a blocking pop of multiple elements, in the order they were popped. */
export interface PoppedMany {
  key: string;
  values: Reply[];
}

/** Result of a blocking pop of a single sorted set member. */
export interface PoppedScored {
  key: string;
  member: Reply;
  score: number;
}

/** Result of a blocking pop of multiple sorted set members. */
export interface PoppedScoredMany {
  key: string;
  members: {member: Reply; score: number}[];
}

/** Geographic coordinates (longitude and latitude). */
export interface GeoPosition {
  longitude: number;
  latitude: number;
}

/** A member matched by a geo radius search, with any requested metadata. */
export interface GeoRadiusResult {
  name: string;
  /** Distance from the search center (present when `withDist` is enabled). */
  dist?: number;
  /** Geohash integer of the member (present when `withHash` is enabled). */
  hash?: bigint;
  /** Coordinates of the member (present when `withCoord` is enabled). */
  coord?: GeoPosition;
}

function kindOf(v: Value): string {
  if (v === null) return 'nil';
  if (typeof v === 'bigint') return 'integer';
  if (typeof v === 'number') return 'double';
  if (typeof v === 'boolean') return 'boolean';
  if (Buffer.isBuffer(v)) return 'bulk string';
  if (v instanceof Status) return 'status';
  if (Array.isArray(v)) return 'array';
  if (v instanceof MapReply) return 'map';
  return 'error';
}

function typeErr(v: Value, want: string): Error {
  return new TypeError(`redis: cannot read a ${kindOf(v)} reply as ${want}`);
}

/** Throws `v` if it is an error. */
function ok(v: Value): Exclude<Value, ServerError> {
  if (v instanceof ServerError) throw v;
  return v;
}

export function textOf(v: Value): string {
  v = ok(v);
  if (Buffer.isBuffer(v)) return v.toString('utf8');
  if (v instanceof Status) return v.text;
  if (typeof v === 'bigint' || typeof v === 'number') return String(v);
  throw typeErr(v, 'text');
}

export function numberOf(v: Value): number {
  v = ok(v);
  if (typeof v === 'number') return v;
  if (typeof v === 'bigint') return Number(v);
  if (Buffer.isBuffer(v) || v instanceof Status) {
    const text = textOf(v);
    // How Redis spells what it replies as a string.
    if (text === 'inf' || text === '+inf') return Infinity;
    if (text === '-inf') return -Infinity;
    const n = Number(text);
    if (text.trim() === '' || Number.isNaN(n)) {
      throw new TypeError(`redis: ${JSON.stringify(text)} is not a number`);
    }
    return n;
  }
  throw typeErr(v, 'a number');
}

function bigintOf(v: Value): bigint {
  v = ok(v);
  if (typeof v === 'bigint') return v;
  if (Buffer.isBuffer(v) || v instanceof Status) {
    const text = textOf(v);
    try {
      return BigInt(text);
    } catch {
      throw new TypeError(`redis: ${JSON.stringify(text)} is not an integer`);
    }
  }
  throw typeErr(v, 'an integer');
}

function boolOf(v: Value): boolean {
  v = ok(v);
  if (typeof v === 'boolean') return v;
  if (typeof v === 'bigint') return v !== 0n;
  if (v instanceof Status) return v.text === 'OK';
  if (Buffer.isBuffer(v)) {
    switch (v.toString('utf8')) {
      case '1':
      case 'true':
        return true;
      case '0':
      case 'false':
        return false;
    }
    throw new TypeError(
      `redis: ${JSON.stringify(v.toString())} is not a boolean`,
    );
  }
  throw typeErr(v, 'a boolean');
}

/** An array reply's elements; a map's keys and values in turn; none for nil. */
export function arrayOf(v: Value): Value[] {
  v = ok(v);
  if (v === null) return [];
  if (Array.isArray(v)) return v;
  // A map read as an array is its keys and values in turn, as RESP2 sends one.
  if (v instanceof MapReply) return v.entries.flat();
  throw typeErr(v, 'an array');
}

function plain(v: Value): RedisValue {
  v = ok(v);
  if (Buffer.isBuffer(v)) return v.toString('utf8');
  if (v instanceof Status) return v.text;
  if (typeof v === 'bigint') {
    return v >= BigInt(Number.MIN_SAFE_INTEGER) &&
      v <= BigInt(Number.MAX_SAFE_INTEGER)
      ? Number(v)
      : v;
  }
  if (Array.isArray(v)) return v.map(plain);
  if (v instanceof MapReply) {
    const out = dict<RedisValue>();
    for (const [k, item] of v.entries) out[textOf(k)] = plain(item);
    return out;
  }
  return v;
}

/**
 * An object to hold the fields of a reply under their names. It has no
 * prototype, so a field named `__proto__` is a field like any other, and one
 * named `constructor` is not there unless the reply holds it.
 */
function dict<V>(): Record<string, V> {
  return Object.create(null) as Record<string, V>;
}

function textMapOf(v: Value): Record<string, string> {
  const items = arrayOf(v);
  if (items.length % 2 !== 0) {
    throw new TypeError(
      `redis: expected an even number of elements for key-value pairs, got ${items.length}`,
    );
  }
  const out = dict<string>();
  for (let i = 0; i < items.length; i += 2) {
    out[textOf(items[i])] = textOf(items[i + 1]);
  }
  return out;
}

/** The members of a sorted set with their scores, nested in pairs or flat. */
export function scoredMembersOf(items: Value[]): ScoredMember[] {
  // RESP3 sends each member as a pair; RESP2 sends them flat, in turn.
  if (items.length > 0 && Array.isArray(items[0])) {
    return items.map(item => {
      if (!Array.isArray(item) || item.length !== 2) {
        throw typeErr(item, 'a member and its score');
      }
      return {member: textOf(item[0]), score: numberOf(item[1])};
    });
  }
  if (items.length % 2 !== 0) {
    throw new TypeError(
      `redis: expected an even number of elements for members and scores, got ${items.length}`,
    );
  }
  const out: ScoredMember[] = [];
  for (let i = 0; i < items.length; i += 2) {
    out.push({member: textOf(items[i]), score: numberOf(items[i + 1])});
  }
  return out;
}

function streamEntryOf(v: Value): StreamEntry {
  const parts = arrayOf(v);
  if (parts.length !== 2) throw typeErr(v, 'a stream entry');
  return {id: textOf(parts[0]), fields: textMapOf(parts[1])};
}

function geoPositionOf(v: Value): GeoPosition {
  const parts = arrayOf(v);
  if (parts.length !== 2) throw typeErr(v, 'a position');
  return {longitude: numberOf(parts[0]), latitude: numberOf(parts[1])};
}

/**
 * A Redis command reply, or the error the command failed with. Decode it into
 * the expected type using methods such as {@link Reply.text},
 * {@link Reply.number}, or {@link Reply.textMap}. Every accessor throws if the
 * command failed and returns `null` for a nil reply.
 */
export class Reply {
  /** @internal */
  constructor(
    private readonly reply: Value,
    private readonly err?: Error,
  ) {}

  /** @internal A reply for a command that could not be sent. */
  static failed(err: unknown): Reply {
    return new Reply(null, err instanceof Error ? err : new Error(String(err)));
  }

  /** The error the command failed with, if any. A nil reply is not an error. */
  get error(): Error | undefined {
    return (
      this.err ?? (this.reply instanceof ServerError ? this.reply : undefined)
    );
  }

  /** Returns `true` if the command succeeded and returned nil. */
  isNull(): boolean {
    return !this.err && this.reply === null;
  }

  /** The reply, or the error it failed with, thrown. */
  private get v(): Value {
    if (this.err) throw this.err;
    return this.reply;
  }

  /** Decodes the reply as plain JavaScript values. */
  value(): RedisValue {
    return plain(this.v);
  }

  /** Decodes the reply as UTF-8 text (or stringified digits for a number). */
  text(): string | null {
    return this.v === null ? null : textOf(this.v);
  }

  /** Returns the reply as raw bytes. */
  bytes(): Buffer | null {
    const v = ok(this.v);
    if (v === null) return null;
    return Buffer.isBuffer(v) ? v : Buffer.from(textOf(v), 'utf8');
  }

  /**
   * Decodes the reply as a number, parsing numeric strings if necessary.
   * Integers outside the safe integer range lose precision; use
   * {@link Reply.bigint} for exact 64-bit integers.
   */
  number(): number | null {
    return this.v === null ? null : numberOf(this.v);
  }

  /** Decodes the reply as a `bigint`, parsing numeric strings if necessary. */
  bigint(): bigint | null {
    return this.v === null ? null : bigintOf(this.v);
  }

  /** Decodes the reply as a boolean (non-zero integers and `"OK"` are `true`). */
  bool(): boolean | null {
    return this.v === null ? null : boolOf(this.v);
  }

  /** Decodes the reply as UTF-8 text and parses it as JSON. */
  json<T = unknown>(): T | null {
    const text = this.text();
    return text === null ? null : (JSON.parse(text) as T);
  }

  /** Decodes an array reply as an array of {@link Reply} instances. */
  replies(): Reply[] {
    return arrayOf(this.v).map(item => new Reply(item));
  }

  /**
   * Decodes an array reply as strings. Throws if any element is nil; use
   * {@link Reply.optionalTexts} to preserve missing elements as `null`.
   */
  texts(): string[] {
    return arrayOf(this.v).map(item => {
      if (item === null)
        throw new TypeError('redis: cannot read a nil element as text');
      return textOf(item);
    });
  }

  /**
   * Decodes an array reply as strings, mapping nil elements to `null` (as
   * returned by `mget` and `hmget` for missing keys or fields).
   */
  optionalTexts(): (string | null)[] {
    return arrayOf(this.v).map(item => (item === null ? null : textOf(item)));
  }

  /** Decodes an array reply as numbers. */
  numbers(): number[] {
    return arrayOf(this.v).map(numberOf);
  }

  /** Decodes an array reply as booleans. */
  bools(): boolean[] {
    return arrayOf(this.v).map(boolOf);
  }

  /**
   * Decodes a map reply (or flat array of key-value pairs, as returned by
   * `hgetall`) into a prototype-less object so keys like `__proto__` are
   * handled safely.
   */
  textMap(): Record<string, string> {
    return textMapOf(this.v);
  }

  /**
   * Decodes sorted set members with their scores, as returned by
   * `zrangeWithscores` and `zpopmin`.
   */
  scoredMembers(): ScoredMember[] {
    return scoredMembersOf(arrayOf(this.v));
  }

  /**
   * Decodes stream entries, as returned by `xrange`, `xrevrange`, and
   * `xclaim`.
   */
  streamEntries(): StreamEntry[] {
    return arrayOf(this.v).map(streamEntryOf);
  }

  /**
   * Decodes entries grouped by stream, as returned by `xread` and
   * `xreadGroup`. Returns an empty array if no entries were read.
   */
  streams(): Stream[] {
    const v = ok(this.v);
    if (v === null) return [];
    const pairs: [Value, Value][] =
      v instanceof MapReply
        ? v.entries
        : arrayOf(v).map(item => {
            const parts = arrayOf(item);
            if (parts.length !== 2)
              throw typeErr(item, 'a stream and its entries');
            return [parts[0], parts[1]];
          });
    return pairs.map(([key, entries]) => ({
      key: textOf(key),
      entries: arrayOf(entries).map(streamEntryOf),
    }));
  }

  /** Decodes a pending-entries summary returned by `xpending`. */
  streamPending(): StreamPending {
    const parts = arrayOf(this.v);
    if (parts.length !== 4) throw typeErr(this.v, 'a pending summary');
    const count = numberOf(parts[0]);
    if (count === 0) return {count, lowest: null, highest: null, consumers: []};
    return {
      count,
      lowest: textOf(parts[1]),
      highest: textOf(parts[2]),
      consumers: arrayOf(parts[3]).map(c => {
        const pair = arrayOf(c);
        if (pair.length !== 2) throw typeErr(c, 'a consumer and its count');
        return {name: textOf(pair[0]), pending: numberOf(pair[1])};
      }),
    };
  }

  /** Decodes stream metadata returned by `xinfoStream`. */
  streamInfo(): StreamInfo {
    const items = arrayOf(this.v);
    const out: StreamInfo = {
      length: 0,
      radixTreeKeys: 0,
      radixTreeNodes: 0,
      groups: 0,
      lastGeneratedId: '',
      firstEntry: null,
      lastEntry: null,
    };
    for (let i = 0; i + 1 < items.length; i += 2) {
      const v = items[i + 1];
      switch (textOf(items[i])) {
        case 'length':
          out.length = numberOf(v);
          break;
        case 'radix-tree-keys':
          out.radixTreeKeys = numberOf(v);
          break;
        case 'radix-tree-nodes':
          out.radixTreeNodes = numberOf(v);
          break;
        case 'groups':
          out.groups = numberOf(v);
          break;
        case 'last-generated-id':
          out.lastGeneratedId = textOf(v);
          break;
        case 'first-entry':
          out.firstEntry = v === null ? null : streamEntryOf(v);
          break;
        case 'last-entry':
          out.lastEntry = v === null ? null : streamEntryOf(v);
          break;
      }
    }
    return out;
  }

  /** Decodes an `xautoclaim` reply. */
  streamAutoClaim(): StreamAutoClaim {
    const parts = arrayOf(this.v);
    if (parts.length < 2) throw typeErr(this.v, 'an autoclaim reply');
    return {
      next: textOf(parts[0]),
      claimed: arrayOf(parts[1]).map(streamEntryOf),
      deleted: parts.length > 2 ? arrayOf(parts[2]).map(textOf) : [],
    };
  }

  /**
   * Decodes member positions returned by `geoPos`, with `null` for missing
   * members.
   */
  geoPositions(): (GeoPosition | null)[] {
    return arrayOf(this.v).map(item =>
      item === null ? null : geoPositionOf(item),
    );
  }

  /** Decodes members matched by a `geoRadius` search. */
  geoRadius(): GeoRadiusResult[] {
    return arrayOf(this.v).map(item => {
      // A plain name without any of withDist, withHash and withCoord;
      // otherwise the name, then what was asked for, which the types tell
      // apart: the distance a string, the hash an integer, the position an
      // array.
      if (!Array.isArray(item)) return {name: textOf(item)};
      if (item.length === 0) throw typeErr(item, 'a search result');
      const out: GeoRadiusResult = {name: textOf(item[0])};
      for (const part of item.slice(1)) {
        if (typeof part === 'bigint') out.hash = part;
        else if (Array.isArray(part)) out.coord = geoPositionOf(part);
        else out.dist = numberOf(part);
      }
      return out;
    });
  }
}

/**
 * A pending command reply. Await it directly to get the {@link Reply} (which
 * rejects if the command fails), or chain a decoder method to read the value
 * directly:
 *
 * ```ts
 * const name = await SESSIONS.string.get("name:1").text();
 * ```
 *
 * The command is sent immediately when called, whether or not the returned
 * promise is awaited.
 */
export class ReplyPromise implements PromiseLike<Reply> {
  /** @internal */
  constructor(private readonly reply: Promise<Reply>) {}

  then<T = Reply, E = never>(
    onfulfilled?: ((value: Reply) => T | PromiseLike<T>) | null,
    onrejected?: ((reason: unknown) => E | PromiseLike<E>) | null,
  ): Promise<T | E> {
    return this.reply
      .then(r => {
        if (r.error) throw r.error;
        return r;
      })
      .then(onfulfilled, onrejected);
  }

  catch<E = never>(
    onrejected?: ((reason: unknown) => E | PromiseLike<E>) | null,
  ): Promise<Reply | E> {
    return this.then(undefined, onrejected);
  }

  finally(onfinally?: (() => void) | null): Promise<Reply> {
    return this.then().finally(onfinally);
  }

  /** See {@link Reply.value}. */
  value(): Promise<RedisValue> {
    return this.then(r => r.value());
  }

  /** See {@link Reply.text}. */
  text(): Promise<string | null> {
    return this.then(r => r.text());
  }

  /** See {@link Reply.bytes}. */
  bytes(): Promise<Buffer | null> {
    return this.then(r => r.bytes());
  }

  /** See {@link Reply.number}. */
  number(): Promise<number | null> {
    return this.then(r => r.number());
  }

  /** See {@link Reply.bigint}. */
  bigint(): Promise<bigint | null> {
    return this.then(r => r.bigint());
  }

  /** See {@link Reply.bool}. */
  bool(): Promise<boolean | null> {
    return this.then(r => r.bool());
  }

  /** See {@link Reply.json}. */
  json<T = unknown>(): Promise<T | null> {
    return this.then(r => r.json<T>());
  }

  /** See {@link Reply.replies}. */
  replies(): Promise<Reply[]> {
    return this.then(r => r.replies());
  }

  /** See {@link Reply.texts}. */
  texts(): Promise<string[]> {
    return this.then(r => r.texts());
  }

  /** See {@link Reply.optionalTexts}. */
  optionalTexts(): Promise<(string | null)[]> {
    return this.then(r => r.optionalTexts());
  }

  /** See {@link Reply.numbers}. */
  numbers(): Promise<number[]> {
    return this.then(r => r.numbers());
  }

  /** See {@link Reply.bools}. */
  bools(): Promise<boolean[]> {
    return this.then(r => r.bools());
  }

  /** See {@link Reply.textMap}. */
  textMap(): Promise<Record<string, string>> {
    return this.then(r => r.textMap());
  }

  /** See {@link Reply.scoredMembers}. */
  scoredMembers(): Promise<ScoredMember[]> {
    return this.then(r => r.scoredMembers());
  }

  /** See {@link Reply.streamEntries}. */
  streamEntries(): Promise<StreamEntry[]> {
    return this.then(r => r.streamEntries());
  }

  /** See {@link Reply.streams}. */
  streams(): Promise<Stream[]> {
    return this.then(r => r.streams());
  }

  /** See {@link Reply.streamPending}. */
  streamPending(): Promise<StreamPending> {
    return this.then(r => r.streamPending());
  }

  /** See {@link Reply.streamInfo}. */
  streamInfo(): Promise<StreamInfo> {
    return this.then(r => r.streamInfo());
  }

  /** See {@link Reply.streamAutoClaim}. */
  streamAutoClaim(): Promise<StreamAutoClaim> {
    return this.then(r => r.streamAutoClaim());
  }

  /** See {@link Reply.geoPositions}. */
  geoPositions(): Promise<(GeoPosition | null)[]> {
    return this.then(r => r.geoPositions());
  }

  /** See {@link Reply.geoRadius}. */
  geoRadius(): Promise<GeoRadiusResult[]> {
    return this.then(r => r.geoRadius());
  }
}

/**
 * Error thrown by a pipeline or transaction when the server rejects one or
 * more queued commands. The remaining commands still executed, as Redis does
 * not support rollbacks.
 */
export class BatchError extends Error {
  /** Replies for every queued command in order, including each command's error. */
  readonly replies: Reply[];

  /** @internal */
  constructor(replies: Reply[], first: Error) {
    super(first.message);
    this.replies = replies;
    Object.defineProperty(this, 'name', {
      value: 'BatchError',
      enumerable: false,
      configurable: true,
    });
    Object.setPrototypeOf(this, BatchError.prototype);
  }
}

/** Converters for the commands whose reply has one shape. */
export const as = {
  /** The reply, for the caller to read. */
  reply: (v: Value): Reply => new Reply(v),
  none: (v: Value): void => {
    ok(v);
  },
  number: (v: Value): number => numberOf(ok(v) === null ? nilErr() : v),
  optionalNumber: (v: Value): number | null =>
    ok(v) === null ? null : numberOf(v),
  bool: (v: Value): boolean => boolOf(ok(v) === null ? nilErr() : v),
  text: (v: Value): string => textOf(ok(v) === null ? nilErr() : v),
  bools: (v: Value): boolean[] => arrayOf(v).map(boolOf),
  popped: (v: Value): Popped | null => {
    const parts = popParts(v, 2);
    return parts && {key: textOf(parts[0]), value: new Reply(parts[1])};
  },
  poppedMany: (v: Value): PoppedMany | null => {
    const parts = popParts(v, 2);
    return (
      parts && {
        key: textOf(parts[0]),
        values: arrayOf(parts[1]).map(value => new Reply(value)),
      }
    );
  },
  poppedScored: (v: Value): PoppedScored | null => {
    const parts = popParts(v, 3);
    return (
      parts && {
        key: textOf(parts[0]),
        member: new Reply(parts[1]),
        score: numberOf(parts[2]),
      }
    );
  },
  poppedScoredMany: (v: Value): PoppedScoredMany | null => {
    const parts = popParts(v, 2);
    return (
      parts && {
        key: textOf(parts[0]),
        members: arrayOf(parts[1]).map(pair => {
          const [member, score] = arrayOf(pair);
          return {member: new Reply(member), score: numberOf(score)};
        }),
      }
    );
  },
};

/** The `n` parts of a pop's reply, or `null` for the nil of a timeout. */
function popParts(v: Value, n: number): Value[] | null {
  if (ok(v) === null) return null;
  const parts = arrayOf(v);
  if (parts.length !== n) {
    throw new TypeError(
      `redis: expected ${n} values in pop reply, got ${parts.length}`,
    );
  }
  return parts;
}

function nilErr(): never {
  throw new TypeError('redis: command returned an unexpected nil reply');
}
