import {numberOf} from './reply';
import type {Target} from './target';
import {Cmd, ServerError, type Value} from './wire';

/**
 * A bitfield integer type consisting of a signedness prefix (`"i"` or `"u"`)
 * and a bit width, such as `"u8"` or `"i5"`.
 */
export type BitfieldType = `${'i' | 'u'}${number}`;

/**
 * The starting position of a bitfield integer: either a bit index, or a
 * multiple of the integer type's width (for example, `"#2"` for a `u8` is
 * bit 16).
 */
export type BitOffset = number | `#${number}`;

/**
 * Controls how subsequent `set` and `incrBy` operations handle values that
 * overflow their integer type's range:
 *
 * - `"wrap"`: wrap around (default)
 * - `"sat"`: saturate at the type's minimum or maximum value
 * - `"fail"`: leave the value unchanged and return `null`
 */
export type Overflow = 'wrap' | 'sat' | 'fail';

function get(c: Cmd, type: BitfieldType, offset: BitOffset) {
  c.arg('GET').arg(type).arg(offset);
}

function set(
  c: Cmd,
  type: BitfieldType,
  offset: BitOffset,
  value: number | bigint,
) {
  c.arg('SET').arg(type).arg(offset).arg(value);
}

function incrBy(
  c: Cmd,
  type: BitfieldType,
  offset: BitOffset,
  increment: number | bigint,
) {
  c.arg('INCRBY').arg(type).arg(offset).arg(increment);
}

function overflow(c: Cmd, mode: Overflow) {
  c.arg('OVERFLOW').arg(mode.toUpperCase());
}

/** A bitfield's replies, one per `get`, `set`, and `incrBy`. */
function replies(v: Value): (number | null)[] {
  if (v instanceof ServerError) throw v;
  if (!Array.isArray(v))
    throw new TypeError('redis: BITFIELD did not return an array');
  return v.map(item => {
    if (item === null) return null;
    if (typeof item === 'bigint' && !Number.isSafeInteger(Number(item))) {
      throw new RangeError(
        `redis: bitfield integer ${item} does not fit in a safe JavaScript number`,
      );
    }
    return numberOf(item);
  });
}

/**
 * Builder for read-only bitfield operations (`BITFIELD_RO`), created by
 * `bitmap.bitfieldRo`. Add reads with {@link BitfieldRo.get} and run them with
 * {@link BitfieldRo.invoke}.
 */
export class BitfieldRo {
  /** @internal */
  constructor(
    protected readonly t: Target,
    protected readonly c: Cmd,
  ) {}

  /** Reads the integer of type `type` at `offset`. */
  get(type: BitfieldType, offset: BitOffset): this {
    get(this.c, type, offset);
    return this;
  }

  /**
   * Executes the operations and returns one result per `get`, `set`, and
   * `incrBy` in order (`null` for any operation aborted by
   * `overflow('fail')`). Throws a `RangeError` if a returned value cannot be
   * represented accurately as a JavaScript `number`.
   */
  async invoke(): Promise<(number | null)[]> {
    return replies(await this.t.run(this.c));
  }
}

/**
 * Builder for bitfield operations (`BITFIELD`), created by `bitmap.bitfield`.
 * Add operations in order and execute them as a single command with
 * {@link Bitfield.invoke}.
 */
export class Bitfield extends BitfieldRo {
  /**
   * Sets the integer of type `type` at `offset` to `value` and returns its
   * previous value.
   */
  set(type: BitfieldType, offset: BitOffset, value: number | bigint): this {
    set(this.c, type, offset, value);
    return this;
  }

  /**
   * Adds `increment` to the integer of type `type` at `offset` and returns the
   * new value.
   */
  incrBy(
    type: BitfieldType,
    offset: BitOffset,
    increment: number | bigint,
  ): this {
    incrBy(this.c, type, offset, increment);
    return this;
  }

  /**
   * Sets the overflow behavior for subsequent `set` and `incrBy` operations.
   */
  overflow(mode: Overflow): this {
    overflow(this.c, mode);
    return this;
  }
}

/** A {@link BitfieldRo} builder being queued on a pipeline or transaction. */
export class QueuedBitfieldRo {
  /** @internal */
  constructor(
    protected readonly queued: Cmd[],
    protected readonly c: Cmd,
  ) {}

  /** Reads the integer of type `type` at `offset`. */
  get(type: BitfieldType, offset: BitOffset): this {
    get(this.c, type, offset);
    return this;
  }

  /** Queues the accumulated operations as a single command. */
  queue(): void {
    this.queued.push(this.c);
  }
}

/** A {@link Bitfield} builder being queued on a pipeline or transaction. */
export class QueuedBitfield extends QueuedBitfieldRo {
  /**
   * Sets the integer of type `type` at `offset` to `value` and returns its
   * previous value.
   */
  set(type: BitfieldType, offset: BitOffset, value: number | bigint): this {
    set(this.c, type, offset, value);
    return this;
  }

  /**
   * Adds `increment` to the integer of type `type` at `offset` and returns the
   * new value.
   */
  incrBy(
    type: BitfieldType,
    offset: BitOffset,
    increment: number | bigint,
  ): this {
    incrBy(this.c, type, offset, increment);
    return this;
  }

  /**
   * Sets the overflow behavior for subsequent `set` and `incrBy` operations.
   */
  overflow(mode: Overflow): this {
    overflow(this.c, mode);
    return this;
  }
}
