import {describe, expect, test} from 'bun:test';
import {caller, Steps, unwrap, wrap} from './steps';

/** What was sent, in order, with the calls a fake tool made between. */
function recorder(): {said: string[]; steps: Steps} {
  const said: string[] = [];
  let next = 0;
  const steps = new Steps(async (method, params) => {
    const what = method.replace('Encore.', '');
    if (what === 'stepBegin') {
      const id = String(++next);
      said.push(`begin ${id} ${String(params.name)}`);
      return {id};
    }
    const how =
      params.discard === true
        ? ' discarded'
        : params.error
          ? ` error: ${String(params.error)}`
          : '';
    said.push(`end ${String(params.id)}${how}`);
    return {};
  });
  return {said, steps};
}

class Locator {
  constructor(
    private readonly log: string[],
    readonly selector: string,
  ) {}
  async click(): Promise<void> {
    this.log.push(`tool: click ${this.selector}`);
  }
  first(): Locator {
    return new Locator(this.log, `${this.selector} >> first`);
  }
}

class Keyboard {
  constructor(private readonly log: string[]) {}
  async press(key: string): Promise<void> {
    this.log.push(`tool: press ${key}`);
  }
}

class Page {
  readonly #secret = 'kept';
  readonly keyboard: Keyboard;
  constructor(private readonly log: string[]) {
    this.keyboard = new Keyboard(log);
  }
  async goto(url: string): Promise<string> {
    this.log.push(`tool: goto ${url}`);
    return this.#secret;
  }
  locator(selector: string): Locator {
    return new Locator(this.log, selector);
  }
  async fail(): Promise<void> {
    throw new Error('no such element');
  }
  async takes(locator: Locator): Promise<boolean> {
    return locator instanceof Locator && unwrap(locator) === locator;
  }
  on(): this {
    return this;
  }
}

describe("a tool's objects, wrapped", () => {
  test('a call is a step, begun before the tool hears of it', async () => {
    const {said, steps} = recorder();
    const page = wrap(new Page(said), 'page', steps);
    // A method that reads a private field is called on the page itself.
    expect(await page.goto('http://localhost:5173/')).toBe('kept');
    expect(said).toEqual([
      'begin 1 page.goto("http://localhost:5173/")',
      'tool: goto http://localhost:5173/',
      'end 1',
    ]);
  });

  test('what only names what to act on is no step, and names the next one', async () => {
    const {said, steps} = recorder();
    const page = wrap(new Page(said), 'page', steps);
    await page.locator('#pay').first().click();
    await Promise.resolve();
    expect(said.filter(line => !line.includes('discarded'))).toEqual([
      'begin 1 page.locator("#pay")',
      'begin 2 page.locator("#pay").first()',
      'begin 3 page.locator("#pay").first().click()',
      'tool: click #pay >> first',
      'end 3',
    ]);
    expect(said.filter(line => line.includes('discarded')).sort()).toEqual([
      'end 1 discarded',
      'end 2 discarded',
    ]);
  });

  test('what hangs off a page is wrapped too', async () => {
    const {said, steps} = recorder();
    const page = wrap(new Page(said), 'page', steps);
    await page.keyboard.press('Enter');
    expect(said[0]).toBe('begin 1 page.keyboard.press("Enter")');
  });

  test('a call that fails is a step that failed', async () => {
    const {said, steps} = recorder();
    const page = wrap(new Page(said), 'page', steps);
    await expect(page.fail()).rejects.toThrow('no such element');
    expect(said).toEqual([
      'begin 1 page.fail()',
      'end 1 error: no such element',
    ]);
  });

  test("a wrapper handed back to the tool is the tool's own object", async () => {
    const {said, steps} = recorder();
    const page = wrap(new Page(said), 'page', steps);
    const locator = page.locator('#pay');
    expect(locator).toBeInstanceOf(Locator);
    expect(await page.takes(locator)).toBe(true);
    // One object has one wrapper.
    expect(wrap(unwrap(page), 'page', steps)).toBe(page);
  });

  test('listening is no step', () => {
    const {said, steps} = recorder();
    const page = wrap(new Page(said), 'page', steps);
    page.on();
    expect(said).toEqual([]);
  });

  test('a connection that takes no steps is left alone', async () => {
    const said: string[] = [];
    const steps = new Steps(async () => {
      throw new Error("not Encore's browser");
    });
    const page = wrap(new Page(said), 'page', steps);
    await page.goto('a');
    await page.goto('b');
    expect(said).toEqual(['tool: goto a', 'tool: goto b']);
  });
});

test("the caller is the test's own frame", () => {
  const at = caller();
  expect(at?.file.endsWith('steps.test.ts')).toBe(true);
  expect(at?.line).toBeGreaterThan(0);
});
