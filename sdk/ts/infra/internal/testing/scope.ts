/**
 * Which test a call belongs to, in test mode: each test has a scope of its
 * own, the core's (`encore_sdk_core::test_scope`), with its own instances of
 * the app's databases, buckets and Redis databases, what it published, and
 * the values it gave secrets and configs.
 *
 * A call belongs to the scope `scoped()` runs it in (AsyncLocalStorage, which
 * follows `await`, timers and handlers), else to the one test the runner's
 * hooks began ({@link setupHooks}). Outside test mode there are no scopes,
 * and every lookup is `null` at once.
 *
 * In a system test's process the tests run against the app's test session
 * ({@link systemTest}): each scope is then a test the session knows, with an
 * id its calls and messages carry ({@link Scope.carried}).
 *
 * @internal
 */
import {AsyncLocalStorage} from 'node:async_hooks';
import * as runtime from '../runtime/mod';
import {setCarriedLookup} from './carry';
import {causedBy, Telemetry} from './telemetry';

/** The core's scopes: `null` outside test mode. */
const scopes: runtime.TestScopes | null =
  (runtime as {TEST_SCOPES?: runtime.TestScopes | null}).TEST_SCOPES ?? null;

/** Whether the process runs as a test, under `encore test` or a test runner. */
export const testMode = scopes !== null;

/**
 * The test session the process's tests run against, when they are system
 * tests, those of a suite: `null` for a service's tests, and outside test
 * mode.
 */
export const systemTest: runtime.SystemTest | null = scopes?.system() ?? null;

/** How a test ended, as its runner says. */
export type Outcome = 'passed' | 'failed' | 'skipped';

/** One test: the core's scope, and the handles made of it. */
export class Scope {
  readonly native: runtime.TestScope;
  readonly name: string | undefined;
  private readonly databases = new Map<string, runtime.SQLDatabase>();
  private readonly buckets = new Map<string, runtime.Bucket>();
  private readonly redis = new Map<string, runtime.RedisDatabase>();
  private readonly clickhouse = new Map<string, runtime.ClickHouseDatabase>();
  /** The ids of the messages published as bytes rather than JSON. */
  readonly raw = new Set<string>();
  /** The values the test gave configs, built as the config's type. */
  readonly configs = new Map<string, unknown>();
  /** Done with, but left to the hooks that run after the test's own. */
  finished = false;
  /** How the test ended, once something has said. */
  private outcome?: Outcome;
  private carry?: runtime.TestCarried | null;

  constructor(native: runtime.TestScope, name?: string) {
    this.native = native;
    this.name = name;
  }

  /** What the test's calls and messages carry of it, when it is a system
   * test: `null` for a service's test. */
  get carried(): runtime.TestCarried | null {
    if (this.carry === undefined) this.carry = this.native.carried();
    return this.carry;
  }

  /**
   * Says how a system test ended, for its session to record, and prints
   * what a failed one caused in the app to standard error, under the
   * failure its runner prints. Once per test: the first to say so is the
   * one that saw it end. Nothing for a service's test.
   */
  async ended(outcome: Outcome): Promise<void> {
    if (systemTest === null || this.outcome !== undefined) return;
    this.outcome = outcome;
    this.native.setOutcome(outcome);
    if (outcome !== 'failed') return;
    let caused: string;
    try {
      // As it is now: a failed test may have left the app at work.
      caused = causedBy(
        Telemetry.parse(await this.native.telemetry(false, null)),
      );
    } catch {
      // The test's own failure is what there is to say.
      return;
    }
    if (caused !== '') console.error(caused);
  }

  /** The test's instance of the database `name`, for `access`. */
  sqlDatabase(name: string, access?: runtime.SQLAccess): runtime.SQLDatabase {
    let db = this.databases.get(name);
    if (db === undefined) {
      db = this.native.sqlDatabase(name);
      this.databases.set(name, db);
    }
    if (access === undefined) return db;
    const key = `${name}\0${access}`;
    let handle = this.databases.get(key);
    if (handle === undefined) {
      handle = db.withAccess(access);
      this.databases.set(key, handle);
    }
    return handle;
  }

  /** The test's instance of the bucket `name`. */
  bucket(name: string): runtime.Bucket {
    let bucket = this.buckets.get(name);
    if (bucket === undefined) {
      bucket = this.native.bucket(name);
      this.buckets.set(name, bucket);
    }
    return bucket;
  }

  /** The test's instance of the Redis database `name`. */
  redisDatabase(name: string): runtime.RedisDatabase {
    let db = this.redis.get(name);
    if (db === undefined) {
      db = this.native.redisDatabase(name);
      this.redis.set(name, db);
    }
    return db;
  }

  /** The test's instance of the ClickHouse database `name`. */
  clickhouseDatabase(name: string): runtime.ClickHouseDatabase {
    let db = this.clickhouse.get(name);
    if (db === undefined) {
      db = this.native.clickhouseDatabase(name);
      this.clickhouse.set(name, db);
    }
    return db;
  }

  /** Ends the test, releasing its resources. */
  end(): void {
    this.databases.clear();
    this.clickhouse.clear();
    this.buckets.clear();
    this.redis.clear();
    this.native.end();
  }
}

const storage = new AsyncLocalStorage<Scope>();

/** The scopes the hooks began and have not ended. */
const hooked = new Set<Scope>();

/** Whether a runner's hooks begin a scope for each test: then a resource
 * used outside any test is a mistake. */
let hooksActive = false;

/** Begins a test's scope. `null` outside test mode. */
export function begin(name?: string): Scope | null {
  if (scopes === null) return null;
  return new Scope(scopes.begin(name ?? null), name);
}

/** Runs `fn` as part of `scope`'s test. */
export function runIn<R>(scope: Scope, fn: () => R): R {
  return storage.run(scope, fn);
}

/**
 * The scope of the test the call belongs to, without the error for a call
 * outside any test: `null` then, as outside test mode. Throws when several
 * tests the hooks began run at once, as it cannot tell which.
 */
export function lookupScope(): Scope | null {
  if (scopes === null) return null;
  const scope = storage.getStore();
  if (scope !== undefined) return scope;
  if (hooked.size === 1) return hooked.values().next().value!;
  if (hooked.size > 1) {
    throw new Error(
      'several tests are running at once, so Encore cannot tell which one this call belongs to: ' +
        'wrap each concurrent test in `scoped()` from @encore.dev/sdk/testing',
    );
  }
  return null;
}

/**
 * The scope of the test a use of a resource belongs to, or `null` to use the
 * process's own instances: outside test mode, or in a test runner whose
 * hooks begin no scopes. Throws for a use outside any test while the hooks
 * do, as the tests would never see what it does.
 */
export function currentScope(): Scope | null {
  const scope = lookupScope();
  if (scope === null && hooksActive) {
    throw new Error(
      'a resource was used outside any test (in a beforeAll, an afterAll, or at module level), ' +
        'where no test will see what it does: each test has databases, buckets and topics of its own. ' +
        'Set up the data each test needs in beforeEach, or in a fixture (`fixture()` and ' +
        '`useFixture()` from @encore.dev/sdk/testing)',
    );
  }
  return scope;
}

/** The scope of the current test, or an error saying there is none. */
export function requireScope(): Scope {
  if (scopes === null) {
    throw new Error(
      'not running as a test: run it with your test runner, or `encore test`',
    );
  }
  const scope = lookupScope();
  if (scope === null) {
    throw new Error(
      'there is no current test: add the runner adapter for your test runner ' +
        '(such as @encore.dev/sdk/testing/vitest), or wrap the test in `scoped()`',
    );
  }
  return scope;
}

/** The core's scopes, or an error outside test mode. */
export function requireScopes(): runtime.TestScopes {
  if (scopes === null) {
    throw new Error(
      'not running as a test: run it with your test runner, or `encore test`',
    );
  }
  return scopes;
}

/** Ends the scopes whose tests are done. */
function endFinished(): void {
  for (const scope of hooked) {
    if (scope.finished) {
      hooked.delete(scope);
      scope.end();
    }
  }
}

/** What a runner calls a hook with: its test context, if it has one. */
type HookArgs = unknown[];

/** The scope the hooks began for the test of a runner's test context. */
const byContext = new WeakMap<object, Scope>();

/** The scopes that end with their runner's `onTestFinished`. */
const endsItself = new WeakSet<Scope>();

/** Whether a hook's argument is its runner's test context: an object, or
 * vitest's, a function with properties. */
export function isContext(ctx: unknown): ctx is object {
  return (typeof ctx === 'object' && ctx !== null) || typeof ctx === 'function';
}

/**
 * The scope a `beforeEach` hook added after {@link setupHooks}' belongs to:
 * that of the test with the context `ctx`, or without one, as in jest and
 * bun, the one begun last.
 */
export function hookScope(ctx: unknown): Scope | null {
  if (isContext(ctx)) return byContext.get(ctx) ?? null;
  return [...hooked].reverse().find(scope => !scope.finished) ?? null;
}

/** The name of the test a hook runs for, for diagnostics: vitest's and
 * node:test's contexts have it, and jest's and bun's `expect`. */
export function testName(ctx: unknown): string | undefined {
  const c = ctx as {task?: {name?: unknown}; name?: unknown} | undefined;
  const name = c?.task?.name ?? c?.name;
  if (typeof name === 'string') return name;
  const expect = (globalThis as {expect?: {getState?: () => unknown}}).expect;
  const state = expect?.getState?.() as {currentTestName?: unknown} | undefined;
  return typeof state?.currentTestName === 'string'
    ? state.currentTestName
    : undefined;
}

if (systemTest !== null) {
  // A call or a publish carries the test it is made for, found as a
  // resource finds its test. Where several tests run at once and none is
  // current, it cannot be told which, and the lookup throws as a resource's
  // does: a call made without the test would be done on data no test sees.
  setCarriedLookup(() => lookupScope()?.carried ?? null);
}

/**
 * How the test of a runner's test context ended, where the context says:
 * vitest's has the test's result once it is done, and node:test's whether it
 * passed. `undefined` where it does not, as in jest and bun, whose hooks are
 * not told.
 */
export function outcomeOf(ctx: unknown): Outcome | undefined {
  if (!isContext(ctx)) return undefined;
  const c = ctx as {task?: {result?: {state?: unknown}}; passed?: unknown};
  switch (c.task?.result?.state) {
    case 'pass':
      return 'passed';
    case 'fail':
      return 'failed';
    case 'skip':
    case 'todo':
      return 'skipped';
  }
  if (typeof c.passed === 'boolean') return c.passed ? 'passed' : 'failed';
  return undefined;
}

/** A runner's hooks, as `setup` takes them. */
export interface Hooks {
  beforeEach(fn: (...args: unknown[]) => unknown): void;
  afterEach(fn: (...args: unknown[]) => unknown): void;
  afterAll?(fn: (...args: unknown[]) => unknown): void;
}

/**
 * Registers per-test scopes with a runner's hooks: a scope begins before each
 * test and ends after it. `prepare` runs in each test's scope after it
 * begins, as the test's first hook.
 *
 * A runner that gives the test's context an `onTestFinished` (vitest) ends
 * the scope after every other hook. Others run the hooks a test file
 * registers after these, so the scope is only marked done after the test,
 * for the hooks after it to use, and ends when the next test begins or the
 * file's tests are done.
 *
 * A system test is also told how it ended, where the runner's context says
 * ({@link outcomeOf}), and a failed one prints what it caused in the app.
 */
export function setupHooks(
  hooks: Hooks,
  prepare?: (scope: Scope) => Promise<void> | void,
): void {
  if (scopes === null) return;
  hooksActive = true;
  // The functions take no parameters by name: jest and bun pass a hook that
  // does a `done` callback to call.
  hooks.beforeEach((...args: HookArgs) => {
    endFinished();
    const ctx = args[0];
    const scope = begin(testName(ctx))!;
    hooked.add(scope);
    if (isContext(ctx)) {
      byContext.set(ctx, scope);
      const onFinished = (ctx as {onTestFinished?: unknown}).onTestFinished;
      if (typeof onFinished === 'function') {
        endsItself.add(scope);
        onFinished.call(ctx, async () => {
          try {
            const outcome = outcomeOf(ctx);
            if (outcome !== undefined) await scope.ended(outcome);
          } finally {
            hooked.delete(scope);
            scope.end();
          }
        });
      }
    }
    if (prepare !== undefined) return runIn(scope, () => prepare(scope));
    return undefined;
  });
  hooks.afterEach((...args: HookArgs) => {
    const ctx = args[0];
    // Without the test's context, as in jest and bun, the test that began
    // first: concurrent tests there use `scoped()`, not these scopes.
    const scope = isContext(ctx)
      ? byContext.get(ctx)
      : [...hooked].find(scope => !scope.finished);
    if (scope === undefined || !hooked.has(scope)) return undefined;
    scope.finished = true;
    // A scope that ends itself says how its test ended then, once the
    // hooks after this one have run. Any other says so now, while the
    // failure is what the runner prints next.
    if (endsItself.has(scope)) return undefined;
    const outcome = outcomeOf(ctx);
    return outcome === undefined ? undefined : scope.ended(outcome);
  });
  hooks.afterAll?.(() => endFinished());
}
