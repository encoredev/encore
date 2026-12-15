import {afterAll, beforeAll, describe, expect, spyOn, test} from 'bun:test';
import {
  ROOT_CONTEXT,
  SpanKind,
  SpanStatusCode,
  trace,
  type Attributes,
  type AttributeValue,
  type Context,
  type Span,
  type SpanContext,
  type SpanOptions,
  type SpanStatus,
  type Tracer,
  type TracerProvider,
} from '@opentelemetry/api';
import {
  activeContext,
  withContext,
} from '@encore.dev/sdk/internal/otel/context';
import {Field} from '@encore.dev/sdk/reqctx';
import {
  api,
  APIError,
  currentRequest,
  HandlerResponse,
  middleware,
  Service,
} from '../mod';
import type {EndpointEntry, ServeOptions} from './descriptor';

// The SDK's runtime, which serve() starts, reads its runtime config from the
// process's environment, which Bun's process.env does not write to: the suite
// runs in a child process started with it.
const CHILD = 'ENCORE_API_SERVE_TEST_CHILD';
const child = process.env[CHILD] === '1';

function runtimeConfig(): string {
  return JSON.stringify({
    environment: {app_id: 'app-id'},
    deployment: {
      hosted_services: [
        {
          name: 'svc',
          routes: [
            {
              path: '/users/{id}',
              methods: ['GET'],
              endpoint: {
                name: 'users',
                recording: {
                  redaction: {
                    path_params: ['id'],
                    query: ['token'],
                  },
                },
              },
            },
          ],
        },
      ],
    },
  });
}

test.if(!child)(
  'serve(), in a process with a runtime config',
  () => {
    const config = runtimeConfig();
    const proc = Bun.spawnSync({
      cmd: [process.execPath, 'test', import.meta.path],
      cwd: import.meta.dir,
      env: {
        ...process.env,
        [CHILD]: '1',
        ENCORE_RUNTIME_CONFIG: config,
        ENCORE_LISTEN_ADDR: '127.0.0.1:0',
      },
    });
    const output = proc.stdout.toString() + proc.stderr.toString();
    if (proc.exitCode !== 0) throw new Error(output);
    expect(output).toMatch(/\b0 fail\b/);
  },
  60_000,
);

// A service that is not under test: it shuts down on SIGTERM.
const drainScript = `
  import { api } from ${JSON.stringify(`${import.meta.dir}/../mod.ts`)};
  import { serve } from ${JSON.stringify(`${import.meta.dir}/mod.ts`)};
  const slow = api({}, async () => {
    console.log("in flight");
    await new Promise((r) => setTimeout(r, 300));
    return { done: true };
  });
  const served = await serve({
    service: "s",
    endpoints: [{ value: slow, name: "slow", raw: false, methods: ["GET"], path: "/slow",
      expose: false, tags: {}, sensitive: false, request: [], response: { headers: [] } }],
  });
  console.log("port " + served.port);
`;

// Windows has no SIGTERM to send, and the Ctrl-Break it can send a child
// ends a Bun process whatever it listens for.
test.if(!child && process.platform !== 'win32')(
  'on SIGTERM, answers the requests in flight, then exits',
  async () => {
    const proc = Bun.spawn({
      cmd: [process.execPath, '-e', drainScript],
      env: {
        ...process.env,
        NODE_ENV: 'production',
        ENCORE_LOG: 'off',
        ENCORE_RUNTIME_CONFIG: runtimeConfig(),
        ENCORE_LISTEN_ADDR: '127.0.0.1:0',
      },
      stdout: 'pipe',
      stderr: 'pipe',
    });
    const reader = proc.stdout.getReader();
    let out = '';
    const waitFor = async (re: RegExp): Promise<RegExpExecArray> => {
      for (;;) {
        const m = re.exec(out);
        if (m) return m;
        const {value, done} = await reader.read();
        if (done) throw new Error(`exited early: ${out}`);
        out += new TextDecoder().decode(value);
      }
    };
    const port = (await waitFor(/port (\d+)/))[1];
    const pending = fetch(`http://127.0.0.1:${port}/slow`);
    await waitFor(/in flight/);
    proc.kill('SIGTERM');
    const res = await pending;
    expect(res.status).toBe(200);
    expect(await res.json()).toEqual({done: true});
    expect(await proc.exited).toBe(0);
  },
  30_000,
);

const {serve, setTracerProviderForTesting} = child
  ? await import('./mod')
  : ({} as typeof import('./mod'));
// Importing it starts the runtime, which the parent has no config for: a test
// runner's process without one would ask the Encore daemon for one.
const {CallError} = child
  ? await import('@encore.dev/sdk/clients')
  : ({} as typeof import('@encore.dev/sdk/clients'));

// --- a tracer that records spans in memory ---

class RecordedSpan implements Span {
  attributes: Attributes = {};
  status: SpanStatus = {code: SpanStatusCode.UNSET};
  exceptions: unknown[] = [];
  ended = false;
  constructor(
    public name: string,
    public kind: SpanKind,
    public parent: SpanContext | undefined,
    private ctx: SpanContext,
    attrs: Attributes | undefined,
  ) {
    Object.assign(this.attributes, attrs);
  }
  spanContext(): SpanContext {
    return this.ctx;
  }
  setAttribute(key: string, value: AttributeValue): this {
    this.attributes[key] = value;
    return this;
  }
  setAttributes(attrs: Attributes): this {
    Object.assign(this.attributes, attrs);
    return this;
  }
  addEvent(): this {
    return this;
  }
  addLink(): this {
    return this;
  }
  addLinks(): this {
    return this;
  }
  setStatus(status: SpanStatus): this {
    this.status = status;
    return this;
  }
  updateName(name: string): this {
    this.name = name;
    return this;
  }
  end(): void {
    this.ended = true;
  }
  isRecording(): boolean {
    return this.ctx.traceFlags === 1;
  }
  recordException(e: unknown): void {
    this.exceptions.push(e);
  }
}

const spans: RecordedSpan[] = [];
let nextId = 1;
const tracer: Tracer = {
  startSpan(name: string, options: SpanOptions = {}, ctx?: Context): Span {
    const parent = ctx ? trace.getSpanContext(ctx) : undefined;
    const id = (nextId++).toString(16).padStart(16, '0');
    const span = new RecordedSpan(
      name,
      options.kind ?? SpanKind.INTERNAL,
      parent,
      {
        traceId: parent?.traceId ?? 'f'.repeat(32),
        spanId: id,
        traceFlags: parent?.traceFlags ?? 1,
      },
      options.attributes,
    );
    spans.push(span);
    return span;
  },
  startActiveSpan(): never {
    throw new Error('unused');
  },
};
const provider: TracerProvider = {
  getTracer(name) {
    expect(name).toBe('encore.sdk');
    return tracer;
  },
};

/** The last span named `name`, once ended. */
async function spanNamed(name: string): Promise<RecordedSpan> {
  for (let i = 0; i < 50; i++) {
    for (let j = spans.length - 1; j >= 0; j--) {
      const s = spans[j]!;
      if (s.name === name && s.ended) return s;
    }
    await new Promise(r => setTimeout(r, 5));
  }
  throw new Error(`no ended span ${name}: ${spans.map(s => s.name)}`);
}

/** The message of the error `res` answered with. */
async function errorMessage(res: Response): Promise<string> {
  return ((await res.json()) as {message: string}).message;
}

// --- the service ---

interface User {
  id: number;
  name: string;
  born?: Date;
  etag?: string;
}

const order: string[] = [];
const outer = middleware(async (req, next) => {
  order.push(`outer ${req.requestMeta.api.endpoint}`);
  req.data.seen = 'outer';
  const resp = await next(req);
  resp.header.set('X-Outer', '1');
  return resp;
});
const exposedOnly = middleware({target: {expose: true}}, async (req, next) => {
  order.push(`exposed ${req.requestMeta.api.endpoint}`);
  return next(req);
});
const rawOnly = middleware({target: {isRaw: true}}, async (req, next) => {
  order.push(`raw ${req.rawRequest?.url}`);
  return next(req);
});
const tagged = middleware({target: {tags: {mode: 'short'}}}, async () => {
  const resp = new HandlerResponse({short: true});
  resp.status = 202;
  return resp;
});
const creator = middleware({target: {tags: {op: 'create'}}}, async (req, next) => {
  const resp = await next(req);
  resp.status = 201;
  return resp;
});

const requestUser = Field.named<{id: string}>('user');

let seenInHandler: unknown;
const getUser = api(
  {expose: true, method: 'GET', path: '/users/:id'},
  async (p: {
    id: number;
    fields?: string[];
    locale?: string;
  }): Promise<User> => {
    seenInHandler = {
      call: currentRequest(),
      span: trace.getSpan(activeContext())?.spanContext().spanId,
      user: requestUser.get(),
    };
    if (p.id === 0) throw APIError.notFound('no such user');
    if (p.id === 13) throw new Error('database exploded');
    if (p.id === 7) throw new CallError('not_found', 'no such product');
    if (p.id === 8) {
      // As a call that got no answer fails.
      throw new CallError(
        'unavailable',
        'GET http://10.0.0.7:8080/products: connection refused',
        {status: 0},
      );
    }
    return {
      id: p.id,
      name: p.locale === 'sv' ? `användare ${p.fields?.join(',')}` : 'user',
      born: new Date(Date.UTC(2000, 0, 2)),
      etag: `v${p.id}`,
    };
  },
);

let created: unknown;
const createUser = api(
  {method: 'POST', path: '/users', tags: {op: 'create'}},
  async (p: {name: string; born: Date; token?: string}): Promise<void> => {
    created = p;
  },
);
const ping = api({}, async () => ({pong: true}));
const short = api({tags: {mode: 'short'}}, async () => ({never: true}));
const hook = api.raw({method: 'POST', path: '/hook'}, async (req, res) => {
  const chunks: Buffer[] = [];
  for await (const c of req) chunks.push(c as Buffer);
  res.setHeader('Content-Type', 'text/plain');
  res.end(`got ${Buffer.concat(chunks).toString()}`);
});
// Answers without reading the body.
const rawIgnore = api.raw(
  {method: 'POST', path: '/raw-ignore', bodyLimit: 16},
  async (_req, res) => {
    setTimeout(() => res.end('ignored'), 50);
  },
);
const rawUpload = api.raw(
  {method: 'POST', path: '/raw-upload', bodyLimit: 16},
  async (req, res) => {
    let size = 0;
    for await (const c of req) size += (c as Buffer).length;
    res.end(`got ${size}`);
  },
);
const rawFail = api.raw({path: '/raw-fail'}, async () => {
  throw APIError.permissionDenied('nope');
});

const userSchema = {
  type: 'object',
  properties: {
    id: {type: 'integer', minimum: 0},
    fields: {type: 'array', items: {type: 'string'}},
    locale: {type: 'string'},
  },
  required: ['id'],
};

function entry(
  e: Partial<EndpointEntry> & Pick<EndpointEntry, 'value' | 'name'>,
): EndpointEntry {
  return {
    raw: false,
    methods: ['POST'],
    path: `/svc.${e.name}`,
    expose: false,
    tags: {},
    sensitive: false,
    request: [],
    response: {headers: []},
    ...e,
  };
}

// Status codes, cookies, body limits and wildcards.
const createdWithStatus = api({}, async () => ({id: 'c1', status: 201}));
const plainStatus = api({}, async () => ({id: 'p', status: 0}));
const login = api({}, async () => ({
  session: {
    value: 's3cr3t',
    httpOnly: true,
    secure: true,
    path: '/',
    maxAge: 3600,
    sameSite: 'Strict',
  },
  theme: 'dark',
  empty: '',
  name: 'grace',
}));
const tag = api({}, async (p: {meta: Record<string, unknown>}) => ({
  admin: 'admin' in p.meta,
  keys: Object.keys(p.meta),
}));
const SEEN = new Date(Date.UTC(2026, 0, 2, 15, 4, 5));
const remember = api({}, async () => ({
  token: 'abc+/==',
  seen: SEEN,
  note: 'a b;c%',
}));
const recall = api(
  {},
  async (p: {token: string; seen: Date; note: string}) => ({
    token: p.token,
    seen: p.seen.toISOString(),
    note: p.note,
  }),
);
const upload = api({}, async (p: {data: string}) => p);
const file = api({}, async (p: {rest: string}) => ({
  rest: p.rest,
  tag: currentRequest()?.headers['x-file-tag'],
}));
// eslint-disable-next-line @typescript-eslint/no-empty-object-type
const emptyRequest = api({}, async (p: {}) => ({got: p}));

const featureEndpoints: EndpointEntry[] = [
  entry({
    value: emptyRequest,
    name: 'emptyRequest',
    // A request type without fields: an encoding with nothing in it.
    request: [{methods: ['POST'], params: []}],
  }),
  entry({
    value: createdWithStatus,
    name: 'created',
    response: {headers: [], status: 'status'},
  }),
  entry({
    value: plainStatus,
    name: 'plainStatus',
    response: {headers: [], status: 'status'},
  }),
  entry({
    value: login,
    name: 'login',
    response: {
      headers: [],
      cookies: [
        {field: 'session', name: 'session'},
        {field: 'theme', name: 'theme'},
        {field: 'empty', name: 'empty'},
      ],
    },
  }),
  entry({
    value: remember,
    name: 'remember',
    response: {
      headers: [],
      cookies: [
        {field: 'token', name: 'token'},
        {field: 'seen', name: 'seen'},
        {field: 'note', name: 'note'},
      ],
    },
  }),
  entry({
    value: recall,
    name: 'recall',
    request: [
      {
        methods: ['POST'],
        params: [
          {
            field: 'token',
            name: 'token',
            location: 'cookie',
            schema: {type: 'string'},
            optional: false,
          },
          {
            field: 'seen',
            name: 'seen',
            location: 'cookie',
            schema: {
              type: 'string',
              format: 'date-time',
              'x-encore-date': true,
            },
            optional: false,
          },
          {
            field: 'note',
            name: 'note',
            location: 'cookie',
            schema: {type: 'string'},
            optional: false,
          },
        ],
        schema: {
          type: 'object',
          properties: {
            token: {type: 'string'},
            seen: {type: 'string', format: 'date-time', 'x-encore-date': true},
            note: {type: 'string'},
          },
          required: ['token', 'seen', 'note'],
        },
      },
    ],
  }),
  entry({
    value: tag,
    name: 'tag',
    request: [
      {
        methods: ['POST'],
        params: [],
        schema: {
          type: 'object',
          properties: {meta: {type: 'object', additionalProperties: {}}},
          required: ['meta'],
        },
      },
    ],
  }),
  entry({
    value: upload,
    name: 'upload',
    bodyLimit: 16,
    request: [
      {
        methods: ['POST'],
        params: [],
        schema: {
          type: 'object',
          properties: {data: {type: 'string'}},
          required: ['data'],
        },
      },
    ],
  }),
  entry({
    value: file,
    name: 'file',
    methods: ['GET'],
    path: '/files/{*rest}',
    request: [
      {
        methods: ['GET'],
        params: [
          {
            field: 'rest',
            name: 'rest',
            location: 'path',
            schema: {type: 'string'},
            optional: false,
          },
        ],
        schema: {
          type: 'object',
          properties: {rest: {type: 'string'}},
          required: ['rest'],
        },
      },
    ],
  }),
];

const endpoints: EndpointEntry[] = [
  ...featureEndpoints,
  entry({
    value: getUser,
    name: 'getUser',
    methods: ['GET'],
    path: '/users/{id}',
    expose: true,
    request: [
      {
        methods: ['GET'],
        params: [
          {
            field: 'id',
            name: 'id',
            location: 'path',
            schema: {type: 'integer'},
            optional: false,
          },
          {
            field: 'fields',
            name: 'fields',
            location: 'query',
            schema: {type: 'array', items: {type: 'string'}},
            optional: true,
          },
          {
            field: 'locale',
            name: 'Accept-Language',
            location: 'header',
            schema: {type: 'string'},
            optional: true,
          },
        ],
        schema: userSchema,
      },
    ],
    response: {headers: [{field: 'etag', name: 'ETag'}]},
  }),
  entry({
    value: createUser,
    name: 'createUser',
    path: '/users',
    tags: {op: 'create'},
    request: [
      {
        methods: ['POST'],
        params: [
          {
            field: 'token',
            name: 'X-Token',
            location: 'header',
            schema: {type: 'string'},
            optional: true,
          },
        ],
        schema: {
          type: 'object',
          properties: {
            name: {type: 'string', minLength: 2},
            born: {$ref: '#/$defs/Born'},
            token: {type: 'string'},
          },
          required: ['name', 'born'],
          $defs: {
            Born: {type: 'string', format: 'date-time', 'x-encore-date': true},
          },
        },
      },
    ],
  }),
  entry({value: ping, name: 'ping', methods: ['GET', 'POST']}),
  entry({value: short, name: 'short', methods: ['GET'], tags: {mode: 'short'}}),
  entry({
    value: hook,
    name: 'hook',
    raw: true,
    path: '/hook',
    request: [],
    response: undefined,
  }),
  entry({
    value: rawIgnore,
    name: 'rawIgnore',
    raw: true,
    path: '/raw-ignore',
    bodyLimit: 16,
    request: [],
    response: undefined,
  }),
  entry({
    value: rawUpload,
    name: 'rawUpload',
    raw: true,
    path: '/raw-upload',
    bodyLimit: 16,
    request: [],
    response: undefined,
  }),
  entry({
    value: rawFail,
    name: 'rawFail',
    raw: true,
    methods: ['GET'],
    path: '/raw-fail',
    request: [],
    response: undefined,
  }),
];

describe.if(child)('serve()', () => {
  let base: string;
  let close: () => Promise<void>;

  beforeAll(async () => {
    setTracerProviderForTesting(provider);
    const served = await serve({
      service: 'svc',
      definition: new Service('svc', {
        middlewares: [outer, exposedOnly, rawOnly, tagged, creator],
      }),
      endpoints,
    });
    base = `http://127.0.0.1:${served.port}`;
    close = served.close;
  });

  afterAll(async () => {
    await close?.();
    setTracerProviderForTesting(undefined);
  });

  describe('status codes, cookies, body limits and wildcards', () => {
    test('a status code field sets the status and leaves the body', async () => {
      const res = await fetch(`${base}/svc.created`, {method: 'POST'});
      expect(res.status).toBe(201);
      expect(await res.json()).toEqual({id: 'c1'});
      const plain = await fetch(`${base}/svc.plainStatus`, {method: 'POST'});
      expect(plain.status).toBe(200);
    });

    test('cookie fields set cookies with their options', async () => {
      const res = await fetch(`${base}/svc.login`, {method: 'POST'});
      expect(res.status).toBe(200);
      const cookies = res.headers.getSetCookie();
      expect(cookies).toEqual([
        'session=s3cr3t; Path=/; Max-Age=3600; Secure; HttpOnly; SameSite=Strict',
        'theme=dark',
      ]);
      expect(await res.json()).toEqual({name: 'grace'});
    });

    test('a body member named __proto__ is a member, as JSON.parse makes it', async () => {
      const res = await fetch(`${base}/svc.tag`, {
        method: 'POST',
        body: '{"meta":{"__proto__":{"admin":true}}}',
      });
      expect(res.status).toBe(200);
      expect(await res.json()).toEqual({admin: false, keys: ['__proto__']});
    });

    test('a cookie a response sets reads back the same', async () => {
      const set = await fetch(`${base}/svc.remember`, {method: 'POST'});
      const cookies = set.headers.getSetCookie();
      // As Go's net/http sends them, but for what a cookie cannot hold.
      expect(cookies).toEqual([
        'token=abc+/==',
        'seen=2026-01-02T15:04:05.000Z',
        'note=a%20b%3Bc%25',
      ]);
      const res = await fetch(`${base}/svc.recall`, {
        method: 'POST',
        headers: {cookie: cookies.join('; ')},
      });
      expect(res.status).toBe(200);
      expect(await res.json()).toEqual({
        token: 'abc+/==',
        seen: SEEN.toISOString(),
        note: 'a b;c%',
      });
    });

    test('a body over its limit is refused', async () => {
      const ok = await fetch(`${base}/svc.upload`, {
        method: 'POST',
        body: '{"data":"ok"}',
      });
      expect(ok.status).toBe(200);
      const big = await fetch(`${base}/svc.upload`, {
        method: 'POST',
        body: JSON.stringify({data: 'x'.repeat(64)}),
      });
      expect(big.status).toBe(413);
      const err = (await big.json()) as {code: string; message: string};
      expect(err.code).toBe('invalid_argument');
      expect(err.message).toContain('limit of 16 bytes');
    });

    test('a request type without fields is an empty object', async () => {
      const res = await fetch(`${base}/svc.emptyRequest`, {method: 'POST'});
      expect(res.status).toBe(200);
      expect(await res.json()).toEqual({got: {}});
    });

    test('a wildcard takes the rest of the path', async () => {
      const res = await fetch(`${base}/files/a/b/c%20d.txt`);
      expect(res.status).toBe(200);
      expect(await res.json()).toEqual({rest: 'a/b/c d.txt'});
    });

    test('a path-only request still exposes headers to the handler', async () => {
      const res = await fetch(`${base}/files/report.txt`, {
        headers: {'X-File-Tag': 'notes'},
      });
      expect(await res.json()).toEqual({rest: 'report.txt', tag: 'notes'});
    });

    test("Encore's own headers are no field's", async () => {
      await expect(
        serve({
          service: 'bad',
          endpoints: [
            entry({
              value: ping,
              name: 'ping',
              response: {headers: [{field: 'trace', name: 'X-Encore-Trace'}]},
            }),
          ],
        }),
      ).rejects.toThrow(
        'headers starting with "X-Encore-" are reserved for Encore',
      );
    });
  });

  describe('typed endpoints', () => {
    test('decode the request and write the response', async () => {
      order.length = 0;
      const res = await fetch(`${base}/users/42?fields=a&fields=b`, {
        headers: {'Accept-Language': 'sv'},
      });
      expect(res.status).toBe(200);
      expect(res.headers.get('content-type')).toBe('application/json');
      expect(res.headers.get('etag')).toBe('v42');
      expect(res.headers.get('x-outer')).toBe('1');
      expect(await res.json()).toEqual({
        id: 42,
        name: 'användare a,b',
        born: '2000-01-02T00:00:00.000Z',
      });
      expect(order).toEqual(['outer getUser', 'exposed getUser']);
    });

    test('give the handler its call and span', async () => {
      await fetch(`${base}/users/7`);
      const {call, span} = seenInHandler as {call: any; span: string};
      expect(call.api).toEqual({
        service: 'svc',
        endpoint: 'getUser',
        raw: false,
        tags: {},
      });
      expect(call.pathParams).toEqual({id: '7'});
      expect(call.parsedPayload).toEqual({id: 7});
      expect(call.middlewareData).toEqual({seen: 'outer'});
      expect(span).toBe(
        (await spanNamed('GET /users/{id}')).spanContext().spanId,
      );
    });

    test('make Date fields Dates, and keep headers from the body', async () => {
      const res = await fetch(`${base}/users`, {
        method: 'POST',
        headers: {'X-Token': 'real'},
        body: JSON.stringify({
          name: 'ada',
          born: '1815-12-10T00:00:00Z',
          token: 'spoofed',
        }),
      });
      expect(res.status).toBe(201);
      expect(await res.text()).toBe('');
      const p = created as {name: string; born: Date; token: string};
      expect(p.born).toBeInstanceOf(Date);
      expect(p.born.toISOString()).toBe('1815-12-10T00:00:00.000Z');
      expect(p.token).toBe('real');
    });

    test('answer a request that fails validation with invalid_argument', async () => {
      let res = await fetch(`${base}/users/-1`);
      expect(res.status).toBe(400);
      expect(await res.json()).toEqual({
        code: 'invalid_argument',
        message: 'the path parameter "id": must be at least 0',
        details: null,
      });

      res = await fetch(`${base}/users/abc`);
      expect(await errorMessage(res)).toBe(
        'the path parameter "id": "abc" is not an integer',
      );

      res = await fetch(`${base}/users`, {
        method: 'POST',
        body: '{"name": "a", "born": "never"}',
      });
      expect(res.status).toBe(400);
      expect(await errorMessage(res)).toBe(
        'the field `name`: must be at least 2 characters long',
      );

      res = await fetch(`${base}/users`, {
        method: 'POST',
        body: '{"name": "ab", "born": "never"}',
      });
      expect(await errorMessage(res)).toContain(
        'the field `born`: "never" is not a date and time',
      );

      res = await fetch(`${base}/users`, {method: 'POST', body: 'nope'});
      expect(await errorMessage(res)).toContain(
        'the request body: is not valid JSON',
      );
    });

    test('answer an APIError with its code', async () => {
      const res = await fetch(`${base}/users/0`);
      expect(res.status).toBe(404);
      expect(res.headers.get('x-outer')).toBeNull();
      expect(await res.json()).toEqual({
        code: 'not_found',
        message: 'no such user',
        details: null,
      });
    });

    test("answer a failed call as internal: its code is the other service's", async () => {
      for (const id of [7, 8]) {
        const res = await fetch(`${base}/users/${id}`);
        expect(res.status).toBe(500);
        expect(await res.json()).toEqual({
          code: 'internal',
          message: 'an internal error occurred',
          details: null,
        });
      }
    });

    test('answer any other error as internal, telling nothing', async () => {
      const res = await fetch(`${base}/users/13`);
      expect(res.status).toBe(500);
      expect(await res.json()).toEqual({
        code: 'internal',
        message: 'an internal error occurred',
        details: null,
      });
      const span = await spanNamed('GET /users/{id}');
      expect(span.attributes['http.response.status_code']).toBe(500);
      expect(span.attributes['error.type']).toBe('500');
      expect(span.status).toEqual({
        code: SpanStatusCode.ERROR,
        message: 'database exploded',
      });
      expect((span.exceptions[0] as Error).message).toBe('database exploded');
    });

    test('without a request, take nothing, on each of their methods', async () => {
      for (const method of ['GET', 'POST']) {
        const res = await fetch(`${base}/svc.ping`, {
          method,
          body: method === 'POST' ? 'ignored' : undefined,
        });
        expect([method, res.status, await res.json()]).toEqual([
          method,
          200,
          {pong: true},
        ]);
      }
    });

    test('answer HEAD as GET, without a body', async () => {
      const res = await fetch(`${base}/users/5`, {method: 'HEAD'});
      expect(res.status).toBe(200);
      expect(res.headers.get('etag')).toBe('v5');
      expect(await res.text()).toBe('');
    });
  });

  describe('middleware', () => {
    test("may answer in the endpoint's place", async () => {
      const res = await fetch(`${base}/svc.short`);
      expect(res.status).toBe(202);
      expect(await res.json()).toEqual({short: true});
    });

    test('targets raw endpoints, and sees their request', async () => {
      order.length = 0;
      const res = await fetch(`${base}/hook`, {method: 'POST', body: 'hello'});
      expect(res.status).toBe(200);
      expect(await res.text()).toBe('got hello');
      expect(order).toEqual(['outer hook', 'raw /hook']);
    });
  });

  describe('raw endpoints', () => {
    test('hold a body to their limit, as typed ones do', async () => {
      const post = (body: string | ReadableStream<Uint8Array>) =>
        fetch(`${base}/raw-upload`, {method: 'POST', body, duplex: 'half'});
      const ok = await post('0123456789');
      expect(await ok.text()).toBe('got 10');
      const tooLarge = {
        code: 'invalid_argument',
        message:
          "the request body is larger than the endpoint's limit of 16 bytes",
        details: null,
      };
      // Said up front, in Content-Length.
      const declared = await post('x'.repeat(100));
      expect(declared.status).toBe(413);
      expect(await declared.json()).toEqual(tooLarge);
      // Found out as it arrives.
      const streamed = await post(
        new ReadableStream({
          start(c) {
            for (let i = 0; i < 10; i++)
              c.enqueue(new TextEncoder().encode('0123456789'));
            c.close();
          },
        }),
      );
      expect(streamed.status).toBe(413);
      expect(await streamed.json()).toEqual(tooLarge);
    });

    test('refuse a body over their limit that the handler never reads', async () => {
      const streamed = await fetch(`${base}/raw-ignore`, {
        method: 'POST',
        body: new ReadableStream({
          start(c) {
            for (let i = 0; i < 10; i++)
              c.enqueue(new TextEncoder().encode('0123456789'));
            c.close();
          },
        }),
        duplex: 'half',
      });
      expect(streamed.status).toBe(413);
      await streamed.text();
      // The service is still up.
      const ok = await fetch(`${base}/raw-ignore`, {method: 'POST', body: 'x'});
      expect(await ok.text()).toBe('ignored');
    });

    test('answer an APIError thrown before answering', async () => {
      const res = await fetch(`${base}/raw-fail`);
      expect(res.status).toBe(403);
      expect(await res.json()).toEqual({
        code: 'permission_denied',
        message: 'nope',
        details: null,
      });
    });
  });

  describe('routing', () => {
    test('answers a request no endpoint takes with not_found', async () => {
      let res = await fetch(`${base}/nope`);
      expect(res.status).toBe(404);
      expect(await res.json()).toEqual({
        code: 'not_found',
        message: 'no endpoint in service svc handles GET /nope',
        details: null,
      });
      res = await fetch(`${base}/users/1`, {method: 'DELETE'});
      expect(res.status).toBe(404);
      expect(await errorMessage(res)).toContain('allowed methods: GET');
      expect(
        (await spanNamed('DELETE')).attributes['http.response.status_code'],
      ).toBe(404);
    });
  });

  describe('spans', () => {
    test('skip HTTP redaction for a non-recording span and still propagate it', async () => {
      const {Redactor} = await import('@encore.dev/sdk/redaction');
      const redact = spyOn(Redactor.prototype, 'http');
      try {
        const response = await fetch(
          `${base}/users/42?token=synthetic-secret`,
          {
            headers: {
              traceparent:
                '00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-00',
            },
          },
        );
        expect(response.status).toBe(200);
        const span = await spanNamed('GET /users/{id}');
        expect(span.isRecording()).toBe(false);
        expect(redact).not.toHaveBeenCalled();
        expect(span.attributes).toEqual({});
        expect(span.spanContext().traceId).toBe(
          '0af7651916cd43dd8448eb211c80319c',
        );
        expect((seenInHandler as {span: string}).span).toBe(
          span.spanContext().spanId,
        );
      } finally {
        redact.mockRestore();
      }
    });

    test('are servers, named after the route, continuing the trace', async () => {
      await fetch(`${base}/users/42?token=synthetic-secret`, {
        headers: {
          traceparent:
            '00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01',
          'User-Agent': 'test',
        },
      });
      const span = await spanNamed('GET /users/{id}');
      expect(span.kind).toBe(SpanKind.SERVER);
      expect(span.parent?.traceId).toBe('0af7651916cd43dd8448eb211c80319c');
      expect(span.parent?.spanId).toBe('b7ad6b7169203331');
      expect(span.attributes).toMatchObject({
        'http.request.method': 'GET',
        'http.route': '/users/{id}',
        'url.path': '/users/REDACTED',
        'url.scheme': 'http',
        'server.address': '127.0.0.1',
        'http.response.status_code': 200,
      });
      expect(JSON.stringify(span.attributes)).not.toContain('synthetic-secret');
      expect(span.attributes['url.query']).toBe('token=REDACTED');
      expect(span.attributes['user_agent.original']).toBe('test');
      expect(span.status.code).toBe(SpanStatusCode.UNSET);
      const call = (seenInHandler as {call: any}).call;
      expect(call.trace).toEqual({
        traceId: '0af7651916cd43dd8448eb211c80319c',
        spanId: 'b7ad6b7169203331',
      });
    });
  });

  describe('Request Context', () => {
    test("is the handler's, as the request carries it", async () => {
      const user = Buffer.from('{"id":"u1"}').toString('base64url');
      await fetch(`${base}/users/42`, {
        headers: {'X-Encore-Meta-Ctx-User': user},
      });
      expect((seenInHandler as {user: unknown}).user).toEqual({id: 'u1'});
      await fetch(`${base}/users/42`);
      expect((seenInHandler as {user: unknown}).user).toBeUndefined();
    });

    test('is not what was set where the server was started', async () => {
      const started = await withContext(
        requestUser.context({id: 'starter'}, ROOT_CONTEXT),
        () =>
          serve({
            service: 'svc',
            definition: new Service('svc', {}),
            endpoints,
          }),
      );
      try {
        const url = `http://127.0.0.1:${started.port}/users/42`;
        await fetch(url);
        expect((seenInHandler as {user: unknown}).user).toBeUndefined();
        // Nor with a request that carries another field.
        await fetch(url, {headers: {'X-Encore-Meta-Ctx-Tenant': 'ImEi'}});
        expect((seenInHandler as {user: unknown}).user).toBeUndefined();
      } finally {
        await started.close();
      }
    });
  });

  describe('serve() refuses', () => {
    const ok = entry({value: ping, name: 'ping', methods: ['GET']});
    const cases: [string, ServeOptions, string][] = [
      [
        'a value no api() made',
        {service: 's', endpoints: [entry({value: () => 1, name: 'x'})]},
        'endpoint s.x: export is not a value created by api(), api.raw(), or an api.stream…() function (got a function)',
      ],
      [
        'an undefined value',
        {service: 's', endpoints: [entry({value: undefined, name: 'x'})]},
        'got undefined',
      ],
      [
        'a raw value described as typed',
        {service: 's', endpoints: [entry({value: hook, name: 'hook'})]},
        'described as an api() endpoint, but created with api.raw()',
      ],
      [
        'an endpoint declared twice',
        {service: 's', endpoints: [ok, ok]},
        'endpoint s.ping: is declared more than once',
      ],
      [
        'a route routed twice',
        {service: 's', endpoints: [ok, {...ok, name: 'ping2'}]},
        'duplicate route GET /svc.ping',
      ],
      [
        'a malformed path',
        {service: 's', endpoints: [{...ok, path: '/a/:id'}]},
        'expected a literal or {param}',
      ],
      [
        'no methods',
        {service: 's', endpoints: [{...ok, methods: []}]},
        'must be a non-empty list of uppercase HTTP methods',
      ],
      [
        'a path parameter the path lacks',
        {
          service: 's',
          endpoints: [
            entry({
              value: getUser,
              name: 'g',
              methods: ['GET'],
              request: [
                {
                  methods: ['GET'],
                  params: [
                    {
                      field: 'id',
                      name: 'id',
                      location: 'path',
                      schema: {type: 'integer'},
                      optional: false,
                    },
                  ],
                },
              ],
            }),
          ],
        },
        'field "id" references path parameter {id}, which is not in the route path',
      ],
      [
        'a malformed request encoding',
        {
          service: 's',
          endpoints: [
            entry({
              value: getUser,
              name: 'g',
              methods: ['GET'],
              request: [
                {
                  methods: ['GET'],
                  params: [
                    {
                      field: 'f',
                      name: 'f',
                      location: 'query',
                      schema: {type: 'object'},
                      optional: false,
                    },
                  ],
                },
              ],
            }),
          ],
        },
        'invalid request encoding: the query parameter "f"',
      ],
      [
        'a definition that is no Service',
        {service: 's', definition: {middlewares: []}, endpoints: []},
        'default-exports something other than a Service',
      ],
      [
        'a Service of another name',
        {service: 's', definition: new Service('t'), endpoints: []},
        'defines a Service named "t", which must match the service name "s"',
      ],
    ];
    for (const [what, opts, message] of cases) {
      test(what, async () => {
        await expect(serve(opts)).rejects.toThrow(message);
      });
    }
  });
});
