import {beforeEach, describe, expect, test} from 'bun:test';
import {
  ROOT_CONTEXT,
  trace,
  TraceFlags,
  ValueType,
  type ObservableResult,
} from '@opentelemetry/api';
import type {
  CollectReply,
  InstrumentHandle,
  InstrumentOptions,
  MeterBackend,
} from './backend';
import {MeterProvider} from './meter';

interface Recorded {
  id: number;
  value: number;
  attrs?: string;
  span?: Buffer;
}

class FakeMeters implements MeterBackend {
  enabled?: boolean;
  registered: InstrumentOptions[] = [];
  recorded: Recorded[] = [];
  collectors: ((reply: CollectReply) => void)[] = [];

  instrument(opts: InstrumentOptions): InstrumentHandle {
    const id = this.registered.push(opts) - 1;
    const recorded = this.recorded;
    return {
      id,
      record(value, attrs, span) {
        recorded.push({id, value, attrs, span});
      },
    };
  }

  addCollector(collect: (reply: CollectReply) => void) {
    this.collectors.push(collect);
  }

  /** Runs the collector, resolving with what it sends; it has
   * `timeout` milliseconds to. */
  collect(timeout = 1000): Promise<[number[], number[], string[]]> {
    return new Promise(resolve =>
      this.collectors[0]!({timeout, send: (...args) => resolve(args)}),
    );
  }
}

let backend: FakeMeters;
let provider: MeterProvider;

beforeEach(() => {
  backend = new FakeMeters();
  provider = new MeterProvider(backend);
});

const TRACE_ID = '0af7651916cd43dd8448eb211c80319c';
const SPAN_ID = 'b7ad6b7169203331';

describe('Meter', () => {
  test('is one per name, version and schema URL', () => {
    expect(provider.getMeter('a\0b', 'c')).not.toBe(
      provider.getMeter('a', 'b\0c'),
    );
  });

  test("registers instruments in the meter's scope", () => {
    const meter = provider.getMeter('lib', '1.2.3', {schemaUrl: 's'});
    expect(provider.getMeter('lib', '1.2.3', {schemaUrl: 's'})).toBe(meter);
    meter.createCounter('c', {unit: '{req}', description: 'd'});
    meter.createUpDownCounter('u', {valueType: ValueType.INT});
    meter.createHistogram('h', {
      advice: {explicitBucketBoundaries: [1, 2]},
    });
    meter.createGauge('g');
    meter.createObservableCounter('oc');
    meter.createObservableUpDownCounter('ou');
    meter.createObservableGauge('og');
    expect(backend.registered).toEqual([
      {
        scopeName: 'lib',
        scopeVersion: '1.2.3',
        scopeSchemaUrl: 's',
        kind: 0,
        number: 2,
        name: 'c',
        unit: '{req}',
        description: 'd',
        boundaries: undefined,
      },
      ...[
        [1, 0, 'u', undefined],
        [2, 2, 'h', [1, 2]],
        [3, 2, 'g', undefined],
        [4, 2, 'oc', undefined],
        [5, 2, 'ou', undefined],
        [6, 2, 'og', undefined],
      ].map(([kind, number, name, boundaries]) => ({
        scopeName: 'lib',
        scopeVersion: '1.2.3',
        scopeSchemaUrl: 's',
        kind,
        number,
        name,
        unit: undefined,
        description: undefined,
        boundaries,
      })),
    ]);
  });

  test('without an exporter, skips attributes and span lookup', () => {
    backend.enabled = false;
    const meter = provider.getMeter('lib');
    const attrs = {
      get route(): string {
        throw new Error('read attributes');
      },
    };
    const ctx = {
      setValue: ROOT_CONTEXT.setValue,
      deleteValue: ROOT_CONTEXT.deleteValue,
      getValue(): never {
        throw new Error('read span');
      },
    };
    meter.createCounter('c').add(1, attrs, ctx);
    meter.createUpDownCounter('u').add(-1, attrs, ctx);
    meter.createHistogram('h').record(2, attrs, ctx);
    meter.createGauge('g').record(3, attrs, ctx);
    expect(backend.registered).toHaveLength(0);
    expect(backend.recorded).toHaveLength(0);
  });

  test('records each measurement with its attributes as JSON', () => {
    const meter = provider.getMeter('lib');
    const counter = meter.createCounter('c');
    const histogram = meter.createHistogram('h');
    counter.add(1);
    counter.add(2, {route: '/x', ok: true, n: 3});
    histogram.record(0.5, {});
    expect(backend.recorded).toEqual([
      {id: 0, value: 1, attrs: undefined, span: undefined},
      {
        id: 0,
        value: 2,
        attrs: '{"route":"/x","ok":true,"n":3}',
        span: undefined,
      },
      {id: 1, value: 0.5, attrs: '{}', span: undefined},
    ]);
  });

  test('passes the span a measurement is taken in when sampled', () => {
    const counter = provider.getMeter('lib').createCounter('c');
    const ctx = (traceFlags: number) =>
      trace.setSpanContext(ROOT_CONTEXT, {
        traceId: TRACE_ID,
        spanId: SPAN_ID,
        traceFlags,
      });
    counter.add(1, undefined, ctx(TraceFlags.SAMPLED));
    counter.add(1, undefined, ctx(TraceFlags.NONE));
    const span = backend.recorded[0]!.span!;
    expect(span.toString('hex')).toBe(`${TRACE_ID}${SPAN_ID}01`);
    expect(backend.recorded[1]!.span).toBeUndefined();
  });
});

describe('observable instruments', () => {
  test('adds one collector, with the first callback', () => {
    const meter = provider.getMeter('lib');
    const gauge = meter.createObservableGauge('g');
    expect(backend.collectors).toHaveLength(0);
    gauge.addCallback(() => {});
    meter.createObservableCounter('c').addCallback(() => {});
    expect(backend.collectors).toHaveLength(1);
  });

  test("a collection replies with every callback's observations", async () => {
    const meter = provider.getMeter('lib');
    const gauge = meter.createObservableGauge('g');
    const counter = meter.createObservableCounter('c');
    const other = provider.getMeter('other').createObservableUpDownCounter('u');
    gauge.addCallback(r => r.observe(1, {a: 'x'}));
    gauge.addCallback(r => r.observe(2));
    counter.addCallback(() => {
      throw new Error('boom');
    });
    meter.addBatchObservableCallback(
      r => {
        r.observe(counter, 10);
        r.observe(other, 20, {b: 1});
        // Not one of the batch's: ignored.
        r.observe(gauge, 30);
      },
      [counter, other],
    );
    expect(await backend.collect()).toEqual([
      [0, 0, 1, 2],
      [1, 2, 10, 20],
      ['{"a":"x"}', '', '', '{"b":1}'],
    ]);
  });

  test('waits for callbacks returning promises', async () => {
    const gauge = provider.getMeter('lib').createObservableGauge('g');
    let late: ObservableResult | undefined;
    gauge.addCallback(async r => {
      await new Promise(resolve => setTimeout(resolve, 5));
      r.observe(1);
      late = r;
    });
    expect(await backend.collect()).toEqual([[0], [1], ['']]);
    // Observations after the reply are dropped.
    late!.observe(2);
  });

  test('replies by the deadline without callbacks still pending', async () => {
    const meter = provider.getMeter('lib');
    meter
      .createObservableGauge('hung')
      .addCallback(() => new Promise(() => {}));
    let n = 0;
    meter.createObservableCounter('ok').addCallback(async r => r.observe(++n));
    let late: ObservableResult | undefined;
    meter.createObservableGauge('late').addCallback(async r => {
      late = r;
      await new Promise(resolve => setTimeout(resolve, 200));
    });
    expect(await backend.collect(20)).toEqual([[1], [1], ['']]);
    expect(await backend.collect(20)).toEqual([[1], [2], ['']]);
    // Observations after the reply are dropped.
    late!.observe(3);
  });

  test('removed callbacks no longer run', async () => {
    const meter = provider.getMeter('lib');
    const gauge = meter.createObservableGauge('g');
    const cb = (r: ObservableResult) => r.observe(1);
    const batch = () => {
      throw new Error('not removed');
    };
    gauge.addCallback(cb);
    meter.addBatchObservableCallback(batch, [gauge]);
    gauge.removeCallback(cb);
    meter.removeBatchObservableCallback(batch, [gauge]);
    expect(await backend.collect()).toEqual([[], [], []]);
  });
});
