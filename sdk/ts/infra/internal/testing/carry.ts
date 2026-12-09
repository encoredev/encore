/**
 * What a system test's calls and messages carry of the test: the Request
 * Context field that holds its id, and its span for them to continue, so
 * that what the app does for the test can be told from the rest.
 *
 * Apart from the module that knows the tests (`./scope`), which needs the
 * runtime: what sends calls loads without it, and asks here. Outside a
 * system test nothing is registered, and a context is sent as it is.
 *
 * @internal
 */
import {
  createTraceState,
  isSpanContextValid,
  trace,
  type Context,
} from '@opentelemetry/api';
import {activeContext} from '../otel/context';
import {parseTraceparent} from '../otel/propagator';
import * as reqfields from '../reqfields';

/** What one system test's calls and messages carry. */
export interface Carried {
  /** The name of the Request Context field that holds the test's id. */
  readonly fieldName: string;
  /** The field's value, in a field's wire form. */
  readonly field: string;
  /** The test's span as a `traceparent`, where the process records spans. */
  readonly traceparent?: string | null;
  /** The `tracestate` that goes with it. */
  readonly tracestate?: string | null;
}

/** Finds what the current test carries: `null` when there is none. It
 * throws where several tests run at once and none is current, as it cannot
 * tell which one a call belongs to. */
let lookup: (() => Carried | null) | undefined;

/** Registers how the current system test is found: by `./scope`, in a
 * system test's process only. */
export function setCarriedLookup(fn: (() => Carried | null) | undefined): void {
  lookup = fn;
}

/**
 * The context a call or a publish made in `ctx` is made in: in a system
 * test, `ctx` with what the current test carries added where `ctx` has none
 * (see {@link withCarried}). Anywhere else, `ctx` itself.
 *
 * It throws where several tests run at once and none is current: a call
 * sent then would carry no test, and what the app did for it would be done
 * on data no test sees and waited for by none.
 */
export function outgoingContext(ctx: Context = activeContext()): Context {
  if (lookup === undefined) return ctx;
  const carried = lookup();
  return carried === null ? ctx : withCarried(ctx, carried);
}

/**
 * {@link outgoingContext}, for what is recorded or sent elsewhere than to
 * the app: where no test can be told from another, `ctx` itself.
 */
export function outgoingContextIfKnown(ctx: Context): Context {
  try {
    return outgoingContext(ctx);
  } catch {
    return ctx;
  }
}

/**
 * `ctx` with what a test carries added where `ctx` has none: the field that
 * holds the test's id, unless `ctx` holds one, as the context of a request
 * made for another test does, and the test's span, unless `ctx` has a span
 * of its own.
 */
export function withCarried(ctx: Context, carried: Carried): Context {
  let out = ctx;
  const fields = reqfields.current(ctx);
  if (!Object.hasOwn(fields, carried.fieldName)) {
    out = reqfields.withFields(
      {...fields, [carried.fieldName]: carried.field},
      out,
    );
  }
  const span = trace.getSpanContext(ctx);
  if (
    (span === undefined || !isSpanContextValid(span)) &&
    carried.traceparent
  ) {
    const parent = parseTraceparent(carried.traceparent);
    if (parent !== undefined) {
      if (carried.tracestate) {
        parent.traceState = createTraceState(carried.tracestate);
      }
      out = trace.setSpanContext(out, parent);
    }
  }
  return out;
}
