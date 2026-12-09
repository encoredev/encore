/**
 * System tests: end-to-end tests that run against the full Encore application
 * rather than inside a single service.
 *
 * While a service test runs in isolation (calls to other services are not
 * routed and Pub/Sub messages are not delivered automatically), tests in a
 * system test suite — a directory containing `encore.systest.json` — run
 * against a live test session of the app. Services start lazily on first use
 * with your test secrets, test configs, and session-scoped infrastructure:
 *
 * ```ts
 * import {serviceClient} from "@encore.dev/sdk/clients";
 * import {Database} from "@encore.dev/sdk/storage/postgres";
 * import {system} from "@encore.dev/sdk/testing";
 *
 * const orders = serviceClient("orders");
 * const billing = Database.named("billing");
 *
 * test("placing an order charges the card", async () => {
 *   const res = await orders.fetch("/orders", {
 *     method: "POST",
 *     body: JSON.stringify({sku: "tee", qty: 2}),
 *   });
 *   const order = await res.json();
 *   // Wait for billing's subscription to process the order event.
 *   await system.settled();
 *
 *   const row = await billing.queryRow`
 *     SELECT amount FROM charges WHERE order_id = ${order.id}`;
 *   expect(row?.amount).toBe(4000);
 * });
 * ```
 *
 * System tests can call any service and access any resource in the app (via
 * `*.named(...)` or by importing a service's declaration).
 *
 * ## Data isolation and fixtures
 *
 * By default, each test gets its own isolated copy of every database (with
 * migrations applied), Redis database, and object bucket. Any work services
 * perform on behalf of the test operates on that test's data, allowing tests to
 * run in parallel without interfering with one another.
 *
 * You can also start tests from a `fixture`: its setup calls the app, waits for
 * resulting work to finish, and snapshots all databases, buckets, and Redis
 * databases so every test loading the fixture gets its own copy.
 *
 * Background work not tied to a request (such as a worker polling loop) runs
 * against the session's shared data. To test that work, set `"data": "shared"`
 * in `encore.systest.json` so tests share that data as well.
 *
 * ## Pub/Sub and telemetry
 *
 * Messages published during a system test are delivered to real subscriptions
 * in their declaring services. Wait for asynchronous work to finish with
 * {@link settled} instead of calling `deliver()`.
 *
 * Each test has an ID propagated across all requests and Pub/Sub messages it
 * triggers. On failure, Encore prints the trace tree of what the test caused
 * in the app (supported automatically in Vitest and `node --test`, and in any
 * runner when wrapped with `scoped`).
 *
 * Configure your test runner adapter (e.g. `@encore.dev/sdk/testing/vitest`)
 * and run tests with `encore test` or directly with your runner inside the
 * suite directory.
 *
 * @module
 */
import {requireScope, systemTest, type Scope} from '../internal/testing/scope';
import {caller, Steps} from '../internal/testing/steps';
import {Telemetry} from '../internal/testing/telemetry';

export {Telemetry} from '../internal/testing/telemetry';
export type {LostContext} from '../internal/testing/telemetry';
export type {
  DeliveryWhat,
  Filter,
  HopWhat,
  Log,
  OtherWhat,
  PublishWhat,
  QueryWhat,
  RequestWhat,
  Span,
  SpanEvent,
  SpanKind,
  SpanLink,
  SpanStatus,
  TestWhat,
  What,
} from '../internal/testing/telemetry';

/** Returns the active system test session or throws if not in a system test. */
function session(): NonNullable<typeof systemTest> {
  if (systemTest === null) {
    throw new Error(
      'this is not a system test: only the tests of a system test suite, a directory ' +
        'with an `encore.systest.json`, run against the app',
    );
  }
  return systemTest;
}

/** Returns the active test scope within a system test process. */
function current(): Scope {
  session();
  return requireScope();
}

/** Options for {@link settled}. */
export interface SettledOptions {
  /** Maximum wait time in milliseconds. Defaults to 30,000 ms (30 seconds). */
  timeout?: number;
}

/**
 * Waits until all asynchronous work triggered by the current test has finished
 * — no requests are in flight to services or gateways, and no Pub/Sub messages
 * are queued, in progress, or awaiting retry. Rejects after 30 seconds (or
 * `options.timeout`) with details of what is still pending.
 *
 * Only work tagged with the current test's propagated ID is tracked, so
 * parallel tests do not block one another and unrelated background activity is
 * ignored. If a service fails to propagate request context on an outgoing call,
 * that work loses the test ID, runs outside the test's isolated data, and is
 * flagged in {@link telemetry}.
 *
 * In suites configured with `"data": "shared"`, `settled()` waits for all
 * in-flight work across the app. Fire-and-forget work that continues after a
 * handler has already responded is not tracked.
 *
 * @example
 *  await orders.fetch("/orders", {method: "POST", body}); // publishes `order-placed`
 *  await system.settled();                                // billing has handled it
 */
export async function settled(options?: SettledOptions): Promise<void> {
  await current().native.settled(options?.timeout ?? null);
}

/**
 * Returns the URL of gateway or frontend `name` in the current test session,
 * for use with custom clients (such as WebSockets). Frontends start lazily on
 * first connection.
 *
 * Encore SDK clients and generated gateway clients automatically attach the
 * current test context. For custom HTTP clients, pass {@link headers} on each
 * request.
 *
 * @example
 *  import {Client} from "./encore_gen/gateway/api";
 *  const api = new Client();
 */
export function url(name: string): string {
  const system = session();
  const found = system.url(name);
  if (found === null) {
    const known = system.gateways();
    throw new Error(
      `unknown gateway or frontend ${JSON.stringify(name)} ` +
        `(available: ${known.length === 0 ? 'none' : known.join(', ')})`,
    );
  }
  return found;
}

/**
 * Returns lowercase HTTP headers that bind a custom client's request to the
 * current test (carrying the test ID Request Context field and active trace
 * span).
 *
 * @example
 *  const res = await fetch(`${system.url("api")}/health`, {
 *    headers: system.headers(),
 *  });
 */
export function headers(): Record<string, string> {
  return {...current().carried?.headers};
}

/** Options for {@link telemetry}. */
export interface TelemetryOptions {
  /**
   * Wait for the app to settle (as in {@link settled}) before reading recorded
   * telemetry so all triggered work is captured. Set to `false` to read a
   * snapshot immediately. Defaults to `true`.
   */
  settle?: boolean;
  /** Maximum time to wait for settling, in milliseconds. Defaults to 30,000 ms. */
  timeout?: number;
}

/**
 * Returns all telemetry recorded by the app for the current test (waiting for
 * {@link settled} by default): every span triggered across services,
 * inter-service requests, and Pub/Sub deliveries, along with their logs.
 *
 * Inspect typed span details via {@link Span.what} (requests, queries,
 * publishes, deliveries). Converting the result to a string renders the same
 * trace tree printed on test failure, and {@link Telemetry.shape} strips
 * run-specific values for snapshot testing.
 *
 * @example
 *  const recorded = await system.telemetry();
 *  expect(recorded.requests({service: "catalog"})).toHaveLength(1);
 *  expect(recorded.deliveries().every(d => d.what.handled)).toBe(true);
 *  expect(recorded.errors()).toEqual([]);
 */
export async function telemetry(
  options?: TelemetryOptions,
): Promise<Telemetry> {
  const json = await current().native.telemetry(
    options?.settle ?? true,
    options?.timeout ?? null,
  );
  return Telemetry.parse(json);
}

/** Options for {@link browser}. */
export interface BrowserOptions {
  /**
   * Controls when browser recordings are saved: `'failed'` (failed tests or
   * runners that do not report outcomes), `'all'`, or `'off'`. Defaults to
   * `ENCORE_TEST_RECORD` if set, otherwise `'failed'`.
   */
  record?: 'failed' | 'all' | 'off';
  /** Additional command-line flags passed to Chromium. */
  args?: string[];
  /** Browser viewport/window size in CSS pixels. Defaults to 1280×800. */
  window?: {width: number; height: number};
}

/** Handle to the current test's managed Chromium instance (see {@link browser}). */
export interface Browser {
  /**
   * Chrome DevTools Protocol WebSocket endpoint for connecting tools such as
   * Puppeteer (`connect`) or Playwright (`connectOverCDP`).
   */
  readonly wsEndpoint: string;
  /**
   * Path to the self-contained HTML recording file written when the test ends,
   * replaying page frames alongside test steps and backend telemetry, or `null`
   * if recording is disabled.
   */
  readonly recording: string | null;
  /**
   * Returns the URL a browser page uses to reach gateway or frontend `name`
   * (matching the local `encore run` origin, transparently routed to the test
   * session).
   */
  url(name: string): string;
  /**
   * Groups the actions and network requests inside `fn` under a named step in
   * test telemetry and browser recordings (including the call site). Returns
   * the result of `fn`, marking the step failed if `fn` throws.
   *
   * Browser adapters (`@encore.dev/sdk/testing/playwright` and `puppeteer`)
   * record individual page calls automatically; use `step` for custom CDP tools
   * or to group multiple calls under a higher-level label.
   *
   * @example
   *  await browser.step("pay with a saved card", async () => {
   *    await page.click("#saved-card");
   *    await page.click("#pay");
   *  });
   */
  step<R>(name: string, fn: () => R | Promise<R>): Promise<R>;
}

/**
 * Starts (or returns) a headless Chromium instance managed by Encore for the
 * current system test, automatically closed when the test ends.
 *
 * The managed browser integrates directly with the test session:
 * - Pages reach frontends and APIs at their usual `encore run` URLs (such as
 *   `http://localhost:4000`), transparently routed to the test session.
 * - Every app request from a page carries the test ID, so backend work uses the
 *   test's isolated data and is waited on by {@link settled}.
 * - Browser actions, page requests, console errors, uncaught page exceptions,
 *   and failed requests are captured in {@link telemetry} alongside backend
 *   spans.
 * - Page sessions are recorded to an HTML file on failure (see
 *   {@link Browser.recording}).
 *
 * Prefer the Playwright (`@encore.dev/sdk/testing/playwright`) or Puppeteer
 * (`@encore.dev/sdk/testing/puppeteer`) adapters when using those libraries;
 * use this function directly for other Chrome DevTools Protocol clients.
 * Encore downloads the `browser/chromium` component automatically on first use.
 *
 * @example
 *  const {wsEndpoint, url} = await system.browser();
 *  const browser = await puppeteer.connect({browserWSEndpoint: wsEndpoint});
 *  const page = await browser.newPage();
 *  await page.goto(url("web"));
 */
export async function browser(options?: BrowserOptions): Promise<Browser> {
  const json = await current().native.browser(
    options?.record ?? null,
    options?.args ?? null,
    options?.window?.width ?? null,
    options?.window?.height ?? null,
  );
  const info = JSON.parse(json) as {
    wsEndpoint: string;
    urls: Record<string, string>;
    recording: string;
    stepsUrl: string;
  };
  // Said to the session over HTTP, on the listener the browser's DevTools
  // endpoint is on: a test with a tool of its own has no hold on the tool's
  // connection. Each word is answered before the next thing is done.
  const steps = new Steps(async (method, params) => {
    if (info.stepsUrl === '')
      throw new Error('the test session does not support browser steps');
    const response = await fetch(
      `${info.stepsUrl}/${method.replace('Encore.', '')}`,
      {
        method: 'POST',
        headers: {'content-type': 'application/json'},
        body: JSON.stringify(params),
      },
    );
    if (!response.ok)
      throw new Error(
        `test session returned HTTP ${response.status} for browser step`,
      );
    return response.json();
  });
  return {
    async step<R>(name: string, fn: () => R | Promise<R>): Promise<R> {
      const at = caller();
      const step = steps.begin(name, at);
      // The session has heard the step began before `fn` does anything.
      await step;
      try {
        const result = await fn();
        await steps.end(step);
        return result;
      } catch (err) {
        await steps.end(step, err instanceof Error ? err.message : String(err));
        throw err;
      }
    },
    wsEndpoint: info.wsEndpoint,
    recording: info.recording === '' ? null : info.recording,
    url(name: string): string {
      const found = info.urls[name];
      if (found === undefined) {
        const known = Object.keys(info.urls).filter(n => n !== 'proxy');
        throw new Error(
          `unknown gateway or frontend ${JSON.stringify(name)} ` +
            `(available: ${known.length === 0 ? 'none' : known.sort().join(', ')})`,
        );
      }
      return found;
    },
  };
}
