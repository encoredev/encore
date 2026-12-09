/**
 * Playwright adapter for driving Encore's managed system-test browser.
 *
 * {@link connect} attaches Playwright to the Chromium instance Encore starts
 * for the current test (see `system.browser` in `@encore.dev/sdk/testing`).
 * Requests from pages route to the test session under your test's isolated
 * data, pages are recorded, and every page or locator call is automatically
 * tracked with its call site in test telemetry and recordings.
 *
 * Pass your own `playwright` or `playwright-core` `chromium` module; because
 * Playwright connects over CDP (`connectOverCDP`), no separate Playwright
 * browser download is required.
 *
 * @example
 *  // With any test runner:
 *  import {chromium} from "playwright-core";
 *  import {connect, url} from "@encore.dev/sdk/testing/playwright";
 *
 *  test("pays from the browser", async () => {
 *    const browser = await connect(chromium);
 *    const page = await browser.newPage();
 *    await page.goto(await url("web"));
 *    await page.getByRole("button", {name: "Pay"}).click();
 *    await page.getByText("Thanks!").waitFor();
 *  });
 *
 * @example
 *  // With Playwright Test:
 *  import {test as base, expect} from "@playwright/test";
 *  import {extend} from "@encore.dev/sdk/testing/playwright";
 *
 *  const test = extend(base);
 *  test.use({frontend: "web"}); // page.goto("/") opens it
 *
 *  test("pays from the browser", async ({page}) => {
 *    await page.goto("/");
 *    await page.getByRole("button", {name: "Pay"}).click();
 *    await expect(page.getByText("Thanks!")).toBeVisible();
 *  });
 *
 * @module
 */
import '../internal/testing/runner';
import {Steps, wrap} from '../internal/testing/steps';
import {setup} from './mod';
import {browser as testBrowser, type BrowserOptions} from './system';

/** Minimal subset of Playwright's `chromium` required by {@link connect}. */
export interface Chromium<B> {
  connectOverCDP(
    endpointURL: string,
    options?: Record<string, unknown>,
  ): Promise<B>;
}

/** Options for {@link connect}. */
export interface ConnectOptions extends BrowserOptions {
  /** Additional Playwright options passed to `connectOverCDP` (e.g. `slowMo`). */
  connect?: Record<string, unknown>;
}

/** Minimal subset of a connected Playwright browser used internally. */
interface Connected {
  newBrowserCDPSession(): Promise<{
    send(method: string, params?: Record<string, unknown>): Promise<unknown>;
  }>;
}

/**
 * Connects Playwright's `chromium` to the current test's Encore browser
 * (starting it if needed) and returns the Playwright `Browser`. The browser is
 * automatically closed when the test ends.
 */
export async function connect<B>(
  chromium: Chromium<B>,
  options?: ConnectOptions,
): Promise<B> {
  const info = await testBrowser(options);
  const browser = await chromium.connectOverCDP(
    info.wsEndpoint,
    options?.connect,
  );
  const session = await (
    browser as unknown as Connected
  ).newBrowserCDPSession();
  const steps = new Steps((method, params) => session.send(method, params));
  return wrap(browser as object, 'browser', steps) as B;
}

/**
 * Returns the URL a page in the current test's browser uses to reach gateway
 * or frontend `name` (matching the local `encore run` origin).
 */
export async function url(name: string): Promise<string> {
  return (await testBrowser()).url(name);
}

/** Extra Playwright Test options added by {@link extend}. */
export interface Options {
  /**
   * Name of the frontend to use as `baseURL` so `page.goto("/")` opens it.
   * Falls back to Playwright's configured `baseURL` when unset.
   */
  frontend: string | undefined;
  /** Encore browser options for each test (see `system.browser`). */
  encoreBrowser: BrowserOptions;
}

/** Minimal subset of Playwright Test's `test` object required by {@link extend}. */
interface Extendable {
  extend(fixtures: Record<string, unknown>): unknown;
}

/** Minimal subset of Playwright Test's `TestInfo` used internally. */
interface TestInfo {
  titlePath: string[];
  status?: string;
  expectedStatus?: string;
  attach(
    name: string,
    options: {path?: string; contentType?: string},
  ): Promise<void>;
}

type Hook = (ctx: {name: string; passed?: boolean}) => unknown;

/** Captures Encore's per-test scope hooks for Playwright Test fixtures. */
let hooks: {before: Hook; after: Hook} | undefined;

function scopeHooks(): {before: Hook; after: Hook} | undefined {
  if (hooks !== undefined) return hooks;
  let before: Hook | undefined;
  let after: Hook | undefined;
  setup({
    beforeEach: fn => {
      before = fn as Hook;
    },
    afterEach: fn => {
      after = fn as Hook;
    },
  });
  // Outside test mode nothing is registered, and the tests run as they are.
  if (before !== undefined && after !== undefined) hooks = {before, after};
  return hooks;
}

/**
 * Extends Playwright Test's `test` so each test runs in an Encore system test
 * scope with `context` and `page` connected to Encore's managed browser
 * (Playwright does not launch its own browser).
 *
 * Adds {@link Options.frontend} and {@link Options.encoreBrowser} for use with
 * `test.use(...)`, and attaches the HTML recording to Playwright's report when
 * a test fails.
 *
 * ```ts
 * const test = extend(base);
 * ```
 */
export function extend<T>(base: T): T {
  const fixtures: Record<string, unknown> = {
    frontend: [undefined, {option: true}],
    encoreBrowser: [{}, {option: true}],

    // The test's scope: begun before anything of the test's, ended after.
    _encoreTest: [
      async (
        // Playwright Test reads a fixture's needs off this pattern, and
        // takes nothing else for it: this one needs none.
        // eslint-disable-next-line no-empty-pattern
        {}: object,
        use: () => Promise<void>,
        testInfo: TestInfo,
      ) => {
        const scope = scopeHooks();
        const ctx: {name: string; passed?: boolean} = {
          name: testInfo.titlePath.slice(1).join(' › '),
        };
        await scope?.before(ctx);
        try {
          await use();
        } finally {
          if (testInfo.status !== 'skipped') {
            ctx.passed = testInfo.status === testInfo.expectedStatus;
          }
          await scope?.after(ctx);
        }
      },
      {auto: true},
    ],

    context: async (
      {
        playwright,
        contextOptions,
        frontend,
        encoreBrowser,
        // Named so that the test's scope is begun first.
        _encoreTest: _scope,
      }: {
        playwright: {chromium: Chromium<unknown>};
        contextOptions: Record<string, unknown>;
        frontend: string | undefined;
        encoreBrowser: BrowserOptions;
        _encoreTest: void;
      },
      use: (context: unknown) => Promise<void>,
      testInfo: TestInfo,
    ) => {
      const info = await testBrowser(encoreBrowser);
      const browser = (await connect(playwright.chromium, encoreBrowser)) as {
        newContext(options: Record<string, unknown>): Promise<{
          close(): Promise<void>;
        }>;
        close(): Promise<void>;
      };
      const context = await browser.newContext({
        ...contextOptions,
        ...(frontend === undefined ? {} : {baseURL: info.url(frontend)}),
      });
      try {
        await use(context);
      } finally {
        const failed = testInfo.status !== testInfo.expectedStatus;
        if (failed && info.recording !== null) {
          // Written when the test ends, a moment from now: named, so that
          // the report says where to find it.
          await testInfo
            .attach('encore-recording', {
              path: info.recording,
              contentType: 'text/html',
            })
            .catch(() => undefined);
        }
        await context.close().catch(() => undefined);
        await browser.close().catch(() => undefined);
      }
    },
  };
  // `context` waits for the test's scope by naming it among its fixtures.
  return (base as unknown as Extendable).extend(fixtures) as T;
}
