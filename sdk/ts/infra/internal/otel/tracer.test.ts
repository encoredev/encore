import {beforeEach, describe, expect, test} from 'bun:test';
import {
  context,
  createTraceState,
  ROOT_CONTEXT,
  SpanKind,
  SpanStatusCode,
  trace,
  type Span as ApiSpan,
} from '@opentelemetry/api';
import {
  ATTR_LEN,
  EVENT_LEN,
  HEADER_LEN,
  ITEM_LEN,
  LINK_LEN,
  MAX_COUNT,
  TYPE_I64,
  TYPE_STR,
} from './encode';
import {Field} from '../../reqctx/mod';
import {
  activeCtxBytes,
  Span,
  ContextManager,
  TracerProvider,
  type Backend,
} from './index';

interface StartCall {
  name: string;
  kind: number;
  parent?: Buffer;
  tracestate?: string;
  startUnixNanos?: bigint;
  packed: Buffer;
}

/** Deterministic ids: span id n = 00..0n, a root's trace id = n repeated.
 * A child keeps its parent's flags; a root gets `rootFlags`. */
class FakeBackend implements Backend {
  n = 0;
  rootFlags = 1;
  starts: StartCall[] = [];
  ends: Buffer[] = [];

  startSpan(
    name: string,
    kind: number,
    parent: Buffer | undefined,
    tracestate: string | undefined,
    startUnixNanos: bigint | undefined,
    packed: Buffer,
  ) {
    this.starts.push({
      name,
      kind,
      parent,
      tracestate,
      startUnixNanos,
      packed,
    });
    const n = ++this.n;
    const ctx = Buffer.alloc(25);
    if (parent) parent.copy(ctx, 0, 0, 16);
    else ctx.fill(n, 0, 16);
    ctx[23] = n;
    ctx[24] = parent ? parent[24]! : this.rootFlags;
    return {
      ctx,
      tracestate: tracestate ?? '',
      startUnixNanos: startUnixNanos ?? 1000n,
      startMonoNanos: 7n,
    };
  }

  endSpan(packed: Buffer) {
    this.ends.push(packed);
  }
}

const backend = new FakeBackend();
// A no-op when another test file registered one first.
context.setGlobalContextManager(new ContextManager());
trace.setGlobalTracerProvider(new TracerProvider(backend));
const tracer = trace.getTracer('test');

function tableOff(buf: Buffer): number {
  return (
    HEADER_LEN +
    buf.readUInt32LE(8) * ATTR_LEN +
    buf.readUInt32LE(12) * ITEM_LEN +
    buf.readUInt32LE(16) * EVENT_LEN +
    buf.readUInt32LE(20) * LINK_LEN
  );
}

function str(buf: Buffer, off: number): string {
  const start = tableOff(buf) + buf.readUInt32LE(off);
  return buf.subarray(start, start + buf.readUInt32LE(off + 4)).toString();
}

/** A packed span's string and integer attributes. */
function decodeAttributes(buf: Buffer): Record<string, string | number> {
  const out: Record<string, string | number> = {};
  for (let i = 0; i < buf.readUInt32LE(4); i++) {
    const off = HEADER_LEN + i * ATTR_LEN;
    if (buf[off + 8] === TYPE_STR) out[str(buf, off)] = str(buf, off + 16);
    if (buf[off + 8] === TYPE_I64) {
      out[str(buf, off)] = Number(buf.readBigInt64LE(off + 16));
    }
  }
  return out;
}

beforeEach(() => {
  backend.n = 0;
  backend.rootFlags = 1;
  backend.starts = [];
  backend.ends = [];
});

describe('Tracer', () => {
  test("spans carry the tracer's scope on start and end", () => {
    const lib = trace.getTracer('lib', '1.2.3');
    expect(trace.getTracer('lib', '1.2.3')).toBe(lib);
    expect(trace.getTracer('lib')).not.toBe(lib);
    lib.startSpan('s').end();
    for (const packed of [backend.starts[0]!.packed, backend.ends[0]!]) {
      expect(str(packed, 104)).toBe('lib');
      expect(str(packed, 112)).toBe('1.2.3');
    }
    tracer.startSpan('t').end();
    expect(str(backend.ends[1]!, 104)).toBe('test');
    expect(str(backend.ends[1]!, 112)).toBe('');
  });

  test("child span carries the parent's trace id and span id", () => {
    const parent = tracer.startSpan('parent');
    expect(parent).toBeInstanceOf(Span);
    expect(backend.starts[0]!.parent).toBeUndefined();
    const child = tracer.startSpan(
      'child',
      {kind: SpanKind.CLIENT},
      trace.setSpan(ROOT_CONTEXT, parent),
    );
    const p = parent.spanContext();
    const c = child.spanContext();
    expect(c.traceId).toBe(p.traceId);
    expect(c.spanId).not.toBe(p.spanId);
    expect(backend.starts[1]!.parent!.toString('hex', 16, 24)).toBe(p.spanId);

    child.end();
    const packed = backend.ends[0]!;
    expect(str(packed, 24)).toBe('child');
    expect(packed[1]).toBe(SpanKind.CLIENT);
    expect(packed[3]).toBe(1);
    expect(packed.toString('hex', 48, 64)).toBe(p.traceId);
    expect(packed.toString('hex', 64, 72)).toBe(c.spanId);
    expect(packed.toString('hex', 72, 80)).toBe(p.spanId);
    expect(packed.readBigUInt64LE(80)).toBe(1000n);
    expect(packed.readBigUInt64LE(88)).toBe(7n);
    parent.end();
    expect(backend.ends[1]!.subarray(72, 80).every(b => b === 0)).toBe(true);
  });

  test('startActiveSpan makes the span active inside the callback', async () => {
    await tracer.startActiveSpan('outer', async (outer: ApiSpan) => {
      expect(trace.getActiveSpan()).toBe(outer);
      await new Promise(r => setTimeout(r, 1));
      expect(trace.getActiveSpan()).toBe(outer);
      const child = tracer.startSpan('inner');
      expect(child.spanContext().traceId).toBe(outer.spanContext().traceId);
      expect(activeCtxBytes()).toBe((outer as Span).ctxBytes);
      outer.end();
    });
    expect(trace.getActiveSpan()).toBeUndefined();
    expect(activeCtxBytes()).toBeUndefined();
  });

  test('startActiveSpan overloads', () => {
    const opts = tracer.startActiveSpan(
      'a',
      {kind: SpanKind.SERVER},
      (s: ApiSpan) => {
        s.end();
        return 1;
      },
    );
    expect(opts).toBe(1);
    expect(backend.starts[0]!.kind).toBe(SpanKind.SERVER);
    const parent = tracer.startSpan('p');
    tracer.startActiveSpan(
      'b',
      {},
      trace.setSpan(ROOT_CONTEXT, parent),
      (s: ApiSpan) => {
        expect(s.spanContext().traceId).toBe(parent.spanContext().traceId);
      },
    );
  });

  test('root ignores the active span', () => {
    tracer.startActiveSpan('a', (a: ApiSpan) => {
      const b = tracer.startSpan('b', {root: true});
      expect(backend.starts[1]!.parent).toBeUndefined();
      expect(b.spanContext().traceId).not.toBe(a.spanContext().traceId);
    });
  });

  test('a non-Encore parent is passed as bytes with its tracestate', () => {
    const remote = {
      traceId: '0102030405060708090a0b0c0d0e0f10',
      spanId: '1112131415161718',
      traceFlags: 1,
      traceState: createTraceState('vendor=x'),
      isRemote: true,
    };
    const ctx = trace.setSpanContext(ROOT_CONTEXT, remote);
    const span = context.with(ctx, () => tracer.startSpan('s'));
    const start = backend.starts[0]!;
    expect(start.parent!.toString('hex')).toBe(
      remote.traceId + remote.spanId + '01',
    );
    expect(start.tracestate).toBe('vendor=x');
    expect(span.spanContext().traceId).toBe(remote.traceId);
    expect(span.spanContext().traceState!.serialize()).toBe('vendor=x');
    span.end();
    expect(backend.ends[0]!.toString('hex', 72, 80)).toBe(remote.spanId);
    expect(str(backend.ends[0]!, 40)).toBe('vendor=x');
    expect(context.with(ctx, activeCtxBytes)!.toString('hex')).toBe(
      remote.traceId + remote.spanId + '01',
    );
  });

  test('only the scope and time are needed up front without a root endpoint', () => {
    const link = {
      context: {
        traceId: 'a'.repeat(32),
        spanId: 'b'.repeat(16),
        traceFlags: 1,
      },
    };
    const span = tracer.startSpan('s', {
      attributes: {a: 1},
      links: [link],
      startTime: [2, 5],
    });
    const start = backend.starts[0]!;
    expect(start.startUnixNanos).toBe(2_000_000_005n);
    expect(decodeAttributes(start.packed)).toEqual({});
    expect(start.packed.readUInt32LE(20)).toBe(0);
    span.end();
    expect(decodeAttributes(backend.ends[0]!)).toEqual({a: 1});
    expect(backend.ends[0]!.readUInt32LE(20)).toBe(1);
  });

  test('only roots send the endpoint for sampling, within the attribute limit', () => {
    const attributes = {'encore.endpoint.name': 'checkout'};
    const root = tracer.startSpan('root', {attributes});
    const ctx = trace.setSpan(ROOT_CONTEXT, root);
    tracer.startSpan('child', {attributes}, ctx).end();
    root.end();
    expect(decodeAttributes(backend.starts[0]!.packed)).toEqual(attributes);
    expect(decodeAttributes(backend.starts[1]!.packed)).toEqual({});
    expect(decodeAttributes(backend.ends[0]!)).toEqual(attributes);

    const full = Object.fromEntries(
      Array.from({length: MAX_COUNT}, (_, i) => ['k' + i, i]),
    );
    tracer.startSpan('full', {attributes: {...full, ...attributes}}).end();
    expect(decodeAttributes(backend.starts[2]!.packed)).not.toHaveProperty(
      'encore.endpoint.name',
    );
  });

  test('counts distinct span attributes and accepts updates at the limit', () => {
    const span = tracer.startSpan('s', {attributes: {a: 1}});
    span.setAttribute('', 2);
    span.setAttributes({a: 3, missing: undefined, b: 4});
    for (let i = 2; i < MAX_COUNT; i++) span.setAttribute('k' + i, i);
    span.setAttribute('extra', 5);
    span.setAttributes({a: 6, b: 7});
    span.setAttribute('k2', 8);
    span.end();

    const attributes = decodeAttributes(backend.ends[0]!);
    expect(Object.keys(attributes)).toHaveLength(MAX_COUNT);
    expect(attributes).toMatchObject({a: 6, b: 7, k2: 8});
    expect(attributes['k' + (MAX_COUNT - 1)]).toBe(MAX_COUNT - 1);
    expect(attributes).not.toHaveProperty('extra');
  });

  test('counts attribute names inherited from Object like any other key', () => {
    const span = tracer.startSpan('s');
    span.setAttribute('__proto__', 'first');
    span.setAttribute('constructor', 'second');
    for (let i = 0; i < MAX_COUNT; i++) span.setAttribute('k' + i, i);
    span.setAttribute('toString', 'extra');
    span.end();

    const packed = backend.ends[0]!;
    expect(packed.readUInt32LE(4)).toBe(MAX_COUNT);
    expect(str(packed, HEADER_LEN)).toBe('__proto__');
    expect(str(packed, HEADER_LEN + ATTR_LEN)).toBe('constructor');
    expect(str(packed, HEADER_LEN + (MAX_COUNT - 1) * ATTR_LEN)).toBe(
      'k' + (MAX_COUNT - 3),
    );
  });

  test('end twice packs once', () => {
    const span = tracer.startSpan('s');
    expect(span.isRecording()).toBe(true);
    span.end();
    span.setAttribute('late', 1);
    span.end();
    expect(backend.ends.length).toBe(1);
    expect(span.isRecording()).toBe(false);
  });

  test('recordException yields an event', () => {
    const span = tracer.startSpan('s', {attributes: {a: 1}});
    span.setAttributes({b: 'x'});
    span.recordException(new TypeError('bad'));
    span.setStatus({code: SpanStatusCode.ERROR, message: 'bad'});
    span.setStatus({code: SpanStatusCode.UNSET});
    span.end([3, 0]);
    const packed = backend.ends[0]!;
    expect(packed[2]).toBe(SpanStatusCode.ERROR);
    expect(str(packed, 32)).toBe('bad');
    expect(packed.readBigUInt64LE(96)).toBe(3_000_000_000n);
    expect(packed.readUInt32LE(4)).toBe(2);
    expect(packed.readUInt32LE(16)).toBe(1);
    expect(packed.readUInt32LE(8)).toBe(5);
    const event = HEADER_LEN + 5 * ATTR_LEN;
    expect(str(packed, event)).toBe('exception');
    const keys = [2, 3, 4].map(i => str(packed, HEADER_LEN + i * ATTR_LEN));
    expect(keys).toEqual([
      'exception.type',
      'exception.message',
      'exception.stacktrace',
    ]);
    expect(str(packed, HEADER_LEN + 2 * ATTR_LEN + 16)).toBe('TypeError');
  });
});

describe('non-recording spans', () => {
  const unsampled = {
    traceId: '0102030405060708090a0b0c0d0e0f10',
    spanId: '1112131415161718',
    traceFlags: 0,
    isRemote: true,
  };

  test('a span under an unsampled parent is not recording', () => {
    const ctx = trace.setSpanContext(ROOT_CONTEXT, unsampled);
    const span = tracer.startSpan(
      's',
      {attributes: {a: 1}, links: [{context: unsampled}]},
      ctx,
    );
    expect(span.isRecording()).toBe(false);
    const sc = span.spanContext();
    expect(sc.traceId).toBe(unsampled.traceId);
    expect(sc.spanId).not.toBe(unsampled.spanId);
    expect(sc.traceFlags).toBe(0);
    const start = backend.starts[0]!;
    expect(start.parent!.toString('hex')).toBe(
      unsampled.traceId + unsampled.spanId + '00',
    );
    expect(decodeAttributes(start.packed)).toEqual({});
    expect(start.packed.readUInt32LE(20)).toBe(0);
    span.recordException({
      name: 'Error',
      get stack(): string {
        throw new Error('an unsampled span must not read the stack');
      },
    });

    // Propagation keeps the flag.
    const child = tracer.startSpan('c', {}, trace.setSpan(ROOT_CONTEXT, span));
    expect(child.spanContext().traceId).toBe(unsampled.traceId);
    expect(backend.starts[1]!.parent![24]).toBe(0);
    expect(child.isRecording()).toBe(false);
    child.end();
    span.end();
    expect(backend.ends).toHaveLength(0);
  });

  test('a root the runtime did not sample is not recording', () => {
    backend.rootFlags = 0;
    const span = tracer.startSpan('root', {attributes: {a: 1}});
    expect(span.isRecording()).toBe(false);
    expect(span.spanContext().traceFlags).toBe(0);
    span.end();
    expect(backend.ends).toHaveLength(0);
  });

  test('a span under a sampled parent records', () => {
    const ctx = trace.setSpanContext(ROOT_CONTEXT, {
      ...unsampled,
      traceFlags: 1,
    });
    const span = tracer.startSpan('s', {attributes: {a: 1}}, ctx);
    expect(span.isRecording()).toBe(true);
    expect(span.spanContext().traceFlags).toBe(1);
    expect(backend.starts[0]!.packed.readUInt32LE(4)).toBe(0);
    span.end();
    expect(backend.ends.length).toBe(1);
  });
});

describe('Request Context', () => {
  test('fields declared with trace are attributes of spans started with them', () => {
    const tenant = new Field<string>('test-tenant', {trace: true});
    const user = new Field<{id: string}>('test-user');
    const ctx = tenant.context('acme', user.context({id: 'u1'}, ROOT_CONTEXT));
    tracer.startSpan('s', {attributes: {own: 1}}, ctx).end();
    tracer
      .startSpan('wins', {attributes: {'encore.ctx.test-tenant': 'x'}}, ctx)
      .end();
    tracer.startSpan('none', {}, ROOT_CONTEXT).end();
    const attrs = (i: number) => decodeAttributes(backend.ends[i]!);
    expect(attrs(0)).toEqual({'encore.ctx.test-tenant': '"acme"', own: 1});
    expect(attrs(1)).toEqual({'encore.ctx.test-tenant': 'x'});
    expect(attrs(2)).toEqual({});
  });

  test('a span parents on the span context set in its context', () => {
    const sc = {
      traceId: '0102030405060708090a0b0c0d0e0f10',
      spanId: '1112131415161718',
      traceFlags: 1,
    };
    const ctx = trace.setSpanContext(ROOT_CONTEXT, sc);
    const span = context.with(ctx, () => tracer.startSpan('user'));
    expect(backend.starts[0]!.parent!.toString('hex', 16, 24)).toBe(sc.spanId);
    expect(span.spanContext().traceId).toBe(sc.traceId);
  });
});
