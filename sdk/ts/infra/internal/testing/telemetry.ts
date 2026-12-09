/**
 * What a test session recorded for one system test, as the core read it
 * (`encore_sdk_core::system_test::telemetry`): the spans and the lines logged
 * in them, each span said to be what it is of. The core hands it over as
 * JSON, with the tree and the errors worked out; this gives it types.
 *
 * @internal
 */

/** A span's kind. */
export type SpanKind =
  'internal' | 'server' | 'client' | 'producer' | 'consumer';

/** A span's status. */
export type SpanStatus = 'unset' | 'ok' | 'error';

/** The test itself: the root of its trace. */
export interface TestWhat {
  type: 'test';
  name: string;
}

/**
 * A request Encore handed a service, or took at a gateway: recorded by
 * Encore where it hands the request over, whether or not the service records
 * a span of its own.
 */
export interface RequestWhat {
  type: 'request';
  /** The service it was handed to, or the gateway that took it. */
  service: string;
  method: string;
  path: string;
  /** The route it matched, when the service's API spec says. */
  route?: string;
  /** The endpoint it matched, by name, when known. */
  endpoint?: string;
  /** The response's status; 0 when none was sent. */
  status: number;
  /** Who made it: the service whose span it is under, `test` for the test
   * itself, none when its parent is not among the spans. */
  caller?: string;
  /** How long it was held for its service to start, if it was, in
   * nanoseconds. */
  coldStartNanos?: number;
  /** Whether a call between services carried its request's context
   * (`propagated`), as Encore judged it, when it did. */
  propagation?: string;
}

/** A query a service, or the test, ran on a database. */
export interface QueryWhat {
  type: 'query';
  database: string;
  /** What it does to what (`INSERT charges`). */
  summary: string;
  statement: string;
}

/** A message published to a topic. */
export interface PublishWhat {
  type: 'publish';
  topic: string;
  messageId: string;
}

/** A message delivered to a subscription: one attempt. */
export interface DeliveryWhat {
  type: 'delivery';
  topic: string;
  subscription: string;
  messageId: string;
  /** Which delivery of the message it is: 1 the first. */
  attempt: number;
  /** Whether the handler handled it. */
  handled: boolean;
}

/** Encore's own doing on a request's way: sending it on, or holding it
 * while its service starts. Part of the request. */
export interface HopWhat {
  type: 'hop';
}

/** Anything else: a span of the app's own, a cache command, a connect. */
export interface OtherWhat {
  type: 'other';
}

/** What a span is of, with what a test asks of one. */
export type What =
  | TestWhat
  | RequestWhat
  | QueryWhat
  | PublishWhat
  | DeliveryWhat
  | HopWhat
  | OtherWhat;

/** An event of a span. */
export interface SpanEvent {
  name: string;
  timeUnixNanos: bigint;
  attributes: Record<string, unknown>;
}

/** A link to another span. */
export interface SpanLink {
  traceId: string;
  spanId: string;
}

/** One span. */
export interface Span<W extends What = What> {
  traceId: string;
  spanId: string;
  /** None for the root of a trace. */
  parentSpanId?: string;
  name: string;
  kind: SpanKind;
  /** The service that recorded it: the app's name for the test's own
   * spans. */
  service: string;
  /** The instrumentation scope that recorded it. */
  scope: string;
  startUnixNanos: bigint;
  endUnixNanos: bigint;
  status: SpanStatus;
  /** Empty unless the status says. */
  statusMessage: string;
  attributes: Record<string, unknown>;
  events: SpanEvent[];
  /** The spans it is linked to: a delivery's, to the publish of its
   * message. */
  links: SpanLink[];
  /** What the span is of. */
  what: W;
}

/** A line a service logged, or something Encore captured of a request. */
export interface Log {
  timeUnixNanos: bigint;
  /** `error`, `warn`, `info`, `debug` or `trace`; empty when unknown. */
  level: string;
  body: string;
  service: string;
  /** Empty for a line logged outside any span. */
  traceId: string;
  spanId: string;
  /** The name of the event it is, for one that is no line; empty for a
   * line. */
  eventName: string;
  attributes: Record<string, unknown>;
}

/**
 * Which spans of a kind to list: those whose {@link Span.what} has each
 * value given. `{service: "orders", status: 200}` matches the requests the
 * `orders` service answered with a 200.
 */
export type Filter<W extends What> = Partial<Omit<W, 'type'>>;

/** What a test session recorded for one test. */
export class Telemetry {
  /** The test's id. */
  readonly testId: string;
  /** Every span of every trace the test caused, by start: the test's own
   * trace, and that of each delivery of a message published for it. */
  readonly spans: readonly Span[];
  /** The lines the services logged in those traces, and what Encore
   * captured of their requests, by time. */
  readonly logs: readonly Log[];
  private readonly rendered: string;
  private readonly shaped: string;
  private readonly wrong: readonly string[];
  private readonly lost: readonly LostContext[];

  /** @internal */
  constructor(wire: Wire) {
    this.testId = wire.test_id ?? '';
    this.spans = (wire.spans ?? []).map(span);
    this.logs = (wire.logs ?? []).map(log);
    this.rendered = wire.rendered ?? '';
    this.shaped = wire.shape ?? '';
    this.wrong = wire.errors ?? [];
    this.lost = (wire.lost_context ?? []).map(lost => ({
      caller: lost.caller,
      service: lost.service,
      method: lost.method,
      path: lost.path,
      verdict: lost.verdict,
      ofTest: lost.of_test,
    }));
  }

  /**
   * Reads the core's JSON (`Telemetry::to_json`). The times in it are
   * nanoseconds since the Unix epoch, past what a JavaScript number holds
   * exactly, so they are read as bigints.
   *
   * @internal
   */
  static parse(json: string): Telemetry {
    // A key is the only place a string is followed by a colon, so this
    // quotes the values of those keys and nothing in a string.
    const quoted = json.replace(
      /"((?:start|end|time)_unix_nanos)"\s*:\s*(\d+)/g,
      '"$1":"$2"',
    );
    return new Telemetry(JSON.parse(quoted) as Wire);
  }

  /** The requests services were handed, and gateways took, in order. */
  requests(filter?: Filter<RequestWhat>): Span<RequestWhat>[] {
    return this.of('request', filter);
  }

  /** The queries run on the app's databases, in order. */
  queries(filter?: Filter<QueryWhat>): Span<QueryWhat>[] {
    return this.of('query', filter);
  }

  /** The messages published, in order. */
  publishes(filter?: Filter<PublishWhat>): Span<PublishWhat>[] {
    return this.of('publish', filter);
  }

  /** The deliveries of messages to subscriptions, an attempt each, in
   * order. */
  deliveries(filter?: Filter<DeliveryWhat>): Span<DeliveryWhat>[] {
    return this.of('delivery', filter);
  }

  private of<W extends What>(type: W['type'], filter?: Filter<W>): Span<W>[] {
    const wanted = Object.entries(filter ?? {}).filter(
      ([, value]) => value !== undefined,
    );
    return this.spans.filter(
      (span): span is Span<W> =>
        span.what.type === type &&
        wanted.every(
          ([key, value]) =>
            (span.what as unknown as Record<string, unknown>)[key] === value,
        ),
    );
  }

  /**
   * What went wrong in what the test caused, a line each: requests answered
   * with a server error, spans that failed, deliveries the handler did not
   * handle, calls between services that lost their request's context, and
   * lines logged as errors.
   */
  errors(): string[] {
    return [...this.wrong];
  }

  /**
   * The calls between services that lost their request's context, and with
   * it the test: those a service made for the test, then those only known
   * to have been made while it ran, each kind of call once. A test that
   * finds its own data without what it expected finds why here. The tree
   * (`toString`) lists them under it.
   */
  lostContext(): LostContext[] {
    return [...this.lost];
  }

  /**
   * The tree without what differs between runs — ids, times, how long
   * anything took, cold starts — for a snapshot of which services a flow
   * touches, and in what order. Spans beside each other that overlap in
   * time are listed by name, so concurrent calls give one shape.
   */
  shape(): string {
    return this.shaped;
  }

  /**
   * What the test caused, as a tree: each request and what the service did
   * for it, then each delivery, with statuses and how long each took. What
   * a failed test prints.
   */
  toString(): string {
    return this.rendered;
  }
}

/**
 * What a failed system test prints of what its session recorded for it: the
 * tree of what it caused in the app, under a line saying so. Empty for a
 * test that caused nothing there.
 */
export function causedBy(recorded: Telemetry): string {
  // The test's own span alone: it reached nothing.
  if (recorded.spans.length <= 1) return '';
  const tree = recorded.toString().trimEnd();
  if (tree === '') return '';
  const lines = tree.split('\n').map(line => `  ${line}`);
  return ['', 'What this test caused in the app:', ...lines].join('\n');
}

/** The core's JSON: its `Serialize` derives, with a nanosecond time quoted
 * by {@link Telemetry.parse}. */
interface Wire {
  test_id?: string;
  spans?: WireSpan[];
  logs?: WireLog[];
  rendered?: string;
  shape?: string;
  errors?: string[];
  lost_context?: {
    caller?: string;
    service: string;
    method: string;
    path: string;
    verdict: string;
    of_test: boolean;
  }[];
}

/**
 * A call between services that did not carry its request's context, and so
 * not the test: what the service called did for it, it did on the data the
 * services share, not on the test's.
 */
export interface LostContext {
  /** The service that made the call, when it is known. */
  readonly caller?: string;
  /** The service called. */
  readonly service: string;
  readonly method: string;
  readonly path: string;
  /** How it was lost: `context_dropped` for a call in its request's trace
   * without its Request Context, `detached` for one in a trace of its own,
   * `untraced` for one with no trace. */
  readonly verdict: string;
  /** Whether the call is known to be the test's: one in its trace. Not one
   * only known to have been made while it ran, which may be another
   * test's running beside it. */
  readonly ofTest: boolean;
}

interface WireSpan {
  trace_id: string;
  span_id: string;
  parent_span_id?: string;
  name: string;
  kind: SpanKind;
  service: string;
  scope: string;
  start_unix_nanos: string | number;
  end_unix_nanos: string | number;
  status: SpanStatus;
  status_message?: string;
  attributes?: Record<string, unknown>;
  events?: {
    name: string;
    time_unix_nanos: string | number;
    attributes?: Record<string, unknown>;
  }[];
  links?: {trace_id: string; span_id: string}[];
  what: WireWhat;
}

type WireWhat =
  | TestWhat
  | {
      type: 'request';
      service: string;
      method: string;
      path: string;
      route?: string;
      endpoint?: string;
      status: number;
      caller?: string;
      cold_start_nanos?: number;
      propagation?: string;
    }
  | QueryWhat
  | {type: 'publish'; topic: string; message_id: string}
  | {
      type: 'delivery';
      topic: string;
      subscription: string;
      message_id: string;
      attempt: number;
      handled: boolean;
    }
  | HopWhat
  | OtherWhat;

interface WireLog {
  time_unix_nanos: string | number;
  level: string;
  body: string;
  service: string;
  trace_id?: string;
  span_id?: string;
  event_name?: string;
  attributes?: Record<string, unknown>;
}

function span(wire: WireSpan): Span {
  return {
    traceId: wire.trace_id,
    spanId: wire.span_id,
    ...(wire.parent_span_id === undefined
      ? {}
      : {parentSpanId: wire.parent_span_id}),
    name: wire.name,
    kind: wire.kind,
    service: wire.service,
    scope: wire.scope,
    startUnixNanos: BigInt(wire.start_unix_nanos),
    endUnixNanos: BigInt(wire.end_unix_nanos),
    status: wire.status,
    statusMessage: wire.status_message ?? '',
    attributes: wire.attributes ?? {},
    events: (wire.events ?? []).map(event => ({
      name: event.name,
      timeUnixNanos: BigInt(event.time_unix_nanos),
      attributes: event.attributes ?? {},
    })),
    links: (wire.links ?? []).map(link => ({
      traceId: link.trace_id,
      spanId: link.span_id,
    })),
    what: what(wire.what),
  };
}

function what(wire: WireWhat): What {
  switch (wire.type) {
    case 'request': {
      const {cold_start_nanos: coldStartNanos, ...rest} = wire;
      return coldStartNanos === undefined ? rest : {...rest, coldStartNanos};
    }
    case 'publish':
      return {type: wire.type, topic: wire.topic, messageId: wire.message_id};
    case 'delivery':
      return {
        type: wire.type,
        topic: wire.topic,
        subscription: wire.subscription,
        messageId: wire.message_id,
        attempt: wire.attempt,
        handled: wire.handled,
      };
    default:
      return wire;
  }
}

function log(wire: WireLog): Log {
  return {
    timeUnixNanos: BigInt(wire.time_unix_nanos),
    level: wire.level,
    body: wire.body,
    service: wire.service,
    traceId: wire.trace_id ?? '',
    spanId: wire.span_id ?? '',
    eventName: wire.event_name ?? '',
    attributes: wire.attributes ?? {},
  };
}
