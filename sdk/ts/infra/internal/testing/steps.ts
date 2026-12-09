/**
 * Says which statement of a test is running while it has its browser do
 * something, for the adapters of `@encore.dev/sdk/testing`.
 *
 * A test's browser is reached through Encore, which reads what the test's
 * tool has it do — a click, a key, a navigation — off the protocol. That
 * says what was done, not which line of the test did it. So each call the
 * test makes on its tool's objects is reported as a **step**, with the call
 * as written and where it is, on the connection the tool's own commands go
 * over: what the browser is told between a step's beginning and its end is
 * that statement's doing.
 *
 * The tool's objects are wrapped ({@link wrap}), not changed: a call on a
 * wrapper reports the step and makes the call on the object itself.
 *
 * @internal
 */

/** Sends a command of Encore's own over a tool's connection to the browser. */
export type Send = (
  method: string,
  params: Record<string, unknown>,
) => Promise<unknown>;

/** Reports steps over a connection. */
export class Steps {
  private readonly send: Send;
  /** Set once the connection has failed: nothing more is reported. */
  private gone = false;

  constructor(send: Send) {
    this.send = send;
  }

  /** Runs `fn` as the step `name`, made at `at`. */
  async run<R>(
    name: string,
    at: Location | null,
    fn: () => R,
  ): Promise<Awaited<R>> {
    const step = this.begin(name, at);
    try {
      const result = await fn();
      await this.end(step);
      return result;
    } catch (err) {
      await this.end(step, said(err));
      throw err;
    }
  }

  /**
   * Says the step `name` begins, now: the word is on its way before this
   * returns, ahead of whatever the caller has the browser do next. Resolves
   * to the step's id, or `null` where nothing took it.
   */
  begin(name: string, at: Location | null): Promise<string | null> {
    if (this.gone) return Promise.resolve(null);
    let sent: Promise<unknown>;
    try {
      sent = this.send('Encore.stepBegin', {name, ...(at ?? {})});
    } catch {
      this.gone = true;
      return Promise.resolve(null);
    }
    return sent.then(
      answer => {
        const id = (answer as {id?: unknown} | undefined)?.id;
        return typeof id === 'string' ? id : null;
      },
      () => {
        // Not Encore's browser, or it has closed: the test goes on as it is.
        this.gone = true;
        return null;
      },
    );
  }

  /** Says the step `step` ended, with `error` if it failed. */
  async end(step: Promise<string | null>, error?: string): Promise<void> {
    await this.finish(step, error === undefined ? {} : {error});
  }

  /** Takes back the step `step`: what began was no statement of its own. */
  async discard(step: Promise<string | null>): Promise<void> {
    await this.finish(step, {discard: true});
  }

  private async finish(
    step: Promise<string | null>,
    params: Record<string, unknown>,
  ): Promise<void> {
    const id = await step;
    if (id === null || this.gone) return;
    try {
      await this.send('Encore.stepEnd', {id, ...params});
    } catch {
      this.gone = true;
    }
  }
}

/** What an error says. */
function said(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

/** Where in the test a call was made. */
export interface Location {
  file: string;
  line: number;
}

/** The frames that are not the test's: this SDK's, the tools', Node's. */
const NOT_THE_TEST =
  /[\\/]node_modules[\\/]|[\\/]internal[\\/]testing[\\/]steps\.[cm]?[jt]s|[\\/]testing[\\/](puppeteer|playwright|system)\.[cm]?[jt]s|^node:|\(node:/;

/** Where the test called from: the first frame of the stack that is its own. */
export function caller(): Location | null {
  const holder: {stack?: string} = {};
  const limit = Error.stackTraceLimit;
  Error.stackTraceLimit = 30;
  Error.captureStackTrace(holder, caller);
  Error.stackTraceLimit = limit;
  for (const frame of (holder.stack ?? '').split('\n').slice(1)) {
    if (NOT_THE_TEST.test(frame)) continue;
    const found =
      /\(?((?:file:\/\/)?(?:[A-Za-z]:)?[^():]+):(\d+):\d+\)?\s*$/.exec(frame);
    if (found === null) continue;
    let file = found[1]!.trim();
    if (file.startsWith('file://')) {
      try {
        file = decodeURIComponent(new URL(file).pathname);
      } catch {
        // As it is written.
      }
    }
    return {file, line: Number(found[2])};
  }
  return null;
}

/** An argument of a call, as it would be written, in short. */
function written(arg: unknown): string {
  switch (typeof arg) {
    case 'string':
      return JSON.stringify(arg.length > 60 ? arg.slice(0, 59) + '…' : arg);
    case 'function':
      return 'fn';
    case 'undefined':
      return 'undefined';
    case 'object': {
      if (arg === null) return 'null';
      if (arg instanceof RegExp) return String(arg);
      const proto = Object.getPrototypeOf(arg) as object | null;
      if (proto !== Object.prototype && proto !== null && !Array.isArray(arg)) {
        return proto.constructor?.name ?? 'object';
      }
      try {
        const json = JSON.stringify(arg, (_key, value: unknown) =>
          value instanceof RegExp ? String(value) : value,
        );
        return json.length > 60 ? json.slice(0, 59) + '…' : json;
      } catch {
        return Array.isArray(arg) ? '[…]' : '{…}';
      }
    }
    default:
      return String(arg);
  }
}

/** What a tool's objects are called in a step's name, by their class. */
const NAMES: Array<[RegExp, string]> = [
  [/Page$/, 'page'],
  [/Frame$/, 'frame'],
  [/Keyboard$/, 'keyboard'],
  [/Mouse$/, 'mouse'],
  [/Touchscreen$/, 'touchscreen'],
  [/Context$/, 'context'],
];

/** The objects whose calls are steps, by their class: what a test acts on. */
const WRAPPED =
  /(Page|Frame|FrameLocator|Locator|ElementHandle|JSHandle|Keyboard|Mouse|Touchscreen|BrowserContext|Browser)$/;

/** The calls that are no statement of a test's about its pages. */
const NOT_STEPS = new Set([
  'on',
  'once',
  'off',
  'addListener',
  'removeListener',
  'removeAllListeners',
  'emit',
  'then',
  'catch',
  'finally',
  'close',
  'disconnect',
  'dispose',
  'newPage',
  'newContext',
  'createBrowserContext',
  'createCDPSession',
  'newCDPSession',
  'newBrowserCDPSession',
  'pages',
  'contexts',
  'browserContexts',
  'target',
  'targets',
  'version',
  'userAgent',
  'toString',
  'toJSON',
  'constructor',
]);

function className(value: object): string {
  return (
    (Object.getPrototypeOf(value) as {constructor?: {name?: string}} | null)
      ?.constructor?.name ?? ''
  );
}

function wrappable(value: unknown): value is object {
  return (
    typeof value === 'object' &&
    value !== null &&
    WRAPPED.test(className(value))
  );
}

/** The wrappers made, by what each wraps, so that one object has one. */
const wrappers = new WeakMap<object, object>();
/** What each wrapper wraps. */
const wrapped = new WeakMap<object, object>();

/** The tool's own object for `value`, if `value` is a wrapper of one. */
export function unwrap<T>(value: T): T {
  if (typeof value === 'object' && value !== null) {
    return (wrapped.get(value) as T | undefined) ?? value;
  }
  return value;
}

/**
 * Wraps `target`, an object of a test's tool, so that each call made on it
 * is reported to `steps`: `label` is what it is called in a step's name
 * (`page`, or the call that gave it, as `page.locator("#pay")`).
 */
export function wrap<T extends object>(
  target: T,
  label: string,
  steps: Steps,
): T {
  const existing = wrappers.get(target);
  if (existing !== undefined) return existing as T;
  const proxy = new Proxy(target, {
    get(obj, prop) {
      // Read as the object itself: its getters and private fields are its own.
      const value: unknown = Reflect.get(obj, prop, obj);
      if (typeof prop === 'symbol') {
        return typeof value === 'function' ? value.bind(obj) : value;
      }
      if (typeof value !== 'function') {
        // What hangs off it: `page.keyboard`, `page.mouse`.
        return wrappable(value)
          ? wrap(value, `${label}.${prop}`, steps)
          : value;
      }
      if (prop.startsWith('_') || NOT_STEPS.has(prop)) {
        return (...args: unknown[]) =>
          below(value.apply(obj, args.map(unwrap)), steps);
      }
      return (...args: unknown[]) => {
        const real = args.map(unwrap);
        const name = `${label}.${prop}(${args.map(written).join(', ')})`;
        // Said before the call is made: what the call has the browser do
        // follows it on the connection, and is the step's.
        const step = steps.begin(name, caller());
        let result: unknown;
        try {
          result = value.apply(obj, real);
        } catch (err) {
          void steps.end(step, said(err));
          throw err;
        }
        if (isThenable(result)) {
          return Promise.resolve(result).then(
            async done => {
              await steps.end(step);
              return below(done, steps, name);
            },
            async (err: unknown) => {
              await steps.end(step, said(err));
              throw err;
            },
          );
        }
        // What a call gives at once is what to act on next, not an action.
        void steps.discard(step);
        return wrappable(result) ? wrap(result, name, steps) : result;
      };
    },
  });
  wrappers.set(target, proxy);
  wrapped.set(proxy, target);
  return proxy;
}

function isThenable(value: unknown): value is PromiseLike<unknown> {
  return (
    typeof value === 'object' &&
    value !== null &&
    typeof (value as {then?: unknown}).then === 'function' &&
    // A locator is no promise, though some can be awaited.
    !wrappable(value)
  );
}

/** What a call that is no step gave, wrapped where a test acts on it. */
function below(value: unknown, steps: Steps, label?: string): unknown {
  if (isThenable(value)) {
    return Promise.resolve(value).then(inner => below(inner, steps, label));
  }
  if (Array.isArray(value)) {
    return value.map((item: unknown) => below(item, steps, label));
  }
  if (wrappable(value)) return wrap(value, label ?? named(value), steps);
  return value;
}

/** What an object of a tool's is called when nothing says how it was got. */
function named(value: object): string {
  const name = className(value);
  for (const [pattern, label] of NAMES) {
    if (pattern.test(name)) return label;
  }
  return name.charAt(0).toLowerCase() + name.slice(1);
}
