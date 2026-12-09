import {describe, expect, test} from 'bun:test';
import {createContextKey, ROOT_CONTEXT} from '@opentelemetry/api';
import {EventEmitter} from 'node:events';
import {ContextManager} from './context_manager';

const KEY = createContextKey('k');

describe('ContextManager', () => {
  const mgr = new ContextManager();
  const get = () => mgr.active().getValue(KEY);

  test('root outside any scope', () => {
    expect(mgr.active()).toBe(ROOT_CONTEXT);
  });

  test("with returns the callback's value and restores the outer context", () => {
    const ctx = ROOT_CONTEXT.setValue(KEY, 1);
    expect(mgr.with(ctx, get)).toBe(1);
    expect(mgr.active()).toBe(ROOT_CONTEXT);
  });

  test('survives await', async () => {
    const got = await mgr.with(ROOT_CONTEXT.setValue(KEY, 'a'), async () => {
      await Promise.resolve();
      await new Promise(r => setImmediate(r));
      return get();
    });
    expect(got).toBe('a');
  });

  test('survives setTimeout', async () => {
    const got = await mgr.with(
      ROOT_CONTEXT.setValue(KEY, 't'),
      () => new Promise(resolve => setTimeout(() => resolve(get()), 1)),
    );
    expect(got).toBe('t');
  });

  test('Promise.all branches keep their own contexts', async () => {
    const branch = (v: string, ms: number) =>
      mgr.with(ROOT_CONTEXT.setValue(KEY, v), async () => {
        await new Promise(r => setTimeout(r, ms));
        return get();
      });
    expect(await Promise.all([branch('x', 5), branch('y', 1)])).toEqual([
      'x',
      'y',
    ]);
  });

  test('nested with', async () => {
    const seen = await mgr.with(
      ROOT_CONTEXT.setValue(KEY, 'outer'),
      async () => {
        const inner = await mgr.with(
          mgr.active().setValue(KEY, 'inner'),
          async () => {
            await new Promise(r => setTimeout(r, 1));
            return get();
          },
        );
        return [inner, get()];
      },
    );
    expect(seen).toEqual(['inner', 'outer']);
  });

  test('with passes thisArg and args', () => {
    const self = {n: 2};
    const got = mgr.with(
      ROOT_CONTEXT,
      function (this: typeof self, x: number) {
        return this.n * x;
      },
      self,
      3,
    );
    expect(got).toBe(6);
  });

  test('bind runs a function in the bound context', () => {
    const ctx = ROOT_CONTEXT.setValue(KEY, 'bound');
    const fn = mgr.bind(ctx, (x: number) => [x, get()]);
    expect(fn.length).toBe(1);
    expect(fn(1)).toEqual([1, 'bound']);
    expect(mgr.with(ROOT_CONTEXT.setValue(KEY, 'other'), () => fn(2))).toEqual([
      2,
      'bound',
    ]);
  });

  test('bind runs EventEmitter listeners in the bound context', () => {
    const ee = new EventEmitter();
    expect(mgr.bind(ROOT_CONTEXT.setValue(KEY, 'ee'), ee)).toBe(ee);
    const seen: unknown[] = [];
    mgr.with(ROOT_CONTEXT.setValue(KEY, 'other'), () => {
      ee.on('a', () => seen.push(['on', get()]));
      ee.once('a', () => seen.push(['once', get()]));
      ee.prependListener('a', () => seen.push(['prepend', get()]));
    });
    ee.emit('a');
    ee.emit('a');
    expect(seen).toEqual([
      ['prepend', 'ee'],
      ['on', 'ee'],
      ['once', 'ee'],
      ['prepend', 'ee'],
      ['on', 'ee'],
    ]);
  });

  test('removeListener and off remove bound listeners', () => {
    const ee = mgr.bind(ROOT_CONTEXT.setValue(KEY, 'ee'), new EventEmitter());
    const calls: string[] = [];
    const a = () => calls.push('a');
    const b = () => calls.push('b');
    const c = () => calls.push('c');
    ee.on('x', a);
    ee.once('x', b);
    ee.on('x', c);
    ee.removeListener('x', a);
    ee.off('x', b);
    ee.emit('x');
    expect(calls).toEqual(['c']);
    expect(ee.listenerCount('x')).toBe(1);
  });

  test('removeAllListeners on a bound emitter', () => {
    const ee = mgr.bind(ROOT_CONTEXT, new EventEmitter());
    const f = () => {};
    ee.on('x', f);
    ee.on('y', f);
    ee.removeAllListeners('x');
    expect(ee.listenerCount('x')).toBe(0);
    expect(ee.listenerCount('y')).toBe(1);
    ee.removeAllListeners();
    expect(ee.listenerCount('y')).toBe(0);
  });

  test('binding an emitter twice keeps the first context', () => {
    const ee = new EventEmitter();
    mgr.bind(ROOT_CONTEXT.setValue(KEY, 1), ee);
    mgr.bind(ROOT_CONTEXT.setValue(KEY, 2), ee);
    let seen: unknown;
    ee.on('x', () => (seen = get()));
    ee.emit('x');
    expect(seen).toBe(1);
  });

  test('bind returns non-functions unchanged', () => {
    const obj = {a: 1};
    expect(mgr.bind(ROOT_CONTEXT, obj)).toBe(obj);
  });
});
