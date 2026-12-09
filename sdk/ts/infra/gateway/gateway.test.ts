import {beforeEach, describe, expect, mock, test} from 'bun:test';

const logged: Array<{err: unknown; msg?: string}> = [];
mock.module('../log', () => ({
  default: {
    error: (err: unknown, msg?: string) => logged.push({err, msg}),
    warn: () => {},
    debug: () => {},
    withRuntimeTarget() {
      return this;
    },
  },
}));

const {check, Dispatcher, kebab, spec} = await import('./serve');
const {ErrCode, GatewayError, Rejection, reject, respond} =
  await import('./errors');
const match = await import('./match');
const {Hook} = await import('./request');
const {Field} = await import('../reqctx/mod');
const reqfields = await import('../internal/reqfields');
const {activeContext} = await import('../internal/otel/context');
type RawEvent = import('./serve').RawEvent;
type Middleware = import('./middleware').Middleware;
type Request = import('./request').Request;

/** A request as the native runtime keeps it. */
class View {
  gateway = 'edge';
  service = 'users';
  route = '/users/{id}';
  method = 'GET';
  path = '/users/42';
  host = 'example.com';
  clientIp = '10.0.0.1';
  traceparent: string | null =
    '00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01';
  tracestate: string | null = 'vendor=1';
  constructor(
    readonly headers: Array<[string, string]> = [],
    readonly query: Array<[string, string]> = [],
    readonly context: Array<{name: string; value: string}> = [],
  ) {}
  pathParam(name: string) {
    return name === 'id' ? '42' : undefined;
  }
  headerValues(name: string) {
    return this.headers.filter(([n]) => n === name).map(([, v]) => v);
  }
  queryValues(name: string) {
    return this.query.filter(([n]) => n === name).map(([, v]) => v);
  }
  cookie(name: string) {
    for (const value of this.headerValues('cookie')) {
      for (const part of value.split(';')) {
        const [n, v] = part.trim().split('=');
        if (n === name) return v;
      }
    }
    return undefined;
  }
}

type Call = [string, ...unknown[]];

/** The native runtime's gateway functions, recording what they are told. */
function fakeNative() {
  const calls: Call[] = [];
  const native = {
    calls,
    waited: 0 as number | null,
    taken: true,
    gatewayRegister: () => 0,
    gatewayServe: () => 'tcp:127.0.0.1:0',
    gatewayContinue: (...args: unknown[]) => (
      calls.push(['continue', ...args]),
      native.taken
    ),
    gatewayRespond: (...args: unknown[]) => (
      calls.push(['respond', ...args]),
      native.taken
    ),
    gatewayResponseEdits: (...args: unknown[]) => (
      calls.push(['responseEdits', ...args]),
      native.taken
    ),
    gatewayFail: (...args: unknown[]) => (
      calls.push(['fail', ...args]),
      native.taken
    ),
    gatewayWaited: () => native.waited,
    gatewayDropped: () => 0,
  };
  return native;
}

/** A dispatcher of `mws`, numbered as registered. */
function dispatcherOf(...mws: Middleware[]) {
  const native = fakeNative();
  const regs = check(mws);
  const d = new Dispatcher(native, new Map(regs.map((r, i) => [i, r])));
  return {native, d};
}

function requestEvent(
  eventId: number,
  view = new View(),
  request = 1,
  middleware = 0,
): RawEvent {
  return {kind: 'request', middleware, request, eventId, view: view as never};
}

function finish(request = 1, middleware = 0): RawEvent {
  return {kind: 'finish', middleware, request, eventId: 0};
}

async function run(d: InstanceType<typeof Dispatcher>, ...events: RawEvent[]) {
  d.deliver(events);
  await d.drained();
}

beforeEach(() => {
  logged.length = 0;
});

describe('names', () => {
  test('a class name is kebab-cased', () => {
    expect(kebab('RateLimit')).toBe('rate-limit');
    expect(kebab('JWTAuth')).toBe('jwt-auth');
    expect(kebab('Auth')).toBe('auth');
    expect(kebab('Rate_Limit2')).toBe('rate-limit2');
  });

  test('a class instance is named after its class, a plain object by itself', () => {
    class RateLimit {
      async onRequest() {}
    }
    const [byClass, byName] = check([
      new RateLimit(),
      {name: 'auth', onRequest() {}},
    ]);
    expect(byClass!.name).toBe('rate-limit');
    expect(byName!.name).toBe('auth');
  });
});

describe('check', () => {
  const refused = (mws: unknown[], message: RegExp) =>
    expect(() => check(mws)).toThrow(message);

  test('refuses what cannot be served', () => {
    refused([], /at least one Middleware/);
    class Auth {
      onRequest() {}
    }
    refused([Auth], /instantiate it/);
    refused([{onRequest() {}}], /has no name/);
    refused([{name: 'Auth', onRequest() {}}], /not kebab-case/);
    refused([{name: 'auth'}], /has no hook/);
    refused([{name: 'auth', onRequest: 'yes'}], /must be a function/);
    refused([{name: 'auth', onRequest() {}, timeoutMs: 0}], /positive number/);
    refused([{name: 'auth', onRequest() {}, onError: 'open'}], /failClosed/);
    refused(
      [{name: 'auth', onRequest() {}, match: {path: '/'}}],
      /must be a Matcher/,
    );
    refused(
      [
        {name: 'auth', onRequest() {}},
        {name: 'auth', onComplete() {}},
      ],
      /two middleware are named "auth"/,
    );
  });

  test('a misspelt hook is refused rather than left uncalled', () => {
    refused(
      [{name: 'auth', onRequst() {}}],
      /onRequst is not a Middleware hook; did you mean onRequest\?/,
    );
    class Logger {
      onCompleted() {}
    }
    refused([new Logger()], /did you mean onComplete\?/);
    // onError is a setting; other properties are not checked.
    expect(
      check([
        {
          name: 'auth',
          onError: 'failOpen',
          other: 1,
          onRequest() {},
        } as Middleware,
      ]),
    ).toHaveLength(1);
  });
});

test('a Middleware registers its hooks, match and settings, and reads everything', () => {
  class Meter {
    match = match.pathPrefix('/api').and(match.method('OPTIONS').not());
    timeoutMs = 250.4;
    onError = 'failOpen' as const;
    onComplete() {}
    onRequest() {}
  }
  const [reg] = check([new Meter()]);
  expect(JSON.parse(spec(reg!))).toEqual({
    name: 'meter',
    interest: {
      hooks: ['request', 'complete'],
      reads: {
        headers: ['*'],
        query: ['*'],
        cookies: [],
        responseHeaders: ['*'],
      },
      match: {
        all: [{path: {prefix: '/api'}}, {not: {method: ['OPTIONS']}}],
      },
    },
    timeoutMs: 250,
    onError: 'failOpen',
  });
  const [plain] = check([{name: 'auth', onRequest() {}}]);
  expect(JSON.parse(spec(plain!))).toMatchObject({
    timeoutMs: 5000,
    onError: 'failClosed',
  });
  expect(JSON.parse(spec(plain!)).interest.match).toBeUndefined();
});

test('matchers spell the gateway core JSON', () => {
  const m = match.anyOf(
    match.service('billing', 'orders'),
    match.route('GET', '/users/{id}'),
    match.route(undefined, '/health'),
    match.path('/exact'),
    match.pathGlob('/users/**'),
    match.header('authorization', match.prefix('Bearer ')),
    match.query('debug'),
    match.cookie('session', match.regex('[a-f0-9]+')),
    match.header('x-plan', match.oneOf('pro', 'team')),
    match.header('x-tenant', match.equals('acme')),
    match.header('x-test', match.absent()),
  );
  expect(JSON.parse(JSON.stringify(m))).toEqual({
    anyOf: [
      {service: ['billing', 'orders']},
      {route: {method: 'GET', template: '/users/{id}'}},
      {route: {template: '/health'}},
      {path: {exact: '/exact'}},
      {path: {glob: '/users/**'}},
      {header: {name: 'authorization', cond: {prefix: 'Bearer '}}},
      {query: {name: 'debug', cond: {present: true}}},
      {cookie: {name: 'session', cond: {regex: '[a-f0-9]+'}}},
      {header: {name: 'x-plan', cond: {oneOf: ['pro', 'team']}}},
      {header: {name: 'x-tenant', cond: {equals: 'acme'}}},
      {header: {name: 'x-test', cond: {absent: true}}},
    ],
  });
  expect(() => match.allOf({} as never)).toThrow(TypeError);
  expect(() => match.header('x', 'y' as never)).toThrow(TypeError);
});

describe('rejections', () => {
  test('reject answers with the code and its status', () => {
    const rej = reject(ErrCode.ResourceExhausted, 'slow down').withHeader(
      'Retry-After',
      '3',
    );
    expect(rej).toBeInstanceOf(Error);
    expect([rej.status, rej.code, rej.errorMessage]).toEqual([
      429,
      ErrCode.ResourceExhausted,
      'slow down',
    ]);
    expect(rej.headers).toEqual([['Retry-After', '3']]);
    expect(() => reject('nope' as never, 'x')).toThrow(TypeError);
  });

  test('respond answers with any response', () => {
    const rej = respond(302, {location: '/login'}, 'go');
    expect([rej.status, rej.code]).toEqual([302, undefined]);
    expect(rej.headers).toEqual([['location', '/login']]);
    expect(new TextDecoder().decode(rej.body)).toBe('go');
    expect(() => respond(42)).toThrow(RangeError);
  });
});

describe('onRequest', () => {
  test('lets the request through with its edits, attributes and skips', async () => {
    let seen: string[] = [];
    const {native, d} = dispatcherOf({
      name: 'auth',
      onRequest(req) {
        expect(req.header('Authorization')).toBe('Bearer t');
        expect([
          req.method,
          req.path,
          req.service,
          req.route,
          req.pathParam('id'),
        ]).toEqual(['GET', '/users/42', 'users', '/users/{id}', '42']);
        expect(req.query('q')).toBe('x');
        expect(req.cookie('session')).toBe('s1');
        expect(req.spanContext?.traceId).toBe(
          '0af7651916cd43dd8448eb211c80319c',
        );
        req.setHeader('X-User', 'alice');
        req.addHeader('x-user', 'bob');
        seen = req.headerValues('x-user');
        req.delHeader('x-drop');
        req.setAttributes({'user.id': 'alice', admin: true, n: 3, ratio: 0.5});
        req.skip(Hook.Response | Hook.Complete);
      },
    });
    const view = new View(
      [
        ['authorization', 'Bearer t'],
        ['cookie', 'a=1; session=s1'],
      ],
      [['q', 'x']],
    );
    await run(d, requestEvent(7, view));
    expect(seen).toEqual(['alice', 'bob']);
    expect(native.calls).toEqual([
      [
        'continue',
        7,
        [
          {op: 0, name: 'X-User', value: 'alice'},
          {op: 1, name: 'x-user', value: 'bob'},
          {op: 2, name: 'x-drop', value: ''},
        ],
        [],
        [
          {key: 'user.id', value: 'alice', integer: false},
          {key: 'admin', value: true, integer: false},
          {key: 'n', value: 3, integer: true},
          {key: 'ratio', value: 0.5, integer: false},
        ],
        Hook.Response | Hook.Complete,
      ],
    ]);
  });

  test('a Rejection returned or thrown answers the request', async () => {
    const {native, d} = dispatcherOf(
      {
        name: 'returns',
        onRequest: () => reject(ErrCode.Unauthenticated, 'missing token'),
      },
      {
        name: 'throws',
        onRequest: async () => {
          throw respond(302, [['location', '/login']], 'bye');
        },
      },
    );
    await run(
      d,
      requestEvent(1, new View(), 1, 0),
      requestEvent(2, new View(), 1, 1),
    );
    expect(native.calls).toEqual([
      ['respond', 1, 401, 'unauthenticated', 'missing token', [], null],
      [
        'respond',
        2,
        302,
        null,
        '',
        [{name: 'location', value: '/login'}],
        Buffer.from('bye'),
      ],
    ]);
  });

  test('any other error fails the hook, and is logged', async () => {
    const {native, d} = dispatcherOf(
      {
        name: 'broken',
        onRequest() {
          throw new TypeError('no store');
        },
      },
      {
        name: 'protected',
        onRequest: req => req.setHeader('x-encore-meta-ctx-user', 'x'),
      },
      {name: 'returns', onRequest: () => 'yes' as never},
    );
    await run(
      d,
      requestEvent(1, new View(), 1, 0),
      requestEvent(2, new View(), 1, 1),
      requestEvent(3, new View(), 1, 2),
    );
    expect(native.calls[0]).toEqual([
      'fail',
      1,
      'request',
      'TypeError: no store',
      'error',
    ]);
    expect(native.calls[1]![0]).toBe('fail');
    expect(String(native.calls[1]![3])).toContain(
      "the header is Encore's to set",
    );
    expect(native.calls[2]![0]).toBe('fail');
    expect(String(native.calls[2]![3])).toContain(
      'returns nothing, or a Rejection',
    );
    expect(logged).toHaveLength(3);
  });

  test('a hook that runs out of time fails as a timeout, its signal aborted', async () => {
    let signal: AbortSignal | undefined;
    const {native, d} = dispatcherOf({
      name: 'slow',
      timeoutMs: 20,
      async onRequest(req) {
        signal = req.signal;
        await new Promise(resolve => setTimeout(resolve, 200));
      },
    });
    await run(d, requestEvent(5));
    expect(native.calls).toEqual([
      ['fail', 5, 'request', 'took longer than its timeout, 20ms', 'timeout'],
    ]);
    expect(signal?.aborted).toBe(true);
  });

  test('a hook the gateway gave up on is not run; one past its time times out', async () => {
    let calls = 0;
    const {native, d} = dispatcherOf({
      name: 'auth',
      timeoutMs: 100,
      onRequest: () => void calls++,
    });
    native.waited = null;
    await run(d, requestEvent(1));
    native.waited = 150;
    await run(d, requestEvent(2, new View(), 2));
    expect(calls).toBe(0);
    expect(native.calls).toEqual([
      ['fail', 2, 'request', 'took longer than its timeout, 100ms', 'timeout'],
    ]);
  });

  test('edits are only for onRequest', async () => {
    let later: Request | undefined;
    const {d} = dispatcherOf({
      name: 'auth',
      onRequest(req) {
        later = req;
      },
      onComplete(done) {
        done.request.setHeader('x', 'y');
      },
    });
    await run(d, requestEvent(1), {
      kind: 'complete',
      middleware: 0,
      request: 1,
      eventId: 0,
      view: new View() as never,
    });
    expect(() => later!.setHeader('x', 'y')).toThrow(/only for onRequest/);
    expect(String((logged[0]!.err as Error).message)).toContain(
      'only for onRequest',
    );
  });
});

describe('Request Context', () => {
  interface User {
    id: string;
    admin?: boolean;
  }
  const currentUser = new Field<User>('gw-user');
  const plan = new Field<string>('gw-plan');
  const wire = (value: unknown) => reqfields.encode(value);
  const withContext = (fields: Record<string, unknown>) =>
    new View(
      [],
      [],
      Object.entries(fields).map(([name, value]) => ({
        name,
        value: wire(value),
      })),
    );

  test('fields are set only while the Middleware decides', async () => {
    let later: Request | undefined;
    const errors: string[] = [];
    const {native, d} = dispatcherOf({
      name: 'auth',
      onRequest(req) {
        later = req;
        // As the Middleware before it set them.
        expect(req.get(plan)).toBe('pro');
        expect(req.get(currentUser)).toBeUndefined();
        req.set(currentUser, {id: 'ada', admin: true});
        req.unset(plan);
        expect(req.get(currentUser)).toEqual({id: 'ada', admin: true});
        expect(req.get(plan)).toBeUndefined();
        for (const bad of [
          () => req.set(plan, 'x'.repeat(4096)),
          () => req.set(plan, 1n as never),
          () => req.set('gw-plan' as never, 'pro'),
        ]) {
          try {
            bad();
          } catch (err) {
            errors.push(`${(err as Error).name}: ${(err as Error).message}`);
          }
        }
      },
    });
    await run(d, requestEvent(1, withContext({'gw-plan': 'pro'})));
    expect(errors).toEqual([
      expect.stringMatching(/^RangeError: .*more than the 4096 a field may/),
      expect.stringMatching(/^TypeError: reqctx: field "gw-plan"/),
      'TypeError: Request.set takes a Field of @encore.dev/sdk/reqctx, not a string',
    ]);
    // Refused values set nothing.
    expect(later!.fields).toEqual({'gw-user': wire({id: 'ada', admin: true})});
    expect(native.calls).toEqual([
      [
        'continue',
        1,
        [],
        [
          {name: 'gw-user', value: wire({id: 'ada', admin: true})},
          {name: 'gw-plan', value: null},
        ],
        [],
        0,
      ],
    ]);
    expect(() => later!.set(currentUser, {id: 'bob'})).toThrow(
      /Request.set is only for onRequest/,
    );
    expect(() => later!.unset(currentUser)).toThrow(
      /Request.unset is only for onRequest/,
    );
  });

  test("hooks run in their request's context, as onRequest sets it", async () => {
    const seen: unknown[] = [];
    const readPlan = async () => {
      await new Promise(resolve => setTimeout(resolve, 1));
      return plan.get();
    };
    const {native, d} = dispatcherOf({
      name: 'auth',
      async onRequest(req) {
        seen.push(['before', plan.get(), currentUser.get()]);
        req.set(currentUser, {id: 'ada'});
        // Work started now reads the fields as the hook goes on to set
        // them, as its calls send them.
        const later = readPlan();
        req.set(plan, 'team');
        seen.push(['task', await later]);
        seen.push(['after', currentUser.get(), {...reqfields.current()}]);
      },
      onResponse() {
        seen.push(['response', currentUser.get()]);
      },
      onComplete(done) {
        seen.push(['complete', done.request.get(plan), plan.get()]);
      },
    });
    await run(
      d,
      requestEvent(10, withContext({'gw-plan': 'pro'})),
      {
        kind: 'response',
        middleware: 0,
        request: 1,
        eventId: 11,
        status: 200,
        headers: {values: () => []},
      },
      {
        kind: 'complete',
        middleware: 0,
        request: 1,
        eventId: 0,
        view: withContext({'gw-plan': 'team'}) as never,
      },
      finish(),
    );
    const user = wire({id: 'ada'});
    const team = wire('team');
    expect(seen).toEqual([
      ['before', 'pro', undefined],
      ['task', 'team'],
      ['after', {id: 'ada'}, {'gw-plan': team, 'gw-user': user}],
      ['response', {id: 'ada'}],
      ['complete', 'team', 'team'],
    ]);
    expect(native.calls[0]).toEqual([
      'continue',
      10,
      [],
      [
        {name: 'gw-user', value: user},
        {name: 'gw-plan', value: team},
      ],
      [],
      0,
    ]);
    // Outside its hooks, none of the request's context is current.
    expect(reqfields.current(activeContext())).toEqual({});
  });

  test('fields set by a hook that fails are dropped for its later hooks', async () => {
    const seen: unknown[] = [];
    const {native, d} = dispatcherOf({
      name: 'auth',
      onRequest(req) {
        req.set(currentUser, {id: 'ada'});
        req.unset(plan);
        throw new Error('down');
      },
      onResponse(req) {
        seen.push(currentUser.get(), req.get(plan));
      },
    });
    await run(d, requestEvent(1, withContext({'gw-plan': 'pro'})), {
      kind: 'response',
      middleware: 0,
      request: 1,
      eventId: 2,
      status: 200,
      headers: {values: () => []},
    });
    expect(native.calls[0]![0]).toBe('fail');
    expect(seen).toEqual([undefined, 'pro']);
  });
});

describe('state', () => {
  test('is kept for the later hooks of the request, and dropped when it is done', async () => {
    const seen: unknown[] = [];
    const {d} = dispatcherOf({
      name: 'billing',
      onRequest(req) {
        req.state = {user: 'alice'};
      },
      onResponse(req) {
        seen.push(req.state);
      },
      onComplete(done) {
        seen.push(done.request.state);
        expect(done.status).toBe(200);
        expect(done.received).toEqual(new Date(1000));
      },
    });
    await run(
      d,
      requestEvent(1),
      {
        kind: 'response',
        middleware: 0,
        request: 1,
        eventId: 2,
        status: 200,
        headers: {values: () => []},
      },
      {
        kind: 'complete',
        middleware: 0,
        request: 1,
        eventId: 0,
        view: new View() as never,
        completed: {
          status: 200,
          receivedUnixMs: 1000,
          durationMs: 3,
          requestBodySize: 0,
          responseBodySize: 2,
        },
      },
      finish(),
      {
        kind: 'complete',
        middleware: 0,
        request: 1,
        eventId: 0,
        view: new View() as never,
        completed: {
          status: 200,
          receivedUnixMs: 1000,
          durationMs: 1,
          requestBodySize: 0,
          responseBodySize: 0,
        },
      },
    );
    expect(seen).toEqual([{user: 'alice'}, {user: 'alice'}, undefined]);
  });

  test('goes back to what it was when the hook fails, or its answer is not taken', async () => {
    const seen: unknown[] = [];
    const {native, d} = dispatcherOf({
      name: 'billing',
      onRequest(req) {
        req.state = 'set';
        req.setHeader('x-user', 'alice');
        throw new Error('down');
      },
      onResponse(req) {
        seen.push(req.state, req.header('x-user'));
      },
    });
    await run(d, requestEvent(1), {
      kind: 'response',
      middleware: 0,
      request: 1,
      eventId: 2,
      status: 200,
      headers: {values: () => []},
    });
    expect(seen).toEqual([undefined, undefined]);

    native.taken = false;
    const second = dispatcherOf({
      name: 'late',
      onRequest(req) {
        req.state = 'set';
      },
      onResponse(req) {
        seen.push(req.state);
      },
    });
    second.native.taken = false;
    await run(second.d, requestEvent(1), {
      kind: 'response',
      middleware: 0,
      request: 1,
      eventId: 2,
      status: 200,
      headers: {values: () => []},
    });
    expect(seen.at(-1)).toBeUndefined();
  });

  test('a hook that goes on after its timeout cannot set it', async () => {
    const seen: unknown[] = [];
    let wrote!: () => void;
    const late = new Promise<void>(resolve => (wrote = resolve));
    const {native, d} = dispatcherOf({
      name: 'slow',
      timeoutMs: 20,
      async onRequest(req) {
        await new Promise(resolve => setTimeout(resolve, 60));
        try {
          req.state = 'late';
        } finally {
          wrote();
        }
      },
      onResponse(req) {
        seen.push(req.state);
      },
    });
    await run(d, requestEvent(1));
    expect(native.calls).toEqual([
      ['fail', 1, 'request', 'took longer than its timeout, 20ms', 'timeout'],
    ]);
    await late;
    await new Promise(resolve => setTimeout(resolve, 0));
    await run(d, {
      kind: 'response',
      middleware: 0,
      request: 1,
      eventId: 2,
      status: 200,
      headers: {values: () => []},
    });
    expect(seen).toEqual([undefined]);
    expect(logged).toHaveLength(1);
    expect(logged[0]!.msg).toContain('failed after its timeout');
    expect(String((logged[0]!.err as Error).message)).toContain('timed out');
  });
});

test('onResponse edits the response headers it reads', async () => {
  let read: string[] = [];
  const {native, d} = dispatcherOf({
    name: 'headers',
    onResponse(_req, resp) {
      expect(resp.status).toBe(201);
      resp.addHeader('Vary', 'cookie');
      read = resp.headerValues('vary');
      resp.delHeader('server');
      expect(() => resp.setHeader('content-length', '1')).toThrow(
        /Encore's to set/,
      );
    },
  });
  const headers = {
    values: (name: string) => (name === 'vary' ? ['origin'] : []),
  };
  await run(d, requestEvent(0), {
    kind: 'response',
    middleware: 0,
    request: 1,
    eventId: 4,
    status: 201,
    headers,
  });
  expect(read).toEqual(['origin', 'cookie']);
  expect(native.calls).toEqual([
    [
      'responseEdits',
      4,
      [
        {op: 1, name: 'Vary', value: 'cookie'},
        {op: 2, name: 'server', value: ''},
      ],
    ],
  ]);
});

test("one Middleware's hooks for a request run in order, those of others concurrently", async () => {
  const order: string[] = [];
  let release!: () => void;
  const gate = new Promise<void>(resolve => (release = resolve));
  const {d} = dispatcherOf({
    name: 'observer',
    async onRequestBody(req, chunk, end) {
      if (req.id === 1 && !end) await gate;
      order.push(
        `${req.id}:${new TextDecoder().decode(chunk)}${end ? '.' : ''}`,
      );
    },
  });
  d.deliver([
    requestEvent(0, new View(), 1),
    {
      kind: 'requestBody',
      middleware: 0,
      request: 1,
      eventId: 0,
      chunk: Buffer.from('a'),
      end: false,
    },
    {
      kind: 'requestBody',
      middleware: 0,
      request: 1,
      eventId: 0,
      chunk: Buffer.from('b'),
      end: true,
    },
    requestEvent(0, new View(), 2),
    {
      kind: 'requestBody',
      middleware: 0,
      request: 2,
      eventId: 0,
      chunk: Buffer.from('c'),
      end: true,
    },
  ]);
  await new Promise(resolve => setTimeout(resolve, 10));
  expect(order).toEqual(['2:c.']);
  release();
  await d.drained();
  expect(order).toEqual(['2:c.', '1:a', '1:b.']);
});

test('the dispatcher closes when the host says no events will come', async () => {
  const {d} = dispatcherOf({name: 'auth', onRequest() {}});
  let closed = false;
  void d.closed.then(() => (closed = true));
  d.deliver([]);
  await Promise.resolve();
  expect(closed).toBe(false);
  d.deliver(null);
  await d.closed;
  expect(closed).toBe(true);
});

test('a GatewayError is an Error, and a Rejection one too', () => {
  expect(new GatewayError('x')).toBeInstanceOf(Error);
  expect(reject(ErrCode.NotFound, 'x')).toBeInstanceOf(Rejection);
});
