/**
 * Puppeteer adapter for driving Encore's managed system-test browser.
 *
 * {@link connect} attaches Puppeteer to the Chromium instance Encore starts
 * for the current test (see `system.browser` in `@encore.dev/sdk/testing`).
 * Requests from pages route to the test session under your test's isolated
 * data, and page sessions are recorded.
 *
 * Every page call is automatically tracked with its call site so test
 * telemetry and recordings link each test statement to the browser actions and
 * backend requests it triggered:
 *
 *     page.locator("#pay").click()        checkout.test.ts:14
 *       click button "Pay"
 *         POST http://localhost:4000/orders 500
 *           POST orders /orders 500
 *
 * Pass your own `puppeteer` or `puppeteer-core` module; no separate browser
 * download is needed because Encore manages Chromium.
 *
 * @example
 *  import puppeteer from "puppeteer-core";
 *  import {system} from "@encore.dev/sdk/testing";
 *  import {connect, url} from "@encore.dev/sdk/testing/puppeteer";
 *
 *  test("pays from the browser", async () => {
 *    const browser = await connect(puppeteer);
 *    const page = await browser.newPage();
 *    await page.goto(await url("web"));
 *    await page.locator("button#pay").click();
 *    await page.waitForSelector("#thanks");
 *    await system.settled();
 *  });
 *
 * @module
 */
import {Steps, wrap} from '../internal/testing/steps';
import {browser as testBrowser, type BrowserOptions} from './system';

/** Minimal subset of Puppeteer required by {@link connect}. */
export interface Puppeteer<B> {
  connect(options: {
    browserWSEndpoint: string;
    defaultViewport?: {width: number; height: number} | null;
    [option: string]: unknown;
  }): Promise<B>;
}

/** Options for {@link connect}. */
export interface ConnectOptions extends BrowserOptions {
  /**
   * Additional Puppeteer options passed to `puppeteer.connect` (such as
   * `slowMo` or `protocolTimeout`).
   */
  connect?: Record<string, unknown>;
}

/** Minimal subset of a connected Puppeteer browser used internally. */
interface Connected {
  target(): {
    createCDPSession(): Promise<{
      send(method: string, params?: Record<string, unknown>): Promise<unknown>;
    }>;
  };
}

/**
 * Connects `puppeteer` to the current test's Encore browser (starting it if
 * needed) and returns the Puppeteer `Browser`. The browser is automatically
 * closed when the test ends.
 *
 * Page viewports match `options.window` (defaulting to 1280×800) unless
 * overridden via `options.connect.defaultViewport`.
 */
export async function connect<B>(
  puppeteer: Puppeteer<B>,
  options?: ConnectOptions,
): Promise<B> {
  const info = await testBrowser(options);
  const browser = await puppeteer.connect({
    defaultViewport: options?.window ?? {width: 1280, height: 800},
    ...options?.connect,
    browserWSEndpoint: info.wsEndpoint,
  });
  // The commands that say which statement is running go over the
  // connection Puppeteer's own do, so they arrive in order with them.
  const session = await (browser as unknown as Connected)
    .target()
    .createCDPSession();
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
