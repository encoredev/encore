import {describe, expect, test} from 'bun:test';
import {causedBy, Telemetry} from './telemetry';

const TRACE = '0af7651916cd43dd8448eb211c80319c';
const DELIVERY_TRACE = '1bf7651916cd43dd8448eb211c80319d';
/** A time past what a number holds exactly. */
const START = 1762812345678901234n;

/** The core's JSON for a test that placed an order: `Telemetry::to_json`. */
function recorded(): string {
  const at = (ms: bigint) => `${START + ms * 1_000_000n}`;
  return `{
    "test_id": "00f067aa0ba902b7",
    "spans": [
      {"trace_id": "${TRACE}", "span_id": "0000000000000001", "name": "places an order",
       "kind": "internal", "service": "shop", "scope": "encore",
       "start_unix_nanos": ${at(0n)}, "end_unix_nanos": ${at(900n)}, "status": "unset",
       "attributes": {"encore.test.id": "00f067aa0ba902b7"},
       "what": {"type": "test", "name": "places an order"}},
      {"trace_id": "${TRACE}", "span_id": "0000000000000002", "parent_span_id": "0000000000000001",
       "name": "POST /orders", "kind": "server", "service": "proxy", "scope": "encore-gateway",
       "start_unix_nanos": ${at(1n)}, "end_unix_nanos": ${at(40n)}, "status": "unset",
       "attributes": {"http.response.status_code": 200, "note": "\\"start_unix_nanos\\":1"},
       "what": {"type": "request", "service": "orders", "method": "POST", "path": "/orders",
                "status": 200, "caller": "test", "cold_start_nanos": 20000000}},
      {"trace_id": "${TRACE}", "span_id": "0000000000000003", "parent_span_id": "0000000000000002",
       "name": "proxy", "kind": "client", "service": "proxy", "scope": "encore-gateway",
       "start_unix_nanos": ${at(2n)}, "end_unix_nanos": ${at(39n)}, "status": "unset",
       "attributes": {}, "what": {"type": "hop"}},
      {"trace_id": "${TRACE}", "span_id": "0000000000000004", "parent_span_id": "0000000000000003",
       "name": "INSERT orders", "kind": "client", "service": "orders", "scope": "encore",
       "start_unix_nanos": ${at(5n)}, "end_unix_nanos": ${at(9n)}, "status": "unset",
       "attributes": {},
       "events": [{"name": "rows", "time_unix_nanos": ${at(8n)}, "attributes": {"count": 1}}],
       "what": {"type": "query", "database": "orders", "summary": "INSERT orders",
                "statement": "INSERT INTO orders (sku) VALUES ($1)"}},
      {"trace_id": "${TRACE}", "span_id": "0000000000000005", "parent_span_id": "0000000000000003",
       "name": "publish order-placed", "kind": "producer", "service": "orders", "scope": "encore",
       "start_unix_nanos": ${at(10n)}, "end_unix_nanos": ${at(12n)}, "status": "unset",
       "attributes": {}, "what": {"type": "publish", "topic": "order-placed", "message_id": "m1"}},
      {"trace_id": "${DELIVERY_TRACE}", "span_id": "0000000000000006",
       "name": "process charge", "kind": "consumer", "service": "billing", "scope": "encore",
       "start_unix_nanos": ${at(20n)}, "end_unix_nanos": ${at(330n)}, "status": "error",
       "status_message": "card declined", "attributes": {},
       "links": [{"trace_id": "${TRACE}", "span_id": "0000000000000005"}],
       "what": {"type": "delivery", "topic": "order-placed", "subscription": "charge",
                "message_id": "m1", "attempt": 1, "handled": false}}
    ],
    "logs": [
      {"time_unix_nanos": ${at(25n)}, "level": "error", "body": "card declined",
       "service": "billing", "trace_id": "${DELIVERY_TRACE}", "span_id": "0000000000000006",
       "attributes": {"order": 7}},
      {"time_unix_nanos": ${at(26n)}, "level": "", "body": "", "service": "billing",
       "event_name": "encore.request", "attributes": {}}
    ],
    "rendered": "test places an order\\n  POST orders /orders 200  39ms\\n",
    "shape": "test places an order\\n  POST orders /orders 200\\n",
    "errors": ["delivery of order-placed to billing.charge failed (attempt 1): card declined"]
  }`;
}

describe('Telemetry', () => {
  const telemetry = Telemetry.parse(recorded());

  test('is the core’s model, in the language’s types', () => {
    expect(telemetry.testId).toBe('00f067aa0ba902b7');
    expect(telemetry.spans).toHaveLength(6);
    const [own, request, , query, , delivery] = telemetry.spans;
    expect(own!.what).toEqual({type: 'test', name: 'places an order'});
    expect(own!.parentSpanId).toBeUndefined();
    expect(own!.attributes['encore.test.id']).toBe('00f067aa0ba902b7');
    expect(request).toMatchObject({
      traceId: TRACE,
      spanId: '0000000000000002',
      parentSpanId: '0000000000000001',
      kind: 'server',
      service: 'proxy',
      scope: 'encore-gateway',
      status: 'unset',
      statusMessage: '',
      events: [],
      links: [],
    });
    expect(request!.what).toEqual({
      type: 'request',
      service: 'orders',
      method: 'POST',
      path: '/orders',
      status: 200,
      caller: 'test',
      coldStartNanos: 20_000_000,
    });
    expect(query!.events).toEqual([
      {
        name: 'rows',
        timeUnixNanos: START + 8_000_000n,
        attributes: {count: 1},
      },
    ]);
    expect(delivery!.statusMessage).toBe('card declined');
    expect(delivery!.links).toEqual([
      {traceId: TRACE, spanId: '0000000000000005'},
    ]);
    expect(delivery!.what).toEqual({
      type: 'delivery',
      topic: 'order-placed',
      subscription: 'charge',
      messageId: 'm1',
      attempt: 1,
      handled: false,
    });
  });

  test('keeps a time to the nanosecond', () => {
    const [own, request] = telemetry.spans;
    expect(own!.startUnixNanos).toBe(START);
    expect(own!.endUnixNanos - own!.startUnixNanos).toBe(900_000_000n);
    expect(telemetry.logs[0]!.timeUnixNanos).toBe(START + 25_000_000n);
    // What looks like a time inside a string is left as it is.
    expect(request!.attributes.note).toBe('"start_unix_nanos":1');
  });

  test('lists the spans of a kind, and those a filter matches', () => {
    expect(telemetry.requests().map(r => r.what.path)).toEqual(['/orders']);
    expect(
      telemetry.requests({service: 'orders', caller: 'test'}),
    ).toHaveLength(1);
    expect(telemetry.requests({service: 'billing'})).toEqual([]);
    expect(telemetry.requests({status: 500})).toEqual([]);
    expect(telemetry.queries().map(q => q.what.summary)).toEqual([
      'INSERT orders',
    ]);
    expect(telemetry.queries({database: 'orders'})).toHaveLength(1);
    expect(telemetry.queries({database: 'billing'})).toEqual([]);
    expect(telemetry.publishes({topic: 'order-placed'})).toHaveLength(1);
    expect(telemetry.publishes({topic: 'other'})).toEqual([]);
    expect(telemetry.deliveries().map(d => d.what.subscription)).toEqual([
      'charge',
    ]);
    expect(telemetry.deliveries({handled: true})).toEqual([]);
    expect(
      telemetry.deliveries({topic: 'order-placed', handled: false}),
    ).toHaveLength(1);
    // A filter's key given as undefined asks nothing.
    expect(telemetry.requests({service: undefined})).toHaveLength(1);
  });

  test('reads the lines', () => {
    expect(telemetry.logs).toEqual([
      {
        timeUnixNanos: START + 25_000_000n,
        level: 'error',
        body: 'card declined',
        service: 'billing',
        traceId: DELIVERY_TRACE,
        spanId: '0000000000000006',
        eventName: '',
        attributes: {order: 7},
      },
      {
        timeUnixNanos: START + 26_000_000n,
        level: '',
        body: '',
        service: 'billing',
        traceId: '',
        spanId: '',
        eventName: 'encore.request',
        attributes: {},
      },
    ]);
  });

  test('has the tree, the shape and the errors the core worked out', () => {
    expect(`${telemetry}`).toBe(
      'test places an order\n  POST orders /orders 200  39ms\n',
    );
    expect(telemetry.shape()).toBe(
      'test places an order\n  POST orders /orders 200\n',
    );
    expect(telemetry.errors()).toEqual([
      'delivery of order-placed to billing.charge failed (attempt 1): card declined',
    ]);
  });

  test('reads a session that recorded nothing', () => {
    const empty = Telemetry.parse('{}');
    expect(empty.spans).toEqual([]);
    expect(empty.logs).toEqual([]);
    expect(empty.requests()).toEqual([]);
    expect(empty.errors()).toEqual([]);
    expect(`${empty}`).toBe('');
  });
});

describe('what a failed test prints', () => {
  test('is the tree, under a line saying what it is', () => {
    expect(causedBy(Telemetry.parse(recorded()))).toBe(
      '\nWhat this test caused in the app:\n' +
        '  test places an order\n' +
        '    POST orders /orders 200  39ms',
    );
  });

  test('is nothing for a test that reached nothing', () => {
    const alone = JSON.parse(recorded()) as {spans: unknown[]};
    alone.spans = alone.spans.slice(0, 1);
    expect(causedBy(Telemetry.parse(JSON.stringify(alone)))).toBe('');
    expect(causedBy(Telemetry.parse('{}'))).toBe('');
  });
});
