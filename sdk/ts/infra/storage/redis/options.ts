import type {RedisArg} from './wire';

/**
 * Expiration setting for `setOptions`: expire after a relative duration in
 * seconds (`ex`) or milliseconds (`px`), at a Unix timestamp in seconds
 * (`exAt`) or milliseconds (`pxAt`), or preserve the key's existing expiration
 * (`keepTtl`).
 */
export type SetExpiry =
  | {ex: number}
  | {px: number}
  | {exAt: number}
  | {pxAt: number}
  | {keepTtl: true};

/** Options for setting a key with `setOptions`. */
export interface SetOptions {
  /**
   * Condition for setting the key: only if it does not exist (`"nx"`), or only
   * if it already exists (`"xx"`).
   */
  condition?: 'nx' | 'xx';
  /** Return the key's previous value, or `null` if it did not exist. */
  get?: boolean;
  /**
   * When the key should expire. If omitted, the key does not expire and any
   * existing expiration is cleared.
   */
  expiry?: SetExpiry;
}

/**
 * Expiration update for `getEx`: set a new expiration as in {@link SetExpiry},
 * or remove the existing expiration (`persist`).
 */
export type Expiry =
  | {ex: number}
  | {px: number}
  | {exAt: number}
  | {pxAt: number}
  | {persist: true};

/** The end of a list: its head (`"left"`) or its tail (`"right"`). */
export type Direction = 'left' | 'right';

/** A unit of distance: meters, kilometers, miles, or feet. */
export type Unit = 'm' | 'km' | 'mi' | 'ft';

/** Options controlling which fields and how many results a geo radius search returns. */
export interface RadiusOptions {
  /** Include each member's longitude and latitude coordinates. */
  withCoord?: boolean;
  /** Include each member's distance from the search center. */
  withDist?: boolean;
  /** Include each member's geohash integer. */
  withHash?: boolean;
  /** Maximum number of matching members to return. */
  count?: number;
  /** Sort order: nearest first (`"asc"`) or farthest first (`"desc"`). Unsorted if omitted. */
  order?: 'asc' | 'desc';
}

/**
 * Maximum number of entries to keep when trimming a stream: exact (`approx`
 * omitted or `false`), or approximate (`approx: true`), which keeps at least
 * `maxlen` entries and is cheaper to compute.
 */
export interface StreamMaxlen {
  maxlen: number;
  approx?: boolean;
}

/** Options controlling what a scan matches and how much work it does per round trip. */
export interface ScanOptions {
  /** Only return elements matching a glob-style pattern (for example, `user:*`). */
  pattern?: string;
  /** Hint for how many elements to inspect per round trip. */
  count?: number;
}

/** @internal */
export function expiryArgs(expiry: SetExpiry | Expiry): RedisArg[] {
  if ('ex' in expiry) return ['EX', expiry.ex];
  if ('px' in expiry) return ['PX', expiry.px];
  if ('exAt' in expiry) return ['EXAT', expiry.exAt];
  if ('pxAt' in expiry) return ['PXAT', expiry.pxAt];
  if ('keepTtl' in expiry) return ['KEEPTTL'];
  return ['PERSIST'];
}

/** @internal */
export function setArgs(options: SetOptions): RedisArg[] {
  const out: RedisArg[] = [];
  if (options.condition === 'nx') out.push('NX');
  if (options.condition === 'xx') out.push('XX');
  if (options.get) out.push('GET');
  if (options.expiry) out.push(...expiryArgs(options.expiry));
  return out;
}

/** @internal */
export function directionArg(d: Direction): string {
  return d === 'right' ? 'RIGHT' : 'LEFT';
}

/** @internal */
export function radiusArgs(options: RadiusOptions = {}): RedisArg[] {
  const out: RedisArg[] = [];
  if (options.withCoord) out.push('WITHCOORD');
  if (options.withDist) out.push('WITHDIST');
  if (options.withHash) out.push('WITHHASH');
  if (options.count) out.push('COUNT', options.count);
  if (options.order === 'asc') out.push('ASC');
  if (options.order === 'desc') out.push('DESC');
  return out;
}

/** @internal */
export function maxlenArgs(m: StreamMaxlen): RedisArg[] {
  return ['MAXLEN', m.approx ? '~' : '=', m.maxlen];
}
