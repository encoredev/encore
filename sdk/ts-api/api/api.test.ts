import {describe, expect, test} from 'bun:test';
import {endpointInfo} from './api';
import {
  api,
  APIError,
  ErrCode,
  HandlerResponse,
  middleware,
  ResponseHeader,
  Service,
  type Cookie,
  type EndsWith,
  type Header,
  type IsEmail,
  type IsURL,
  type MatchesRegexp,
  type Max,
  type MaxLen,
  type Min,
  type MinLen,
  type Query,
  type StartsWith,
  type StreamIn,
  type StreamOut,
} from './mod';
import {targets} from './middleware';
import {isService} from './service';

describe('api()', () => {
  interface Params {
    id: number;
  }
  interface User {
    id: number;
    name: string;
  }

  test('is callable as its handler, always asynchronously', async () => {
    const get = api(
      {expose: true, method: 'GET', path: '/users/:id'},
      (p: Params): User => ({id: p.id, name: 'ada'}),
    );
    const out = get({id: 1});
    expect(out).toBeInstanceOf(Promise);
    expect(await out).toEqual({id: 1, name: 'ada'});
  });

  test('takes no argument for a handler without a request', async () => {
    const ping = api({}, async (): Promise<{ok: boolean}> => ({ok: true}));
    expect(await ping()).toEqual({ok: true});
  });

  test('carries its options and kind', () => {
    const opts = {
      expose: true,
      method: ['GET', 'POST'] as const,
      tags: {access: 'read'},
    };
    const ep = api(
      {...opts, method: [...opts.method]},
      async (_: Params) => undefined,
    );
    const info = endpointInfo(ep)!;
    expect(info.kind).toBe('typed');
    expect(info.options).toEqual({
      expose: true,
      method: ['GET', 'POST'],
      tags: {access: 'read'},
    });
    expect(Object.isFrozen(info.options)).toBe(true);
    expect(endpointInfo(() => 1)).toBeUndefined();
    expect(endpointInfo({})).toBeUndefined();
  });

  test('api.raw makes a raw endpoint', async () => {
    let called = false;
    const hook = api.raw({method: 'POST', path: '/hook'}, (_req, _resp) => {
      called = true;
    });
    expect(endpointInfo(hook)?.kind).toBe('raw');
    await hook(undefined as never, undefined as never);
    expect(called).toBe(true);
  });

  test('refuses what is no endpoint', () => {
    expect(() => api(undefined as never, async () => ({}))).toThrow(
      'the options must be an object',
    );
    expect(() => api({}, 'x' as never)).toThrow(
      'the handler must be a function',
    );
    expect(() => api.raw({}, undefined as never)).toThrow('api.raw');
  });

  test('types its calls', () => {
    const get = api({}, async (p: Params): Promise<User> => ({...p, name: ''}));
    // @ts-expect-error: the request is required.
    void (() => get());
    // @ts-expect-error: the request's fields are typed.
    void (() => get({id: 'x'}));
    const ping = api({}, async () => ({ok: true}));
    // @ts-expect-error: it takes nothing.
    void (() => ping({}));
  });
});

describe('APIError', () => {
  test('has the code, status and JSON of Encore errors', () => {
    const err = APIError.notFound('no such user');
    expect(err).toBeInstanceOf(Error);
    expect(err.name).toBe('APIError');
    expect(err.code).toBe(ErrCode.NotFound);
    expect(err.status).toBe(404);
    expect(JSON.stringify(err)).toBe(
      '{"code":"not_found","message":"no such user","details":null}',
    );
    const detailed = err.withDetails({id: 1});
    expect(detailed.toJSON()).toEqual({
      code: 'not_found' as ErrCode,
      message: 'no such user',
      details: {id: 1},
    });
  });

  test('maps every code to its status', () => {
    const statuses: Record<string, number> = {
      ok: 200,
      canceled: 499,
      unknown: 500,
      invalid_argument: 400,
      deadline_exceeded: 504,
      not_found: 404,
      already_exists: 409,
      permission_denied: 403,
      resource_exhausted: 429,
      failed_precondition: 400,
      aborted: 409,
      out_of_range: 400,
      unimplemented: 501,
      internal: 500,
      unavailable: 503,
      data_loss: 500,
      unauthenticated: 401,
    };
    for (const code of Object.values(ErrCode)) {
      expect([code, new APIError(code, '').status]).toEqual([
        code,
        statuses[code]!,
      ]);
    }
  });

  test('has a helper per code', () => {
    const cause = new Error('cause');
    expect(APIError.invalidArgument('x', cause).cause).toBe(cause);
    expect(APIError.unauthenticated('x').code).toBe(ErrCode.Unauthenticated);
    expect(APIError.permissionDenied('x').code).toBe(ErrCode.PermissionDenied);
    expect(APIError.unavailable('x').code).toBe(ErrCode.Unavailable);
  });
});

describe('Service', () => {
  test('takes options, or a name and options', () => {
    const mw = middleware(async (req, next) => next(req));
    const a = new Service({middlewares: [mw]});
    expect(a.name).toBeUndefined();
    expect(a.cfg.middlewares).toEqual([mw]);
    const b = new Service('users', {middlewares: [mw]});
    expect(b.name).toBe('users');
    expect(new Service().cfg).toEqual({});
    expect(isService(a) && isService(b)).toBe(true);
    expect(isService({cfg: {}})).toBe(false);
  });

  test('refuses middleware that is not', () => {
    expect(() => new Service({middlewares: [1 as never]})).toThrow(
      'middlewares[0] is not a middleware',
    );
  });
});

describe('middleware()', () => {
  test('keeps its options, frozen', () => {
    const mw = middleware({target: {expose: true}}, async (req, next) =>
      next(req),
    );
    expect(mw.options).toEqual({target: {expose: true}});
    expect(Object.isFrozen(mw.options)).toBe(true);
    const bare = middleware(async (req, next) => next(req));
    expect(bare.options).toBeUndefined();
  });

  test('targets endpoints by exposure, kind and tags', () => {
    const fn = async (req: any, next: any) => next(req);
    const ep = (
      expose: boolean,
      raw: boolean,
      tags: Record<string, string> = {},
    ) => ({
      expose,
      raw,
      tags,
    });
    expect(targets(middleware(fn), ep(false, false))).toBe(true);
    const exposed = middleware({target: {expose: true}}, fn);
    expect(targets(exposed, ep(true, false))).toBe(true);
    expect(targets(exposed, ep(false, false))).toBe(false);
    const raw = middleware({target: {isRaw: true}}, fn);
    expect(targets(raw, ep(false, true))).toBe(true);
    expect(targets(raw, ep(false, false))).toBe(false);
    const stream = middleware({target: {isStream: true}}, fn);
    expect(targets(stream, {...ep(false, false), stream: true})).toBe(true);
    expect(targets(stream, ep(false, false))).toBe(false);
    const tagged = middleware({target: {tags: {access: 'admin'}}}, fn);
    expect(targets(tagged, ep(false, false, {access: 'admin'}))).toBe(true);
    expect(targets(tagged, ep(false, false, {access: 'user'}))).toBe(false);
    expect(targets(tagged, ep(false, false, {}))).toBe(false);
    const hasKey = middleware({target: {tags: {auth: true}}}, fn);
    expect(targets(hasKey, ep(false, false, {auth: 'jwt'}))).toBe(true);
    expect(targets(hasKey, ep(false, false, {}))).toBe(false);
    expect(
      targets(middleware({target: {tags: {}}}, fn), ep(false, false)),
    ).toBe(true);
    const both = middleware(
      {target: {expose: true, tags: {access: 'admin', auth: true}}},
      fn,
    );
    expect(
      targets(both, ep(true, false, {access: 'admin', auth: 'jwt'})),
    ).toBe(true);
    expect(targets(both, ep(true, false, {access: 'admin'}))).toBe(false);
    expect(
      targets(both, ep(false, false, {access: 'admin', auth: 'jwt'})),
    ).toBe(false);
  });

  test('response headers set, add and delete whatever their case', () => {
    const h = new ResponseHeader();
    h.set('X-A', '1');
    h.add('x-a', '2');
    h.add('X-B', ['3', '4']);
    expect(h.headers).toEqual({'X-A': ['1', '2'], 'X-B': ['3', '4']});
    h.set('x-a', '5');
    expect(h.headers).toEqual({'X-B': ['3', '4'], 'x-a': '5'});
    h.delete('X-A');
    expect(h.headers).toEqual({'X-B': ['3', '4']});
    const resp = new HandlerResponse({a: 1});
    expect(resp.__internalHeaders()).toBeUndefined();
    resp.header.set('X', 'y');
    resp.status = 201;
    expect(resp.__internalHeaders()).toEqual({X: 'y'});
    expect(resp.status).toBe(201);
  });
});

// Markers are types: these must compile, and their values be usable as the
// types they mark.
describe('markers', () => {
  interface Request {
    locale?: Header<'Accept-Language'>;
    count: Header<number, 'X-Count'>;
    since?: Header<Date, 'X-Since'>;
    fields?: Query<string[]>;
    page: Query<number, 'p'> & Min<1> & Max<100>;
    q?: Query;
    session?: Cookie<'sid'>;
    visits?: Cookie<number, 'visits'>;
    name: string & MinLen<1> & MaxLen<10>;
    email: string & IsEmail;
    site: string & IsURL;
    code: string & StartsWith<'a'> & EndsWith<'z'> & MatchesRegexp<'^a.*z$'>;
  }

  test('accept and give their values', () => {
    const r: Request = {
      locale: 'sv',
      count: 3,
      since: new Date(0),
      fields: ['a'],
      page: 2,
      q: 'x',
      session: 'abc',
      visits: 1,
      name: 'ada',
      email: 'a@b.c',
      site: 'https://x',
      code: 'abz',
    };
    const s: string = r.locale!;
    const n: number = r.count + r.page;
    const d: Date = r.since!;
    const f: string[] = r.fields!;
    expect([s, n, d.getTime(), f]).toEqual(['sv', 5, 0, ['a']]);
    // @ts-expect-error: a number header holds numbers.
    const bad: Request['count'] = 'x';
    void bad;
  });
});

describe('api.stream…()', () => {
  interface Who {
    name: string;
  }
  interface Post {
    text: string;
  }
  interface Said {
    by: string;
  }
  async function* posts(...texts: string[]) {
    for (const text of texts) yield {text};
  }
  const streamIn = (...texts: string[]): StreamIn<Post> => ({
    recv: () => Promise.reject(new Error('unused')),
    [Symbol.asyncIterator]: () => posts(...texts),
  });

  // Every form is also one for the compiler to check.
  const inOut = api.streamInOut<Post, Said>({}, async stream => {
    for await (const {text} of stream) await stream.send({by: text});
  });
  const inOutWho = api.streamInOut<Who, Post, Said>({}, async (who, stream) => {
    for await (const {text} of stream) await stream.send({by: who.name + text});
  });
  const out = api.streamOut<Said>({path: '/out'}, async stream => {
    await stream.send({by: 'me'});
    await stream.close();
  });
  const outWho = api.streamOut<Who, Said>({}, async (who, stream) => {
    await stream.send({by: who.name});
  });
  const taken = api.streamIn<Post>({}, async stream => {
    for await (const _ of stream);
  });
  // Two type arguments are the messages and the response to the compiler,
  // unless the handler annotates its parameters.
  const takenWho = api.streamIn<Who, Post>(
    {},
    async (_who: Who, stream: StreamIn<Post>) => {
      for await (const _ of stream);
    },
  );
  const takenVoid = api.streamIn<Who, Post, void>({}, async (_who, stream) => {
    for await (const _ of stream);
  });
  const answered = api.streamIn<Post, Said>({}, async stream => {
    let by = '';
    for await (const {text} of stream) by += text;
    return {by};
  });
  const answeredWho = api.streamIn<Who, Post, Said>({}, async (who, stream) => {
    let by = who.name;
    for await (const {text} of stream) by += text;
    return {by};
  });

  test('can be called with a stream of the test', async () => {
    const sent: Said[] = [];
    const sink: StreamOut<Said> = {
      send: async msg => void sent.push(msg),
      close: async () => {},
    };
    await inOut({...streamIn('a'), ...sink});
    await inOutWho({name: 'b'}, {...streamIn('c'), ...sink});
    await out(sink);
    await outWho({name: 'd'}, sink);
    expect(sent.map(s => s.by)).toEqual(['a', 'bc', 'me', 'd']);
    expect(await taken(streamIn('a'))).toBeUndefined();
    expect(await takenWho({name: 'a'}, streamIn('a'))).toBeUndefined();
    expect(await takenVoid({name: 'a'}, streamIn('a'))).toBeUndefined();
    expect(await answered(streamIn('a', 'b'))).toEqual({by: 'ab'});
    expect(await answeredWho({name: 'x'}, streamIn('y'))).toEqual({by: 'xy'});
  });

  test('are marked with their direction', () => {
    const direction = (v: unknown) => endpointInfo(v)?.direction;
    expect([inOut, out, answered].map(direction)).toEqual([
      'inout',
      'out',
      'in',
    ]);
    expect(endpointInfo(out)?.kind).toBe('stream');
    expect(() => api.streamOut({}, null as any)).toThrow('api.streamOut');
  });
});
