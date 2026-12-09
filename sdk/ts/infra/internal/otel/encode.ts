// The packed span buffers. The layout is documented by its decoder,
// `crates/encore_telemetry/src/packed.rs`.

import type {
  Attributes,
  HrTime,
  Link,
  SpanContext,
  TimeInput,
} from '@opentelemetry/api';

export const VERSION = 1;
export const HEADER_LEN = 120;
export const ATTR_LEN = 24;
export const ITEM_LEN = 8;
export const EVENT_LEN = 24;
export const LINK_LEN = 48;

/** Length of a span context buffer: trace id, span id, flags. */
export const CTX_LEN = 25;

/** Bounds the buffer; the runtime enforces the real limits. */
export const MAX_COUNT = 128;

export const TYPE_STR = 0;
export const TYPE_BOOL = 1;
export const TYPE_I64 = 2;
export const TYPE_F64 = 3;
export const TYPE_STR_ARRAY = 4;
export const TYPE_BOOL_ARRAY = 5;
export const TYPE_I64_ARRAY = 6;
export const TYPE_F64_ARRAY = 7;

const I64_MAX = (1n << 63n) - 1n;
const I64_MIN = -(1n << 63n);

type Value =
  | {t: typeof TYPE_STR; v: string}
  | {t: typeof TYPE_BOOL; v: boolean}
  | {t: typeof TYPE_I64; v: bigint}
  | {t: typeof TYPE_F64; v: number}
  | {t: typeof TYPE_STR_ARRAY; v: string[]}
  | {t: typeof TYPE_BOOL_ARRAY; v: boolean[]}
  | {t: typeof TYPE_I64_ARRAY; v: bigint[]}
  | {t: typeof TYPE_F64_ARRAY; v: number[]};

interface Entry {
  key: string;
  value: Value;
}

function clampI64(v: bigint): bigint {
  return v > I64_MAX ? I64_MAX : v < I64_MIN ? I64_MIN : v;
}

function isInt(v: unknown): boolean {
  return typeof v === 'bigint' || Number.isSafeInteger(v);
}

/** An attribute value as a packed value; `undefined` when unsupported. */
export function toValue(v: unknown): Value | undefined {
  switch (typeof v) {
    case 'string':
      return {t: TYPE_STR, v};
    case 'boolean':
      return {t: TYPE_BOOL, v};
    case 'number':
      return Number.isSafeInteger(v)
        ? {t: TYPE_I64, v: BigInt(v)}
        : {t: TYPE_F64, v};
    case 'bigint':
      return {t: TYPE_I64, v: clampI64(v)};
    case 'object':
      if (Array.isArray(v)) return arrayValue(v);
      return undefined;
    default:
      return undefined;
  }
}

/** Typed by the first non-null item; items of other types are dropped. */
function arrayValue(arr: unknown[]): Value | undefined {
  const first = arr.find(x => x != null);
  switch (typeof first) {
    case 'undefined':
    case 'string':
      return {
        t: TYPE_STR_ARRAY,
        v: arr.filter((x): x is string => typeof x === 'string'),
      };
    case 'boolean':
      return {
        t: TYPE_BOOL_ARRAY,
        v: arr.filter((x): x is boolean => typeof x === 'boolean'),
      };
    case 'number':
    case 'bigint': {
      const nums = arr.filter(
        (x): x is number | bigint =>
          typeof x === 'number' || typeof x === 'bigint',
      );
      return nums.every(isInt)
        ? {t: TYPE_I64_ARRAY, v: nums.map(x => clampI64(BigInt(x)))}
        : {t: TYPE_F64_ARRAY, v: nums.map(Number)};
    }
    default:
      return undefined;
  }
}

/** An instrumentation scope. */
export interface Scope {
  name: string;
  version?: string;
}

/** The span-level fields of a packed buffer. */
export interface PackedHeader {
  scope: Scope;
  name: string;
  kind: number;
  statusCode: number;
  /** Read for ERROR only. */
  statusMessage?: string;
  tracestate?: string;
  /** 25-byte span context; zeros when absent. */
  ctx?: Buffer;
  /** 8 bytes; zeros when absent. */
  parentSpanId?: Buffer;
  startUnixNanos?: bigint;
  startMonoNanos?: bigint;
  /** Zero or absent: the runtime's clock. */
  endUnixNanos?: bigint;
}

type Ref = (off: number, data: string) => void;

interface EventRec {
  name: string;
  timeUnixNanos: bigint;
  first: number;
  count: number;
}

interface LinkRec {
  ctx: Buffer;
  tracestate: string;
  first: number;
  count: number;
}

/** Builds one packed buffer. Span attributes first, then events and links
 * in any order, then `finish`. */
export class PackedWriter {
  private readonly attrs: Entry[] = [];
  private spanAttrCount = 0;
  private readonly events: EventRec[] = [];
  private readonly links: LinkRec[] = [];

  spanAttrs(attrs: Attributes | undefined): this {
    if (this.attrs.length > 0 || this.events.length || this.links.length) {
      throw new Error('span attributes must be written first');
    }
    this.pushAttrs(attrs);
    this.spanAttrCount = this.attrs.length;
    return this;
  }

  event(name: string, timeUnixNanos: bigint, attrs?: Attributes): this {
    if (this.events.length >= MAX_COUNT) return this;
    const [first, count] = this.pushAttrs(attrs);
    this.events.push({name, timeUnixNanos, first, count});
    return this;
  }

  /** `ctx`: 25 bytes. */
  link(ctx: Buffer, tracestate: string, attrs?: Attributes): this {
    if (this.links.length >= MAX_COUNT) return this;
    const [first, count] = this.pushAttrs(attrs);
    this.links.push({ctx, tracestate, first, count});
    return this;
  }

  private pushAttrs(attrs: Attributes | undefined): [number, number] {
    const first = this.attrs.length;
    if (attrs) {
      let n = 0;
      for (const key of Object.keys(attrs)) {
        if (n >= MAX_COUNT) break;
        const value = toValue(attrs[key]);
        if (value === undefined) continue;
        this.attrs.push({key, value});
        n++;
      }
    }
    return [first, this.attrs.length - first];
  }

  finish(h: PackedHeader): Buffer {
    return this.pack(HEADER_LEN, (fixed, ref, itemCount) => {
      fixed[0] = VERSION;
      fixed[1] = h.kind;
      fixed[2] = h.statusCode;
      fixed[3] = h.ctx ? h.ctx[24]! : 0;
      fixed.writeUInt32LE(this.spanAttrCount, 4);
      fixed.writeUInt32LE(this.attrs.length, 8);
      fixed.writeUInt32LE(itemCount, 12);
      fixed.writeUInt32LE(this.events.length, 16);
      fixed.writeUInt32LE(this.links.length, 20);
      ref(24, h.name);
      ref(32, h.statusMessage ?? '');
      ref(40, h.tracestate ?? '');
      ref(104, h.scope.name);
      ref(112, h.scope.version ?? '');
      if (h.ctx) h.ctx.copy(fixed, 48, 0, 24);
      if (h.parentSpanId) h.parentSpanId.copy(fixed, 72, 0, 8);
      fixed.writeBigUInt64LE(h.startUnixNanos ?? 0n, 80);
      fixed.writeBigUInt64LE(h.startMonoNanos ?? 0n, 88);
      fixed.writeBigUInt64LE(h.endUnixNanos ?? 0n, 96);
    });
  }

  /** Lays out header, attributes, items, events, links, and the data
   * table. `header` runs first, so its strings lead the table. */
  private pack(
    headerLen: number,
    header: (fixed: Buffer, ref: Ref, itemCount: number) => void,
  ): Buffer {
    const attrs = this.attrs;
    let itemCount = 0;
    for (const a of attrs) {
      if (a.value.t >= TYPE_STR_ARRAY)
        itemCount += (a.value.v as unknown[]).length;
    }
    const attrsOff = headerLen;
    const itemsOff = attrsOff + attrs.length * ATTR_LEN;
    const eventsOff = itemsOff + itemCount * ITEM_LEN;
    const linksOff = eventsOff + this.events.length * EVENT_LEN;
    const tableOff = linksOff + this.links.length * LINK_LEN;

    const fixed = Buffer.alloc(tableOff);
    const table: string[] = [];
    let tableLen = 0;
    const ref: Ref = (off, data) => {
      const n = Buffer.byteLength(data, 'utf8');
      fixed.writeUInt32LE(tableLen, off);
      fixed.writeUInt32LE(n, off + 4);
      if (n > 0) {
        table.push(data);
        tableLen += n;
      }
    };

    header(fixed, ref, itemCount);

    let item = 0;
    const items = <T>(
      v: number,
      xs: T[],
      write: (off: number, x: T) => void,
    ) => {
      fixed.writeUInt32LE(item, v);
      fixed.writeUInt32LE(xs.length, v + 4);
      for (const x of xs) write(itemsOff + item++ * ITEM_LEN, x);
    };
    attrs.forEach((a, i) => {
      const off = attrsOff + i * ATTR_LEN;
      ref(off, a.key);
      fixed[off + 8] = a.value.t;
      const v = off + 16;
      switch (a.value.t) {
        case TYPE_STR:
          ref(v, a.value.v);
          break;
        case TYPE_BOOL:
          fixed[v] = a.value.v ? 1 : 0;
          break;
        case TYPE_I64:
          fixed.writeBigInt64LE(a.value.v, v);
          break;
        case TYPE_F64:
          fixed.writeDoubleLE(a.value.v, v);
          break;
        case TYPE_STR_ARRAY:
          items(v, a.value.v, ref);
          break;
        case TYPE_BOOL_ARRAY:
          items(v, a.value.v, (o, x) => (fixed[o] = x ? 1 : 0));
          break;
        case TYPE_I64_ARRAY:
          items(v, a.value.v, (o, x) => fixed.writeBigInt64LE(x, o));
          break;
        case TYPE_F64_ARRAY:
          items(v, a.value.v, (o, x) => fixed.writeDoubleLE(x, o));
          break;
      }
    });

    this.events.forEach((e, i) => {
      const off = eventsOff + i * EVENT_LEN;
      ref(off, e.name);
      fixed.writeBigUInt64LE(e.timeUnixNanos, off + 8);
      fixed.writeUInt32LE(e.first, off + 16);
      fixed.writeUInt32LE(e.count, off + 20);
    });

    this.links.forEach((l, i) => {
      const off = linksOff + i * LINK_LEN;
      l.ctx.copy(fixed, off, 0, CTX_LEN);
      ref(off + 28, l.tracestate);
      fixed.writeUInt32LE(l.first, off + 36);
      fixed.writeUInt32LE(l.count, off + 40);
    });

    const out = Buffer.allocUnsafe(tableOff + tableLen);
    fixed.copy(out, 0);
    let off = tableOff;
    for (const d of table) off += out.write(d, off, 'utf8');
    return out;
  }
}

/** The 25-byte buffer of a hex span context. */
export function ctxBytes(sc: SpanContext): Buffer {
  const buf = Buffer.alloc(CTX_LEN);
  buf.write(sc.traceId, 0, 16, 'hex');
  buf.write(sc.spanId, 16, 8, 'hex');
  buf[24] = sc.traceFlags & 0xff;
  return buf;
}

function writeLinks(w: PackedWriter, links: readonly Link[] | undefined) {
  for (const l of links ?? []) {
    w.link(
      ctxBytes(l.context),
      l.context.traceState?.serialize() ?? '',
      l.attributes,
    );
  }
}

/** The start buffer: scope, attributes, and links; other fields zero. */
export function encodeStart(
  scope: Scope,
  attrs: Attributes | undefined,
  links: readonly Link[] | undefined,
): Buffer {
  const w = new PackedWriter().spanAttrs(attrs);
  writeLinks(w, links);
  return w.finish({scope, name: '', kind: 0, statusCode: 0});
}

export interface PackedEvent {
  name: string;
  timeUnixNanos: bigint;
  attributes?: Attributes;
}

/** Everything a finished span carries. */
export interface PackedSpanEnd extends PackedHeader {
  ctx: Buffer;
  attributes: Attributes;
  events: readonly PackedEvent[];
  links: readonly Link[];
}

/** The end buffer of a finished span. */
export function encodeEnd(span: PackedSpanEnd): Buffer {
  const w = new PackedWriter().spanAttrs(span.attributes);
  for (const e of span.events) w.event(e.name, e.timeUnixNanos, e.attributes);
  writeLinks(w, span.links);
  return w.finish(span);
}

// Wall clock in nanoseconds, from a monotonic source anchored once.
const anchor = BigInt(Date.now()) * 1_000_000n - process.hrtime.bigint();

export function nowUnixNanos(): bigint {
  return anchor + process.hrtime.bigint();
}

function isHrTime(t: unknown): t is HrTime {
  return (
    Array.isArray(t) &&
    t.length === 2 &&
    typeof t[0] === 'number' &&
    typeof t[1] === 'number'
  );
}

export function isTimeInput(t: unknown): t is TimeInput {
  return isHrTime(t) || typeof t === 'number' || t instanceof Date;
}

function millisToNanos(ms: number): bigint {
  const whole = Math.trunc(ms);
  return BigInt(whole) * 1_000_000n + BigInt(Math.round((ms - whole) * 1e6));
}

/** Unix nanoseconds of a time input. Numbers are epoch milliseconds, or
 * `performance.now()` offsets when not above `performance.now()`, as in
 * the OTel SDK. */
export function timeToUnixNanos(t: TimeInput): bigint {
  if (isHrTime(t))
    return BigInt(t[0]) * 1_000_000_000n + BigInt(Math.trunc(t[1]));
  if (t instanceof Date) return BigInt(t.getTime()) * 1_000_000n;
  return millisToNanos(t <= performance.now() ? performance.timeOrigin + t : t);
}
