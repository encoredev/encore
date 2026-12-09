import {afterEach, describe, expect, test} from 'bun:test';
import {
  createTraceState,
  ROOT_CONTEXT,
  trace,
  TraceFlags,
} from '@opentelemetry/api';
import {recordOrigin, wrapFetch} from '../fetch';
import {withContext} from '../otel/context';
import {contextCtxBytes} from '../otel/span';
import * as reqfields from '../reqfields';
import {
  outgoingContext,
  setCarriedLookup,
  withCarried,
  type Carried,
} from './carry';

const wire = (value: unknown) =>
  Buffer.from(JSON.stringify(value)).toString('base64url');

const TEST_TRACE = '0af7651916cd43dd8448eb211c80319c';
const TEST_SPAN = 'b7ad6b7169203331';

/** What the test `00f067aa0ba902b7` carries, as the core gives it. */
const carried: Carried = {
  fieldName: 'encore-test',
  field: wire('00f067aa0ba902b7'),
  traceparent: `00-${TEST_TRACE}-${TEST_SPAN}-01`,
  tracestate: 'encore=rc',
};

/** A request's context: a span of its own, and the test it is made for. */
const requestContext = trace.setSpanContext(
  reqfields.withFields(
    {'encore-test': wire('another-test'), plan: wire('pro')},
    ROOT_CONTEXT,
  ),
  {
    traceId: '1bf7651916cd43dd8448eb211c80319d',
    spanId: 'c8ad6b7169203332',
    traceFlags: TraceFlags.SAMPLED,
    traceState: createTraceState('vendor=1'),
  },
);

afterEach(() => setCarriedLookup(undefined));

describe('withCarried', () => {
  test('adds the test to a context that has none', () => {
    const ctx = withCarried(ROOT_CONTEXT, carried);
    expect(reqfields.current(ctx)).toEqual({'encore-test': carried.field});
    const span = trace.getSpanContext(ctx)!;
    expect(span.traceId).toBe(TEST_TRACE);
    expect(span.spanId).toBe(TEST_SPAN);
    expect(span.traceFlags).toBe(TraceFlags.SAMPLED);
    expect(span.traceState?.serialize()).toBe('encore=rc');
  });

  test('is what the runtime is handed of a publish made for the test', () => {
    // The test's span, for the publish to be under, then the test's field,
    // for the span the runtime records of it.
    const bytes = contextCtxBytes(withCarried(ROOT_CONTEXT, carried))!;
    expect(bytes.subarray(0, 25).toString('hex')).toBe(
      `${TEST_TRACE}${TEST_SPAN}01`,
    );
    expect(bytes.subarray(25).toString('latin1')).toBe(carried.field);
    // Where the process records no spans, the field alone.
    const spanless = contextCtxBytes(
      withCarried(ROOT_CONTEXT, {...carried, traceparent: null}),
    )!;
    expect(spanless.subarray(0, 25)).toEqual(Buffer.alloc(25));
    expect(spanless.subarray(25).toString('latin1')).toBe(carried.field);
    // A context of no test hands over its span, or nothing.
    expect(contextCtxBytes(ROOT_CONTEXT)).toBeUndefined();
  });

  test('keeps the fields a context has beside it', () => {
    const ctx = withCarried(
      reqfields.withFields({plan: wire('pro')}, ROOT_CONTEXT),
      carried,
    );
    expect(reqfields.current(ctx)).toEqual({
      plan: wire('pro'),
      'encore-test': carried.field,
    });
  });

  test('keeps the test and the span a context already has', () => {
    const ctx = withCarried(requestContext, carried);
    expect(ctx).toBe(requestContext);
  });

  test('adds each where only the other is there', () => {
    const spanOnly = trace.setSpanContext(
      ROOT_CONTEXT,
      trace.getSpanContext(requestContext)!,
    );
    const withField = withCarried(spanOnly, carried);
    expect(reqfields.current(withField)['encore-test']).toBe(carried.field);
    expect(trace.getSpanContext(withField)!.spanId).toBe('c8ad6b7169203332');

    const fieldOnly = reqfields.withFields(
      {'encore-test': wire('another-test')},
      ROOT_CONTEXT,
    );
    const withSpan = withCarried(fieldOnly, carried);
    expect(reqfields.current(withSpan)['encore-test']).toBe(
      wire('another-test'),
    );
    expect(trace.getSpanContext(withSpan)!.spanId).toBe(TEST_SPAN);
  });

  test('adds no span where the process records none', () => {
    const ctx = withCarried(ROOT_CONTEXT, {
      fieldName: 'encore-test',
      field: carried.field,
      traceparent: null,
      tracestate: null,
    });
    expect(reqfields.current(ctx)).toEqual({'encore-test': carried.field});
    expect(trace.getSpanContext(ctx)).toBeUndefined();
  });
});

describe('outgoingContext', () => {
  test('is the context itself outside a system test', () => {
    expect(outgoingContext(ROOT_CONTEXT)).toBe(ROOT_CONTEXT);
    expect(outgoingContext(requestContext)).toBe(requestContext);
  });

  test('is the context itself where there is no current test', () => {
    setCarriedLookup(() => null);
    expect(outgoingContext(ROOT_CONTEXT)).toBe(ROOT_CONTEXT);
  });

  test('adds the current test', () => {
    setCarriedLookup(() => carried);
    const ctx = outgoingContext(ROOT_CONTEXT);
    expect(reqfields.current(ctx)).toEqual({'encore-test': carried.field});
    expect(
      reqfields.messageAttributes({source: 'web'}, outgoingContext()),
    ).toEqual({source: 'web', 'encore_ctx_encore-test': carried.field});
  });

  test("makes what the test's own code does the test's", () => {
    // A query, an object read: the runtime's spans of it are under the
    // test's span, and carry its id.
    setCarriedLookup(() => carried);
    const bytes = contextCtxBytes(ROOT_CONTEXT)!;
    expect(bytes.subarray(0, 25).toString('hex')).toBe(
      `${TEST_TRACE}${TEST_SPAN}01`,
    );
    expect(bytes.subarray(25).toString('latin1')).toBe(carried.field);
  });
});

describe('a call made in a system test', () => {
  /** A `fetch` that records the headers of what it is asked to send. */
  function recording() {
    const sent: {url: string; headers: Record<string, string>}[] = [];
    const base = (async (input: string | URL | Request, init?: RequestInit) => {
      sent.push({
        url: String(input instanceof Request ? input.url : input),
        headers: Object.fromEntries(new Headers(init?.headers)),
      });
      return new Response('ok');
    }) as typeof globalThis.fetch;
    return {sent, fetch: wrapFetch(base)};
  }

  const SERVICE = 'http://127.0.0.1:4000/orders';
  recordOrigin(SERVICE);

  test('carries the test, and continues its span', async () => {
    setCarriedLookup(() => carried);
    const {sent, fetch} = recording();
    await fetch(`${SERVICE}/1`, {headers: {accept: 'application/json'}});
    expect(sent[0]!.headers).toEqual({
      accept: 'application/json',
      'x-encore-meta-ctx-encore-test': carried.field,
      traceparent: `00-${TEST_TRACE}-${TEST_SPAN}-01`,
      tracestate: 'encore=rc',
    });
  });

  test('keeps the test and the span of the context it is made in', async () => {
    setCarriedLookup(() => carried);
    const {sent, fetch} = recording();
    await withContext(requestContext, () => fetch(`${SERVICE}/1`));
    expect(sent[0]!.headers).toEqual({
      'x-encore-meta-ctx-encore-test': wire('another-test'),
      'x-encore-meta-ctx-plan': wire('pro'),
      traceparent: '00-1bf7651916cd43dd8448eb211c80319d-c8ad6b7169203332-01',
      tracestate: 'vendor=1',
    });
  });

  test('keeps a traceparent the request carries', async () => {
    setCarriedLookup(() => carried);
    const {sent, fetch} = recording();
    const traceparent =
      '00-2cf7651916cd43dd8448eb211c80319e-d9ad6b7169203333-01';
    await fetch(`${SERVICE}/1`, {headers: {traceparent}});
    expect(sent[0]!.headers).toEqual({
      'x-encore-meta-ctx-encore-test': carried.field,
      traceparent,
    });
  });

  test('carries nothing to anything but the app’s services', async () => {
    setCarriedLookup(() => carried);
    const {sent, fetch} = recording();
    await fetch('http://127.0.0.1:9/hook', {headers: {accept: 'text/plain'}});
    expect(sent[0]!.headers).toEqual({accept: 'text/plain'});
  });

  test('refuses a call to a service where no test can be told from another', async () => {
    // As `./scope` answers when several tests run at once and none is
    // current: a call sent then would carry no test.
    setCarriedLookup(() => {
      throw new Error('several tests are running at once');
    });
    const {sent, fetch} = recording();
    await expect(fetch(`${SERVICE}/1`)).rejects.toThrow(
      'several tests are running at once',
    );
    expect(sent).toEqual([]);
    expect(() => outgoingContext(ROOT_CONTEXT)).toThrow();
    // A call to anything else carries no test anyway, and what is only
    // recorded is recorded as no test's.
    await fetch('http://127.0.0.1:9/hook');
    expect(sent[0]!.headers).toEqual({});
    expect(contextCtxBytes(ROOT_CONTEXT)).toBeUndefined();
  });

  test('carries nothing outside a system test', async () => {
    const {sent, fetch} = recording();
    await fetch(`${SERVICE}/1`);
    expect(sent[0]!.headers).toEqual({});
  });
});
