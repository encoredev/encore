// Golden fixture `crates/encore_telemetry/src/testdata/golden.hex`: lowercase hex of
// `encodeEnd(golden)`, one line, trailing newline. `UPDATE_GOLDEN=1`
// rewrites it. Decoded by a Rust test with `SpanEnd::from_packed`.
//
// Values:
//   scope "svc" version "1.2.3"
//   name "svc.Op", kind CLIENT (2), status ERROR "boom"
//   trace id 0102030405060708090a0b0c0d0e0f10, span id 0a0b0c0d0e0f1011,
//   trace flags 01, tracestate "vendor=k:v,other=x"
//   parent span id 1112131415161718
//   start unix 1700000000000000000, start mono 42,
//   end unix 1700000000000001000
//   span attributes, in order:
//     s STR "héllo", b BOOL true, i I64 -7, f F64 1.5,
//     big I64 9007199254740993 (bigint), sa STR_ARRAY ["x", "y"], ba BOOL_ARRAY [true, false],
//     ia I64_ARRAY [1, -2, 3], fa F64_ARRAY [1.5, 2]
//   events:
//     "exception" at 1700000000000000500, exception.message STR "boom"
//     "retry" at 1700000000000000700, no attributes
//   link: trace id 3132333435363738393a3b3c3d3e3f40, span id
//     4142434445464748, flags 01, tracestate "k=v", l I64 3

import {describe, expect, test} from 'bun:test';
import {existsSync, readFileSync, writeFileSync} from 'node:fs';
import {createTraceState, type Attributes} from '@opentelemetry/api';
import {
  ATTR_LEN,
  encodeEnd,
  encodeStart,
  EVENT_LEN,
  HEADER_LEN,
  ITEM_LEN,
  LINK_LEN,
  MAX_COUNT,
  timeToUnixNanos,
  toValue,
  TYPE_BOOL,
  TYPE_BOOL_ARRAY,
  TYPE_F64,
  TYPE_F64_ARRAY,
  TYPE_I64,
  TYPE_I64_ARRAY,
  TYPE_STR,
  TYPE_STR_ARRAY,
  type PackedSpanEnd,
} from './encode';

const GOLDEN_PATH = `${import.meta.dir}/../../../../../crates/encore_telemetry/src/testdata/golden.hex`;

const golden: PackedSpanEnd = {
  scope: {name: 'svc', version: '1.2.3'},
  name: 'svc.Op',
  kind: 2,
  statusCode: 2,
  statusMessage: 'boom',
  tracestate: 'vendor=k:v,other=x',
  ctx: Buffer.from(
    '0102030405060708090a0b0c0d0e0f10' + '0a0b0c0d0e0f1011' + '01',
    'hex',
  ),
  parentSpanId: Buffer.from('1112131415161718', 'hex'),
  startUnixNanos: 1_700_000_000_000_000_000n,
  startMonoNanos: 42n,
  endUnixNanos: 1_700_000_000_000_001_000n,
  attributes: {
    s: 'héllo',
    b: true,
    i: -7,
    f: 1.5,
    big: 9007199254740993n,
    sa: ['x', 'y'],
    ba: [true, false],
    ia: [1, -2, 3],
    fa: [1.5, 2],
  } as unknown as Attributes,
  events: [
    {
      name: 'exception',
      timeUnixNanos: 1_700_000_000_000_000_500n,
      attributes: {'exception.message': 'boom'},
    },
    {name: 'retry', timeUnixNanos: 1_700_000_000_000_000_700n},
  ],
  links: [
    {
      context: {
        traceId: '3132333435363738393a3b3c3d3e3f40',
        spanId: '4142434445464748',
        traceFlags: 1,
        traceState: createTraceState('k=v'),
      },
      attributes: {l: 3},
    },
  ],
};

function tableOff(buf: Buffer): number {
  return (
    HEADER_LEN +
    buf.readUInt32LE(8) * ATTR_LEN +
    buf.readUInt32LE(12) * ITEM_LEN +
    buf.readUInt32LE(16) * EVENT_LEN +
    buf.readUInt32LE(20) * LINK_LEN
  );
}

function data(buf: Buffer, off: number): Buffer {
  const start = tableOff(buf) + buf.readUInt32LE(off);
  return buf.subarray(start, start + buf.readUInt32LE(off + 4));
}

const str = (buf: Buffer, off: number) => data(buf, off).toString('utf8');
const attr = (i: number) => HEADER_LEN + i * ATTR_LEN;

describe('encodeEnd', () => {
  const buf = encodeEnd(golden);

  test('matches the golden fixture', () => {
    const got = buf.toString('hex');
    if (process.env.UPDATE_GOLDEN === '1' || !existsSync(GOLDEN_PATH)) {
      if (process.env.UPDATE_GOLDEN !== '1') {
        throw new Error(`missing ${GOLDEN_PATH}; run with UPDATE_GOLDEN=1`);
      }
      writeFileSync(GOLDEN_PATH, got + '\n');
    }
    expect(got).toBe(readFileSync(GOLDEN_PATH, 'utf8').trim());
  });

  test('header', () => {
    expect(buf[0]).toBe(1);
    expect(buf[1]).toBe(2);
    expect(buf[2]).toBe(2);
    expect(buf[3]).toBe(1);
    expect(buf.readUInt32LE(4)).toBe(9);
    expect(buf.readUInt32LE(8)).toBe(11);
    expect(buf.readUInt32LE(12)).toBe(9);
    expect(buf.readUInt32LE(16)).toBe(2);
    expect(buf.readUInt32LE(20)).toBe(1);
    expect(str(buf, 24)).toBe('svc.Op');
    expect(str(buf, 32)).toBe('boom');
    expect(str(buf, 40)).toBe('vendor=k:v,other=x');
    expect(buf.toString('hex', 48, 64)).toBe(
      '0102030405060708090a0b0c0d0e0f10',
    );
    expect(buf.toString('hex', 64, 72)).toBe('0a0b0c0d0e0f1011');
    expect(buf.toString('hex', 72, 80)).toBe('1112131415161718');
    expect(buf.readBigUInt64LE(80)).toBe(1_700_000_000_000_000_000n);
    expect(buf.readBigUInt64LE(88)).toBe(42n);
    expect(buf.readBigUInt64LE(96)).toBe(1_700_000_000_000_001_000n);
    expect(str(buf, 104)).toBe('svc');
    expect(str(buf, 112)).toBe('1.2.3');
  });

  test('attributes', () => {
    const types = Array.from({length: 11}, (_, i) => buf[attr(i) + 8]);
    expect(types).toEqual([
      TYPE_STR,
      TYPE_BOOL,
      TYPE_I64,
      TYPE_F64,
      TYPE_I64,
      TYPE_STR_ARRAY,
      TYPE_BOOL_ARRAY,
      TYPE_I64_ARRAY,
      TYPE_F64_ARRAY,
      TYPE_STR,
      TYPE_I64,
    ]);
    expect(str(buf, attr(0))).toBe('s');
    expect(str(buf, attr(0) + 16)).toBe('héllo');
    expect(buf[attr(1) + 16]).toBe(1);
    expect(buf.readBigInt64LE(attr(2) + 16)).toBe(-7n);
    expect(buf.readDoubleLE(attr(3) + 16)).toBe(1.5);
    expect(buf.readBigInt64LE(attr(4) + 16)).toBe(9007199254740993n);
    const items = HEADER_LEN + 11 * ATTR_LEN;
    // ia: items [4, 7)
    expect(buf.readUInt32LE(attr(7) + 16)).toBe(4);
    expect(buf.readUInt32LE(attr(7) + 20)).toBe(3);
    expect(buf.readBigInt64LE(items + 5 * ITEM_LEN)).toBe(-2n);
    expect(str(buf, items + ITEM_LEN)).toBe('y');
  });

  test('events and links', () => {
    const events = HEADER_LEN + 11 * ATTR_LEN + 9 * ITEM_LEN;
    expect(str(buf, events)).toBe('exception');
    expect(buf.readBigUInt64LE(events + 8)).toBe(1_700_000_000_000_000_500n);
    expect(buf.readUInt32LE(events + 16)).toBe(9);
    expect(buf.readUInt32LE(events + 20)).toBe(1);
    expect(str(buf, events + EVENT_LEN)).toBe('retry');
    expect(buf.readUInt32LE(events + EVENT_LEN + 20)).toBe(0);
    const link = events + 2 * EVENT_LEN;
    expect(buf.toString('hex', link, link + 24)).toBe(
      '3132333435363738393a3b3c3d3e3f40' + '4142434445464748',
    );
    expect(buf[link + 24]).toBe(1);
    expect(str(buf, link + 28)).toBe('k=v');
    expect(buf.readUInt32LE(link + 36)).toBe(10);
    expect(buf.readUInt32LE(link + 40)).toBe(1);
  });
});

describe('encodeStart', () => {
  test('scope, attributes, and links, zero header', () => {
    const buf = encodeStart({name: 'lib'}, {a: 'x'}, golden.links);
    expect(buf[0]).toBe(1);
    expect(buf.readUInt32LE(4)).toBe(1);
    expect(buf.readUInt32LE(20)).toBe(1);
    expect(buf.subarray(48, 104).every(b => b === 0)).toBe(true);
    expect(str(buf, 104)).toBe('lib');
    expect(str(buf, 112)).toBe('');
  });

  test('counts are capped', () => {
    const attrs: Attributes = {};
    for (let i = 0; i < MAX_COUNT + 5; i++) attrs[`k${i}`] = i;
    expect(encodeStart({name: 'lib'}, attrs, undefined).readUInt32LE(4)).toBe(
      MAX_COUNT,
    );
  });
});

describe('toValue', () => {
  test('numbers', () => {
    expect(toValue(2)).toEqual({t: TYPE_I64, v: 2n});
    expect(toValue(2.5)).toEqual({t: TYPE_F64, v: 2.5});
    expect(toValue(2 ** 60)).toEqual({t: TYPE_F64, v: 2 ** 60});
    expect(toValue(1n << 70n)).toEqual({t: TYPE_I64, v: (1n << 63n) - 1n});
    expect(toValue(-(1n << 70n))).toEqual({t: TYPE_I64, v: -(1n << 63n)});
  });

  test('arrays drop mixed and null items', () => {
    expect(toValue(['a', 1, null, 'b'])).toEqual({
      t: TYPE_STR_ARRAY,
      v: ['a', 'b'],
    });
    expect(toValue([null, true, 'x'])).toEqual({
      t: TYPE_BOOL_ARRAY,
      v: [true],
    });
    expect(toValue([1, 2.5])).toEqual({t: TYPE_F64_ARRAY, v: [1, 2.5]});
    expect(toValue([1, 2n])).toEqual({t: TYPE_I64_ARRAY, v: [1n, 2n]});
    expect(toValue([])).toEqual({t: TYPE_STR_ARRAY, v: []});
  });

  test('unsupported', () => {
    expect(toValue(undefined)).toBeUndefined();
    expect(toValue(null)).toBeUndefined();
    expect(toValue({})).toBeUndefined();
    expect(toValue([{}])).toBeUndefined();
    expect(toValue(new Uint8Array([1]))).toBeUndefined();
  });
});

describe('timeToUnixNanos', () => {
  test('inputs', () => {
    expect(timeToUnixNanos([1_700_000_000, 5])).toBe(
      1_700_000_000_000_000_005n,
    );
    expect(timeToUnixNanos(new Date(1_700_000_000_000))).toBe(
      1_700_000_000_000_000_000n,
    );
    expect(timeToUnixNanos(1_700_000_000_000.5)).toBe(
      1_700_000_000_000_500_000n,
    );
  });
});
