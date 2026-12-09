import {afterAll, describe, expect, mock, test} from 'bun:test';
import type {RuntimeConfig} from '../runtime/mod';

const config: RuntimeConfig = {services: {}};

mock.module('../runtime/mod', () => ({
  runtimeConfig: () => config,
}));

const {service} = await import('./mod');
const {
  CallError,
  ResponseInfo,
  deadline,
  errorBody,
  httpStatus,
  unlessNotFound,
} = await import('./call');
const reqfields = await import('../reqfields');
const {withContext} = await import('../otel/context');
const {ROOT_CONTEXT} = await import('@opentelemetry/api');

/** What the server received. */
interface Received {
  path: string;
  method: string;
  headers: Record<string, string>;
  body: string;
}

const received: Received[] = [];

/** A local server answering each path as `routes` says, recording what it
 * receives. */
const routes: Record<string, (req: Request) => Response | Promise<Response>> = {
  '/users/1': () => Response.json({id: 1, name: 'ada'}),
  '/created': () => {
    const h = new Headers({
      'content-type': 'application/json',
      'x-request-id': 'req-123',
    });
    h.append('set-cookie', 'sid=abc; Path=/; HttpOnly');
    h.append('set-cookie', 'theme=dark');
    return new Response(JSON.stringify({ok: true}), {status: 201, headers: h});
  },
  '/missing': () =>
    Response.json(
      {code: 'not_found', message: 'no such user', details: null},
      {status: 404, headers: {'x-err-id': 'e-404'}},
    ),
  '/bad-gateway': () => new Response('upstream down', {status: 502}),
  '/teapot': () => new Response('', {status: 418}),
  '/empty': () => new Response(null, {status: 204}),
  '/not-json': () => new Response('{nope'),
  '/slow': async () => {
    await Bun.sleep(500);
    return Response.json({late: true});
  },
  '/stalled': () =>
    new Response(
      new ReadableStream({
        start(c) {
          c.enqueue(new TextEncoder().encode('{"a":'));
        },
      }),
    ),
  '/graphql': async req => {
    const {query, variables} = (await req.json()) as {
      query: string;
      variables: Record<string, unknown>;
    };
    if (query.includes('Fail')) {
      return Response.json({
        data: null,
        errors: [
          {message: 'no user', extensions: {code: 'NOT_FOUND'}},
          {message: 'and more'},
        ],
      });
    }
    return Response.json({data: {user: {id: variables['id']}}});
  },
};

const srv = Bun.serve({
  port: 0,
  hostname: '127.0.0.1',
  async fetch(req) {
    const url = new URL(req.url);
    received.push({
      path: url.pathname + url.search,
      method: req.method,
      headers: Object.fromEntries(req.headers),
      body: req.method === 'GET' ? '' : await req.clone().text(),
    });
    const route = routes[url.pathname];
    return route ? route(req) : new Response('no route', {status: 500});
  },
});
afterAll(() => srv.stop(true));

const base = `http://127.0.0.1:${srv.port}`;
const users = service('users');
const mocked = {baseUrl: `${base}/`};

/** The error `promise` fails with. */
async function failure(
  promise: Promise<unknown>,
): Promise<InstanceType<typeof CallError>> {
  try {
    await promise;
  } catch (err) {
    if (err instanceof CallError) return err;
    throw err;
  }
  throw new Error('the call did not fail');
}

describe('a call', () => {
  test('goes to the base URL a client is given, with its parameters', async () => {
    received.length = 0;
    const user = await users.json<{id: number}>(
      {...mocked, headers: {'x-client': 'a', 'x-both': 'client'}},
      {headers: {'x-call': 'b', 'x-both': 'call'}},
      {
        method: 'GET',
        path: '/users/1',
        query: [
          ['limit', 10],
          ['tags', ['a', 'b']],
          ['skipped', undefined],
          ['filter', {role: 'admin'}],
        ],
        headers: [
          ['x-request-id', 'r1'],
          ['x-none', null],
        ],
      },
    );
    expect(user).toEqual({id: 1, name: 'ada'} as never);
    const got = received[0];
    expect(got?.path).toBe(
      '/users/1?limit=10&tags=a&tags=b&filter=%7B%22role%22%3A%22admin%22%7D',
    );
    expect(got?.headers['x-client']).toBe('a');
    expect(got?.headers['x-call']).toBe('b');
    expect(got?.headers['x-both']).toBe('call');
    expect(got?.headers['x-request-id']).toBe('r1');
    expect(got?.headers['x-none']).toBeUndefined();
  });

  test('sends a JSON body, or one as it is', async () => {
    received.length = 0;
    await users.empty(mocked, undefined, {
      method: 'POST',
      path: '/empty',
      json: {name: 'ada'},
    });
    await users.empty(mocked, undefined, {
      method: 'PUT',
      path: '/empty',
      body: new Uint8Array([1, 2]),
      contentType: 'image/png',
    });
    expect(received[0]?.headers['content-type']).toBe('application/json');
    expect(received[0]?.body).toBe('{"name":"ada"}');
    expect(received[1]?.headers['content-type']).toBe('image/png');
  });

  test('reads an empty answer as null, and bytes as they are', async () => {
    expect(
      await users.json(mocked, undefined, {method: 'GET', path: '/empty'}),
    ).toBeNull();
    const bytes = await users.bytes(mocked, undefined, {
      method: 'GET',
      path: '/users/1',
    });
    expect(new TextDecoder().decode(bytes)).toBe('{"id":1,"name":"ada"}');
  });

  test("fails with the code of Encore's error body", async () => {
    const err = await failure(
      users.json(mocked, undefined, {method: 'GET', path: '/missing'}),
    );
    expect(err).toBeInstanceOf(CallError);
    expect([err.code, err.status, err.message]).toEqual([
      'not_found',
      404,
      'no such user',
    ]);
    // In either case, as Go's client reads it.
    const shouted = errorBody(
      new Response(null, {status: 400}),
      '{"code":"PERMISSION_DENIED","message":"not yours"}',
    );
    expect(shouted.code).toBe('permission_denied');
  });

  test('fails with the code an error status means', async () => {
    let err = await failure(
      users.json(mocked, undefined, {method: 'GET', path: '/bad-gateway'}),
    );
    expect([err.code, err.status, err.message]).toEqual([
      'unavailable',
      502,
      'upstream down',
    ]);
    err = await failure(
      users.json(mocked, undefined, {method: 'GET', path: '/teapot'}),
    );
    expect([err.code, err.status, err.message]).toEqual([
      'unknown',
      418,
      "I'm a Teapot",
    ]);
  });

  test('fails with internal on an answer that is not JSON', async () => {
    const err = await failure(
      users.json(mocked, undefined, {method: 'GET', path: '/not-json'}),
    );
    expect(err.code).toBe('internal');
    expect(err.message).toStartWith('decoding the answer');
  });

  test("fails with invalid_argument on a header or a body it can't send", async () => {
    for (const call of [
      users.json(
        mocked,
        {headers: {'x-tenant': 'a\nb'}},
        {method: 'GET', path: '/users/1'},
      ),
      users.json({...mocked, headers: {'a b': 'x'}}, undefined, {
        method: 'GET',
        path: '/users/1',
      }),
      users.json(mocked, undefined, {
        method: 'GET',
        path: '/users/1',
        headers: [['x-id', 'a\r\nb']],
      }),
      users.json(mocked, undefined, {
        method: 'POST',
        path: '/users',
        json: {id: 1n},
      }),
    ]) {
      const err = await failure(call);
      expect([err.code, err.status]).toEqual(['invalid_argument', 0]);
    }
  });

  test('fails with unavailable when no answer comes', async () => {
    const err = await failure(
      users.json({baseUrl: 'http://127.0.0.1:1'}, undefined, {
        method: 'GET',
        path: '/users/1',
        query: [['token', 's3cret']],
      }),
    );
    // No answer, so no status.
    expect([err.code, err.status]).toEqual(['unavailable', 0]);
    // The URL without its query, which may hold secrets: an error that
    // escapes a handler is logged.
    expect(err.message).toStartWith('GET http://127.0.0.1:1/users/1: ');
    expect(err.message).not.toContain('s3cret');
    expect(err.cause).toBeDefined();
  });

  test("fails with deadline_exceeded past its timeout, its own or its client's", async () => {
    let err = await failure(
      users.json(mocked, {timeout: 50}, {method: 'GET', path: '/slow'}),
    );
    // No answer came, so no status.
    expect([err.code, err.status]).toEqual(['deadline_exceeded', 0]);
    err = await failure(
      users.json({...mocked, timeout: 50}, undefined, {
        method: 'GET',
        path: '/slow',
      }),
    );
    expect(err.code).toBe('deadline_exceeded');
    // The call's own replaces its client's.
    expect(
      await users.json(
        {...mocked, timeout: 50},
        {timeout: 2_000},
        {method: 'GET', path: '/slow'},
      ),
    ).toEqual({late: true});
    // null lifts its client's.
    expect(
      await users.json(
        {...mocked, timeout: 50},
        {timeout: null},
        {method: 'GET', path: '/slow'},
      ),
    ).toEqual({late: true});
  });

  test('times out reading a stalled answer', async () => {
    const err = await failure(
      users.json(mocked, {timeout: 100}, {method: 'GET', path: '/stalled'}),
    );
    expect(err.code).toBe('deadline_exceeded');
  });

  test('fails with canceled when its signal aborts it', async () => {
    const abort = new AbortController();
    setTimeout(() => abort.abort(), 50);
    const err = await failure(
      users.json(
        mocked,
        {signal: abort.signal, timeout: 2_000},
        {method: 'GET', path: '/slow'},
      ),
    );
    expect([err.code, err.status]).toEqual(['canceled', 0]);
  });

  test('sends through the fetch its client is given', async () => {
    const seen: string[] = [];
    const fetch = ((input: string | URL | Request, init?: RequestInit) => {
      seen.push(String(input));
      return globalThis.fetch(input, init);
    }) as typeof globalThis.fetch;
    await users.json({...mocked, fetch}, undefined, {
      method: 'GET',
      path: '/users/1',
    });
    expect(seen).toEqual([`${base}/users/1`]);
  });
});

describe('a service', () => {
  test('is looked up on the first call, carrying the Request Context', async () => {
    config.services = {users: `${base}/`};
    const looked = service('users');
    received.length = 0;
    const ctx = reqfields.withFields({tenant: 'acme'}, ROOT_CONTEXT);
    await withContext(ctx, () =>
      looked.json({}, undefined, {
        method: 'GET',
        path: '/users/1',
      }),
    );
    expect(received[0]?.path).toBe('/users/1');
    expect(
      Object.keys(received[0]?.headers ?? {}).some(h =>
        h.startsWith(reqfields.HEADER_PREFIX),
      ),
    ).toBe(true);
  });

  test('a client with its own base URL sends no Request Context', async () => {
    received.length = 0;
    const ctx = reqfields.withFields({tenant: 'acme'}, ROOT_CONTEXT);
    await withContext(ctx, () =>
      service('other').json(
        {baseUrl: `http://localhost:${srv.port}`},
        undefined,
        {
          method: 'GET',
          path: '/users/1',
        },
      ),
    );
    expect(
      Object.keys(received[0]?.headers ?? {}).some(h =>
        h.startsWith(reqfields.HEADER_PREFIX),
      ),
    ).toBe(false);
  });

  test('throws, as env.service does, when Encore knows no such service', async () => {
    config.services = {};
    const call = service('nope').json({}, undefined, {
      method: 'GET',
      path: '/',
    });
    await expect(call).rejects.not.toBeInstanceOf(CallError);
    await expect(
      service('nope').json({}, undefined, {method: 'GET', path: '/'}),
    ).rejects.toThrow('"nope"');
  });
});

describe('a GraphQL call', () => {
  test("returns the data's field", async () => {
    received.length = 0;
    const user = await users.graphql<{id: string}>(
      mocked,
      undefined,
      '/graphql',
      'query User($id: ID!) { user(id: $id) { id } }',
      {id: 'u1', skipped: undefined},
      'user',
    );
    expect(user).toEqual({id: 'u1'});
    expect(JSON.parse(received[0]?.body ?? '')).toEqual({
      query: 'query User($id: ID!) { user(id: $id) { id } }',
      variables: {id: 'u1'},
    });
  });

  test("fails with the first error's code, keeping them all", async () => {
    const err = await failure(
      users.graphql(mocked, undefined, '/graphql', 'query Fail { x }', {}, 'x'),
    );
    expect([err.code, err.status, err.message]).toEqual([
      'not_found',
      404,
      'no user; and more',
    ]);
    expect(err.graphqlErrors).toHaveLength(2);
  });

  test('fails with internal on a required field missing or null', async () => {
    const err = await failure(
      users.graphql(
        mocked,
        undefined,
        '/graphql',
        'query { me { id } }',
        {},
        'me',
        true,
      ),
    );
    expect([err.code, err.status]).toEqual(['internal', 0]);
    // One that may be null is.
    expect(
      await users.graphql(
        mocked,
        undefined,
        '/graphql',
        'query { me { id } }',
        {},
        'me',
      ),
    ).toBeNull();
  });
});

describe('CallError', () => {
  test('has the status its code is answered with', () => {
    const err = new CallError('permission_denied', 'nope');
    expect([err.name, err.status, err.message]).toEqual([
      'CallError',
      403,
      'nope',
    ]);
    expect(httpStatus('unauthenticated')).toBe(401);
  });

  test('is known from another copy of the package by its name and code', () => {
    const other = Object.assign(new Error('x'), {code: 'not_found'});
    Object.defineProperty(other, 'name', {value: 'CallError'});
    expect(other instanceof CallError).toBe(true);
    const wrongCode = Object.assign(new Error('x'), {code: 'nope'});
    Object.defineProperty(wrongCode, 'name', {value: 'CallError'});
    expect(wrongCode instanceof CallError).toBe(false);
    expect(new Error('x') instanceof CallError).toBe(false);
    expect(('CallError' as unknown) instanceof CallError).toBe(false);
  });
});

describe('a deadline', () => {
  test('makes what ended a call after it ran out deadline_exceeded, before its timer fires', () => {
    // As a service resetting the stream at the same deadline does, its
    // answer read before the timer's callback runs.
    const limit = deadline({timeout: 20}, undefined);
    const until = performance.now() + 30;
    while (performance.now() < until) {
      // The event loop is blocked: the timer cannot fire.
    }
    expect(limit.signal?.aborted).toBe(false);
    expect(limit.expired()).toBe(true);
    const err = limit.error(new Error('stream reset'), 'x', 'unavailable');
    expect(err.code).toBe('deadline_exceeded');
    limit.done();
  });
});

describe('unlessNotFound', () => {
  test("is the call's answer, or undefined when it fails with not_found", async () => {
    expect(await unlessNotFound(Promise.resolve(1))).toBe(1);
    expect(
      await unlessNotFound(Promise.reject(new CallError('not_found', 'none'))),
    ).toBeUndefined();
  });

  test('throws any other failure as it is', async () => {
    const denied = new CallError('permission_denied', 'nope');
    await expect(unlessNotFound(Promise.reject(denied))).rejects.toBe(denied);
    const other = new Error('x');
    await expect(unlessNotFound(Promise.reject(other))).rejects.toBe(other);
  });
});

describe('ResponseInfo', () => {
  test('captures status, headers, cookies, errors, and resets on reuse', async () => {
    const info = new ResponseInfo();
    const out = await users.json<{ok: boolean}>(
      mocked,
      {responseInfo: info},
      {method: 'POST', path: '/created'},
    );
    expect(out).toEqual({ok: true});
    expect(info.status).toBe(201);
    expect(info.headers.get('x-request-id')).toBe('req-123');
    expect(info.headers.getSetCookie()).toEqual([
      'sid=abc; Path=/; HttpOnly',
      'theme=dark',
    ]);

    // Reused on an error response: captures error status & headers, clears old headers.
    const err = await failure(
      users.json(
        mocked,
        {responseInfo: info},
        {method: 'GET', path: '/missing'},
      ),
    );
    expect(err.code).toBe('not_found');
    expect(info.status).toBe(404);
    expect(info.headers.get('x-err-id')).toBe('e-404');
    expect(info.headers.get('x-request-id')).toBeNull();

    // Reused on a GraphQL call.
    const gql = await users.graphql<{id: string}>(
      mocked,
      {responseInfo: info},
      '/graphql',
      'query User($id: ID!) { user(id: $id) { id } }',
      {id: 'u1'},
      'user',
    );
    expect(gql).toEqual({id: 'u1'});
    expect(info.status).toBe(200);
    expect(info.headers.get('content-type')).toContain('application/json');

    // Reused on a pre-send abort: resets to 0 and empty headers.
    const ac = new AbortController();
    ac.abort();
    await failure(
      users.json(
        mocked,
        {responseInfo: info, signal: ac.signal},
        {method: 'GET', path: '/created'},
      ),
    );
    expect(info.status).toBe(0);
    expect(info.headers.get('content-type')).toBeNull();
  });
});
