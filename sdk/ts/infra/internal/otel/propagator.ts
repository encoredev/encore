import {
  createTraceState,
  isSpanContextValid,
  trace,
  type Context,
  type SpanContext,
  type TextMapGetter,
  type TextMapPropagator,
  type TextMapSetter,
} from '@opentelemetry/api';

export const TRACEPARENT = 'traceparent';
export const TRACESTATE = 'tracestate';

const TRACEPARENT_RE =
  /^\s*([0-9a-f]{2})-([0-9a-f]{32})-([0-9a-f]{16})-([0-9a-f]{2})(-.*)?\s*$/;

/** Parses a W3C `traceparent`; `undefined` when malformed or all-zero.
 * Versions above 00 are read by their version-00 prefix. */
export function parseTraceparent(value: string): SpanContext | undefined {
  const m = TRACEPARENT_RE.exec(value);
  if (!m) return undefined;
  const [, version, traceId, spanId, flags, rest] = m;
  if (version === 'ff') return undefined;
  if (version === '00' && rest) return undefined;
  const sc: SpanContext = {
    traceId: traceId!,
    spanId: spanId!,
    traceFlags: parseInt(flags!, 16),
    isRemote: true,
  };
  return isSpanContextValid(sc) ? sc : undefined;
}

/** The version-00 `traceparent` of `sc`. */
export function formatTraceparent(sc: SpanContext): string {
  const flags = (sc.traceFlags & 0xff).toString(16).padStart(2, '0');
  return `00-${sc.traceId}-${sc.spanId}-${flags}`;
}

/** W3C Trace Context propagation. */
export class W3CPropagator implements TextMapPropagator {
  inject(ctx: Context, carrier: unknown, setter: TextMapSetter): void {
    const sc = trace.getSpanContext(ctx);
    if (!sc || !isSpanContextValid(sc)) return;
    setter.set(carrier, TRACEPARENT, formatTraceparent(sc));
    const ts = sc.traceState?.serialize();
    if (ts) setter.set(carrier, TRACESTATE, ts);
  }

  extract(ctx: Context, carrier: unknown, getter: TextMapGetter): Context {
    const tp = getter.get(carrier, TRACEPARENT);
    // Multiple traceparent values are invalid.
    if (Array.isArray(tp) && tp.length !== 1) return ctx;
    const value = Array.isArray(tp) ? tp[0] : tp;
    if (!value) return ctx;
    const sc = parseTraceparent(value);
    if (!sc) return ctx;
    const ts = getter.get(carrier, TRACESTATE);
    const tsValue = Array.isArray(ts) ? ts.join(',') : ts;
    if (tsValue) sc.traceState = createTraceState(tsValue);
    return trace.setSpanContext(ctx, sc);
  }

  fields(): string[] {
    return [TRACEPARENT, TRACESTATE];
  }
}
