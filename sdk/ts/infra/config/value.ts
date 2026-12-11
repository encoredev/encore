/**
 * Converts raw config JSON from the runtime into typed values using the
 * config's JSON Schema: duration strings become {@link Duration} instances and
 * secret placeholders become secret handles. Kept separate from the runtime so
 * it can be unit-tested standalone.
 */

/** Matches a non-negative duration string (one or more number+unit segments). */
const DURATION = /^([0-9]+(\.[0-9]+)?(ns|us|µs|ms|s|m|h))+$/;
const UNIT_MS: Record<string, number> = {
  ns: 1e-6,
  us: 1e-3,
  µs: 1e-3,
  ms: 1,
  s: 1000,
  m: 60_000,
  h: 3_600_000,
};

/**
 * A non-negative length of time, written in config files as one or more
 * number-and-unit pairs such as `"30s"`, `"250ms"`, or `"1h30m"`. Supported
 * units are `ns`, `us`, `ms`, `s`, `m`, and `h` (matching Go's
 * `time.ParseDuration`, without a leading sign).
 *
 * @example
 *  interface Checkout { paymentTimeout: Duration }
 *  setTimeout(retry, checkout().paymentTimeout.milliseconds);
 */
export class Duration {
  /**
   * Type brand used by Encore's parser to identify duration fields in a config
   * type. Never set at runtime.
   */
  declare readonly '~encore.duration'?: true;

  private readonly ms: number;

  private constructor(ms: number) {
    this.ms = ms;
  }

  /** Parses a duration string and throws if the format is invalid. */
  static parse(text: string): Duration {
    if (!DURATION.test(text)) {
      throw new Error(
        `${JSON.stringify(text)} is not a valid duration (expected e.g. "30s", "250ms", or "1h30m")`,
      );
    }
    let ms = 0;
    for (const m of text.matchAll(
      /([0-9]+(?:\.[0-9]+)?)(ns|us|µs|ms|s|m|h)/g,
    )) {
      ms += parseFloat(m[1]!) * UNIT_MS[m[2]!]!;
    }
    // Whole nanoseconds, so that "0.1s" is 100ms rather than 100.00000000000001.
    return new Duration(Math.round(ms * 1e6) / 1e6);
  }

  /** Creates a duration of `ms` milliseconds. */
  static ofMilliseconds(ms: number): Duration {
    if (!(ms >= 0)) {
      throw new Error('duration must not be negative');
    }
    return new Duration(ms);
  }

  /** Returns the duration in milliseconds (suitable for `setTimeout`). */
  get milliseconds(): number {
    return this.ms;
  }

  /** Returns the duration in seconds. */
  get seconds(): number {
    return this.ms / 1000;
  }

  /** Formats the duration in config-file syntax (e.g. `"1h30m"`, `"250ms"`, `"0s"`). */
  toString(): string {
    let ms = this.ms;
    if (ms === 0) return '0s';
    let out = '';
    for (const [unit, size] of [
      ['h', 3_600_000],
      ['m', 60_000],
      ['s', 1000],
    ] as const) {
      const n = Math.floor(ms / size);
      if (n > 0) {
        out += `${n}${unit}`;
        ms -= n * size;
      }
    }
    if (ms > 0) {
      // What is left is under a second.
      out += Number.isInteger(ms) ? `${ms}ms` : `${Math.round(ms * 1e6)}ns`;
    }
    return out;
  }

  toJSON(): string {
    return this.toString();
  }
}

/**
 * Property key used in runtime secret placeholders (`{"$encore_secret": "<name>"}`).
 */
export const PLACEHOLDER_KEY = '$encore_secret';

/** Resolves a secret placeholder's name into a secret handle. */
export type SecretOf = (name: string, optional?: boolean) => unknown;

type Schema = Record<string, any>;

/**
 * Converts a raw JSON config `value` according to `schema`, turning duration
 * strings into {@link Duration} instances and secret placeholders into handles
 * via `secretOf`.
 */
export function build(
  schema: Schema,
  value: unknown,
  secretOf: SecretOf,
): unknown {
  return convert(schema, schema, value, secretOf, 0);
}

function resolve(root: Schema, schema: Schema): Schema {
  const ref = schema?.['$ref'];
  if (typeof ref === 'string' && ref.startsWith('#/')) {
    let node: any = root;
    for (const token of ref.slice(2).split('/')) {
      node = node?.[token.replace(/~1/g, '/').replace(/~0/g, '~')];
    }
    if (node && typeof node === 'object') return node;
  }
  return schema;
}

function convert(
  root: Schema,
  schema: Schema | undefined,
  value: unknown,
  secretOf: SecretOf,
  depth: number,
): unknown {
  if (!schema || typeof schema !== 'object' || depth > 128) {
    return value;
  }
  schema = resolve(root, schema);

  // Only a field the schema says reads a secret is one: anywhere else, a
  // value shaped like a placeholder is just data, and must not reach a secret.
  // The keyword is the secret's name: its scope is the config's.
  const secret = schema['x-encore-secret'];
  if (typeof secret === 'string') {
    if (!isPlaceholder(value) || value[PLACEHOLDER_KEY] !== secret) {
      // Never say what the value is: it may be a pasted secret.
      throw new Error(
        `a secret field reads the secret ${secret}, and is not set in config`,
      );
    }
    return secretOf(secret, schema['x-encore-secret-optional'] === true);
  }

  if (schema['x-encore-format'] === 'duration' && typeof value === 'string') {
    return Duration.parse(value);
  }
  if (Array.isArray(schema.anyOf) && value !== null) {
    // `T | null`: the value is a `T`.
    const branch = schema.anyOf.find((b: Schema) => b?.type !== 'null');
    return convert(root, branch, value, secretOf, depth + 1);
  }
  if (Array.isArray(schema.oneOf)) {
    return convert(
      root,
      branchOf(root, schema.oneOf, value),
      value,
      secretOf,
      depth + 1,
    );
  }
  if (Array.isArray(value)) {
    return value.map(item =>
      convert(root, schema!.items, item, secretOf, depth + 1),
    );
  }
  if (value !== null && typeof value === 'object') {
    const props: Schema = schema.properties ?? {};
    const extra =
      typeof schema.additionalProperties === 'object'
        ? schema.additionalProperties
        : undefined;
    const out: Record<string, unknown> = {};
    for (const [k, v] of Object.entries(value)) {
      out[k] = convert(root, props[k] ?? extra, v, secretOf, depth + 1);
    }
    return out;
  }
  return value;
}

/** The branch of a `oneOf` a value is: the one whose constant tag it has. */
function branchOf(
  root: Schema,
  branches: Schema[],
  value: unknown,
): Schema | undefined {
  const resolved = branches.map(b => resolve(root, b));
  if (value !== null && typeof value === 'object' && !Array.isArray(value)) {
    for (const b of resolved) {
      const props = b?.properties;
      if (!props) continue;
      const tagged = Object.entries(props).every(
        ([k, p]: [string, any]) =>
          !('const' in (p ?? {})) ||
          (value as Record<string, unknown>)[k] === p.const,
      );
      if (
        tagged &&
        Object.values(props).some((p: any) => 'const' in (p ?? {}))
      ) {
        return b;
      }
    }
  }
  return undefined;
}

function isPlaceholder(value: unknown): value is {[PLACEHOLDER_KEY]: string} {
  if (value === null || typeof value !== 'object' || Array.isArray(value))
    return false;
  const keys = Object.keys(value);
  return keys.length === 1 && keys[0] === PLACEHOLDER_KEY;
}
