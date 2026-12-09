import {beforeAll, expect, test} from 'bun:test';
import {
  context,
  ROOT_CONTEXT,
  trace,
  TraceFlags,
  type Span as ApiSpan,
} from '@opentelemetry/api';
import type {Backend} from './backend';
import {activeContext, withContext} from './context';
import {TracerProvider} from './provider';

/** Span id n = 00..0n; a child keeps its parent's trace id. */
class FakeBackend implements Backend {
  n = 0;
  parents: (Buffer | undefined)[] = [];

  startSpan(name: string, kind: number, parent: Buffer | undefined) {
    this.parents.push(parent);
    const ctx = Buffer.alloc(25);
    if (parent) parent.copy(ctx, 0, 0, 16);
    else ctx.fill(0xaa, 0, 16);
    ctx[23] = ++this.n;
    ctx[24] = 1;
    return {ctx, tracestate: '', startUnixNanos: 1000n, startMonoNanos: 7n};
  }

  endSpan() {}
}

const REQUEST = {
  traceId: '0af7651916cd43dd8448eb211c80319c',
  spanId: 'b7ad6b7169203331',
  traceFlags: TraceFlags.SAMPLED,
};

// Encore's context manager is not the global, and no other is.
beforeAll(() => context.disable());

test('a span in an Encore context is a child of its span', () => {
  const backend = new FakeBackend();
  const tracer = new TracerProvider(backend).getTracer('t');
  const request = trace.setSpanContext(ROOT_CONTEXT, REQUEST);
  withContext(request, () => {
    tracer.startSpan('child').end();
    tracer.startActiveSpan('active', (span: ApiSpan) => span.end());
  });
  expect(backend.parents.map(p => p?.toString('hex', 0, 24))).toEqual([
    REQUEST.traceId + REQUEST.spanId,
    REQUEST.traceId + REQUEST.spanId,
  ]);
});

test("an active span is active in Encore's context", () => {
  const backend = new FakeBackend();
  const tracer = new TracerProvider(backend).getTracer('t');
  const request = trace.setSpanContext(ROOT_CONTEXT, REQUEST);
  withContext(request, () =>
    tracer.startActiveSpan('active', (span: ApiSpan) => {
      expect(trace.getSpan(activeContext())?.spanContext().spanId).toBe(
        span.spanContext().spanId,
      );
      tracer.startSpan('grandchild').end();
      expect(backend.parents[1]?.toString('hex', 16, 24)).toBe(
        span.spanContext().spanId,
      );
      span.end();
    }),
  );
});
