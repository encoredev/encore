/**
 * Testing helpers for Encore apps. Every test receives isolated infrastructure
 * — databases, buckets, Redis databases, and Pub/Sub topics invisible to other
 * tests — with a single line of runner configuration:
 *
 * | Runner    | Config                                                              |
 * |-----------|---------------------------------------------------------------------|
 * | vitest    | `test.setupFiles: ["@encore.dev/sdk/testing/vitest"]`               |
 * | jest      | `setupFilesAfterEnv: ["@encore.dev/sdk/testing/jest"]`              |
 * | bun       | `bunfig.toml`: `[test] preload = ["@encore.dev/sdk/testing/bun"]`   |
 * | node:test | `import "@encore.dev/sdk/testing/node"` at the top of each test file |
 *
 * Run tests with `encore test` or directly via your test runner (`vitest`,
 * `bun test`, or your editor's test button): Encore detects the app and starts
 * its daemon automatically if needed. Set `ENCORE_TEST=0` to disable this, or
 * `ENCORE_TEST=1` to enable it for an unrecognized runner.
 *
 * Jest needs `NODE_OPTIONS=--experimental-vm-modules` to load the SDK, an ES
 * module. `encore test` sets it when the test script runs `jest`; set it
 * yourself to run Jest directly.
 *
 * In unit tests, background work does not run automatically: messages published
 * to Pub/Sub topics are captured so you can inspect them with {@link published}
 * and trigger subscription handlers explicitly with {@link deliver}.
 *
 * For end-to-end tests in a system test suite (a directory with an
 * `encore.systest.json`), tests run against the full app instead — see
 * {@link system}.
 *
 * @example
 *  import {deliver, published} from "@encore.dev/sdk/testing";
 *
 *  test("signup sends a welcome", async () => {
 *    await signup("ada");
 *    expect(published(signups)).toHaveLength(1);
 *    expect(await deliver(sendWelcome)).toBe(1);
 *  });
 *
 * @module
 */
import type {AnyOptionalSecret, AnySecret} from '../config/secrets';
import {setTestValue, type Config} from '../config/config';
import type {Message} from '../pubsub/subscription';
import {Subscription} from '../pubsub/subscription';
import type {OrderedTopic, Topic} from '../pubsub/topic';
import {fromMessageAttributes} from '../internal/reqfields';
import {
  begin,
  hookScope,
  isContext,
  requireScope,
  requireScopes,
  runIn,
  Scope,
  setupHooks,
  systemTest,
  testMode,
  testName,
  type Hooks,
} from '../internal/testing/scope';

export type {Hooks} from '../internal/testing/scope';
export * as system from './system';

/** Options for {@link setup} and {@link scoped}. */
export interface ScopeOptions {
  /**
   * Initial resource state for each test: a {@link Fixture}, or `null` to start
   * from freshly provisioned empty resources regardless of {@link useFixture}.
   */
  fixture?: Fixture | null;
}

/** Runner hooks registered via {@link setup}, used by {@link useFixture}. */
let registered: Hooks | undefined;

/**
 * Registers per-test infrastructure lifecycle hooks with a test runner so each
 * test starts with isolated resources that are released when it finishes. The
 * runner adapters (`@encore.dev/sdk/testing/vitest`, etc.) call this
 * automatically.
 *
 * Once registered, accessing infrastructure outside a test (for example in
 * `beforeAll` or at module top level) throws because no test would see those
 * writes. Seed shared test data in `beforeEach` or with a {@link fixture}.
 *
 * Outside test mode, this is a no-op so test files can still be imported.
 */
export function setup(hooks: Hooks, options?: ScopeOptions): void {
  registered = hooks;
  const fixture = options?.fixture;
  setupHooks(
    hooks,
    fixture === undefined ? undefined : scope => choose(scope, fixture),
  );
}

/**
 * Wraps a test function in its own isolated resource scope. Use this for
 * concurrent tests (which runner lifecycle hooks cannot distinguish) or runners
 * without hooks.
 *
 * ```ts
 * test.concurrent("x", scoped(async () => { ... }));
 * ```
 *
 * Starts from `options.fixture` if specified, otherwise from any fixture
 * configured via {@link useFixture} (when the runner supplies a test context,
 * as in Vitest and `node:test`). Outside test mode, runs `fn` directly.
 *
 * Wrapping a system test in `scoped` also reports its pass/fail outcome in any
 * runner and prints app telemetry when it fails (see {@link system}).
 */
export function scoped<A extends unknown[], R>(
  fn: (...args: A) => Promise<R> | R,
  options?: ScopeOptions,
): (...args: A) => Promise<R> {
  // No parameters by name: jest and bun pass a test with parameters a
  // `done` callback to call.
  return async (...args: A): Promise<R> => {
    const scope = begin(testName(args[0]));
    if (scope === null) return fn(...args);
    let failed = true;
    try {
      const result = await runIn(scope, async () => {
        const fixture =
          options?.fixture !== undefined ? options.fixture : chosen(args[0]);
        if (fixture !== undefined) await choose(scope, fixture);
        return fn(...args);
      });
      failed = false;
      return result;
    } finally {
      try {
        await scope.ended(failed ? 'failed' : 'passed');
      } finally {
        scope.end();
      }
    }
  };
}

/**
 * Returns all messages published to `topic` during the current test (whether
 * published directly by the test or by code it called), in publish order.
 * Messages are not delivered automatically in unit tests; pass the subscription
 * to {@link deliver} to invoke its handler.
 *
 * Each message's `data` is JSON-decoded unless it was published as raw bytes.
 *
 * Not available in system tests, where published messages are delivered to
 * running services automatically.
 */
export function published<T>(topic: Topic<T> | OrderedTopic<T>): Message<T>[] {
  if (systemTest !== null) {
    throw new Error(
      'published() is not available in system tests because messages are delivered ' +
        'to running services: await system.settled() and assert on the resulting state instead',
    );
  }
  const scope = requireScope();
  return scope.native.published(topic.name).map(msg => ({
    data: (scope.raw.has(msg.id)
      ? msg.data
      : JSON.parse(msg.data.toString('utf8'))) as T,
    rawData: msg.data,
    id: msg.id,
    attributes: fromMessageAttributes(msg.attributes).rest,
    deliveryAttempt: 1,
    publishTime: new Date(msg.publishTime),
    orderingKey: msg.orderingKey ?? null,
  }));
}

/**
 * Invokes `subscription`'s handler sequentially for every matching undelivered
 * message published to its topic during the current test, returning the number
 * of messages handled.
 *
 * Just like in production, messages are filtered by the subscription's filter,
 * decoded using its encoding settings, and delivered with their propagated
 * Request Context fields (starting at `deliveryAttempt: 1`). Messages published
 * back to the same topic by the handler are also delivered during the same call.
 *
 * Stops on the first handler error and rejects with it. The failed message
 * remains pending and will be retried on the next `deliver()` call with an
 * incremented `deliveryAttempt`. Retry policies, ack deadlines, and dead-letter
 * queues do not apply.
 *
 * Not available in system tests, where subscriptions run automatically — use
 * `system.settled()` instead.
 */
export async function deliver<T>(
  subscription: Subscription<T>,
): Promise<number> {
  if (systemTest !== null) {
    throw new Error(
      'deliver() is not available in system tests because subscriptions run automatically ' +
        'in their declaring services: await system.settled() instead',
    );
  }
  const scope = requireScope();
  return Subscription.deliverIn(
    subscription as Subscription<unknown>,
    scope,
    requireScopes().maxDeliveries,
  );
}

/**
 * Overrides `secret` with `value` for the current test only. Other tests do
 * not see the override, and it is cleared when the test ends.
 *
 * Not available in system tests, where services read their own secrets — set
 * test secret values in `secrets.test.toml` instead.
 */
export function setSecret(
  secret: AnySecret | AnyOptionalSecret,
  value: string | Uint8Array,
): void {
  if (systemTest !== null) {
    throw new Error(
      'setSecret() is not available in system tests because running services read their ' +
        'own secrets: configure test secret values in secrets.test.toml instead',
    );
  }
  requireScope().native.setSecret(secret.name, Buffer.from(value));
}

/**
 * Overrides `config` with `value` for the current test only. Other tests do
 * not see the override, and it is cleared when the test ends. Throws if
 * `value` fails schema validation.
 *
 * Not available in system tests, where services read their own config files —
 * set test config values in `<name>.test.config.toml` instead.
 */
export function setConfig<T>(config: Config<T>, value: T): void {
  if (systemTest !== null) {
    throw new Error(
      'setConfig() is not available in system tests because running services read their ' +
        'own config files: configure test values in <name>.test.config.toml instead',
    );
  }
  setTestValue(requireScope(), config, value);
}

/**
 * A reusable snapshot of resource state (such as seeded database rows) that
 * tests can start from instead of empty resources. Create one with
 * {@link fixture}.
 */
export interface Fixture {
  /** Unique name identifying this fixture across all test files in the app. */
  readonly name: string;
  /** Optional parent fixture whose snapshot is loaded before this fixture's setup runs. */
  readonly parent?: Fixture;
  /**
   * Loads this fixture into the current test, building it first if it has not
   * been built yet in this test run. Must be called before the test accesses
   * any resource.
   */
  load(): Promise<void>;
}

/** Options for {@link fixture}. */
export interface FixtureOptions {
  /** Parent fixture to build on; this fixture's setup starts from its saved state. */
  extends?: Fixture;
}

/**
 * Declares a reusable {@link Fixture}: runs `setup` once per test run, saves
 * the resulting state of all touched databases, buckets, and Redis databases,
 * and gives each test that loads it an isolated copy.
 *
 * ```ts
 * const seeded = fixture("users.seeded", async () => {
 *   await db.exec`INSERT INTO users (name) VALUES ('ada'), ('grace')`;
 * });
 * useFixture(seeded);
 * ```
 *
 * `setup` runs normal application code on the first load across all test files
 * and workers. Other resource types start from their initial empty state.
 * Fixtures with the same `name` refer to the same snapshot across files.
 */
export function fixture(
  name: string,
  setup: () => Promise<void> | void,
  options?: FixtureOptions,
): Fixture {
  const f: Fixture = {
    name,
    parent: options?.extends,
    load: () => load(f, requireScope()),
  };
  setups.set(f, setup);
  return f;
}

/**
 * Sets `f` as the default starting fixture for subsequent tests in the current
 * file or `describe` block (pass `null` to reset to freshly provisioned empty
 * resources). Also applies to {@link scoped} tests unless overridden.
 *
 * Requires a test runner adapter (or {@link setup}). No-op outside test mode.
 */
export function useFixture(f: Fixture | null): void {
  if (!testMode) return;
  if (registered === undefined) {
    throw new Error(
      'useFixture() requires a test runner adapter (e.g. add ' +
        '"@encore.dev/sdk/testing/vitest" to Vitest setupFiles)',
    );
  }
  registered.beforeEach((...args: unknown[]) => {
    const ctx = args[0];
    if (isContext(ctx)) chosenFor.set(ctx, f);
    const scope = hookScope(ctx);
    return scope === null ? undefined : choose(scope, f);
  });
}

/** Maps each fixture handle to its setup function. */
const setups = new WeakMap<Fixture, () => Promise<void> | void>();

/** Maps runner test contexts to the fixture selected via `useFixture`. */
const chosenFor = new WeakMap<object, Fixture | null>();

function chosen(ctx: unknown): Fixture | null | undefined {
  return isContext(ctx) ? chosenFor.get(ctx) : undefined;
}

/** Applies fixture `f` (or clears the fixture when `null`) on `scope`. */
async function choose(scope: Scope, f: Fixture | null): Promise<void> {
  if (f === null) scope.native.useFixture(null);
  else await load(f, scope);
}

/** Ensures fixture `f` is built and applies it to `scope`. */
async function load(f: Fixture, scope: Scope): Promise<void> {
  await ensureBuilt(f);
  scope.native.useFixture(f.name);
}

/** Tracks in-flight or completed fixture builds in this process. */
const builds = new WeakMap<Fixture, Promise<void>>();

function ensureBuilt(f: Fixture): Promise<void> {
  let built = builds.get(f);
  if (built === undefined) {
    built = build(f);
    builds.set(f, built);
  }
  return built;
}

/** Builds fixture `f` if no process has built it yet in this test run. */
async function build(f: Fixture): Promise<void> {
  if (f.parent !== undefined) await ensureBuilt(f.parent);
  const scopes = requireScopes();
  const failed = (reason: string, cause?: unknown) =>
    new Error(`failed to load fixture ${JSON.stringify(f.name)}: ${reason}`, {
      cause,
    });
  let native;
  try {
    native = await scopes.acquireFixture(f.name, f.parent?.name ?? null);
  } catch (err) {
    throw failed((err as Error).message, err);
  }
  if (native === null) return;

  // The setup runs in a scope of its own, starting from the parent.
  const scope = new Scope(native, `fixture ${JSON.stringify(f.name)}`);
  try {
    await runIn(scope, async () => setups.get(f)!());
  } catch (err) {
    const error = failed(
      `setup failed: ${err instanceof Error ? err.message : String(err)}`,
      err,
    );
    scopes.failFixture(f.name, error.message);
    scope.end();
    throw error;
  }
  // The resources become the fixture's: saved, not released.
  try {
    await native.saveFixture(f.name);
  } catch (err) {
    throw failed((err as Error).message, err);
  }
}
