import type {ScanOptions} from './options';
import {
  arrayOf,
  scoredMembersOf,
  textOf,
  type FieldValue,
  type ScoredMember,
} from './reply';
import type {Target} from './target';
import {Cmd, type Value} from './wire';

// The scans: they return an iteration, not a reply.
//
// As with Redis's own SCAN, an element present for the whole iteration is
// returned at least once — possibly more — and one added or removed during it
// may or may not be.

/** Iterates over the keys in the database. */
export async function* scanKeys(
  t: Target,
  options: ScanOptions = {},
): AsyncGenerator<string> {
  const prefix = t.prefix() ?? '';
  // Keys are scanned across the whole server, so the pattern has to select
  // this database's: its prefix, then what was asked for.
  const pattern = prefix
    ? escapeGlob(prefix) + (options.pattern ?? '*')
    : options.pattern;
  const base = new Cmd('scan', 'SCAN', false);
  for await (const batch of scanBatches(t, base, pattern, options.count)) {
    for (const item of batch) {
      const key = textOf(item);
      yield key.startsWith(prefix) ? key.slice(prefix.length) : key;
    }
  }
}

/** Iterates over the members of a set. */
export async function* scanMembers(
  t: Target,
  key: string,
  options: ScanOptions = {},
): AsyncGenerator<string> {
  const base = new Cmd('sscan', 'SSCAN', false).key(key);
  for await (const batch of scanBatches(
    t,
    base,
    options.pattern,
    options.count,
  )) {
    for (const item of batch) yield textOf(item);
  }
}

/** Iterates over the fields and values of a hash. */
export async function* scanFields(
  t: Target,
  key: string,
  options: ScanOptions = {},
): AsyncGenerator<FieldValue> {
  const base = new Cmd('hscan', 'HSCAN', false).key(key);
  for await (const batch of scanBatches(
    t,
    base,
    options.pattern,
    options.count,
  )) {
    if (batch.length % 2 !== 0) {
      throw new TypeError(
        'redis: HSCAN reply contains an odd number of elements; expected field-value pairs',
      );
    }
    for (let i = 0; i < batch.length; i += 2) {
      yield {field: textOf(batch[i]), value: textOf(batch[i + 1])};
    }
  }
}

/** Iterates over the members and scores of a sorted set. */
export async function* scanScored(
  t: Target,
  key: string,
  options: ScanOptions = {},
): AsyncGenerator<ScoredMember> {
  const base = new Cmd('zscan', 'ZSCAN', false).key(key);
  for await (const batch of scanBatches(
    t,
    base,
    options.pattern,
    options.count,
  )) {
    for (const member of scoredMembersOf(batch)) yield member;
  }
}

/**
 * Runs `base` — a scan command, up to its cursor — from cursor 0 until the
 * server says there is no more, yielding each batch it returns.
 */
async function* scanBatches(
  t: Target,
  base: Cmd,
  pattern: string | undefined,
  count: number | undefined,
): AsyncGenerator<Value[]> {
  let cursor = '0';
  do {
    const cmd = base.clone().arg(cursor);
    if (pattern !== undefined) cmd.arg('MATCH').arg(pattern);
    if (count) cmd.arg('COUNT').arg(count);
    const parts = arrayOf(await t.run(cmd));
    if (parts.length !== 2) {
      throw new TypeError(
        'redis: unexpected scan reply format; expected a cursor and a batch',
      );
    }
    cursor = textOf(parts[0]);
    yield arrayOf(parts[1]);
  } while (cursor !== '0');
}

/** `text` with the characters a glob pattern gives meaning to escaped. */
function escapeGlob(text: string): string {
  return text.replace(/[*?[\]\\]/g, c => `\\${c}`);
}
