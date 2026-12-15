// What internal/stream.test.ts runs under Bun and under Node: a server with
// stream endpoints, and what its clients see of it. Exits with 1 on the
// first thing that is not as expected.
import assert from 'node:assert/strict';
import net from 'node:net';
import {WebSocket} from 'ws';
import {SpanStatusCode} from '@opentelemetry/api';
import {
  api,
  APIError,
  currentRequest,
  HandlerResponse,
  middleware,
  Service,
} from '../mod.ts';
import {serve, setTracerProviderForTesting} from '../internal/mod.ts';

const spans = [];
setTracerProviderForTesting({
  getTracer: () => ({
    startSpan(name) {
      const span = {name, attrs: {}, status: {code: SpanStatusCode.UNSET}};
      return Object.assign(span, {
        setAttributes: attrs => (Object.assign(span.attrs, attrs), span),
        setAttribute: (k, v) => ((span.attrs[k] = v), span),
        setStatus: s => ((span.status = s), span),
        recordException: () => {},
        spanContext: () => ({
          traceId: '0'.repeat(32),
          spanId: '0'.repeat(16),
          traceFlags: 0,
        }),
        isRecording: () => true,
        end: () => void spans.push(span),
      });
    },
    startActiveSpan: () => {
      throw new Error('unused');
    },
  }),
});
const ended = [];
const done = (name, value) => void ended.push([name, value]);

const chat = api.streamInOut({}, async (p, stream) => {
  for await (const msg of stream) {
    if (msg.text === 'bye') break;
    await stream.send({
      by: `${p.name}@${p.room}`,
      text: msg.text,
      at: msg.at instanceof Date ? msg.at.getTime() : undefined,
      extra: msg.extra,
      in: currentRequest()?.api.endpoint,
    });
  }
  done('chat', await stream.recv().catch(e => e.message));
});
const add = api.streamIn({}, async stream => {
  let total = 0;
  for (;;) {
    const n = await stream.recv();
    if (n === 0) return {total};
    total += n;
  }
});
const quiet = api.streamIn({}, async stream => {
  await stream.recv();
  return {never: 'sent'};
});
const count = api.streamOut({}, async (p, stream) => {
  for (let i = 1; i <= p.to; i++) await stream.send(i);
  await stream.close();
  done('count', await stream.send(0).catch(e => e.message));
});
const wait = api.streamOut({}, async stream => {
  done('waiting');
  await new Promise(r => setTimeout(r, 1e6).unref());
});
const fail = api.streamOut({}, async p => {
  switch (p.with) {
    case 'code':
      throw APIError.notFound('no such log');
    case 'long':
      throw APIError.unavailable('é'.repeat(200));
  }
  throw new Error('the password is hunter2');
});
const slow = api.streamIn({}, async stream => {
  await new Promise(r => setTimeout(r, 100));
  let n = 0;
  for await (const msg of stream) if (msg.length > 0 && ++n === 500) break;
  return {n};
});
const plain = api({}, async () => ({ok: true}));
const raw = api.raw({}, (req, res) => {
  let body = '';
  req.on('data', d => (body += d));
  req.on('end', () => res.end(`raw ${req.headers.upgrade} ${body}`));
});

const guard = middleware({target: {isStream: true}}, async (req, next) => {
  const q = new URLSearchParams(req.requestMeta.pathAndQuery.split('?')[1]);
  if (q.has('denied')) throw APIError.permissionDenied('no');
  if (q.has('answered')) return new HandlerResponse({answered: true});
  if (q.has('greet'))
    await req.stream.send({hello: req.requestMeta.parsedPayload.name});
  if (q.has('late')) throw APIError.permissionDenied('too late');
  return next(req);
});

const string = {type: 'string'};
const message = {
  $ref: '#/$defs/Msg',
  $defs: {
    Msg: {
      type: 'object',
      properties: {
        text: {type: 'string', minLength: 1},
        at: {type: 'string', format: 'date-time', 'x-encore-date': true},
      },
      required: ['text'],
    },
  },
};
const param = (field, location, schema, optional) => ({
  field,
  name: field,
  location,
  schema,
  optional,
});
const entry = (value, name, path, extra) => ({
  value,
  name,
  path,
  raw: false,
  methods: ['GET'],
  expose: false,
  tags: [],
  sensitive: false,
  request: [],
  response: {headers: []},
  ...extra,
});
const request = params => [
  {
    methods: ['GET'],
    params,
    schema: {
      type: 'object',
      properties: Object.fromEntries(params.map(p => [p.field, p.schema])),
      required: params.filter(p => !p.optional).map(p => p.field),
    },
  },
];

const served = await serve({
  service: 'svc',
  definition: new Service({middlewares: [guard]}),
  endpoints: [
    entry(chat, 'chat', '/chat/{room}', {
      request: request([
        param('room', 'path', string, false),
        param('name', 'query', string, true),
        param('limit', 'query', {type: 'number'}, true),
      ]),
      stream: {direction: 'inout', incoming: message},
    }),
    entry(add, 'add', '/add', {
      stream: {direction: 'in', incoming: {type: 'number'}, response: true},
    }),
    entry(quiet, 'quiet', '/quiet', {
      stream: {direction: 'in', incoming: {}, response: false},
    }),
    entry(count, 'count', '/count', {
      request: request([param('to', 'query', {type: 'number'}, false)]),
      stream: {direction: 'out'},
    }),
    entry(wait, 'wait', '/wait', {stream: {direction: 'out'}}),
    entry(fail, 'fail', '/fail', {
      request: request([param('with', 'query', string, true)]),
      stream: {direction: 'out'},
    }),
    entry(slow, 'slow', '/slow', {
      stream: {direction: 'in', incoming: string, response: true},
    }),
    entry(plain, 'plain', '/plain'),
    entry(raw, 'raw', '/raw', {raw: true, methods: ['GET', 'POST']}),
  ],
});
const url = `http://127.0.0.1:${served.port}`;

/** A client: its messages and close, in the order they came. */
function connect(path, protocols = []) {
  const ws = new WebSocket(`ws://127.0.0.1:${served.port}${path}`, protocols);
  const got = [];
  const waiting = [];
  const push = v => (waiting.length > 0 ? waiting.shift()(v) : got.push(v));
  ws.on('message', d => push(d.toString()));
  ws.on('close', (code, reason) => push(`closed ${code} ${reason}`));
  ws.on('unexpected-response', (_, res) => push(`status ${res.statusCode}`));
  ws.on('error', () => {});
  const opened = new Promise(r => ws.once('open', r));
  return {
    ws,
    opened,
    async send(...msgs) {
      await opened;
      for (const m of msgs) ws.send(m);
    },
    next: () =>
      got.length > 0
        ? Promise.resolve(got.shift())
        : new Promise(r => waiting.push(r)),
    async expect(...want) {
      for (const w of want) assert.equal(await this.next(), w);
    },
  };
}

/** Waits for what a handler is done with, or began. */
async function until(name) {
  for (;;) {
    const i = ended.findIndex(([n]) => n === name);
    if (i >= 0) return ended.splice(i, 1)[0][1];
    await new Promise(r => setTimeout(r, 1));
  }
}

/** What the server answers `text` with on a connection of its own. */
function speak(text) {
  return new Promise((resolve, reject) => {
    const c = net.connect(served.port, '127.0.0.1');
    let out = '';
    c.on('data', d => (out += d));
    c.on('close', () => resolve(out));
    c.on('error', reject);
    c.write(text.replaceAll('\n', '\r\n'));
  });
}

// Both ways.
let c = connect('/chat/go?name=ada', ['other', 'encore-ws']);
await c.send('{"text":"hi","extra":1}');
await c.expect('{"by":"ada@go","text":"hi","in":"chat"}');
assert.equal(c.ws.protocol, 'encore-ws');
// What is not of the type is skipped, a binary message is one like any, and
// a Date is made.
await c.send(
  '{"text":',
  '{"text":1}',
  '{"text":""}',
  Buffer.from('{"text":"again","at":"2026-01-02T15:04:05Z"}'),
);
await c.expect(
  `{"by":"ada@go","text":"again","at":${Date.UTC(2026, 0, 2, 15, 4, 5)},"in":"chat"}`,
);
// The handler returning closes it.
await c.send('{"text":"bye"}', '{"text":"unread"}');
assert.match(
  String(await until('chat').then(r => r.text ?? r)),
  /unread|the stream is closed/,
);
await c.expect('closed 1000 ');

// The client leaving ends it.
c = connect('/chat/go');
await c.opened;
c.ws.close(1000, 'left');
assert.equal(await until('chat'), 'the stream is closed');
c = connect('/chat/go');
await c.opened;
c.ws.terminate();
assert.equal(await until('chat'), 'the stream is closed');

// From the client, with an answer and without.
c = connect('/add');
await c.send('1', '2', '39', '0');
await c.expect('{"total":42}', 'closed 1000 ');
c = connect('/quiet');
await c.send('1');
await c.expect('closed 1000 ');
// More messages than a handler has received yet.
c = connect('/slow');
await c.send(...Array(500).fill(JSON.stringify('x'.repeat(1000))));
await c.expect('{"n":500}', 'closed 1000 ');

// To the client.
c = connect('/count?to=3');
await c.expect('1', '2', '3', 'closed 1000 ');
assert.equal(await until('count'), 'the stream is closed');
c = connect('/wait');
await c.send('1');
await c.expect('closed 1008 the stream takes no messages');
await until('waiting');

// A handler that fails.
for (const [how, want] of [
  ['code', '1008 not_found: no such log'],
  ['other', '1011 internal: an internal error occurred'],
  ['long', `1011 unavailable: ${'é'.repeat(55)}`],
]) {
  await connect(`/fail?with=${how}`).expect(`closed ${want}`);
}

// A handshake is refused, and middleware answers, before the WebSocket.
for (const [path, status] of [
  ['/chat/go?limit=x', 400],
  ['/count', 400],
  ['/chat/go?denied', 403],
  ['/chat/go?answered', 200],
  ['/nowhere', 404],
]) {
  const answer = await speak(
    `GET ${path} HTTP/1.1\nHost: x\nConnection: Upgrade${path === '/nowhere' ? ', close' : ''}\nUpgrade: websocket\nSec-WebSocket-Version: 13\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\n\n`,
  );
  assert.match(answer, new RegExp(`^HTTP/1.1 ${status} `), path);
}
// Middleware may use the stream, which accepts it.
c = connect('/chat/go?name=ada&greet');
await c.expect('{"hello":"ada"}');
await c.send('{"text":"hi"}');
await c.expect('{"by":"ada@go","text":"hi","in":"chat"}');
c.ws.close();
await until('chat');
await connect('/chat/go?name=ada&greet&late').expect(
  '{"hello":"ada"}',
  'closed 1008 permission_denied: too late',
);

// Requests that are no WebSocket's for a stream.
let resp = await fetch(`${url}/chat/go`);
assert.equal(resp.status, 400);
assert.match((await resp.json()).message, /connect to it with a WebSocket/);
resp = await fetch(`${url}/plain`);
assert.deepEqual([resp.status, await resp.json()], [200, {ok: true}]);
const h2c = (method, path, body) =>
  speak(
    `${method} ${path} HTTP/1.1\nHost: x\nConnection: Upgrade, close\nUpgrade: h2c\nContent-Length: ${body.length}\n\n${body}`,
  );
assert.match(await h2c('GET', '/plain', ''), /^HTTP\/1.1 200 .*\{"ok":true\}/s);
assert.match(
  await h2c('POST', '/raw', 'hello'),
  /^HTTP\/1.1 200 .*raw h2c hello/s,
);
assert.match(await h2c('GET', '/chat/go', ''), /^HTTP\/1.1 400 /);
assert.match(
  await speak(
    'GET /chat/go HTTP/1.1\nHost: x\nConnection: Upgrade\nUpgrade: websocket\n\n',
  ),
  /^HTTP\/1.1 400 .*the WebSocket handshake is invalid/s,
);

// A stream's span.
for (const [name, status, code] of [
  ['GET /count', 101, SpanStatusCode.UNSET],
  ['GET /fail', 101, SpanStatusCode.ERROR],
  ['GET /chat/{room}', 403, SpanStatusCode.UNSET],
]) {
  assert.ok(
    spans.some(
      s =>
        s.name === name &&
        s.attrs['http.response.status_code'] === status &&
        s.status.code === code,
    ),
    `no span ${name} ${status} ${code}: ${JSON.stringify(spans)}`,
  );
}

// Shutting down closes what is open.
const open = [connect('/chat/go'), connect('/wait')];
for (const o of open) await o.opened;
await until('waiting');
const closed = served.close();
for (const o of open)
  await o.expect('closed 1001 the service is shutting down');
assert.equal(await until('chat'), 'the stream is closed');
void closed;

console.log('streams: ok');
process.exit(0);
