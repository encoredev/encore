/**
 * The command groups: one per Redis data type, each holding the commands on
 * it in three forms: the ones that run now, the ones of those that only read,
 * and the ones that queue on a pipeline or a transaction.
 *
 * All three come from one list per group, below, after the Rust SDK's
 * (`sdk/rs/encore/src/storage/redis/commands.rs`): the same commands, named in
 * TypeScript's casing. A command is written once: whether it reads or writes,
 * its parameters, the Redis command it builds, with the arguments that are
 * keys marked, and what its reply is read as. Encore's parser holds the same
 * list (`TS_TABLES.families` in `encore_parser`), which is how it knows what
 * each call needs to be granted; a test there reads this file and fails when
 * the two differ.
 *
 * Two are TypeScript's own, as they are Go's: `incrFloat` and `hincrFloat`,
 * where Rust picks `INCRBY` or `INCRBYFLOAT` by the type of the amount.
 *
 * @module
 */

import {
  directionArg,
  expiryArgs,
  maxlenArgs,
  radiusArgs,
  setArgs,
  type Direction,
  type Expiry,
  type RadiusOptions,
  type ScanOptions,
  type SetOptions,
  type StreamMaxlen,
  type Unit,
} from './options';
import {
  Bitfield,
  BitfieldRo,
  QueuedBitfield,
  QueuedBitfieldRo,
} from './bitfield';
import {as, Reply, ReplyPromise} from './reply';
import {scanFields, scanKeys, scanMembers, scanScored} from './scan';
import {subscribe, type Subscription} from './pubsub';
import type {Target} from './target';
import {Cmd, type Pairs, type RedisArg, type Value} from './wire';

/** A sorted set score bound: a number, `"-inf"`, `"+inf"`, or an exclusive bound such as `"(1.5"`. */
export type ScoreBound = number | string;

/**
 * A command: whether it writes, whether it blocks, how it is built, and what
 * its reply is read as. A command that blocks waits for something to pop, on
 * a connection of its own, and has no queued form: it would hold up the
 * batch's connection.
 */
interface CommandDef<
  A extends unknown[],
  R,
  W extends boolean,
  B extends boolean = boolean,
> {
  readonly write: W;
  readonly blocking: B;
  readonly build: (...args: A) => Cmd;
  readonly reply: (v: Value) => R;
}

/**
 * A command built up by the caller before it runs, `bitfield`'s: what `start`
 * makes of it to run now, and what `queued` makes of it to queue.
 */
interface BuilderDef<A extends unknown[], R, Q, W extends boolean> {
  readonly write: W;
  readonly build: (...args: A) => Cmd;
  readonly start: (t: Target, c: Cmd) => R;
  readonly queued: (queue: Cmd[], c: Cmd) => Q;
}

/**
 * What runs now and is no command of its own to queue: a scan, which returns
 * an iteration, and a subscription.
 */
interface RunDef<A extends unknown[], R, W extends boolean> {
  readonly write: W;
  readonly run: (t: Target, ...args: A) => R;
}

/** A command that only reads. */
function read<A extends unknown[], R>(
  build: (...args: A) => Cmd,
  reply: (v: Value) => R,
): CommandDef<A, R, false, false> {
  return {write: false, blocking: false, build, reply};
}

/** A command that writes. */
function write<A extends unknown[], R>(
  build: (...args: A) => Cmd,
  reply: (v: Value) => R,
): CommandDef<A, R, true, false> {
  return {write: true, blocking: false, build, reply};
}

/** A command that only reads, and blocks. */
function readBlocking<A extends unknown[], R>(
  build: (...args: A) => Cmd,
  reply: (v: Value) => R,
): CommandDef<A, R, false, true> {
  return {write: false, blocking: true, build, reply};
}

/** A command that writes, and blocks. */
function writeBlocking<A extends unknown[], R>(
  build: (...args: A) => Cmd,
  reply: (v: Value) => R,
): CommandDef<A, R, true, true> {
  return {write: true, blocking: true, build, reply};
}

/** A command built up by the caller that only reads. */
function readBuilder<A extends unknown[], R, Q>(
  build: (...args: A) => Cmd,
  start: (t: Target, c: Cmd) => R,
  queued: (queue: Cmd[], c: Cmd) => Q,
): BuilderDef<A, R, Q, false> {
  return {write: false, build, start, queued};
}

/** A command built up by the caller that writes. */
function writeBuilder<A extends unknown[], R, Q>(
  build: (...args: A) => Cmd,
  start: (t: Target, c: Cmd) => R,
  queued: (queue: Cmd[], c: Cmd) => Q,
): BuilderDef<A, R, Q, true> {
  return {write: true, build, start, queued};
}

/** What runs now and only reads. */
function readRun<A extends unknown[], R>(
  run: (t: Target, ...args: A) => R,
): RunDef<A, R, false> {
  return {write: false, run};
}

/**
 * The command Redis calls `name`. Its trace name and whether it writes are
 * the definition's, filled in as the group is put together.
 */
function cmd(name: string): Cmd {
  return new Cmd('', name, false);
}

/** A bit as Redis takes one. */
const bitArg = (b: boolean) => (b ? 1 : 0);

/** One key, or several. */
const keyList = (keys: string | string[]): string[] =>
  typeof keys === 'string' ? [keys] : keys;

const generic = {
  /** Whether the key exists. */
  exists: read((key: string) => cmd('EXISTS').key(key), as.bool),
  /**
   * The seconds until the key expires: -1 if it never does, -2 if it does not
   * exist.
   */
  ttl: read((key: string) => cmd('TTL').key(key), as.number),
  /**
   * The milliseconds until the key expires: -1 if it never does, -2 if it does
   * not exist.
   */
  pttl: read((key: string) => cmd('PTTL').key(key), as.number),
  /**
   * The type of the value at the key: `string`, `list`, `set`, `zset`, `hash`,
   * `stream`, or `none` if it does not exist.
   */
  keyType: read((key: string) => cmd('TYPE').key(key), as.text),
  /**
   * The Unix time, in seconds, the key expires at: -1 if it never does, -2 if
   * it does not exist.
   */
  expireTime: read((key: string) => cmd('EXPIRETIME').key(key), as.number),
  /** Iterates over the database's keys. */
  scan: readRun((t: Target, options?: ScanOptions) => scanKeys(t, options)),

  /** Deletes the keys, returning how many existed. */
  del: write((...keys: string[]) => cmd('DEL').keys(keys), as.number),
  /**
   * Deletes the keys, reclaiming their memory in the background. Returns how
   * many existed.
   */
  unlink: write((...keys: string[]) => cmd('UNLINK').keys(keys), as.number),
  /** Sets the key to expire after `seconds`. Returns `false` if the key does not exist. */
  expire: write(
    (key: string, seconds: number) => cmd('EXPIRE').key(key).arg(seconds),
    as.bool,
  ),
  /** Sets the key to expire after `milliseconds`. Returns `false` if the key does not exist. */
  pexpire: write(
    (key: string, milliseconds: number) =>
      cmd('PEXPIRE').key(key).arg(milliseconds),
    as.bool,
  ),
  /**
   * Sets the key to expire at the given Unix timestamp in seconds. Returns
   * `false` if the key does not exist.
   */
  expireAt: write(
    (key: string, timestamp: number) => cmd('EXPIREAT').key(key).arg(timestamp),
    as.bool,
  ),
  /** Removes the key's expiration. Returns `false` if it had none or does not exist. */
  persist: write((key: string) => cmd('PERSIST').key(key), as.bool),
  /** Renames the key, replacing `newKey` if it exists. */
  rename: write(
    (key: string, newKey: string) => cmd('RENAME').key(key).key(newKey),
    as.none,
  ),
  /** Renames the key only if `newKey` does not exist. Returns `false` if `newKey` already exists. */
  renameNx: write(
    (key: string, newKey: string) => cmd('RENAMENX').key(key).key(newKey),
    as.bool,
  ),
  /**
   * Copies the value at `source` to `destination`. Returns `false` if
   * `destination` already exists.
   */
  copy: write(
    (source: string, destination: string) =>
      cmd('COPY').key(source).key(destination),
    as.bool,
  ),
  /** Updates the last-access time of the keys and returns how many exist. */
  touch: write((...keys: string[]) => cmd('TOUCH').keys(keys), as.number),
};

const string = {
  /** Returns the value at the key, or nil if it does not exist. */
  get: read((key: string) => cmd('GET').key(key), as.reply),
  /**
   * Returns the values for the keys in order, with missing keys as nil.
   * Decode with {@link Reply.optionalTexts}.
   */
  mget: read((...keys: string[]) => cmd('MGET').keys(keys), as.reply),
  /** The length of the value at the key, in bytes. */
  strlen: read((key: string) => cmd('STRLEN').key(key), as.number),
  /**
   * The part of the value from byte `from` to byte `to`, inclusive. Negative
   * offsets count from the end.
   */
  getrange: read(
    (key: string, from: number, to: number) =>
      cmd('GETRANGE').key(key).arg(from).arg(to),
    as.reply,
  ),

  /** Sets the key to the value. */
  set: write(
    (key: string, value: RedisArg) => cmd('SET').key(key).arg(value),
    as.none,
  ),
  /** Sets the key to the value, expiring in `seconds`. */
  setEx: write(
    (key: string, value: RedisArg, seconds: number) =>
      cmd('SETEX').key(key).arg(seconds).arg(value),
    as.none,
  ),
  /** Sets the key to the value only if it does not exist. Returns `false` if it already exists. */
  setNx: write(
    (key: string, value: RedisArg) => cmd('SETNX').key(key).arg(value),
    as.bool,
  ),
  /**
   * Sets the key to the value using `options` (existence condition,
   * expiration, and optionally returning the previous value).
   */
  setOptions: write(
    (key: string, value: RedisArg, options: SetOptions) =>
      cmd('SET').key(key).arg(value).argsOf(setArgs(options)),
    as.reply,
  ),
  /** Sets each key to its value, all at once. */
  mset: write((items: Pairs<RedisArg>) => cmd('MSET').pairs(items), as.none),
  /**
   * Sets each key to its value only if none of the keys exist. Returns `false`
   * if any key already exists, leaving all keys unchanged.
   */
  msetNx: write(
    (items: Pairs<RedisArg>) => cmd('MSETNX').pairs(items),
    as.bool,
  ),
  /** Returns the value at the key and deletes the key. */
  getDel: write((key: string) => cmd('GETDEL').key(key), as.reply),
  /** Returns the value at the key and updates its expiration according to `expiry`. */
  getEx: write(
    (key: string, expiry: Expiry) =>
      cmd('GETEX').key(key).argsOf(expiryArgs(expiry)),
    as.reply,
  ),
  /** Appends to the value at the key, returning its new length. */
  append: write(
    (key: string, value: RedisArg) => cmd('APPEND').key(key).arg(value),
    as.number,
  ),
  /** Overwrites the value from byte `offset`, returning its new length. */
  setrange: write(
    (key: string, offset: number, value: RedisArg) =>
      cmd('SETRANGE').key(key).arg(offset).arg(value),
    as.number,
  ),
  /**
   * Adds `delta` to the integer at the key, returning the result. A missing
   * key counts as 0.
   */
  incr: write(
    (key: string, delta: number | bigint) => cmd('INCRBY').key(key).arg(delta),
    as.number,
  ),
  /**
   * Adds `delta` to the number at the key, returning the result. A missing key
   * counts as 0.
   */
  incrFloat: write(
    (key: string, delta: number) => cmd('INCRBYFLOAT').key(key).arg(delta),
    as.number,
  ),
  /** Subtracts `delta` from the integer at the key, returning the result. */
  decr: write(
    (key: string, delta: number | bigint) => cmd('DECRBY').key(key).arg(delta),
    as.number,
  ),
};

const bitmap = {
  /** The bit at `offset`. */
  getbit: read(
    (key: string, offset: number) => cmd('GETBIT').key(key).arg(offset),
    as.bool,
  ),
  /** How many bits are set. */
  bitcount: read((key: string) => cmd('BITCOUNT').key(key), as.number),
  /** How many bits are set from byte `start` to byte `end`, inclusive. */
  bitcountRange: read(
    (key: string, start: number, end: number) =>
      cmd('BITCOUNT').key(key).arg(start).arg(end),
    as.number,
  ),
  /** The position of the first bit that is `bit`, or -1 if there is none. */
  bitpos: read(
    (key: string, bit: boolean) => cmd('BITPOS').key(key).arg(bitArg(bit)),
    as.number,
  ),

  /** Sets the bit at `offset` and returns its previous value. */
  setbit: write(
    (key: string, offset: number, value: boolean) =>
      cmd('SETBIT').key(key).arg(offset).arg(bitArg(value)),
    as.bool,
  ),
  /**
   * Stores the AND of the sources at `destination`, returning its length in
   * bytes.
   */
  bitAnd: write(
    (destination: string, ...sources: string[]) =>
      cmd('BITOP').arg('AND').key(destination).keys(sources),
    as.number,
  ),
  /**
   * Stores the OR of the sources at `destination`, returning its length in
   * bytes.
   */
  bitOr: write(
    (destination: string, ...sources: string[]) =>
      cmd('BITOP').arg('OR').key(destination).keys(sources),
    as.number,
  ),
  /**
   * Stores the XOR of the sources at `destination`, returning its length in
   * bytes.
   */
  bitXor: write(
    (destination: string, ...sources: string[]) =>
      cmd('BITOP').arg('XOR').key(destination).keys(sources),
    as.number,
  ),
  /**
   * Stores the inverse of the source at `destination`, returning its length in
   * bytes.
   */
  bitNot: write(
    (destination: string, source: string) =>
      cmd('BITOP').arg('NOT').key(destination).key(source),
    as.number,
  ),
  /**
   * Reads and writes arbitrary-width integers (up to 64 bits) at any bit
   * offset in the string. Chain operations, then call {@link Bitfield.invoke}.
   */
  bitfield: writeBuilder(
    (key: string) => cmd('BITFIELD').key(key),
    (t, c) => new Bitfield(t, c),
    (queue, c) => new QueuedBitfield(queue, c),
  ),
  /** Read-only variant of {@link Bitfield} (`BITFIELD_RO`). */
  bitfieldRo: readBuilder(
    (key: string) => cmd('BITFIELD_RO').key(key),
    (t, c) => new BitfieldRo(t, c),
    (queue, c) => new QueuedBitfieldRo(queue, c),
  ),
};

const hash = {
  /** The value of a field: nil if it does not exist. */
  hget: read(
    (key: string, field: RedisArg) => cmd('HGET').key(key).arg(field),
    as.reply,
  ),
  /**
   * Returns the values of the fields in order, with missing fields as nil.
   * Decode with {@link Reply.optionalTexts}.
   */
  hmget: read(
    (key: string, ...fields: RedisArg[]) =>
      cmd('HMGET').key(key).argsOf(fields),
    as.reply,
  ),
  /** Every field and its value: read it with {@link Reply.textMap}. */
  hgetall: read((key: string) => cmd('HGETALL').key(key), as.reply),
  /** Whether the field exists. */
  hexists: read(
    (key: string, field: RedisArg) => cmd('HEXISTS').key(key).arg(field),
    as.bool,
  ),
  /** How many fields the hash has. */
  hlen: read((key: string) => cmd('HLEN').key(key), as.number),
  /** The names of the fields. */
  hkeys: read((key: string) => cmd('HKEYS').key(key), as.reply),
  /** The values of the fields. */
  hvals: read((key: string) => cmd('HVALS').key(key), as.reply),
  /** The name of a field chosen at random. */
  hrandfield: read((key: string) => cmd('HRANDFIELD').key(key), as.reply),
  /** Iterates over the hash's fields, each with its value. */
  hscan: readRun((t: Target, key: string, options?: ScanOptions) =>
    scanFields(t, key, options),
  ),

  /** Sets a field, returning 1 if it is new and 0 if it was replaced. */
  hset: write(
    (key: string, field: RedisArg, value: RedisArg) =>
      cmd('HSET').key(key).arg(field).arg(value),
    as.number,
  ),
  /** Sets several fields, returning how many are new. */
  hsetMultiple: write(
    (key: string, items: Pairs<RedisArg>) => cmd('HSET').key(key).fields(items),
    as.number,
  ),
  /** Sets a field only if it does not exist. Returns `false` if it already exists. */
  hsetNx: write(
    (key: string, field: RedisArg, value: RedisArg) =>
      cmd('HSETNX').key(key).arg(field).arg(value),
    as.bool,
  ),
  /** Deletes the fields, returning how many existed. */
  hdel: write(
    (key: string, ...fields: RedisArg[]) => cmd('HDEL').key(key).argsOf(fields),
    as.number,
  ),
  /** Adds `delta` to the integer in a field, returning the result. */
  hincr: write(
    (key: string, field: RedisArg, delta: number | bigint) =>
      cmd('HINCRBY').key(key).arg(field).arg(delta),
    as.number,
  ),
  /** Adds `delta` to the number in a field, returning the result. */
  hincrFloat: write(
    (key: string, field: RedisArg, delta: number) =>
      cmd('HINCRBYFLOAT').key(key).arg(field).arg(delta),
    as.number,
  ),
};

const list = {
  /**
   * The elements from index `start` to index `stop`, inclusive. Negative
   * indexes count from the end: `0, -1` is the whole list.
   */
  lrange: read(
    (key: string, start: number, stop: number) =>
      cmd('LRANGE').key(key).arg(start).arg(stop),
    as.reply,
  ),
  /** The element at an index. */
  lindex: read(
    (key: string, index: number) => cmd('LINDEX').key(key).arg(index),
    as.reply,
  ),
  /** How many elements the list has. */
  llen: read((key: string) => cmd('LLEN').key(key), as.number),
  /** The index of the first element equal to `value`: `null` if there is none. */
  lpos: read(
    (key: string, value: RedisArg) => cmd('LPOS').key(key).arg(value),
    as.optionalNumber,
  ),

  /** Prepends the values, returning the list's new length. */
  lpush: write(
    (key: string, ...values: RedisArg[]) =>
      cmd('LPUSH').key(key).argsOf(values),
    as.number,
  ),
  /** Appends the values, returning the list's new length. */
  rpush: write(
    (key: string, ...values: RedisArg[]) =>
      cmd('RPUSH').key(key).argsOf(values),
    as.number,
  ),
  /** Prepends the values if the list exists, returning its length. */
  lpushExists: write(
    (key: string, ...values: RedisArg[]) =>
      cmd('LPUSHX').key(key).argsOf(values),
    as.number,
  ),
  /** Appends the values if the list exists, returning its length. */
  rpushExists: write(
    (key: string, ...values: RedisArg[]) =>
      cmd('RPUSHX').key(key).argsOf(values),
    as.number,
  ),
  /**
   * Removes and returns the first element, or up to `count` elements as an
   * array when `count` is specified.
   */
  lpop: write(
    (key: string, count?: number) =>
      cmd('LPOP')
        .key(key)
        .argsOf(count === undefined ? [] : [count]),
    as.reply,
  ),
  /**
   * Removes and returns the last element, or up to `count` elements as an
   * array when `count` is specified.
   */
  rpop: write(
    (key: string, count?: number) =>
      cmd('RPOP')
        .key(key)
        .argsOf(count === undefined ? [] : [count]),
    as.reply,
  ),
  /** Replaces the element at an index. */
  lset: write(
    (key: string, index: number, value: RedisArg) =>
      cmd('LSET').key(key).arg(index).arg(value),
    as.none,
  ),
  /** Keeps only the elements from index `start` to index `stop`, inclusive. */
  ltrim: write(
    (key: string, start: number, stop: number) =>
      cmd('LTRIM').key(key).arg(start).arg(stop),
    as.none,
  ),
  /**
   * Inserts the value before the first element equal to `pivot`, returning
   * the list's new length, or -1 if there is no such element.
   */
  linsertBefore: write(
    (key: string, pivot: RedisArg, value: RedisArg) =>
      cmd('LINSERT').key(key).arg('BEFORE').arg(pivot).arg(value),
    as.number,
  ),
  /**
   * Inserts the value after the first element equal to `pivot`, returning the
   * list's new length, or -1 if there is no such element.
   */
  linsertAfter: write(
    (key: string, pivot: RedisArg, value: RedisArg) =>
      cmd('LINSERT').key(key).arg('AFTER').arg(pivot).arg(value),
    as.number,
  ),
  /**
   * Removes elements equal to `value`: the first `count` matches when positive,
   * the last `-count` matches when negative, or all matches when 0. Returns the
   * number of removed elements.
   */
  lrem: write(
    (key: string, count: number, value: RedisArg) =>
      cmd('LREM').key(key).arg(count).arg(value),
    as.number,
  ),
  /**
   * Moves an element from one end of `source` to one end of `destination`,
   * returning it.
   */
  lmove: write(
    (source: string, destination: string, from: Direction, to: Direction) =>
      cmd('LMOVE')
        .key(source)
        .key(destination)
        .arg(directionArg(from))
        .arg(directionArg(to)),
    as.reply,
  ),

  /**
   * Removes and returns the first element (along with its key) from the first
   * non-empty list in `keys`, waiting up to `timeout` seconds (`0` waits
   * forever). Returns `null` on timeout.
   */
  blpop: writeBlocking(
    (keys: string | string[], timeout: number) =>
      cmd('BLPOP').keys(keyList(keys)).arg(timeout),
    as.popped,
  ),
  /** Like `blpop`, but pops from the tail of the list. */
  brpop: writeBlocking(
    (keys: string | string[], timeout: number) =>
      cmd('BRPOP').keys(keyList(keys)).arg(timeout),
    as.popped,
  ),
  /**
   * Like `lmove`, waiting up to `timeout` seconds for `source` to have an
   * element (`0` waits forever). Returns nil on timeout.
   */
  blmove: writeBlocking(
    (
      source: string,
      destination: string,
      from: Direction,
      to: Direction,
      timeout: number,
    ) =>
      cmd('BLMOVE')
        .key(source)
        .key(destination)
        .arg(directionArg(from))
        .arg(directionArg(to))
        .arg(timeout),
    as.reply,
  ),
  /**
   * Removes and returns up to `count` elements (along with their key) from the
   * first non-empty list in `keys`, waiting up to `timeout` seconds (`0` waits
   * forever). Returns `null` on timeout.
   */
  blmpop: writeBlocking(
    (keys: string[], from: Direction, count: number, timeout: number) =>
      cmd('BLMPOP')
        .arg(timeout)
        .numkeys(keys)
        .arg(directionArg(from))
        .arg('COUNT')
        .arg(count),
    as.poppedMany,
  ),
};

const set = {
  /** Every member. */
  smembers: read((key: string) => cmd('SMEMBERS').key(key), as.reply),
  /** Whether the value is a member. */
  sismember: read(
    (key: string, member: RedisArg) => cmd('SISMEMBER').key(key).arg(member),
    as.bool,
  ),
  /** Whether each of the values is a member, in order. */
  smismember: read(
    (key: string, ...members: RedisArg[]) =>
      cmd('SMISMEMBER').key(key).argsOf(members),
    as.bools,
  ),
  /** How many members the set has. */
  scard: read((key: string) => cmd('SCARD').key(key), as.number),
  /** A member chosen at random. */
  srandmember: read((key: string) => cmd('SRANDMEMBER').key(key), as.reply),
  /**
   * `count` distinct members chosen at random, or with a negative `count` that
   * many, possibly repeated.
   */
  srandmemberMultiple: read(
    (key: string, count: number) => cmd('SRANDMEMBER').key(key).arg(count),
    as.reply,
  ),
  /** The members of the first set that are in none of the others. */
  sdiff: read((...keys: string[]) => cmd('SDIFF').keys(keys), as.reply),
  /** The members that are in every one of the sets. */
  sinter: read((...keys: string[]) => cmd('SINTER').keys(keys), as.reply),
  /** The members that are in any of the sets. */
  sunion: read((...keys: string[]) => cmd('SUNION').keys(keys), as.reply),
  /** Iterates over the set's members. */
  sscan: readRun((t: Target, key: string, options?: ScanOptions) =>
    scanMembers(t, key, options),
  ),

  /** Adds the members, returning how many are new. */
  sadd: write(
    (key: string, ...members: RedisArg[]) =>
      cmd('SADD').key(key).argsOf(members),
    as.number,
  ),
  /** Removes the members, returning how many there were. */
  srem: write(
    (key: string, ...members: RedisArg[]) =>
      cmd('SREM').key(key).argsOf(members),
    as.number,
  ),
  /** Removes and returns a member chosen at random. */
  spop: write((key: string) => cmd('SPOP').key(key), as.reply),
  /**
   * Moves a member from one set to another. `false` if it is not in `source`.
   */
  smove: write(
    (source: string, destination: string, member: RedisArg) =>
      cmd('SMOVE').key(source).key(destination).arg(member),
    as.bool,
  ),
  /** Stores `sdiff` of the sets at `destination`, returning its size. */
  sdiffstore: write(
    (destination: string, ...keys: string[]) =>
      cmd('SDIFFSTORE').key(destination).keys(keys),
    as.number,
  ),
  /** Stores `sinter` of the sets at `destination`, returning its size. */
  sinterstore: write(
    (destination: string, ...keys: string[]) =>
      cmd('SINTERSTORE').key(destination).keys(keys),
    as.number,
  ),
  /** Stores `sunion` of the sets at `destination`, returning its size. */
  sunionstore: write(
    (destination: string, ...keys: string[]) =>
      cmd('SUNIONSTORE').key(destination).keys(keys),
    as.number,
  ),
};

const sortedSet = {
  /**
   * The members ranked `start` to `stop`, inclusive, lowest score first.
   * Negative ranks count from the highest: `0, -1` is every member.
   */
  zrange: read(
    (key: string, start: number, stop: number) =>
      cmd('ZRANGE').key(key).arg(start).arg(stop),
    as.reply,
  ),
  /**
   * Like `zrange`, including each member's score. Decode with
   * {@link Reply.scoredMembers}.
   */
  zrangeWithscores: read(
    (key: string, start: number, stop: number) =>
      cmd('ZRANGE').key(key).arg(start).arg(stop).arg('WITHSCORES'),
    as.reply,
  ),
  /** The members ranked `start` to `stop`, inclusive, highest score first. */
  zrevrange: read(
    (key: string, start: number, stop: number) =>
      cmd('ZREVRANGE').key(key).arg(start).arg(stop),
    as.reply,
  ),
  /**
   * Like `zrevrange`, including each member's score. Decode with
   * {@link Reply.scoredMembers}.
   */
  zrevrangeWithscores: read(
    (key: string, start: number, stop: number) =>
      cmd('ZREVRANGE').key(key).arg(start).arg(stop).arg('WITHSCORES'),
    as.reply,
  ),
  /** The members with a score from `min` to `max`, lowest first. */
  zrangebyscore: read(
    (key: string, min: ScoreBound, max: ScoreBound) =>
      cmd('ZRANGEBYSCORE').key(key).arg(min).arg(max),
    as.reply,
  ),
  /**
   * Like `zrangebyscore`, including each member's score. Decode with
   * {@link Reply.scoredMembers}.
   */
  zrangebyscoreWithscores: read(
    (key: string, min: ScoreBound, max: ScoreBound) =>
      cmd('ZRANGEBYSCORE').key(key).arg(min).arg(max).arg('WITHSCORES'),
    as.reply,
  ),
  /** A member's score: `null` if it is not a member. */
  zscore: read(
    (key: string, member: RedisArg) => cmd('ZSCORE').key(key).arg(member),
    as.optionalNumber,
  ),
  /**
   * A member's rank, lowest score first, from 0: `null` if it is not a
   * member.
   */
  zrank: read(
    (key: string, member: RedisArg) => cmd('ZRANK').key(key).arg(member),
    as.optionalNumber,
  ),
  /**
   * A member's rank, highest score first, from 0: `null` if it is not a
   * member.
   */
  zrevrank: read(
    (key: string, member: RedisArg) => cmd('ZREVRANK').key(key).arg(member),
    as.optionalNumber,
  ),
  /** How many members the set has. */
  zcard: read((key: string) => cmd('ZCARD').key(key), as.number),
  /** How many members have a score from `min` to `max`. */
  zcount: read(
    (key: string, min: ScoreBound, max: ScoreBound) =>
      cmd('ZCOUNT').key(key).arg(min).arg(max),
    as.number,
  ),
  /** A member chosen at random. */
  zrandmember: read((key: string) => cmd('ZRANDMEMBER').key(key), as.reply),
  /** Iterates over the sorted set's members, each with its score. */
  zscan: readRun((t: Target, key: string, options?: ScanOptions) =>
    scanScored(t, key, options),
  ),

  /**
   * Adds a member with a score, or updates its score. Returns 1 if it is new.
   */
  zadd: write(
    (key: string, member: RedisArg, score: number) =>
      cmd('ZADD').key(key).arg(score).arg(member),
    as.number,
  ),
  /**
   * Adds several members, each with its score, returning how many are new.
   */
  zaddMultiple: write(
    (key: string, items: Pairs<number>) => cmd('ZADD').key(key).scores(items),
    as.number,
  ),
  /** Removes the members, returning how many there were. */
  zrem: write(
    (key: string, ...members: RedisArg[]) =>
      cmd('ZREM').key(key).argsOf(members),
    as.number,
  ),
  /** Adds `delta` to a member's score, returning the result. */
  zincr: write(
    (key: string, member: RedisArg, delta: number) =>
      cmd('ZINCRBY').key(key).arg(delta).arg(member),
    as.number,
  ),
  /**
   * Removes and returns the `count` members with the lowest scores, each with
   * its score: read it with {@link Reply.scoredMembers}.
   */
  zpopmin: write(
    (key: string, count: number) => cmd('ZPOPMIN').key(key).arg(count),
    as.reply,
  ),
  /**
   * Removes and returns the `count` members with the highest scores, each
   * with its score: read it with {@link Reply.scoredMembers}.
   */
  zpopmax: write(
    (key: string, count: number) => cmd('ZPOPMAX').key(key).arg(count),
    as.reply,
  ),
  /**
   * Removes the members with a score from `min` to `max`, returning how many.
   */
  zrembyscore: write(
    (key: string, min: ScoreBound, max: ScoreBound) =>
      cmd('ZREMRANGEBYSCORE').key(key).arg(min).arg(max),
    as.number,
  ),
  /** Removes the members ranked `start` to `stop`, returning how many. */
  zremrangebyrank: write(
    (key: string, start: number, stop: number) =>
      cmd('ZREMRANGEBYRANK').key(key).arg(start).arg(stop),
    as.number,
  ),
  /**
   * Stores at `destination` the members in every one of the sets, their
   * scores summed. Returns its size.
   */
  zinterstore: write(
    (destination: string, ...keys: string[]) =>
      cmd('ZINTERSTORE').key(destination).numkeys(keys),
    as.number,
  ),
  /**
   * Stores at `destination` the members in any of the sets, their scores
   * summed. Returns its size.
   */
  zunionstore: write(
    (destination: string, ...keys: string[]) =>
      cmd('ZUNIONSTORE').key(destination).numkeys(keys),
    as.number,
  ),

  /**
   * Removes and returns the lowest-scoring member (along with its key and
   * score) from the first non-empty sorted set in `keys`, waiting up to
   * `timeout` seconds (`0` waits forever). Returns `null` on timeout.
   */
  bzpopmin: writeBlocking(
    (keys: string | string[], timeout: number) =>
      cmd('BZPOPMIN').keys(keyList(keys)).arg(timeout),
    as.poppedScored,
  ),
  /** Like `bzpopmin`, but pops the highest-scoring member. */
  bzpopmax: writeBlocking(
    (keys: string | string[], timeout: number) =>
      cmd('BZPOPMAX').keys(keyList(keys)).arg(timeout),
    as.poppedScored,
  ),
  /**
   * Removes and returns up to `count` lowest-scoring (`'min'`) or
   * highest-scoring (`'max'`) members (along with their key and scores) from
   * the first non-empty sorted set in `keys`, waiting up to `timeout` seconds
   * (`0` waits forever). Returns `null` on timeout.
   */
  bzmpop: writeBlocking(
    (keys: string[], which: 'min' | 'max', count: number, timeout: number) =>
      cmd('BZMPOP')
        .arg(timeout)
        .numkeys(keys)
        .arg(which === 'max' ? 'MAX' : 'MIN')
        .arg('COUNT')
        .arg(count),
    as.poppedScoredMany,
  ),
};

const geo = {
  /**
   * Returns the positions of the members, with missing members as nil. Decode
   * with {@link Reply.geoPositions}.
   */
  geoPos: read(
    (key: string, ...members: RedisArg[]) =>
      cmd('GEOPOS').key(key).argsOf(members),
    as.reply,
  ),
  /** The distance between two members: `null` if either is not a member. */
  geoDist: read(
    (key: string, from: RedisArg, to: RedisArg, unit: Unit) =>
      cmd('GEODIST').key(key).arg(from).arg(to).arg(unit),
    as.optionalNumber,
  ),
  /** The geohash of each member. */
  geoHash: read(
    (key: string, ...members: RedisArg[]) =>
      cmd('GEOHASH').key(key).argsOf(members),
    as.reply,
  ),
  /**
   * The members within `radius` of a position: read it with
   * {@link Reply.geoRadius}.
   */
  geoRadius: read(
    (
      key: string,
      longitude: number,
      latitude: number,
      radius: number,
      unit: Unit,
      options?: RadiusOptions,
    ) =>
      cmd('GEORADIUS_RO')
        .key(key)
        .arg(longitude)
        .arg(latitude)
        .arg(radius)
        .arg(unit)
        .argsOf(radiusArgs(options)),
    as.reply,
  ),
  /**
   * The members within `radius` of another member: read it with
   * {@link Reply.geoRadius}.
   */
  geoRadiusByMember: read(
    (
      key: string,
      member: RedisArg,
      radius: number,
      unit: Unit,
      options?: RadiusOptions,
    ) =>
      cmd('GEORADIUSBYMEMBER_RO')
        .key(key)
        .arg(member)
        .arg(radius)
        .arg(unit)
        .argsOf(radiusArgs(options)),
    as.reply,
  ),

  /** Adds a member at a position, or moves it there. Returns 1 if it is new. */
  geoAdd: write(
    (key: string, longitude: number, latitude: number, member: RedisArg) =>
      cmd('GEOADD').key(key).arg(longitude).arg(latitude).arg(member),
    as.number,
  ),
};

const stream = {
  /**
   * The entries with an id from `start` to `end`, oldest first. `"-"` and
   * `"+"` are the lowest and highest ids. Read it with
   * {@link Reply.streamEntries}.
   */
  xrange: read(
    (key: string, start: string, end: string) =>
      cmd('XRANGE').key(key).arg(start).arg(end),
    as.reply,
  ),
  /** `xrange`, at most `count` entries. */
  xrangeCount: read(
    (key: string, start: string, end: string, count: number) =>
      cmd('XRANGE').key(key).arg(start).arg(end).arg('COUNT').arg(count),
    as.reply,
  ),
  /** The entries with an id from `end` down to `start`, newest first. */
  xrevrange: read(
    (key: string, end: string, start: string) =>
      cmd('XREVRANGE').key(key).arg(end).arg(start),
    as.reply,
  ),
  /** `xrevrange`, at most `count` entries. */
  xrevrangeCount: read(
    (key: string, end: string, start: string, count: number) =>
      cmd('XREVRANGE').key(key).arg(end).arg(start).arg('COUNT').arg(count),
    as.reply,
  ),
  /** How many entries the stream has. */
  xlen: read((key: string) => cmd('XLEN').key(key), as.number),
  /**
   * Reads entries after the given IDs across `keys` (`ids` corresponds to
   * `keys` in order) without blocking. Decode with {@link Reply.streams}.
   */
  xread: read(
    (keys: string[], ids: string[]) =>
      cmd('XREAD').arg('STREAMS').keys(keys).argsOf(ids),
    as.reply,
  ),
  /**
   * Returns a summary of pending (unacknowledged) entries for a consumer
   * group. Decode with {@link Reply.streamPending}.
   */
  xpending: read(
    (key: string, group: string) => cmd('XPENDING').key(key).arg(group),
    as.reply,
  ),
  /**
   * Returns metadata about the stream. Decode with {@link Reply.streamInfo}.
   */
  xinfoStream: read(
    (key: string) => cmd('XINFO').arg('STREAM').key(key),
    as.reply,
  ),

  /**
   * Appends an entry with the given fields and returns its ID. Pass `"*"` as
   * the ID to let Redis generate one.
   */
  xadd: write(
    (key: string, id: string, fields: Pairs<RedisArg>) =>
      cmd('XADD').key(key).arg(id).fields(fields),
    as.reply,
  ),
  /** Like `xadd`, while trimming the stream to a maximum length. */
  xaddMaxlen: write(
    (key: string, maxlen: StreamMaxlen, id: string, fields: Pairs<RedisArg>) =>
      cmd('XADD').key(key).argsOf(maxlenArgs(maxlen)).arg(id).fields(fields),
    as.reply,
  ),
  /** Deletes the entries with the given ids, returning how many existed. */
  xdel: write(
    (key: string, ...ids: string[]) => cmd('XDEL').key(key).argsOf(ids),
    as.number,
  ),
  /**
   * Trims the stream to a maximum length, returning how many entries were
   * removed.
   */
  xtrim: write(
    (key: string, maxlen: StreamMaxlen) =>
      cmd('XTRIM').key(key).argsOf(maxlenArgs(maxlen)),
    as.number,
  ),
  /**
   * Creates a consumer group that starts reading after `id`: `"$"` for only
   * new entries, `"0"` for all. The stream must exist.
   */
  xgroupCreate: write(
    (key: string, group: string, id: string) =>
      cmd('XGROUP').arg('CREATE').key(key).arg(group).arg(id),
    as.none,
  ),
  /** Like `xgroupCreate`, creating the stream if it does not already exist. */
  xgroupCreateMkstream: write(
    (key: string, group: string, id: string) =>
      cmd('XGROUP').arg('CREATE').key(key).arg(group).arg(id).arg('MKSTREAM'),
    as.none,
  ),
  /** Deletes a consumer group. Returns `false` if the group did not exist. */
  xgroupDestroy: write(
    (key: string, group: string) =>
      cmd('XGROUP').arg('DESTROY').key(key).arg(group),
    as.bool,
  ),
  /**
   * Reads entries as `consumer` in a consumer group (pass `">"` as the ID to
   * read undelivered entries). When `count` is provided, reads at most `count`
   * entries per stream. Treated as a write because Redis records delivery to
   * the consumer. Decode with {@link Reply.streams}.
   */
  xreadGroup: write(
    (
      group: string,
      consumer: string,
      keys: string[],
      ids: string[],
      count?: number,
    ) =>
      cmd('XREADGROUP')
        .arg('GROUP')
        .arg(group)
        .arg(consumer)
        .argsOf(count === undefined ? [] : ['COUNT', count])
        .arg('STREAMS')
        .keys(keys)
        .argsOf(ids),
    as.reply,
  ),
  /**
   * Acknowledges entries delivered to a consumer group and returns how many
   * were pending.
   */
  xack: write(
    (key: string, group: string, ...ids: string[]) =>
      cmd('XACK').key(key).arg(group).argsOf(ids),
    as.number,
  ),
  /**
   * Claims pending entries that have been idle for at least `minIdleMs` for
   * `consumer`. Decode with {@link Reply.streamEntries}.
   */
  xclaim: write(
    (
      key: string,
      group: string,
      consumer: string,
      minIdleMs: number,
      ...ids: string[]
    ) =>
      cmd('XCLAIM')
        .key(key)
        .arg(group)
        .arg(consumer)
        .arg(minIdleMs)
        .argsOf(ids),
    as.reply,
  ),
  /**
   * Claims pending entries starting from `start` that have been idle for at
   * least `minIdleMs` for `consumer`. Decode with
   * {@link Reply.streamAutoClaim}.
   */
  xautoclaim: write(
    (
      key: string,
      group: string,
      consumer: string,
      minIdleMs: number,
      start: string,
    ) =>
      cmd('XAUTOCLAIM')
        .key(key)
        .arg(group)
        .arg(consumer)
        .arg(minIdleMs)
        .arg(start),
    as.reply,
  ),

  /**
   * Like `xread`, waiting up to `blockMs` milliseconds if no entries are
   * immediately available (`0` waits forever). When `count` is provided, reads
   * at most `count` entries per stream. Returns nil on timeout.
   */
  xreadBlock: readBlocking(
    (keys: string[], ids: string[], blockMs: number, count?: number) =>
      cmd('XREAD')
        .argsOf(count === undefined ? [] : ['COUNT', count])
        .arg('BLOCK')
        .arg(blockMs)
        .arg('STREAMS')
        .keys(keys)
        .argsOf(ids),
    as.reply,
  ),
  /**
   * Like `xreadGroup`, waiting up to `blockMs` milliseconds if no entries are
   * immediately available (`0` waits forever). Returns nil on timeout.
   */
  xreadGroupBlock: writeBlocking(
    (
      group: string,
      consumer: string,
      keys: string[],
      ids: string[],
      blockMs: number,
      count?: number,
    ) =>
      cmd('XREADGROUP')
        .arg('GROUP')
        .arg(group)
        .arg(consumer)
        .argsOf(count === undefined ? [] : ['COUNT', count])
        .arg('BLOCK')
        .arg(blockMs)
        .arg('STREAMS')
        .keys(keys)
        .argsOf(ids),
    as.reply,
  ),
};

const hyperloglog = {
  /**
   * The estimated number of distinct elements added to the keys, counted as
   * their union.
   */
  pfcount: read((...keys: string[]) => cmd('PFCOUNT').keys(keys), as.number),

  /** Adds the elements, returning whether the estimate changed. */
  pfadd: write(
    (key: string, ...elements: RedisArg[]) =>
      cmd('PFADD').key(key).argsOf(elements),
    as.bool,
  ),
  /** Stores at `destination` the union of itself and the sources. */
  pfmerge: write(
    (destination: string, ...sources: string[]) =>
      cmd('PFMERGE').key(destination).keys(sources),
    as.none,
  ),
};

const pubsub = {
  /** Subscribes to one or more channels on a dedicated connection. */
  subscribe: readRun(
    (t: Target, ...channels: string[]): Promise<Subscription> =>
      subscribe(t, channels, []),
  ),
  /**
   * Subscribes to channels matching one or more glob-style patterns on a
   * dedicated connection.
   */
  psubscribe: readRun(
    (t: Target, ...patterns: string[]): Promise<Subscription> =>
      subscribe(t, [], patterns),
  ),

  /**
   * Publishes a message to a channel, returning how many subscribers received
   * it. A channel is prefixed like a key, so only this database's subscribers
   * hear it.
   */
  publish: write(
    (channel: string, message: RedisArg) =>
      cmd('PUBLISH').key(channel).arg(message),
    as.number,
  ),
};

/** Every group, by the name it has on a database. */
const groups = {
  generic,
  string,
  bitmap,
  hash,
  list,
  set,
  sortedSet,
  geo,
  stream,
  hyperloglog,
  pubsub,
};

type Groups = typeof groups;

/** A command run now: a reply for the caller to read, or one of one shape. */
type RunForm<D> =
  D extends BuilderDef<infer A, infer R, any, boolean>
    ? (...args: A) => R
    : D extends CommandDef<infer A, infer R, boolean>
      ? (...args: A) => R extends Reply ? ReplyPromise : Promise<R>
      : D extends RunDef<infer A, infer R, boolean>
        ? (...args: A) => R
        : never;

/** Immediate-execution methods for a command group. */
export type Commands<G> = {readonly [K in keyof G]: RunForm<G[K]>};

/** Read-only immediate-execution methods for a command group. */
export type ReadCommands<G> = {
  readonly [K in keyof G as G[K] extends {write: false} ? K : never]: RunForm<
    G[K]
  >;
};

/**
 * Queued methods for a command group on a pipeline or transaction. Replies
 * are returned by `exec()` in the order queued.
 */
export type Queue<G> = {
  readonly [
    K in keyof G as G[K] extends
      BuilderDef<any, any, any, boolean> | CommandDef<any, any, boolean, false>
      ? K
      : never
  ]: G[K] extends BuilderDef<infer A, any, infer Q, boolean>
    ? (...args: A) => Q
    : G[K] extends CommandDef<infer A, any, boolean>
      ? (...args: A) => Queue<G>
      : never;
};

/** Commands that operate on keys of any type (expiration, deletion, renaming). */
export type GenericCommands = Commands<Groups['generic']>;
/** Commands on Redis string values. */
export type StringCommands = Commands<Groups['string']>;
/** Bit-level commands on Redis string values. */
export type BitmapCommands = Commands<Groups['bitmap']>;
/** Commands on Redis hashes (field-value maps). */
export type HashCommands = Commands<Groups['hash']>;
/** Commands on lists. */
export type ListCommands = Commands<Groups['list']>;
/** Commands on sets. */
export type SetCommands = Commands<Groups['set']>;
/** Commands on Redis sorted sets (members ordered by score). */
export type SortedSetCommands = Commands<Groups['sortedSet']>;
/** Commands on geospatial indexes. */
export type GeoCommands = Commands<Groups['geo']>;
/** Commands on streams. */
export type StreamCommands = Commands<Groups['stream']>;
/** Commands on Redis HyperLogLogs (approximate cardinality counters). */
export type HyperLogLogCommands = Commands<Groups['hyperloglog']>;
/** Commands for Redis pub/sub channels. */
export type PubsubCommands = Commands<Groups['pubsub']>;

/** Command groups available on a database, read-write handle, and connection. */
export type CommandGroups = {
  readonly [G in keyof Groups]: Commands<Groups[G]>;
};
/** Read-only command groups available on a read-only database handle. */
export type ReadCommandGroups = {
  readonly [G in keyof Groups]: ReadCommands<Groups[G]>;
};
/** Queued command groups available on a pipeline or transaction. */
export type QueueGroups = {readonly [G in keyof Groups]: Queue<Groups[G]>};

/** `setEx` as a trace names it, after the Rust SDK: `set_ex`. */
function operation(name: string): string {
  return name.replace(/[A-Z]/g, c => `_${c.toLowerCase()}`);
}

type AnyDef =
  | CommandDef<any[], any, boolean>
  | BuilderDef<any[], any, any, boolean>
  | RunDef<any[], any, boolean>;

/** The command `def` builds from `args`, named and marked as it is. */
function built(
  op: string,
  def: CommandDef<any[], any, boolean> | BuilderDef<any[], any, any, boolean>,
  args: unknown[],
): Cmd {
  const c = def.build(...args);
  const out = new Cmd(op, c.name, def.write);
  out.args.push(...c.args);
  return out;
}

function runForms(t: Target, readOnly: boolean) {
  const out: Record<
    string,
    Record<string, (...args: unknown[]) => unknown>
  > = {};
  for (const [groupName, group] of Object.entries(groups) as [
    string,
    Record<string, AnyDef>,
  ][]) {
    const forms: Record<string, (...args: unknown[]) => unknown> = {};
    for (const [name, def] of Object.entries(group)) {
      if (readOnly && def.write) continue;
      if ('run' in def) {
        forms[name] = (...args) => def.run(t, ...args);
        continue;
      }
      const op = operation(name);
      if ('start' in def) {
        forms[name] = (...args) => def.start(t, built(op, def, args));
        continue;
      }
      if (def.reply === as.reply) {
        // Any error, the command's or that of sending it, is the reply's to
        // report when read.
        forms[name] = (...args) =>
          new ReplyPromise(
            (async () => {
              try {
                return new Reply(await t.run(built(op, def, args)));
              } catch (err) {
                return Reply.failed(err);
              }
            })(),
          );
      } else {
        forms[name] = async (...args) =>
          def.reply(await t.run(built(op, def, args)));
      }
    }
    out[groupName] = Object.freeze(forms);
  }
  return Object.freeze(out);
}

/** The command groups of `t`, each running its commands as they are called. */
export function commandGroups(t: Target): CommandGroups {
  return runForms(t, false) as unknown as CommandGroups;
}

/** The command groups of `t` that only read. */
export function readCommandGroups(t: Target): ReadCommandGroups {
  return runForms(t, true) as unknown as ReadCommandGroups;
}

/** The command groups of a pipeline or a transaction, queueing on `queue`. */
export function queueGroups(queue: Cmd[]): QueueGroups {
  const out: Record<
    string,
    Record<string, (...args: unknown[]) => unknown>
  > = {};
  for (const [groupName, group] of Object.entries(groups) as [
    string,
    Record<string, AnyDef>,
  ][]) {
    const forms: Record<string, (...args: unknown[]) => unknown> = {};
    for (const [name, def] of Object.entries(group)) {
      if (!('build' in def)) continue;
      const op = operation(name);
      if ('queued' in def) {
        forms[name] = (...args) => def.queued(queue, built(op, def, args));
        continue;
      }
      if (def.blocking) continue;
      forms[name] = (...args) => {
        queue.push(built(op, def, args));
        return forms;
      };
    }
    out[groupName] = Object.freeze(forms);
  }
  return Object.freeze(out) as unknown as QueueGroups;
}
