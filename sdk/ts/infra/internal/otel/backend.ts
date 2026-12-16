/** The runtime's span calls (the napi `Pipeline` class). */
export interface Backend {
  /** `parent`: 25-byte context. `packed`: start scope, attributes, and
   * links in the packed layout. Returns the new span's 25-byte context. */
  startSpan(
    name: string,
    kind: number,
    parent: Buffer | undefined,
    tracestate: string | undefined,
    startUnixNanos: bigint | undefined,
    packed: Buffer,
  ): {
    ctx: Buffer;
    tracestate: string;
    startUnixNanos: bigint;
    startMonoNanos: bigint;
  };
  /** `packed`: the finished span in the packed layout. */
  endSpan(packed: Buffer): void;
}

/** An instrument to register (the napi `InstrumentOptions`). */
export interface InstrumentOptions {
  scopeName: string;
  scopeVersion?: string;
  scopeSchemaUrl?: string;
  /** 0 counter, 1 up-down counter, 2 histogram, 3 gauge, 4 observable
   * counter, 5 observable up-down counter, 6 observable gauge. */
  kind: number;
  /** 0 `i64`, 1 `u64`, 2 `f64`. */
  number: number;
  name: string;
  unit?: string;
  description?: string;
  boundaries?: number[];
}

/** A registered instrument (the napi `Instrument` class). */
export interface InstrumentHandle {
  /** Identifies an observable instrument's observations. */
  readonly id: number;
  /** `attrs`: a JSON object's text. `span`: 25-byte context. */
  record(value: number, attrs?: string, span?: Buffer): void;
}

/** What a collector replies with, once (the napi `CollectReply` class). */
export interface CollectReply {
  /** The milliseconds left to send in; what is sent later is dropped. */
  readonly timeout: number;
  /** The `i`th observation is `values[i]` for the observable instrument
   * `ids[i]`, with the attributes `attrs[i]`, a JSON object's text. */
  send(ids: number[], values: number[], attrs: string[]): void;
}

/** The runtime's instrument calls (the napi `Meters` class). */
export interface MeterBackend {
  /** False when the runtime has no metrics destination. */
  readonly enabled?: boolean;
  instrument(opts: InstrumentOptions): InstrumentHandle;
  /** Adds this thread's collector, called once per collection. */
  addCollector(collect: (reply: CollectReply) => void): void;
}
