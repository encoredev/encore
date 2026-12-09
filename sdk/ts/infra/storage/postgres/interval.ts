const MICROS_PER_SECOND = 1_000_000;
const MICROS_PER_MINUTE = 60 * MICROS_PER_SECOND;
const MICROS_PER_HOUR = 60 * MICROS_PER_MINUTE;
const INT32_MAX = 2 ** 31 - 1;

/**
 * Represents a PostgreSQL `interval` with its three independent components —
 * `months`, `days`, and `microseconds` — matching PostgreSQL's internal model
 * (months do not have a fixed number of days, and days do not have a fixed
 * number of microseconds across daylight-saving transitions).
 *
 * `interval` columns are returned as ISO 8601 strings (e.g.
 * `'P1Y2M3DT4H5M6.5S'` or `'P1M-2D'`), which can be parsed with
 * {@link Interval.parse}. Query parameters for `interval` columns accept an
 * `Interval`, a `Temporal.Duration`, or any string PostgreSQL parses (e.g.
 * `'1 day 02:00:00'`, `'P1DT2H'`, `'90 minutes'`).
 *
 * @example
 * const row = await db.queryRow`SELECT ${new Interval(1, 0, 0)} + now() AS due`;
 * const {d} = await db.queryRow`SELECT interval '1 day 2 hours' AS d`;
 * Interval.parse(d); // months 0, days 1, microseconds 7_200_000_000
 */
export class Interval {
  /**
   * @param months - Whole months (signed 32-bit integer).
   * @param days - Whole days (signed 32-bit integer).
   * @param microseconds - Whole microseconds (safe integer).
   */
  constructor(
    readonly months: number,
    readonly days: number,
    readonly microseconds: number,
  ) {
    check('months', months, INT32_MAX);
    check('days', days, INT32_MAX);
    check('microseconds', microseconds, Number.MAX_SAFE_INTEGER);
  }

  /**
   * Parses an interval string in ISO 8601 format (`P1Y2M3DT4H5M6.5S`, `P2W`)
   * or PostgreSQL's default format (`1 year 2 mons 3 days 04:05:06.5`,
   * `-1 days +02:00:00`). All components except seconds must be whole numbers;
   * infinite intervals (`infinity`, `-infinity`) throw. To parse other
   * PostgreSQL interval syntaxes, pass the string directly as a query
   * parameter instead.
   *
   * @throws {TypeError} If `s` is not in a supported format.
   */
  static parse(s: string): Interval {
    const parsed = parseISO(s) ?? parsePostgres(s);
    if (parsed === null) {
      throw new TypeError(
        `invalid interval ${JSON.stringify(s)}: expected ISO 8601 ("P1M2DT3S") or Postgres ("1 mon 2 days 00:00:03")`,
      );
    }
    return new Interval(parsed.months, parsed.days, parsed.microseconds);
  }

  /** Formats the interval as an ISO 8601 duration string (e.g. `P1Y2M3DT4H5M6.5S`, `PT0S`). */
  toString(): string {
    const years = Math.trunc(this.months / 12);
    const months = this.months % 12;
    const hours = Math.trunc(this.microseconds / MICROS_PER_HOUR);
    let rest = this.microseconds % MICROS_PER_HOUR;
    const minutes = Math.trunc(rest / MICROS_PER_MINUTE);
    rest %= MICROS_PER_MINUTE;
    const date = part(years, 'Y') + part(months, 'M') + part(this.days, 'D');
    let time = part(hours, 'H') + part(minutes, 'M');
    if (rest !== 0) {
      const sign = rest < 0 ? '-' : '';
      const abs = Math.abs(rest);
      const fraction = String(abs % MICROS_PER_SECOND)
        .padStart(6, '0')
        .replace(/0+$/, '');
      time += `${sign}${Math.trunc(abs / MICROS_PER_SECOND)}${fraction ? '.' + fraction : ''}S`;
    }
    if (date === '' && time === '') return 'PT0S';
    return 'P' + date + (time ? 'T' + time : '');
  }

  toJSON(): string {
    return this.toString();
  }

  private get __encore_interval(): boolean {
    return true;
  }
}

function check(name: string, value: number, max: number) {
  if (!Number.isInteger(value) || Math.abs(value) > max) {
    throw new RangeError(
      `Interval ${name} must be an integer with magnitude at most ${max}, got ${value}`,
    );
  }
}

function part(n: number, unit: string): string {
  return n === 0 ? '' : `${n}${unit}`;
}

interface Parts {
  months: number;
  days: number;
  microseconds: number;
}

const ISO =
  /^P(?:([+-]?\d+)Y)?(?:([+-]?\d+)M)?(?:([+-]?\d+)W)?(?:([+-]?\d+)D)?(?:T(?:([+-]?\d+)H)?(?:([+-]?\d+)M)?(?:([+-]?\d+(?:\.\d{1,6})?)S)?)?$/i;

function parseISO(s: string): Parts | null {
  const m = ISO.exec(s.trim());
  // "P" and "PT" alone name no part.
  if (m === null || m.slice(1).every(g => g === undefined)) return null;
  const n = (g: string | undefined) => (g === undefined ? 0 : Number(g));
  return {
    months: n(m[1]) * 12 + n(m[2]),
    days: n(m[3]) * 7 + n(m[4]),
    microseconds:
      n(m[5]) * MICROS_PER_HOUR +
      n(m[6]) * MICROS_PER_MINUTE +
      seconds(m[7] ?? '0'),
  };
}

const UNITS: Record<string, keyof Parts | 'years'> = {
  year: 'years',
  years: 'years',
  mon: 'months',
  mons: 'months',
  day: 'days',
  days: 'days',
};
const TIME = /^([+-])?(\d+):(\d{2}):(\d{2}(?:\.\d{1,6})?)$/;

function parsePostgres(s: string): Parts | null {
  const words = s.trim().split(/\s+/);
  const parts: Parts = {months: 0, days: 0, microseconds: 0};
  let any = false;
  for (let i = 0; i < words.length; i++) {
    const time = TIME.exec(words[i]);
    if (time !== null) {
      const sign = time[1] === '-' ? -1 : 1;
      parts.microseconds +=
        sign *
        (Number(time[2]) * MICROS_PER_HOUR +
          Number(time[3]) * MICROS_PER_MINUTE +
          seconds(time[4]));
      any = true;
      continue;
    }
    const unit = UNITS[words[i + 1]?.toLowerCase()];
    if (!/^[+-]?\d+$/.test(words[i]) || unit === undefined) return null;
    const n = Number(words[i]);
    if (unit === 'years') parts.months += n * 12;
    else parts[unit] += n;
    any = true;
    i++;
  }
  return any ? parts : null;
}

/** Converts a decimal seconds string (up to 6 decimal places) into microseconds. */
function seconds(s: string): number {
  const negative = s.startsWith('-');
  const [whole, fraction = ''] = s.replace(/^[+-]/, '').split('.');
  const micros =
    Number(whole) * MICROS_PER_SECOND + Number(fraction.padEnd(6, '0'));
  return negative ? -micros : micros;
}
