/**
 * Application metrics: counters, up-down counters, histograms, and gauges.
 *
 * Declare metrics at module level and record to them wherever the measured
 * event occurs. A metric's JSDoc comment is used as its description (falling
 * back to the `description` option):
 *
 * ```typescript
 * import { Counter, Histogram } from "@encore.dev/sdk/metrics";
 *
 * export const ordersPlaced = new Counter("orders_placed", { unit: "{order}" });
 * export const uploadSize = new Histogram("upload_size", {
 *   unit: "By",
 *   buckets: [1024, 65536, 1048576]
 * });
 *
 * ordersPlaced.increment();
 * uploadSize.record(2048);
 * ```
 *
 * Each metric is backed by an OpenTelemetry Metrics API (`@opentelemetry/api`)
 * instrument on the `encore.sdk` meter, created lazily on first use and exported
 * through Encore's meter provider regardless of any global provider.
 * Service-scoped metrics are exported with their service name as a prefix
 * (e.g. `orders_placed` in service `shop` is exported as `shop.orders_placed`).
 * Custom OpenTelemetry instruments created via `meterProvider().getMeter(...)`
 * — such as observable instruments — are exported alongside Encore metrics.
 *
 * Use the `scope` option (as a string literal) to control which services can
 * record to a metric:
 * - `"service"` (default): owned by the declaring service alone.
 * - `"shared"`: shared across services, with each recording service tracked.
 * - `"global"`: app-wide and recordable from any code without usage tracking.
 *
 * ```typescript
 * export const signups = new Counter("signups", { scope: "shared" });
 * ```
 *
 * Use the `*Group` classes to attach typed labels as metric attributes:
 *
 * ```typescript
 * import { CounterGroup } from "@encore.dev/sdk/metrics";
 *
 * interface Outcome {
 *   method: string;
 *   status: number;
 * }
 *
 * export const requests = new CounterGroup<Outcome>("requests_handled");
 *
 * requests.with({ method: "GET", status: 200 }).increment();
 * ```
 *
 * Like shared secrets, a shared or global metric is declared once in the app.
 * Other services record to it by importing the declaration, or (for example,
 * across languages) by binding it by name with `named(...)`, which inherits the
 * declaration's scope, unit, description, and buckets. Bound metrics are
 * exported as declared without a service prefix:
 *
 * ```typescript
 * import { CounterGroup } from "@encore.dev/sdk/metrics";
 *
 * const served = CounterGroup.named<Served>("greetings.served");
 * ```
 *
 * To pass a metric handle to helper functions or other modules, pass `ref()`
 * (calling `ref()` counts as recording to the metric).
 *
 * @module
 */

import type {Recorder} from '../internal/otel/meter';
import {
  hostedService,
  meter,
  meterProvider,
  metricsEnabled,
} from '../internal/runtime/meter';
import {StringLiteral} from '../internal/utils/constraints';

export {meterProvider};
export type {MeterProvider} from '../internal/otel/meter';

/** Common options for declaring a metric. */
export interface MetricOptions {
  /**
   * Controls which services can record to this metric. Must be a string
   * literal:
   * - `"service"` (default): only the declaring service; exported as
   *   `<service>.<name>`.
   * - `"shared"`: any service, with each recording service tracked; exported
   *   as declared.
   * - `"global"`: any code, untracked; exported as declared.
   */
  scope?: 'service' | 'shared' | 'global';
  /** Unit of measurement using [UCUM](https://ucum.org/ucum) syntax (e.g. `"s"`, `"By"`, `"{request}"`). */
  unit?: string;
  /** Human-readable description used when the declaration has no JSDoc comment. */
  description?: string;
  /**
   * Static string-literal tags that classify the metric for policy checks
   * (e.g. `{data: "pci"}`). Keys and values may contain lowercase letters,
   * digits, `_`, and `-`, up to 63 characters. Keys must start with a letter
   * and cannot start with the reserved prefix `encore`. At most 32 tags.
   */
  tags?: Record<string, string>;
}

/** Options for declaring a histogram metric. */
export interface HistogramOptions extends MetricOptions {
  /**
   * Strictly increasing upper bounds for histogram buckets. Each recorded value
   * falls into the first bucket whose bound is greater than or equal to it (or
   * the overflow bucket above the last bound). Uses OpenTelemetry defaults when
   * omitted.
   */
  buckets?: number[];
}

/**
 * Label type for a metric group: an interface or type whose fields are strings,
 * numbers, or booleans. Field names are converted to `snake_case` attribute
 * keys, and numbers are floored to integers (`Math.floor`, so `200.7` becomes
 * `200`).
 */
export type Labels<L> = {[K in keyof L]: string | number | boolean};

type Kind = 'counter' | 'upDownCounter' | 'histogram' | 'gauge';

/** Lazily instantiated underlying OpenTelemetry instrument. */
class Lazy {
  private inst?: Recorder;

  /** `own`: belongs solely to the declaring service and is exported as `<service>.<name>`. */
  constructor(
    private readonly kind: Kind,
    private readonly name: string,
    private readonly opts: HistogramOptions | undefined,
    private readonly own: boolean,
  ) {}

  get(): Recorder {
    this.inst ??= this.make();
    return this.inst;
  }

  private make(): Recorder {
    const m = meter();
    const svc = this.own ? hostedService() : undefined;
    const name = svc ? `${svc}.${this.name}` : this.name;
    const opts = {unit: this.opts?.unit, description: this.opts?.description};
    switch (this.kind) {
      case 'counter':
        return m.createCounter(name, opts) as Recorder;
      case 'upDownCounter':
        return m.createUpDownCounter(name, opts) as Recorder;
      case 'gauge':
        return m.createGauge(name, opts) as Recorder;
      case 'histogram':
        return m.createHistogram(name, {
          ...opts,
          advice: this.opts?.buckets && {
            explicitBucketBoundaries: this.opts.buckets,
          },
        }) as Recorder;
    }
  }
}

/** Creates an instance of `cls` bound to `inst` and pre-encoded `attrs` without invoking its declaring constructor. */
function bind<T>(cls: {prototype: T}, inst: Lazy, attrs?: string): T {
  return Object.assign(Object.create(cls.prototype as object), {
    inst,
    attrs,
  }) as T;
}

/** Reports whether a metric declared with `opts` is service-scoped. */
function own(opts: MetricOptions | undefined): boolean {
  return (opts?.scope ?? 'service') === 'service';
}

/** Encodes `labels` as a JSON attribute object with `snake_case` keys and floored numeric values. */
function attributes(labels: object): string | undefined {
  if (!metricsEnabled()) return undefined;
  const out: Record<string, string | number | boolean> = {};
  for (const [key, value] of Object.entries(labels)) {
    out[snakeCase(key)] = typeof value === 'number' ? Math.floor(value) : value;
  }
  return JSON.stringify(out);
}

/** Converts camelCase/PascalCase to snake_case (e.g. `statusCode` -> `status_code`, `HTTPStatus` -> `http_status`). */
function snakeCase(s: string): string {
  return s
    .replace(/([a-z0-9])([A-Z])/g, '$1_$2')
    .replace(/([A-Z]+)([A-Z][a-z])/g, '$1_$2')
    .toLowerCase();
}

// Encore reads a metric's scope from its `scope` option. A name is a string
// literal: a letter, then letters, digits, `_`, `.`, `-` and `/`.
// `named` binds a shared or global metric declared elsewhere, by another
// service, possibly in another language: its kind and labels are the
// declaration's, and so are its scope, unit, description and buckets.

/**
 * A monotonically increasing metric for counting occurrences or totals.
 * Scoped to the declaring service by default.
 */
export class Counter {
  private readonly inst: Lazy;
  private readonly attrs?: string;

  /** Declares a counter named `name`. */
  constructor(name: string, opts?: MetricOptions) {
    this.inst = new Lazy('counter', name, opts, own(opts));
  }

  /** Binds to a shared or global counter declared elsewhere. */
  static named<N extends string>(name: StringLiteral<N>): Counter {
    return bind(Counter, new Lazy('counter', name, undefined, false));
  }

  /** Increments the counter by 1. */
  increment(): void {
    this.inst.get().recordEncoded(1, this.attrs);
  }

  /** Adds `n` to the counter. Negative values are ignored. */
  add(n: number): void {
    this.inst.get().recordEncoded(n, this.attrs);
  }

  /** Returns this counter handle so it can be passed to other code. */
  ref(): this {
    return this;
  }
}

/**
 * A metric that can increase or decrease by arbitrary deltas, such as
 * in-flight requests or queued jobs. Scoped to the declaring service by
 * default.
 */
export class UpDownCounter {
  private readonly inst: Lazy;
  private readonly attrs?: string;

  /** Declares an up-down counter named `name`. */
  constructor(name: string, opts?: MetricOptions) {
    this.inst = new Lazy('upDownCounter', name, opts, own(opts));
  }

  /** Binds to a shared or global up-down counter declared elsewhere. */
  static named<N extends string>(name: StringLiteral<N>): UpDownCounter {
    return bind(
      UpDownCounter,
      new Lazy('upDownCounter', name, undefined, false),
    );
  }

  /** Adds `n` (positive or negative) to the counter. */
  add(n: number): void {
    this.inst.get().recordEncoded(n, this.attrs);
  }

  /** Increments the counter by 1. */
  increment(): void {
    this.inst.get().recordEncoded(1, this.attrs);
  }

  /** Decrements the counter by 1. */
  decrement(): void {
    this.inst.get().recordEncoded(-1, this.attrs);
  }

  /** Returns this up-down counter handle so it can be passed to other code. */
  ref(): this {
    return this;
  }
}

/**
 * A metric that records the latest instantaneous value of something. Scoped to
 * the declaring service by default.
 */
export class Gauge {
  private readonly inst: Lazy;
  private readonly attrs?: string;

  /** Declares a gauge named `name`. */
  constructor(name: string, opts?: MetricOptions) {
    this.inst = new Lazy('gauge', name, opts, own(opts));
  }

  /** Binds to a shared or global gauge declared elsewhere. */
  static named<N extends string>(name: StringLiteral<N>): Gauge {
    return bind(Gauge, new Lazy('gauge', name, undefined, false));
  }

  /** Sets the gauge to `value`. */
  set(value: number): void {
    this.inst.get().recordEncoded(value, this.attrs);
  }

  /** Returns this gauge handle so it can be passed to other code. */
  ref(): this {
    return this;
  }
}

/**
 * A metric that records the distribution of values, such as request latencies
 * or upload sizes. Scoped to the declaring service by default.
 */
export class Histogram {
  private readonly inst: Lazy;
  private readonly attrs?: string;

  /** Declares a histogram named `name`. */
  constructor(name: string, opts?: HistogramOptions) {
    this.inst = new Lazy('histogram', name, opts, own(opts));
  }

  /** Binds to a shared or global histogram declared elsewhere. */
  static named<N extends string>(name: StringLiteral<N>): Histogram {
    return bind(Histogram, new Lazy('histogram', name, undefined, false));
  }

  /** Records `value` in the histogram. */
  record(value: number): void {
    this.inst.get().recordEncoded(value, this.attrs);
  }

  /** Returns this histogram handle so it can be passed to other code. */
  ref(): this {
    return this;
  }
}

// A group's `named` takes its label type as its type argument. TypeScript
// cannot infer the name's literal type beside an explicit type argument, so
// the name is a plain `string`, and the parser's check is the only one it
// gets.

/**
 * A labeled group of {@link Counter} metrics keyed by `L`. Scoped to the
 * declaring service by default.
 */
export class CounterGroup<L extends Labels<L>> {
  private readonly inst: Lazy;

  /** Declares a counter group named `name`. */
  constructor(name: string, opts?: MetricOptions) {
    this.inst = new Lazy('counter', name, opts, own(opts));
  }

  /** Binds to a shared or global counter group declared elsewhere with labels `L`. */
  static named<L extends Labels<L>>(name: string): CounterGroup<L> {
    return bind(CounterGroup, new Lazy('counter', name, undefined, false));
  }

  /**
   * Returns a {@link Counter} bound to `labels`. Cache the returned handle on
   * hot paths to avoid re-encoding the label attributes.
   */
  with(labels: L): Counter {
    return bind(Counter, this.inst, attributes(labels));
  }

  /** Returns this metric group handle so it can be passed to other code. */
  ref(): this {
    return this;
  }
}

/**
 * A labeled group of {@link UpDownCounter} metrics keyed by `L`. Scoped to the
 * declaring service by default.
 */
export class UpDownCounterGroup<L extends Labels<L>> {
  private readonly inst: Lazy;

  /** Declares an up-down counter group named `name`. */
  constructor(name: string, opts?: MetricOptions) {
    this.inst = new Lazy('upDownCounter', name, opts, own(opts));
  }

  /** Binds to a shared or global up-down counter group declared elsewhere with labels `L`. */
  static named<L extends Labels<L>>(name: string): UpDownCounterGroup<L> {
    return bind(
      UpDownCounterGroup,
      new Lazy('upDownCounter', name, undefined, false),
    );
  }

  /**
   * Returns an {@link UpDownCounter} bound to `labels`. Cache the returned
   * handle on hot paths to avoid re-encoding the label attributes.
   */
  with(labels: L): UpDownCounter {
    return bind(UpDownCounter, this.inst, attributes(labels));
  }

  /** Returns this metric group handle so it can be passed to other code. */
  ref(): this {
    return this;
  }
}

/**
 * A labeled group of {@link Gauge} metrics keyed by `L`. Scoped to the
 * declaring service by default.
 */
export class GaugeGroup<L extends Labels<L>> {
  private readonly inst: Lazy;

  /** Declares a gauge group named `name`. */
  constructor(name: string, opts?: MetricOptions) {
    this.inst = new Lazy('gauge', name, opts, own(opts));
  }

  /** Binds to a shared or global gauge group declared elsewhere with labels `L`. */
  static named<L extends Labels<L>>(name: string): GaugeGroup<L> {
    return bind(GaugeGroup, new Lazy('gauge', name, undefined, false));
  }

  /**
   * Returns a {@link Gauge} bound to `labels`. Cache the returned handle on
   * hot paths to avoid re-encoding the label attributes.
   */
  with(labels: L): Gauge {
    return bind(Gauge, this.inst, attributes(labels));
  }

  /** Returns this metric group handle so it can be passed to other code. */
  ref(): this {
    return this;
  }
}

/**
 * A labeled group of {@link Histogram} metrics keyed by `L`. Scoped to the
 * declaring service by default.
 */
export class HistogramGroup<L extends Labels<L>> {
  private readonly inst: Lazy;

  /** Declares a histogram group named `name`. */
  constructor(name: string, opts?: HistogramOptions) {
    this.inst = new Lazy('histogram', name, opts, own(opts));
  }

  /** Binds to a shared or global histogram group declared elsewhere with labels `L`. */
  static named<L extends Labels<L>>(name: string): HistogramGroup<L> {
    return bind(HistogramGroup, new Lazy('histogram', name, undefined, false));
  }

  /**
   * Returns a {@link Histogram} bound to `labels`. Cache the returned handle
   * on hot paths to avoid re-encoding the label attributes.
   */
  with(labels: L): Histogram {
    return bind(Histogram, this.inst, attributes(labels));
  }

  /** Returns this metric group handle so it can be passed to other code. */
  ref(): this {
    return this;
  }
}
