import {describe, expect, test} from 'bun:test';
import {
  createTraceState,
  defaultTextMapGetter,
  defaultTextMapSetter,
  ROOT_CONTEXT,
  trace,
} from '@opentelemetry/api';
import {W3CPropagator, formatTraceparent, parseTraceparent} from './propagator';

const TRACE = '0af7651916cd43dd8448eb211c80319c';
const SPAN = 'b7ad6b7169203331';

const prop = new W3CPropagator();

function extract(carrier: Record<string, string | string[]>) {
  return trace.getSpanContext(
    prop.extract(ROOT_CONTEXT, carrier, defaultTextMapGetter),
  );
}

describe('W3CPropagator', () => {
  test('inject then extract', () => {
    const ctx = trace.setSpanContext(ROOT_CONTEXT, {
      traceId: TRACE,
      spanId: SPAN,
      traceFlags: 1,
      traceState: createTraceState('vendor=abc,other=x'),
    });
    const carrier: Record<string, string> = {};
    prop.inject(ctx, carrier, defaultTextMapSetter);
    expect(carrier).toEqual({
      traceparent: `00-${TRACE}-${SPAN}-01`,
      tracestate: 'vendor=abc,other=x',
    });

    const sc = extract(carrier)!;
    expect(sc.traceId).toBe(TRACE);
    expect(sc.spanId).toBe(SPAN);
    expect(sc.traceFlags).toBe(1);
    expect(sc.isRemote).toBe(true);
    expect(sc.traceState!.serialize()).toBe('vendor=abc,other=x');
  });

  test('keeps foreign tracestate members', () => {
    const sc = extract({
      traceparent: `00-${TRACE}-${SPAN}-01`,
      tracestate: 'rojo=00f067aa0ba902b7,congo=t61rcWkgMzE',
    })!;
    expect(sc.traceState!.get('rojo')).toBe('00f067aa0ba902b7');
    expect(sc.traceState!.get('congo')).toBe('t61rcWkgMzE');
    const carrier: Record<string, string> = {};
    prop.inject(
      trace.setSpanContext(ROOT_CONTEXT, sc),
      carrier,
      defaultTextMapSetter,
    );
    expect(carrier.tracestate).toBe('rojo=00f067aa0ba902b7,congo=t61rcWkgMzE');
  });

  test('nothing injected without a valid span context', () => {
    const carrier: Record<string, string> = {};
    prop.inject(ROOT_CONTEXT, carrier, defaultTextMapSetter);
    expect(carrier).toEqual({});
  });

  test('rejects invalid traceparent', () => {
    for (const tp of [
      '',
      'garbage',
      `00-${TRACE}-${SPAN}`,
      `00-${TRACE.toUpperCase()}-${SPAN}-01`,
      `00-${'0'.repeat(32)}-${SPAN}-01`,
      `00-${TRACE}-${'0'.repeat(16)}-01`,
      `ff-${TRACE}-${SPAN}-01`,
      `00-${TRACE}-${SPAN}-01-extra`,
      `01-${TRACE}-${SPAN}-01extra`,
      `0-${TRACE}-${SPAN}-01`,
      `00-${TRACE}-${SPAN}-1`,
    ]) {
      expect(extract({traceparent: tp, tracestate: 'a=b'})).toBeUndefined();
    }
    expect(
      extract({
        traceparent: [`00-${TRACE}-${SPAN}-01`, `00-${TRACE}-${SPAN}-01`],
      }),
    ).toBeUndefined();
  });

  test('future versions are read by their prefix', () => {
    expect(parseTraceparent(`01-${TRACE}-${SPAN}-01-extra`)?.traceId).toBe(
      TRACE,
    );
  });

  test('formatTraceparent', () => {
    expect(
      formatTraceparent({traceId: TRACE, spanId: SPAN, traceFlags: 1}),
    ).toBe(`00-${TRACE}-${SPAN}-01`);
  });

  test('fields', () => {
    expect(prop.fields()).toEqual(['traceparent', 'tracestate']);
  });
});
