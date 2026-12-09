import {AsyncLocalStorage} from 'node:async_hooks';
import {EventEmitter} from 'node:events';
import {
  ROOT_CONTEXT,
  type Context,
  type ContextManager as ApiContextManager,
} from '@opentelemetry/api';

type Listener = (...args: unknown[]) => unknown;
type Event = string | symbol;
/** Per event, each listener's bound wrapper. */
type PatchMap = Map<Event, WeakMap<Listener, Listener>>;

const ADD_LISTENER_METHODS = [
  'addListener',
  'on',
  'once',
  'prependListener',
  'prependOnceListener',
] as const;
const REMOVE_LISTENER_METHODS = ['removeListener', 'off'] as const;

/** OTel context on `AsyncLocalStorage`: follows `await`, timers, and
 * callbacks. */
export class ContextManager implements ApiContextManager {
  private als = new AsyncLocalStorage<Context>();
  /** Bound emitters' patched listeners. */
  private patched = new WeakMap<EventEmitter, PatchMap>();
  /** Set while a patched add method runs, so one that calls another (`once`
   * calls `on`) binds the listener once. */
  private adding = false;

  active(): Context {
    return this.als.getStore() ?? ROOT_CONTEXT;
  }

  with<A extends unknown[], F extends (...args: A) => ReturnType<F>>(
    ctx: Context,
    fn: F,
    thisArg?: ThisParameterType<F>,
    ...args: A
  ): ReturnType<F> {
    const cb = thisArg == null ? fn : fn.bind(thisArg);
    return this.als.run(ctx, cb as never, ...args) as ReturnType<F>;
  }

  /** Binds a function, or an `EventEmitter`'s listeners added from now
   * on, to `ctx`. An emitter keeps the context it was first bound to. */
  bind<T>(ctx: Context, target: T): T {
    if (target instanceof EventEmitter) {
      this.bindEmitter(ctx, target);
      return target;
    }
    if (typeof target !== 'function') return target;
    // Preserve the manager while the wrapper receives the caller's dynamic this.
    // eslint-disable-next-line @typescript-eslint/no-this-alias
    const manager = this;
    const fn = target as unknown as Listener;
    const bound = function (this: unknown, ...args: unknown[]) {
      return manager.with(ctx, () => fn.apply(this, args));
    };
    Object.defineProperty(bound, 'length', {value: fn.length});
    return bound as unknown as T;
  }

  private bindEmitter(ctx: Context, ee: EventEmitter) {
    if (this.patched.has(ee)) return;
    this.patched.set(ee, new Map());
    const e = ee as unknown as Record<string, unknown>;
    for (const name of ADD_LISTENER_METHODS) {
      if (typeof e[name] === 'function') {
        e[name] = this.patchAdd(ee, e[name] as Listener, ctx);
      }
    }
    for (const name of REMOVE_LISTENER_METHODS) {
      if (typeof e[name] === 'function') {
        e[name] = this.patchRemove(ee, e[name] as Listener);
      }
    }
    if (typeof ee.removeAllListeners === 'function') {
      e.removeAllListeners = this.patchRemoveAll(
        ee,
        ee.removeAllListeners as Listener,
      );
    }
  }

  private patchAdd(ee: EventEmitter, original: Listener, ctx: Context) {
    // Preserve the manager while the wrapper receives the caller's dynamic this.
    // eslint-disable-next-line @typescript-eslint/no-this-alias
    const manager = this;
    return function (this: unknown, event: Event, listener: Listener) {
      if (manager.adding) return original.call(this, event, listener);
      const map = manager.patched.get(ee)!;
      let listeners = map.get(event);
      if (listeners === undefined) {
        listeners = new WeakMap();
        map.set(event, listeners);
      }
      const bound = manager.bind(ctx, listener);
      listeners.set(listener, bound);
      manager.adding = true;
      try {
        return original.call(this, event, bound);
      } finally {
        manager.adding = false;
      }
    };
  }

  private patchRemove(ee: EventEmitter, original: Listener) {
    // Preserve the manager while the wrapper receives the caller's dynamic this.
    // eslint-disable-next-line @typescript-eslint/no-this-alias
    const manager = this;
    return function (this: unknown, event: Event, listener: Listener) {
      const bound = manager.patched.get(ee)?.get(event)?.get(listener);
      return original.call(this, event, bound ?? listener);
    };
  }

  private patchRemoveAll(ee: EventEmitter, original: Listener) {
    // Preserve the manager while the wrapper receives the caller's dynamic this.
    // eslint-disable-next-line @typescript-eslint/no-this-alias
    const manager = this;
    return function (this: unknown, ...args: unknown[]) {
      const map = manager.patched.get(ee);
      if (args.length === 0) map?.clear();
      else map?.delete(args[0] as Event);
      return original.apply(this, args);
    };
  }

  enable(): this {
    return this;
  }

  disable(): this {
    this.als.disable();
    return this;
  }
}
