import {expect, test} from 'bun:test';
import {Interval} from './interval';

const HOUR = 3_600_000_000;

function parts(i: Interval) {
  return [i.months, i.days, i.microseconds];
}

test('parses ISO 8601', () => {
  expect(parts(Interval.parse('P1Y2M3DT4H5M6.5S'))).toEqual([
    14,
    3,
    4 * HOUR + 5 * 60_000_000 + 6_500_000,
  ]);
  expect(parts(Interval.parse('P2W'))).toEqual([0, 14, 0]);
  expect(parts(Interval.parse('PT0S'))).toEqual([0, 0, 0]);
  expect(parts(Interval.parse('P-1Y-2M3DT-4H-5M-6.000001S'))).toEqual([
    -14,
    3,
    -(4 * HOUR + 5 * 60_000_000 + 6_000_001),
  ]);
});

test("parses Postgres's default output", () => {
  expect(parts(Interval.parse('1 year 2 mons 3 days 04:05:06.5'))).toEqual([
    14,
    3,
    4 * HOUR + 5 * 60_000_000 + 6_500_000,
  ]);
  expect(parts(Interval.parse('-1 days +02:00:00'))).toEqual([0, -1, 2 * HOUR]);
  expect(parts(Interval.parse('-1 mons +40 days -01:00:00'))).toEqual([
    -1,
    40,
    -HOUR,
  ]);
  expect(parts(Interval.parse('100:00:00'))).toEqual([0, 0, 100 * HOUR]);
  expect(parts(Interval.parse('00:00:00'))).toEqual([0, 0, 0]);
});

test('refuses what it cannot parse', () => {
  for (const s of ['', 'P', 'PT', '1 fortnight', 'P1.5Y', '1 day 2', 'soon']) {
    expect(() => Interval.parse(s)).toThrow(TypeError);
  }
});

test('writes ISO 8601 as Postgres does', () => {
  expect(
    new Interval(14, 3, 4 * HOUR + 5 * 60_000_000 + 6_500_000).toString(),
  ).toBe('P1Y2M3DT4H5M6.5S');
  expect(new Interval(0, 0, 0).toString()).toBe('PT0S');
  expect(new Interval(-14, 3, -HOUR - 1).toString()).toBe(
    'P-1Y-2M3DT-1H-0.000001S',
  );
  expect(new Interval(0, 1, 0).toString()).toBe('P1D');
  expect(new Interval(0, 0, 30_000_000).toString()).toBe('PT30S');
  expect(JSON.stringify({d: new Interval(1, 0, 0)})).toBe('{"d":"P1M"}');
  for (const i of [
    new Interval(14, 3, 4 * HOUR + 6_500_000),
    new Interval(-1, 40, -HOUR),
    new Interval(0, 0, 1),
  ]) {
    expect(parts(Interval.parse(i.toString()))).toEqual(parts(i));
  }
});

test('holds only what Postgres does', () => {
  expect(() => new Interval(1.5, 0, 0)).toThrow(RangeError);
  expect(() => new Interval(0, 2 ** 31, 0)).toThrow(RangeError);
  expect(() => new Interval(0, 0, 2 ** 53)).toThrow(RangeError);
  expect(() => new Interval(0, 0, NaN)).toThrow(RangeError);
});
