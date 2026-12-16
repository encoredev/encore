import {
  createTraceState,
  diag,
  isSpanContextValid,
  SpanStatusCode,
  trace,
  TraceFlags,
  type Attributes,
  type AttributeValue,
  type Context,
  type Exception,
  type Link,
  type Span as ApiSpan,
  type SpanContext,
  type SpanKind,
  type SpanStatus,
  type TimeInput,
} from '@opentelemetry/api';
import {current as currentFields, TEST_FIELD} from '../reqfields';
import {outgoingContextIfKnown} from '../testing/carry';
import type {Backend} from './backend';
import {activeContext} from './context';
import {
  ctxBytes,
  encodeEnd,
  isTimeInput,
  MAX_COUNT,
  nowUnixNanos,
  timeToUnixNanos,
  type PackedEvent,
  type Scope,
} from './encode';

export interface SpanInit {
  backend: Backend;
  scope: Scope;
  /** 25 bytes. */
  ctxBytes: Buffer;
  tracestate: string;
  name: string;
  kind: SpanKind;
  /** 8 bytes; absent for a root. */
  parentSpanId?: Buffer;
  startUnixNanos: bigint;
  startMonoNanos: bigint;
  attributes?: Attributes;
  links?: Link[];
}

/** A recording span: identity plus accumulated data; `end()` crosses to the
 * runtime once. */
export class Span implements ApiSpan {
  readonly ctxBytes: Buffer;
  private readonly backend: Backend;
  private readonly scope: Scope;
  private readonly tracestate: string;
  private readonly kind: SpanKind;
  private readonly parentSpanId?: Buffer;
  private readonly startUnixNanos: bigint;
  private readonly startMonoNanos: bigint;
  private ctx?: SpanContext;
  private name: string;
  private readonly attrs: Attributes = {};
  private attrCount = 0;
  private links: Link[];
  private events: PackedEvent[] = [];
  private status: SpanStatus = {code: SpanStatusCode.UNSET};
  private ended = false;
  private readonly sampled: boolean;

  constructor(init: SpanInit) {
    this.backend = init.backend;
    this.scope = init.scope;
    this.ctxBytes = init.ctxBytes;
    this.tracestate = init.tracestate;
    this.name = init.name;
    this.kind = init.kind;
    this.parentSpanId = init.parentSpanId;
    this.startUnixNanos = init.startUnixNanos;
    this.startMonoNanos = init.startMonoNanos;
    this.sampled = (init.ctxBytes[24]! & TraceFlags.SAMPLED) !== 0;
    if (this.sampled && init.attributes) this.setAttributes(init.attributes);
    this.links =
      this.sampled && init.links ? init.links.slice(0, MAX_COUNT) : [];
  }

  spanContext(): SpanContext {
    this.ctx ??= {
      traceId: this.ctxBytes.toString('hex', 0, 16),
      spanId: this.ctxBytes.toString('hex', 16, 24),
      traceFlags: this.ctxBytes[24]!,
      traceState: this.tracestate
        ? createTraceState(this.tracestate)
        : undefined,
      isRemote: false,
    };
    return this.ctx;
  }

  /** False once ended, and for a span of an unsampled trace, which the
   * runtime does not record. */
  isRecording(): boolean {
    return this.sampled && !this.ended;
  }

  private mutable(op: string): boolean {
    if (this.ended) {
      diag.warn(`encore: ${op} on ended span ${this.name}`);
      return false;
    }
    return this.sampled;
  }

  setAttribute(key: string, value: AttributeValue): this {
    if (!this.mutable('setAttribute')) return this;
    if (key.length === 0 || value == null) return this;
    if (!Object.hasOwn(this.attrs, key)) {
      if (this.attrCount >= MAX_COUNT) return this;
      this.attrCount++;
      // A span attribute named __proto__ is data, like any other key.
      if (key === '__proto__') {
        Object.defineProperty(this.attrs, key, {
          value,
          enumerable: true,
          writable: true,
        });
        return this;
      }
    }
    this.attrs[key] = value;
    return this;
  }

  setAttributes(attributes: Attributes): this {
    if (!this.sampled) return this;
    for (const [k, v] of Object.entries(attributes)) {
      if (v !== undefined) this.setAttribute(k, v);
    }
    return this;
  }

  addEvent(
    name: string,
    attributesOrStartTime?: Attributes | TimeInput,
    startTime?: TimeInput,
  ): this {
    if (!this.mutable('addEvent')) return this;
    if (this.events.length >= MAX_COUNT) return this;
    let attributes: Attributes | undefined;
    if (isTimeInput(attributesOrStartTime)) {
      startTime = attributesOrStartTime;
    } else {
      attributes = attributesOrStartTime;
    }
    this.events.push({
      name,
      attributes,
      timeUnixNanos:
        startTime === undefined ? nowUnixNanos() : timeToUnixNanos(startTime),
    });
    return this;
  }

  addLink(link: Link): this {
    if (!this.mutable('addLink')) return this;
    if (this.links.length < MAX_COUNT) this.links.push(link);
    return this;
  }

  addLinks(links: Link[]): this {
    if (!this.sampled) return this;
    for (const l of links) this.addLink(l);
    return this;
  }

  setStatus(status: SpanStatus): this {
    if (!this.mutable('setStatus')) return this;
    // OK is final; UNSET never overrides.
    if (status.code === SpanStatusCode.UNSET) return this;
    if (this.status.code === SpanStatusCode.OK) return this;
    this.status =
      status.code === SpanStatusCode.ERROR
        ? {code: status.code, message: status.message}
        : {code: status.code};
    return this;
  }

  updateName(name: string): this {
    if (!this.mutable('updateName')) return this;
    this.name = name;
    return this;
  }

  recordException(exception: Exception, time?: TimeInput): void {
    if (!this.sampled) return;
    const attributes: Attributes = {};
    if (typeof exception === 'string') {
      attributes['exception.message'] = exception;
    } else if (exception) {
      if (exception.code !== undefined) {
        attributes['exception.type'] = String(exception.code);
      } else if (exception.name) {
        attributes['exception.type'] = exception.name;
      }
      if (exception.message) {
        attributes['exception.message'] = exception.message;
      }
      if (exception.stack) attributes['exception.stacktrace'] = exception.stack;
    }
    this.addEvent('exception', attributes, time);
  }

  end(endTime?: TimeInput): void {
    if (this.ended) {
      diag.warn(`encore: end called twice on span ${this.name}`);
      return;
    }
    this.ended = true;
    // The runtime keeps no state between start and end.
    if (!this.sampled) return;
    try {
      this.backend.endSpan(
        encodeEnd({
          scope: this.scope,
          name: this.name,
          kind: this.kind,
          statusCode: this.status.code,
          statusMessage: this.status.message,
          tracestate: this.tracestate,
          ctx: this.ctxBytes,
          parentSpanId: this.parentSpanId,
          startUnixNanos: this.startUnixNanos,
          startMonoNanos: this.startMonoNanos,
          endUnixNanos: endTime === undefined ? 0n : timeToUnixNanos(endTime),
          attributes: this.attrs,
          events: this.events,
          links: this.links,
        }),
      );
    } catch (err) {
      diag.error('encore: failed to end span', err);
    }
  }
}

/** The 25-byte context of `span`; `undefined` when invalid. */
export function spanCtxBytes(span: ApiSpan): Buffer | undefined {
  if (span instanceof Span) return span.ctxBytes;
  const sc = span.spanContext();
  return isSpanContextValid(sc) ? ctxBytes(sc) : undefined;
}

/** No span, where a call has only the test it is made for to say. */
const NO_SPAN = Buffer.alloc(25);

/**
 * What an infra call hands the runtime of `ctx`, for the spans the runtime
 * records for it: the 25-byte context of the span in `ctx`, their parent, if
 * any.
 *
 * Under test, where `ctx` holds the id of the test the call is made for, the
 * field's wire form follows, after 25 zero bytes where there is no span: the
 * runtime's spans then carry the test's id, as the process's own do, which
 * is what a test's spans are found by. A system test's own infra calls are
 * made for the test, and under its span, where `ctx` says neither.
 */
export function contextCtxBytes(ctx: Context): Buffer | undefined {
  // In a system test's process, what the test's own code does is the
  // test's: a child of its span, as its calls are. Where no test can be
  // told from another, a span is recorded as no test's: the operation
  // itself says so if it needs one.
  ctx = outgoingContextIfKnown(ctx);
  const span = trace.getSpan(ctx);
  const bytes = span ? spanCtxBytes(span) : undefined;
  const test = currentFields(ctx)[TEST_FIELD];
  if (test === undefined) return bytes;
  return Buffer.concat([bytes ?? NO_SPAN, Buffer.from(test, 'latin1')]);
}

/** The active span's 25-byte context, if any. */
export function activeCtxBytes(): Buffer | undefined {
  return contextCtxBytes(activeContext());
}

/** The 25-byte context of the span in `ctx` when it is sampled: what a
 * measurement's exemplar names. */
export function sampledCtxBytes(ctx: Context): Buffer | undefined {
  const span = trace.getSpan(ctx);
  if (span === undefined) return undefined;
  if (span instanceof Span) {
    return span.ctxBytes[24]! & TraceFlags.SAMPLED ? span.ctxBytes : undefined;
  }
  const sc = span.spanContext();
  return sc.traceFlags & TraceFlags.SAMPLED && isSpanContextValid(sc)
    ? ctxBytes(sc)
    : undefined;
}
