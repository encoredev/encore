import {describe, expect, mock, spyOn, test} from 'bun:test';
import type {Meter} from '@opentelemetry/api';
import type {
  InstrumentHandle,
  InstrumentOptions,
  MeterBackend,
} from '../internal/otel/backend';
import {MeterProvider} from '../internal/otel/meter';

let provider: MeterProvider | undefined;
let meter: Meter | undefined;
let enabled = true;
mock.module('../internal/runtime/meter', () => ({
  meterProvider: () => (provider ??= new MeterProvider(backend)),
  meter: () =>
    (meter ??= new MeterProvider(backend).getMeter('encore', '1.2.3')),
  hostedService: () => 'svc',
  metricsEnabled: () => enabled,
}));

const registered: InstrumentOptions[] = [];
const recorded: [string, number, string | undefined][] = [];
const backend: MeterBackend = {
  get enabled() {
    return enabled;
  },
  instrument(opts: InstrumentOptions): InstrumentHandle {
    registered.push(opts);
    return {
      id: registered.length - 1,
      record: (value, attrs) => recorded.push([opts.name, value, attrs]),
    };
  },
  addCollector() {},
};

const m = await import('./mod');

interface Outcome {
  method: string;
  statusCode: number;
  HTTPCached: boolean;
}

describe('Encore metrics', () => {
  test('are instruments of the meter encore, made when first recorded to', () => {
    // A service's own is exported as `<service>.<name>`.
    const c = new m.Counter('orders', {
      unit: '{order}',
      description: 'Orders.',
    });
    expect(registered).toHaveLength(0);
    c.increment();
    c.add(2);
    c.add(3);
    expect(registered).toEqual([
      {
        scopeName: 'encore',
        scopeVersion: '1.2.3',
        scopeSchemaUrl: undefined,
        kind: 0,
        number: 2,
        name: 'svc.orders',
        unit: '{order}',
        description: 'Orders.',
        boundaries: undefined,
      },
    ]);
    expect(recorded.splice(0)).toEqual([
      ['svc.orders', 1, undefined],
      ['svc.orders', 2, undefined],
      ['svc.orders', 3, undefined],
    ]);
    registered.length = 0;
  });

  test('record as their kind', () => {
    const u = new m.UpDownCounter('in_flight', {scope: 'shared'});
    u.increment();
    u.decrement();
    u.add(5);
    new m.Gauge('temp', {scope: 'global'}).set(21.5);
    new m.Histogram('latency', {buckets: [0.1, 1]}).record(0.3);
    expect(registered.map(r => [r.name, r.kind, r.boundaries])).toEqual([
      ['in_flight', 1, undefined],
      ['temp', 3, undefined],
      ['svc.latency', 2, [0.1, 1]],
    ]);
    expect(recorded.splice(0)).toEqual([
      ['in_flight', 1, undefined],
      ['in_flight', -1, undefined],
      ['in_flight', 5, undefined],
      ['temp', 21.5, undefined],
      ['svc.latency', 0.3, undefined],
    ]);
    registered.length = 0;
  });

  test('groups record their labels as snake_case attributes', () => {
    const g = new m.HistogramGroup<Outcome>('requests', {buckets: [1]});
    const ok = g.with({method: 'GET', statusCode: 200.7, HTTPCached: true});
    ok.record(1);
    g.with({method: 'POST', statusCode: 500, HTTPCached: false}).record(2);
    expect(g.ref()).toBe(g);
    expect(ok.ref()).toBe(ok);
    expect(registered).toHaveLength(1);
    expect(recorded.splice(0)).toEqual([
      [
        'svc.requests',
        1,
        '{"method":"GET","status_code":200,"http_cached":true}',
      ],
      [
        'svc.requests',
        2,
        '{"method":"POST","status_code":500,"http_cached":false}',
      ],
    ]);
    registered.length = 0;
  });

  test('without an exporter, binding and recording skip labels', () => {
    enabled = false;
    try {
      const group = new m.CounterGroup<{method: string}>('disabled');
      const counter = group.with({
        get method(): string {
          throw new Error('read disabled labels');
        },
      });
      expect(counter).toBeInstanceOf(m.Counter);
      counter.increment();
      expect(registered).toHaveLength(0);
      expect(recorded).toHaveLength(0);
    } finally {
      enabled = true;
    }
  });

  test("a group's metric encodes its labels once", () => {
    const g = new m.CounterGroup<Outcome>('encoded_once', {scope: 'global'});
    g.with({method: 'GET', statusCode: 200, HTTPCached: false}).increment();
    const stringify = spyOn(JSON, 'stringify');
    try {
      const c = g.with({method: 'PUT', statusCode: 201, HTTPCached: true});
      c.increment();
      c.add(2);
      c.add(3);
      expect(stringify).toHaveBeenCalledTimes(1);
    } finally {
      stringify.mockRestore();
    }
    const attrs = '{"method":"PUT","status_code":201,"http_cached":true}';
    expect(recorded.splice(0)).toEqual([
      [
        'encoded_once',
        1,
        '{"method":"GET","status_code":200,"http_cached":false}',
      ],
      ['encoded_once', 1, attrs],
      ['encoded_once', 2, attrs],
      ['encoded_once', 3, attrs],
    ]);
    registered.length = 0;
  });

  test("a group's metrics take its scope", () => {
    const g = new m.CounterGroup<Outcome>('shared_requests', {scope: 'shared'});
    const c = g.with({method: 'GET', statusCode: 200, HTTPCached: false});
    expect(c).toBeInstanceOf(m.Counter);
    c.increment();
    new m.CounterGroup<Outcome>('own_requests', {scope: 'service'})
      .with({method: 'GET', statusCode: 200, HTTPCached: false})
      .increment();
    expect(registered.map(r => r.name)).toEqual([
      'shared_requests',
      'svc.own_requests',
    ]);
    recorded.length = 0;
    registered.length = 0;
  });

  test("named binds record under the name, with the declaration's unit and buckets", () => {
    // The declaration's unit and buckets are the runtime's to fill in.
    m.CounterGroup.named<Outcome>('served')
      .with({method: 'GET', statusCode: 200, HTTPCached: false})
      .increment();
    m.Histogram.named('latency.shared').record(0.5);
    expect(registered.map(r => [r.name, r.kind, r.unit, r.boundaries])).toEqual(
      [
        ['served', 0, undefined, undefined],
        ['latency.shared', 2, undefined, undefined],
      ],
    );
    expect(recorded.splice(0)).toEqual([
      ['served', 1, '{"method":"GET","status_code":200,"http_cached":false}'],
      ['latency.shared', 0.5, undefined],
    ]);
  });
});
