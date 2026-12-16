import {
  diag,
  ValueType,
  type BatchObservableCallback,
  type BatchObservableResult,
  type Context,
  type Counter as ApiCounter,
  type Gauge as ApiGauge,
  type Histogram as ApiHistogram,
  type Meter as ApiMeter,
  type MeterOptions,
  type MeterProvider as ApiMeterProvider,
  type MetricAttributes,
  type MetricOptions,
  type Observable,
  type ObservableCallback,
  type ObservableResult,
  type UpDownCounter as ApiUpDownCounter,
} from '@opentelemetry/api';
import type {CollectReply, InstrumentHandle, MeterBackend} from './backend';
import {activeContext} from './context';
import {sampledCtxBytes} from './span';

/** Instrument kinds, as the runtime numbers them. */
enum Kind {
  Counter = 0,
  UpDownCounter = 1,
  Histogram = 2,
  Gauge = 3,
  ObservableCounter = 4,
  ObservableUpDownCounter = 5,
  ObservableGauge = 6,
}

/** Number types, as the runtime numbers them. */
enum NumberKind {
  I64 = 0,
  F64 = 2,
}

/** One meter per instrumentation scope; one collector for every
 * observable instrument of the thread. */
export class MeterProvider implements ApiMeterProvider {
  private readonly meters = new Map<string, Meter>();
  private readonly collector: Collector;

  constructor(private readonly backend: MeterBackend) {
    this.collector = new Collector(backend);
  }

  getMeter(name: string, version?: string, options?: MeterOptions): ApiMeter {
    const key = JSON.stringify([name, version ?? '', options?.schemaUrl ?? '']);
    let meter = this.meters.get(key);
    if (!meter) {
      meter = new Meter(this.backend, this.collector, {
        name,
        version,
        schemaUrl: options?.schemaUrl,
      });
      this.meters.set(key, meter);
    }
    return meter;
  }
}

interface MeterScope {
  name: string;
  version?: string;
  schemaUrl?: string;
}

/** Each instrument is registered with the runtime when created; a
 * measurement crosses to it once, its attributes as JSON text. */
export class Meter implements ApiMeter {
  constructor(
    private readonly backend: MeterBackend,
    private readonly collector: Collector,
    private readonly scope: MeterScope,
  ) {}

  createCounter(name: string, options?: MetricOptions): ApiCounter {
    return this.recorder(Kind.Counter, name, options);
  }

  createUpDownCounter(name: string, options?: MetricOptions): ApiUpDownCounter {
    return this.recorder(Kind.UpDownCounter, name, options);
  }

  createHistogram(name: string, options?: MetricOptions): ApiHistogram {
    return this.recorder(Kind.Histogram, name, options);
  }

  createGauge(name: string, options?: MetricOptions): ApiGauge {
    return this.recorder(Kind.Gauge, name, options);
  }

  createObservableCounter(name: string, options?: MetricOptions): Observable {
    return this.observable(Kind.ObservableCounter, name, options);
  }

  createObservableUpDownCounter(
    name: string,
    options?: MetricOptions,
  ): Observable {
    return this.observable(Kind.ObservableUpDownCounter, name, options);
  }

  createObservableGauge(name: string, options?: MetricOptions): Observable {
    return this.observable(Kind.ObservableGauge, name, options);
  }

  addBatchObservableCallback(
    callback: BatchObservableCallback,
    observables: Observable[],
  ): void {
    this.collector.addBatch(callback, observables);
  }

  removeBatchObservableCallback(
    callback: BatchObservableCallback,
    observables: Observable[],
  ): void {
    this.collector.removeBatch(callback, observables);
  }

  private recorder(
    kind: Kind,
    name: string,
    options: MetricOptions | undefined,
  ): Recorder {
    // Older runtimes without the flag still record as usual.
    if (this.backend.enabled === false) {
      return {add() {}, record() {}, recordEncoded() {}};
    }
    return new RuntimeRecorder(this.register(kind, name, options));
  }

  private observable(
    kind: Kind,
    name: string,
    options: MetricOptions | undefined,
  ): Observable {
    return new ObservableInstrument(
      this.register(kind, name, options).id,
      this.collector,
    );
  }

  private register(
    kind: Kind,
    name: string,
    options: MetricOptions | undefined,
  ): InstrumentHandle {
    return this.backend.instrument({
      scopeName: this.scope.name,
      scopeVersion: this.scope.version,
      scopeSchemaUrl: this.scope.schemaUrl,
      kind,
      number:
        options?.valueType === ValueType.INT ? NumberKind.I64 : NumberKind.F64,
      name,
      unit: options?.unit,
      description: options?.description,
      boundaries:
        kind === Kind.Histogram
          ? options?.advice?.explicitBucketBoundaries
          : undefined,
    });
  }
}

/** A synchronous instrument: counter, up-down counter, histogram, gauge. */
export interface Recorder
  extends ApiCounter, ApiUpDownCounter, ApiHistogram, ApiGauge {
  /** Records `value` with `attrs`, attributes as a JSON object's text. */
  recordEncoded(value: number, attrs?: string, ctx?: Context): void;
}

class RuntimeRecorder implements Recorder {
  constructor(private readonly handle: InstrumentHandle) {}

  add(value: number, attributes?: MetricAttributes, ctx?: Context): void {
    this.recordEncoded(
      value,
      attributes === undefined ? undefined : JSON.stringify(attributes),
      ctx,
    );
  }

  record(value: number, attributes?: MetricAttributes, ctx?: Context): void {
    this.add(value, attributes, ctx);
  }

  recordEncoded(value: number, attrs?: string, ctx?: Context): void {
    this.handle.record(value, attrs, sampledCtxBytes(ctx ?? activeContext()));
  }
}

/** An observable instrument: its callbacks run at each collection. */
class ObservableInstrument implements Observable {
  readonly callbacks: ObservableCallback[] = [];

  constructor(
    readonly id: number,
    private readonly collector: Collector,
  ) {}

  addCallback(callback: ObservableCallback): void {
    if (this.callbacks.includes(callback)) return;
    this.callbacks.push(callback);
    this.collector.watch(this);
  }

  removeCallback(callback: ObservableCallback): void {
    const i = this.callbacks.indexOf(callback);
    if (i >= 0) this.callbacks.splice(i, 1);
    if (this.callbacks.length === 0) this.collector.unwatch(this);
  }
}

interface Batch {
  callback: BatchObservableCallback;
  observables: Set<Observable>;
}

/** Runs every observable callback of the thread, at each collection, and
 * replies with all their observations at once: those of callbacks
 * returning promises once they settle, or at the collection's deadline
 * with those settled by then. */
class Collector {
  private readonly observables = new Set<ObservableInstrument>();
  private batches: Batch[] = [];
  private added = false;

  constructor(private readonly backend: MeterBackend) {}

  watch(o: ObservableInstrument): void {
    this.observables.add(o);
    this.add();
  }

  unwatch(o: ObservableInstrument): void {
    this.observables.delete(o);
  }

  addBatch(callback: BatchObservableCallback, observables: Observable[]) {
    const own = observables.filter(o => o instanceof ObservableInstrument);
    const batch = this.batches.find(b => b.callback === callback);
    if (batch) {
      for (const o of own) batch.observables.add(o);
    } else {
      this.batches.push({callback, observables: new Set(own)});
    }
    this.add();
  }

  removeBatch(callback: BatchObservableCallback, observables: Observable[]) {
    const batch = this.batches.find(b => b.callback === callback);
    if (!batch) return;
    for (const o of observables) batch.observables.delete(o);
    if (batch.observables.size === 0) {
      this.batches = this.batches.filter(b => b !== batch);
    }
  }

  /** Runs every callback; never throws. */
  collect(reply: CollectReply): void {
    const out = new Observations();
    const pending: PromiseLike<unknown>[] = [];
    const run = (f: () => unknown) => {
      try {
        const res = f();
        if (isThenable(res)) pending.push(res);
      } catch (err) {
        diag.error('encore: an observable callback failed', err);
      }
    };
    for (const o of this.observables) {
      const result: ObservableResult = {
        observe: (value, attributes) => out.add(o.id, value, attributes),
      };
      for (const cb of o.callbacks) run(() => cb(result));
    }
    for (const b of this.batches) {
      const result: BatchObservableResult = {
        observe: (metric, value, attributes) => {
          if (b.observables.has(metric)) {
            out.add((metric as ObservableInstrument).id, value, attributes);
          }
        },
      };
      run(() => b.callback(result));
    }
    if (pending.length === 0) {
      out.send(reply);
      return;
    }
    // By the deadline, with what has settled: a promise that never settles
    // holds back no collection.
    const timer = setTimeout(() => out.send(reply), reply.timeout);
    (timer as {unref?: () => void}).unref?.();
    void Promise.allSettled(pending).then(() => {
      clearTimeout(timer);
      out.send(reply);
    });
  }

  /** Adds the collector to the runtime with the first callback. */
  private add(): void {
    if (this.added) return;
    this.added = true;
    this.backend.addCollector(reply => this.collect(reply));
  }
}

/** A collection's observations; closed once sent. */
class Observations {
  private ids: number[] = [];
  private values: number[] = [];
  private attrs: string[] = [];
  private sent = false;

  add(id: number, value: number, attributes?: MetricAttributes): void {
    if (this.sent || typeof value !== 'number') return;
    this.ids.push(id);
    this.values.push(value);
    this.attrs.push(attributes === undefined ? '' : JSON.stringify(attributes));
  }

  send(reply: CollectReply): void {
    if (this.sent) return;
    this.sent = true;
    try {
      reply.send(this.ids, this.values, this.attrs);
    } catch (err) {
      diag.error('encore: could not send observations', err);
    }
  }
}

function isThenable(v: unknown): v is PromiseLike<unknown> {
  return (
    typeof v === 'object' &&
    v !== null &&
    typeof (v as PromiseLike<unknown>).then === 'function'
  );
}
