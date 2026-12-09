/**
 * Gateway registration and hook event dispatcher.
 *
 * Middleware are registered with the native gateway runtime, which delivers
 * hook events to the JS event loop in batches. Events for a given
 * `(middleware, request)` pair run sequentially in a lane; separate lanes run
 * concurrently. Blocking `request` and `response` events resolve once the hook
 * returns, throws, or times out.
 */

import {trace, isSpanContextValid} from '@opentelemetry/api';
import log from '../log';
import {activeContext, withContext} from '../internal/otel/context';
import * as reqfields from '../internal/reqfields';
import {GatewayError, Rejection} from './errors';
import {Matcher} from './match';
import {
  HOOKS,
  type ErrorPolicy,
  type HookName,
  type Middleware,
} from './middleware';
import {
  Request,
  Response,
  hookRuns,
  type Completed,
  type HeaderEdit,
  type HookRun,
  type Lane,
  type NativeAttribute,
  type NativeField,
  type NativeHeaders,
  type NativeView,
} from './request';

/** Native gateway runtime bindings. @internal */
export interface GatewayNative {
  gatewayRegister(specJson: string): number;
  gatewayServe(
    runtime: unknown,
    onEvents: (events: RawEvent[] | null) => void,
  ): string;
  gatewayContinue(
    eventId: number,
    headerEdits: HeaderEdit[],
    context: NativeField[],
    attributes: NativeAttribute[],
    skip: number,
  ): boolean;
  gatewayRespond(
    eventId: number,
    status: number,
    code: string | null,
    message: string,
    headers: Array<{name: string; value: string}>,
    body: Buffer | null,
  ): boolean;
  gatewayResponseEdits(eventId: number, headerEdits: HeaderEdit[]): boolean;
  gatewayFail(
    eventId: number,
    hook: string,
    message: string,
    how: string,
  ): boolean;
  gatewayWaited(eventId: number): number | null;
  gatewayDropped(): number;
}

/** Hook event delivered by the native runtime. @internal */
export interface RawEvent {
  kind:
    | 'request'
    | 'requestBody'
    | 'response'
    | 'responseBody'
    | 'complete'
    | 'finish';
  middleware: number;
  request: number;
  /** Event ID to reply to, or 0 when no reply is expected. */
  eventId: number;
  view?: NativeView;
  chunk?: Uint8Array;
  end?: boolean;
  status?: number;
  headers?: NativeHeaders;
  completed?: RawCompleted;
}

/** @internal */
export interface RawCompleted {
  /** 0 when no status was written. */
  status: number;
  rejectedBy?: string | null;
  error?: string | null;
  receivedUnixMs: number;
  durationMs: number;
  upstreamDurationMs?: number | null;
  requestBodySize: number;
  responseBodySize: number;
}

/** Maps JS hook names to the gateway core's Interest JSON hook names. */
const CORE_HOOKS: Record<HookName, string> = {
  onRequest: 'request',
  onRequestBody: 'requestBody',
  onResponse: 'response',
  onResponseBody: 'responseBody',
  onComplete: 'complete',
};

/**
 * Fields exposed to middleware on demand. Cookies are parsed lazily from
 * `Cookie` headers so requests whose middleware never reads cookies skip
 * cookie parsing.
 */
const READS = {
  headers: ['*'],
  query: ['*'],
  cookies: [],
  responseHeaders: ['*'],
};

const DEFAULT_TIMEOUT_MS = 5000;
const POLICIES: ReadonlySet<string> = new Set<ErrorPolicy>([
  'failClosed',
  'failOpen',
]);
const NAME = /^[a-z][a-z0-9]*(?:-[a-z0-9]+)*$/;

/** Converts a class name to kebab-case (e.g. `RateLimit` -> `rate-limit`, `JWTAuth` -> `jwt-auth`). @internal */
export function kebab(className: string): string {
  return className
    .replace(/([a-z0-9])([A-Z])/g, '$1-$2')
    .replace(/([A-Z])([A-Z][a-z])/g, '$1-$2')
    .replace(/_/g, '-')
    .toLowerCase();
}

/** Validated middleware entry used by the dispatcher. @internal */
export interface Registered {
  mw: Middleware;
  name: string;
  hooks: ReadonlySet<HookName>;
  timeoutMs: number;
  onError: ErrorPolicy;
}

/** Collects own and inherited property names of `mw`, excluding `Object.prototype`. */
function properties(mw: object): Set<string> {
  const names = new Set<string>();
  for (
    let o: object | null = mw;
    o !== null && o !== Object.prototype;
    o = Object.getPrototypeOf(o)
  ) {
    for (const key of Object.getOwnPropertyNames(o)) names.add(key);
  }
  return names;
}

function closest(name: string): string {
  let best: string | undefined;
  let bestDistance = 4;
  for (const hook of HOOKS) {
    const d = distance(name.toLowerCase(), hook.toLowerCase());
    if (d < bestDistance) [best, bestDistance] = [hook, d];
  }
  return best ? `; did you mean ${best}?` : '.';
}

/** Computes Levenshtein edit distance between `a` and `b`. */
function distance(a: string, b: string): number {
  let row = Array.from({length: b.length + 1}, (_, j) => j);
  for (let i = 1; i <= a.length; i++) {
    const next = [i];
    for (let j = 1; j <= b.length; j++) {
      next[j] = Math.min(
        row[j]! + 1,
        next[j - 1]! + 1,
        row[j - 1]! + (a[i - 1] === b[j - 1] ? 0 : 1),
      );
    }
    row = next;
  }
  return row[b.length]!;
}

/**
 * Validates middleware passed to `serve` before registering them with the
 * native gateway.
 * @internal
 */
export function check(middleware: readonly unknown[]): Registered[] {
  if (middleware.length === 0) {
    throw new GatewayError('gateway.serve requires at least one Middleware');
  }
  const seen = new Set<string>();
  return middleware.map((value, i) => {
    if (typeof value === 'function') {
      throw new GatewayError(
        `gateway.serve expects Middleware instances; argument ${i} is a class or function — ` +
          'instantiate it first (e.g. new Auth())',
      );
    }
    if (typeof value !== 'object' || value === null) {
      throw new GatewayError(
        `gateway.serve expects Middleware objects; argument ${i} is ${value === null ? 'null' : typeof value}`,
      );
    }
    const mw = value as Middleware;
    const className = mw.constructor?.name;
    const anonymous = !className || className === 'Object';
    const name = mw.name ?? (anonymous ? undefined : kebab(className));
    const where = anonymous ? `middleware ${i}` : className;
    if (name === undefined) {
      throw new GatewayError(
        `middleware ${i} has no name: plain-object middleware must specify a name (e.g. {name: "auth", ...})`,
      );
    }
    if (typeof name !== 'string' || !NAME.test(name)) {
      throw new GatewayError(
        `${where}'s name ${JSON.stringify(name)} is not kebab-case (e.g. "rate-limit")`,
      );
    }
    if (mw.match !== undefined && !(mw.match instanceof Matcher)) {
      throw new GatewayError(
        `${where}.match must be a Matcher from the gateway's match helpers, or undefined`,
      );
    }
    const timeoutMs = mw.timeoutMs ?? DEFAULT_TIMEOUT_MS;
    if (
      typeof timeoutMs !== 'number' ||
      !Number.isFinite(timeoutMs) ||
      timeoutMs <= 0
    ) {
      throw new GatewayError(
        `${where}.timeoutMs must be a positive number of milliseconds, got ${String(timeoutMs)}`,
      );
    }
    const onError = mw.onError ?? 'failClosed';
    if (!POLICIES.has(onError)) {
      throw new GatewayError(
        `${where}.onError must be "failClosed" or "failOpen", got ${JSON.stringify(onError)}`,
      );
    }
    const hooks = new Set<HookName>();
    for (const prop of properties(mw)) {
      if (!/^on[A-Z]/.test(prop) || prop === 'onError') continue;
      if (!(HOOKS as readonly string[]).includes(prop)) {
        throw new GatewayError(
          `${where}.${prop} is not a Middleware hook${closest(prop)} Valid hooks are ` +
            `${HOOKS.join(', ')}; no other property may start with "on" followed by a capital letter ` +
            'except onError.',
        );
      }
      const hook = (mw as unknown as Record<string, unknown>)[prop];
      if (hook === undefined) continue;
      if (typeof hook !== 'function') {
        throw new GatewayError(`${where}.${prop} must be a function`);
      }
      hooks.add(prop as HookName);
    }
    if (hooks.size === 0) {
      throw new GatewayError(
        `middleware ${JSON.stringify(name)} (${where}) has no hook: define at least one of ${HOOKS.join(', ')}`,
      );
    }
    if (seen.has(name)) {
      throw new GatewayError(
        `two middleware are named ${JSON.stringify(name)}: give each middleware a unique name`,
      );
    }
    seen.add(name);
    return {mw, name, hooks, timeoutMs, onError};
  });
}

/** Serializes a validated middleware registration to JSON for the gateway core. @internal */
export function spec(reg: Registered): string {
  const interest: Record<string, unknown> = {
    hooks: HOOKS.filter(h => reg.hooks.has(h)).map(h => CORE_HOOKS[h]),
    reads: READS,
  };
  if (reg.mw.match !== undefined) interest.match = reg.mw.match;
  return JSON.stringify({
    name: reg.name,
    interest,
    timeoutMs: Math.max(1, Math.round(reg.timeoutMs)),
    onError: reg.onError,
  });
}

/** Queued events and state for one middleware on one request. */
interface LaneState extends Lane {
  events: RawEvent[];
  running: boolean;
  request: Request | undefined;
}

/** Result of executing a timed hook. */
type Outcome<T> =
  | {kind: 'returned'; value: T}
  | {kind: 'threw'; error: unknown}
  | {kind: 'timedOut'};

/** Never aborts. */
const NEVER = new AbortController().signal;

/** Dispatches native gateway hook events to registered middleware. @internal */
export class Dispatcher {
  private readonly lanes = new Map<string, LaneState>();
  private readonly running = new Set<Promise<void>>();
  private markClosed!: () => void;
  /** Resolves once the host indicates no further events will arrive. */
  readonly closed = new Promise<void>(resolve => (this.markClosed = resolve));

  constructor(
    private readonly native: GatewayNative,
    private readonly mws: ReadonlyMap<number, Registered>,
  ) {}

  /** Enqueues a batch of events, or `null` when the host closes the stream. */
  deliver(events: RawEvent[] | null): void {
    if (events === null) {
      this.markClosed();
      return;
    }
    for (const event of events) {
      const key = `${event.middleware}:${event.request}`;
      let lane = this.lanes.get(key);
      if (lane === undefined) {
        lane = {
          events: [],
          running: false,
          request: undefined,
          state: undefined,
        };
        this.lanes.set(key, lane);
      }
      lane.events.push(event);
      if (!lane.running) {
        lane.running = true;
        const run = this.run(key, lane);
        this.running.add(run);
        void run.finally(() => this.running.delete(run));
      }
    }
  }

  /** Waits until all active lanes finish processing their queued events. */
  async drained(): Promise<void> {
    while (this.running.size > 0) {
      await Promise.allSettled([...this.running]);
    }
  }

  private async run(key: string, lane: LaneState): Promise<void> {
    try {
      while (lane.events.length > 0) {
        const event = lane.events.shift()!;
        if (event.kind === 'finish') this.lanes.delete(key);
        try {
          await this.handle(lane, event);
        } catch (err) {
          log.error(err, 'failed to handle gateway middleware event');
        }
      }
    } finally {
      lane.running = false;
    }
  }

  private async handle(lane: LaneState, event: RawEvent): Promise<void> {
    const reg = this.mws.get(event.middleware);
    if (reg === undefined) {
      if (event.eventId) {
        this.answer(() =>
          this.native.gatewayFail(
            event.eventId,
            event.kind === 'request' ? 'request' : 'response',
            `no middleware is registered with id ${event.middleware}`,
            'error',
          ),
        );
      }
      return;
    }
    switch (event.kind) {
      case 'request': {
        const req = new Request(reg.name, event.request, event.view, lane);
        lane.request = req;
        if (event.eventId) await this.onRequest(reg, req, event.eventId);
        return;
      }
      case 'requestBody':
      case 'responseBody': {
        const hook =
          event.kind === 'requestBody' ? 'onRequestBody' : 'onResponseBody';
        if (!reg.hooks.has(hook)) return;
        const req = this.request(reg, lane, event.request);
        const chunk = event.chunk ?? new Uint8Array();
        const end = event.end ?? false;
        await this.guard(reg, hook, req, () => reg.mw[hook]!(req, chunk, end));
        return;
      }
      case 'response':
        await this.onResponse(
          reg,
          this.request(reg, lane, event.request),
          event,
        );
        return;
      case 'complete': {
        if (!reg.hooks.has('onComplete')) return;
        const req = new Request(reg.name, event.request, event.view, lane);
        const done = completed(req, event.completed);
        await this.guard(reg, 'onComplete', req, () =>
          reg.mw.onComplete!(done),
        );
        return;
      }
      case 'finish':
        lane.request = undefined;
        lane.state = undefined;
        return;
    }
  }

  /** Returns the lane's `Request`, creating a minimal stub if no `request` event arrived. */
  private request(reg: Registered, lane: LaneState, id: number): Request {
    return (lane.request ??= new Request(reg.name, id, undefined, lane));
  }

  /**
   * Returns the remaining timeout budget in milliseconds, or `undefined` if
   * the gateway is no longer waiting for this event.
   */
  private remaining(reg: Registered, eventId: number): number | undefined {
    const waited = this.native.gatewayWaited(eventId);
    return waited === null || waited === undefined
      ? undefined
      : reg.timeoutMs - waited;
  }

  private timedOut(reg: Registered, hook: string, eventId: number): void {
    this.answer(() =>
      this.native.gatewayFail(
        eventId,
        hook,
        `took longer than its timeout, ${reg.timeoutMs}ms`,
        'timeout',
      ),
    );
  }

  private async onRequest(
    reg: Registered,
    req: Request,
    eventId: number,
  ): Promise<void> {
    if (!reg.hooks.has('onRequest')) {
      this.answer(() => this.native.gatewayContinue(eventId, [], [], [], 0));
      return;
    }
    const remaining = this.remaining(reg, eventId);
    // Given up on: nothing would take its answer, so it is not run.
    if (remaining === undefined) return;
    if (remaining <= 0) return this.timedOut(reg, 'request', eventId);

    const before = {
      state: req.lane.state,
      overrides: copy(req.overrides),
      fields: {...req.fields},
    };
    const abort = new AbortController();
    const hookRun: HookRun = {expired: false};
    req.deciding = true;
    req.hookSignal = abort.signal;
    let taken = false;
    let outcome: Outcome<unknown>;
    try {
      outcome = await within(
        hookRuns.run(hookRun, () =>
          this.traced(req, () => reg.mw.onRequest!(req)),
        ),
        remaining,
        error => logFailure(reg, 'onRequest', error, true),
      );
    } finally {
      req.deciding = false;
      req.hookSignal = NEVER;
    }
    if (outcome.kind === 'timedOut') {
      hookRun.expired = true;
      abort.abort(new Error(`middleware ${reg.name}'s onRequest timed out`));
      this.timedOut(reg, 'request', eventId);
    } else if (
      outcome.kind === 'threw' &&
      !(outcome.error instanceof Rejection)
    ) {
      const error = outcome.error;
      logFailure(reg, 'onRequest', error);
      this.answer(() =>
        this.native.gatewayFail(eventId, 'request', describe(error), 'error'),
      );
    } else {
      const value = outcome.kind === 'threw' ? outcome.error : outcome.value;
      if (value instanceof Rejection) {
        taken = this.respond(eventId, value);
      } else if (value === undefined || value === null) {
        taken = this.answer(() =>
          this.native.gatewayContinue(
            eventId,
            req.edits,
            req.fieldEdits,
            req.attributes,
            req.skipped,
          ),
        );
      } else {
        const message = `onRequest returned ${describeValue(value)}: it returns nothing, or a Rejection`;
        logFailure(reg, 'onRequest', new TypeError(message));
        this.answer(() =>
          this.native.gatewayFail(eventId, 'request', message, 'error'),
        );
      }
    }
    if (!taken) {
      // Failed, timed out, or answered too late: the gateway went on without
      // what the hook did, and so do its later hooks.
      req.lane.state = before.state;
      req.overrides = before.overrides;
      req.edits = [];
      // In place: contexts made from the hook's hold this record.
      for (const name of Object.keys(req.fields)) delete req.fields[name];
      Object.assign(req.fields, before.fields);
      req.fieldEdits = [];
      req.attributes = [];
      req.skipped = 0;
    }
  }

  private async onResponse(
    reg: Registered,
    req: Request,
    event: RawEvent,
  ): Promise<void> {
    const eventId = event.eventId;
    if (!reg.hooks.has('onResponse')) {
      this.answer(() => this.native.gatewayResponseEdits(eventId, []));
      return;
    }
    const remaining = this.remaining(reg, eventId);
    if (remaining === undefined) return;
    if (remaining <= 0) return this.timedOut(reg, 'response', eventId);

    const state = req.lane.state;
    const resp = new Response(reg.name, event.status ?? 0, event.headers);
    const abort = new AbortController();
    const hookRun: HookRun = {expired: false};
    resp.editing = true;
    req.hookSignal = abort.signal;
    let outcome: Outcome<unknown>;
    try {
      outcome = await within(
        hookRuns.run(hookRun, () =>
          this.traced(req, () => reg.mw.onResponse!(req, resp)),
        ),
        remaining,
        error => logFailure(reg, 'onResponse', error, true),
      );
    } finally {
      resp.editing = false;
      req.hookSignal = NEVER;
    }
    let taken = false;
    if (outcome.kind === 'timedOut') {
      hookRun.expired = true;
      abort.abort(new Error(`middleware ${reg.name}'s onResponse timed out`));
      this.timedOut(reg, 'response', eventId);
    } else if (outcome.kind === 'threw') {
      const error = outcome.error;
      logFailure(reg, 'onResponse', error);
      this.answer(() =>
        this.native.gatewayFail(eventId, 'response', describe(error), 'error'),
      );
    } else {
      taken = this.answer(() =>
        this.native.gatewayResponseEdits(eventId, resp.edits),
      );
    }
    // The object it was; what the hook changed inside it stays.
    if (!taken) req.lane.state = state;
  }

  private respond(eventId: number, rej: Rejection): boolean {
    return this.answer(() =>
      this.native.gatewayRespond(
        eventId,
        rej.status,
        rej.code ?? null,
        rej.errorMessage,
        rej.headers.map(([name, value]) => ({name, value})),
        rej.code === undefined && rej.body !== undefined
          ? Buffer.from(rej.body)
          : null,
      ),
    );
  }

  /** Replies to a hook, returning `false` if the gateway is no longer waiting. */
  private answer(answer: () => boolean): boolean {
    try {
      return Boolean(answer());
    } catch (err) {
      log.error(err, 'failed to send gateway middleware hook response');
      return false;
    }
  }

  /** Runs a fire-and-forget hook and logs any error it throws. */
  private async guard(
    reg: Registered,
    hook: HookName,
    req: Request,
    call: () => unknown,
  ): Promise<void> {
    try {
      await this.traced(req, call);
    } catch (err) {
      logFailure(reg, hook, err);
    }
  }

  /**
   * Runs `hook` with the request's active trace context and live Request
   * Context fields so spans and downstream service calls inherit both.
   */
  private traced(req: Request, hook: () => unknown): Promise<unknown> {
    let ctx = reqfields.withLiveFields(req.fields, activeContext());
    const sc = req.spanContext;
    if (sc !== undefined && isSpanContextValid(sc)) {
      ctx = trace.setSpanContext(ctx, sc);
    }
    return withContext(ctx, async () => hook());
  }
}

/** Races `hook` against a `ms` timeout, reporting any late rejection to `late`. */
function within<T>(
  hook: Promise<T>,
  ms: number,
  late: (error: unknown) => void,
): Promise<Outcome<T>> {
  return new Promise(resolve => {
    let done = false;
    const timer = setTimeout(() => {
      done = true;
      resolve({kind: 'timedOut'});
    }, ms);
    hook.then(
      value => {
        if (done) return;
        done = true;
        clearTimeout(timer);
        resolve({kind: 'returned', value});
      },
      error => {
        if (done) {
          if (!(error instanceof Rejection)) late(error);
          return;
        }
        done = true;
        clearTimeout(timer);
        resolve({kind: 'threw', error});
      },
    );
  });
}

function copy(
  overrides: Map<string, string[]> | undefined,
): Map<string, string[]> | undefined {
  return overrides === undefined
    ? undefined
    : new Map([...overrides].map(([name, values]) => [name, [...values]]));
}

function completed(req: Request, done: RawCompleted | undefined): Completed {
  return {
    request: req,
    status: done?.status || undefined,
    rejectedBy: done?.rejectedBy ?? undefined,
    error: done?.error ?? undefined,
    received: new Date(done?.receivedUnixMs ?? 0),
    durationMs: done?.durationMs ?? 0,
    upstreamDurationMs: done?.upstreamDurationMs ?? undefined,
    requestBodySize: done?.requestBodySize ?? 0,
    responseBodySize: done?.responseBodySize ?? 0,
  };
}

/** Formats an error's name and message for gateway logs and failure reports. */
function describe(error: unknown): string {
  if (error instanceof Error) {
    return error.message ? `${error.name}: ${error.message}` : error.name;
  }
  return `threw ${describeValue(error)}`;
}

function describeValue(value: unknown): string {
  if (value === null) return 'null';
  if (typeof value === 'object')
    return `a ${value.constructor?.name ?? 'object'}`;
  return `${typeof value} ${JSON.stringify(value)}`;
}

function logFailure(
  reg: Registered,
  hook: string,
  error: unknown,
  late = false,
): void {
  log.error(
    error,
    late
      ? `middleware ${reg.name}'s ${hook} failed after its timeout`
      : `middleware ${reg.name}'s ${hook} failed`,
    {middleware: reg.name, hook},
  );
}
