import {
  isSpanContextValid,
  SpanKind,
  trace,
  type Context,
  type Span as ApiSpan,
  type SpanOptions,
  type Tracer as ApiTracer,
} from '@opentelemetry/api';
import type {Backend} from './backend';
import {activeContext, withContext} from './context';
import {encodeStart, timeToUnixNanos, type Scope} from './encode';
import {Span, spanCtxBytes} from './span';
import {spanAttributes} from '../reqfields';

/** Every span records under the tracer's scope; the runtime assigns ids
 * and clocks. Spans are parented on, and made active in, the context
 * `activeContext` and `withContext` track. */
export class Tracer implements ApiTracer {
  private readonly scopeStart: Buffer;

  constructor(
    private readonly backend: Backend,
    private readonly scope: Scope,
  ) {
    this.scopeStart = encodeStart(scope, undefined, undefined);
  }

  startSpan(name: string, options: SpanOptions = {}, ctx?: Context): ApiSpan {
    const parentCtx = ctx ?? activeContext();
    // The Request Context fields declared with `trace` are attributes of
    // every span started in their context; the span's own win.
    const recorded = spanAttributes(parentCtx);
    const attributes =
      Object.keys(recorded).length === 0
        ? options.attributes
        : {...recorded, ...options.attributes};
    const parentSpan = options.root ? undefined : trace.getSpan(parentCtx);
    const parent =
      parentSpan && isSpanContextValid(parentSpan.spanContext())
        ? parentSpan
        : undefined;
    const parentBytes = parent && spanCtxBytes(parent);
    const kind = options.kind ?? SpanKind.INTERNAL;

    // Only the root endpoint can affect sampling. When present, keep the
    // original attribute order and limit. Everything else goes with end().
    const start =
      !parent && attributes && 'encore.endpoint.name' in attributes
        ? encodeStart(this.scope, attributes, undefined)
        : this.scopeStart;
    const res = this.backend.startSpan(
      name,
      kind,
      parentBytes,
      parent?.spanContext().traceState?.serialize(),
      options.startTime === undefined
        ? undefined
        : timeToUnixNanos(options.startTime),
      start,
    );

    return new Span({
      backend: this.backend,
      scope: this.scope,
      ctxBytes: res.ctx,
      tracestate: res.tracestate,
      name,
      kind,
      parentSpanId: parentBytes?.subarray(16, 24),
      startUnixNanos: res.startUnixNanos,
      startMonoNanos: res.startMonoNanos,
      attributes,
      links: options.links,
    });
  }

  startActiveSpan<F extends (span: ApiSpan) => unknown>(
    name: string,
    fn: F,
  ): ReturnType<F>;
  startActiveSpan<F extends (span: ApiSpan) => unknown>(
    name: string,
    options: SpanOptions,
    fn: F,
  ): ReturnType<F>;
  startActiveSpan<F extends (span: ApiSpan) => unknown>(
    name: string,
    options: SpanOptions,
    ctx: Context,
    fn: F,
  ): ReturnType<F>;
  startActiveSpan<F extends (span: ApiSpan) => unknown>(
    name: string,
    a?: SpanOptions | F,
    b?: Context | F,
    c?: F,
  ): ReturnType<F> | undefined {
    let options: SpanOptions | undefined;
    let ctx: Context | undefined;
    let fn: F;
    if (typeof a === 'function') {
      fn = a;
    } else if (typeof b === 'function') {
      options = a;
      fn = b;
    } else if (typeof c === 'function') {
      options = a;
      ctx = b;
      fn = c;
    } else {
      return undefined;
    }
    const parent = ctx ?? activeContext();
    const span = this.startSpan(name, options, parent);
    return withContext(
      trace.setSpan(parent, span),
      () => fn(span) as ReturnType<F>,
    );
  }
}
