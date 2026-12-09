// The generated clients of encore_gen, calling a mock of the catalog service
// with each kind of API it declares. Runs under Bun (`npm test`) and Node
// (`npm run test:node`), through with-catalog.mjs, which gives the runtime a
// config where catalog is the mock.

import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {createServer as createHttp1Server, type IncomingMessage} from 'node:http';
import {
  createServer as createHttp2Server,
  type IncomingHttpHeaders,
  type OutgoingHttpHeaders,
  type ServerHttp2Stream,
} from 'node:http2';
import {createServer, type AddressInfo, type Server, type Socket} from 'node:net';
import {fileURLToPath} from 'node:url';
import {after, before, describe, test} from 'node:test';

import {create, type JsonObject} from '@bufbuild/protobuf';
import {ROOT_CONTEXT, trace, TraceFlags} from '@opentelemetry/api';
import {CallError, ResponseInfo, unlessNotFound} from '@encore.dev/sdk/clients';
import {withContext} from '@encore.dev/sdk/internal/otel/context';
import {WebSocketServer} from 'ws';

import {catalog} from './encore_gen/clients/index.js';
import * as openapi from './encore_gen/clients/catalog/openapi.js';
import {ProductSchema, type Product} from './encore_gen/protos/shop/v1/shop_pb.js';

/** What the mock received. */
interface Received {
  path: string;
  headers: IncomingMessage['headers'] | IncomingHttpHeaders;
  body: Buffer;
}

/** A mock of the catalog service, under `/catalog`, recording what it
 * receives: its HTTP/1.1 APIs, and its gRPC API over h2c on the same port,
 * as Encore serves a service. */
function mock(received: Received[]): Server {
  const http1 = createHttp1Server(async (req, res) => {
    const chunks: Buffer[] = [];
    for await (const chunk of req) chunks.push(chunk as Buffer);
    const body = Buffer.concat(chunks);
    const url = new URL(req.url ?? '/', 'http://localhost');
    received.push({path: url.pathname + url.search, headers: req.headers, body});
    const path = url.pathname.replace(/^\/catalog/, '');
    const json = (status: number, value: unknown) => {
      res.writeHead(status, {'Content-Type': 'application/json'});
      res.end(JSON.stringify(value));
    };
    switch (true) {
      case path === '/users/1':
        return json(200, user(1, 'Ada'));
      case path === '/users/404':
        return json(404, {code: 'not_found', message: 'no user 404', details: null});
      case path === '/users/503':
        res.writeHead(503);
        return res.end('down');
      case path === '/users/999':
        // Too slow for the caller's timeout.
        await new Promise(resolve => setTimeout(resolve, 2_000));
        return json(200, user(999, 'Late'));
      case path === '/users':
        return json(200, {total: 1, users: [user(1, 'Ada')]});
      case path === '/graphql':
        return json(200, graphql(JSON.parse(body.toString())));
    }
    json(500, {code: 'internal', message: `no route ${path}`});
  });
  const http2 = createHttp2Server();
  http2.on('stream', (stream, headers) => {
    const path = String(headers[':path']);
    const call = grpcCall(stream);
    void (async () => {
      const requests: Buffer[] = [];
      // Each message as it arrives: Chat answers it before reading the next.
      for await (const m of call.requests) {
        requests.push(m);
        if (path === '/catalog/shop.v1.ProductService/Chat') {
          call.send(stringField(1, (strings(m)[1]?.[0] ?? '').toUpperCase()));
        }
      }
      received.push({path, headers, body: Buffer.concat(requests)});
      const first = requests[0] ?? Buffer.alloc(0);
      switch (path) {
        case '/catalog/shop.v1.ProductService/GetProduct': {
          const id = strings(first)[1]?.[0] ?? '';
          if (id === 'missing') return call.end(5, `no product ${id}`);
          call.send(product(id, `Product ${id}`));
          return call.end(0);
        }
        case '/catalog/shop.v1.ProductService/WatchProducts':
          for (const id of strings(first)[1] ?? []) call.send(product(id, `Watched ${id}`));
          return call.end(0);
        case '/catalog/shop.v1.ProductService/UploadProducts':
          call.send(varintField(1, requests.length));
          return call.end(0);
        case '/catalog/shop.v1.ProductService/Chat':
          return call.end(0);
      }
      call.end(12, `no route ${path}`);
    })();
  });
  // HTTP/2 with prior knowledge starts with its preface, "PRI * HTTP/2.0".
  return createServer(socket => {
    sockets.add(socket);
    socket.once('close', () => sockets.delete(socket));
    socket.once('readable', () => {
      const head: Buffer | null = socket.read(3);
      if (head === null) return socket.destroy();
      socket.unshift(head);
      (head.toString() === 'PRI' ? http2 : http1).emit('connection', socket);
    });
  });
}

/** The mocks' connections, which closing them ends: the HTTP/1.1 and
 * HTTP/2 servers they are handed to do not. */
const sockets = new Set<Socket>();

/** One gRPC call to the mock: its requests' messages, as they arrive, and
 * how to answer. */
function grpcCall(stream: ServerHttp2Stream) {
  stream.on('error', () => {});
  let trailers: OutgoingHttpHeaders = {};
  stream.on('wantTrailers', () => stream.sendTrailers(trailers));
  const start = () => {
    if (!stream.headersSent) {
      stream.respond({':status': 200, 'content-type': 'application/grpc'}, {waitForTrailers: true});
    }
  };
  return {
    requests: (async function* () {
      let buf = Buffer.alloc(0);
      for await (const chunk of stream) {
        buf = Buffer.concat([buf, chunk as Buffer]);
        while (buf.length >= 5 && buf.length >= 5 + buf.readUInt32BE(1)) {
          yield buf.subarray(5, 5 + buf.readUInt32BE(1));
          buf = buf.subarray(5 + buf.readUInt32BE(1));
        }
      }
    })(),
    send(message: Buffer) {
      start();
      const head = Buffer.alloc(5);
      head.writeUInt32BE(message.length, 1);
      stream.write(Buffer.concat([head, message]));
    },
    end(code: number, message = '') {
      const status = {'grpc-status': String(code), 'grpc-message': encodeURIComponent(message)};
      if (!stream.headersSent) {
        stream.respond({':status': 200, 'content-type': 'application/grpc', ...status}, {endStream: true});
        return;
      }
      trailers = status;
      stream.end();
    },
  };
}

function user(id: number, name: string) {
  return {createdAt: '2026-11-06T00:00:00Z', id, name, status: 'active'};
}

function graphql(req: {query: string; variables: Record<string, unknown>}) {
  const me = {
    id: 'u1',
    name: 'Ada',
    email: null,
    role: 'ADMIN',
    joinedAt: '2026-11-06T00:00:00Z',
    posts: [],
  };
  if (req.query.startsWith('query Me')) return {data: {me}};
  if (req.query.startsWith('query Users')) {
    return {data: {users: [{...me, variables: req.variables}]}};
  }
  if (req.query.startsWith('query User')) {
    return {
      data: null,
      errors: [{message: 'no such user', extensions: {code: 'NOT_FOUND'}}],
    };
  }
  return {errors: [{message: 'unexpected query'}]};
}

// A few protobuf wire helpers: the mock needs only strings and varints.

function varint(n: number): Buffer {
  const out: number[] = [];
  do {
    let b = n & 0x7f;
    n = Math.floor(n / 128);
    if (n > 0) b |= 0x80;
    out.push(b);
  } while (n > 0);
  return Buffer.from(out);
}

function stringField(field: number, value: string): Buffer {
  const data = Buffer.from(value);
  return Buffer.concat([varint((field << 3) | 2), varint(data.length), data]);
}

function varintField(field: number, value: number): Buffer {
  return Buffer.concat([varint(field << 3), varint(value)]);
}

function messageField(field: number, data: Buffer): Buffer {
  return Buffer.concat([varint((field << 3) | 2), varint(data.length), data]);
}

/** A shop.v1.Product, with a google.protobuf.StringValue description (13) and
 * a google.protobuf.Struct metadata (14) of `{source: "mock"}`. */
function product(id: string, name: string): Buffer {
  const entry = Buffer.concat([stringField(1, 'source'), messageField(2, stringField(3, 'mock'))]);
  return Buffer.concat([
    stringField(1, id),
    stringField(2, name),
    messageField(13, stringField(1, `About ${id}`)),
    messageField(14, messageField(1, entry)),
  ]);
}

/** The length-delimited fields of a message, as strings, by number. */
function strings(msg: Buffer): Record<number, string[]> {
  const out: Record<number, string[]> = {};
  let at = 0;
  const read = () => {
    let n = 0;
    let shift = 1;
    for (;;) {
      const b = msg[at++] ?? 0;
      n += (b & 0x7f) * shift;
      shift *= 128;
      if ((b & 0x80) === 0) return n;
    }
  };
  while (at < msg.length) {
    const tag = read();
    if ((tag & 7) === 2) {
      const length = read();
      (out[tag >> 3] ??= []).push(msg.subarray(at, at + length).toString());
      at += length;
    } else {
      read();
    }
  }
  return out;
}

async function listen(server: Server): Promise<string> {
  await new Promise<void>(resolve => server.listen(0, '127.0.0.1', resolve));
  return `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
}

/** The CallError `promise` fails with. */
async function failure(promise: Promise<unknown>): Promise<CallError> {
  try {
    await promise;
  } catch (err) {
    assert.ok(err instanceof CallError, `not a CallError: ${String(err)}`);
    return err;
  }
  assert.fail('the call did not fail');
}

async function* from<T>(items: T[]): AsyncGenerator<T> {
  for (const item of items) yield item;
}

/** A request's context: a span, whose trace a call to the service carries. */
const TRACE_ID = '0af7651916cd43dd8448eb211c80319c';
const traced = trace.setSpanContext(ROOT_CONTEXT, {
  traceId: TRACE_ID,
  spanId: 'b7ad6b7169203331',
  traceFlags: TraceFlags.SAMPLED,
});

const received: Received[] = [];
const service = mock(received);
const otherReceived: Received[] = [];
const other = mock(otherReceived);
let otherUrl = '';

before(async () => {
  // with-catalog.mjs gives the runtime a config with catalog at this port.
  const port = Number(process.env['CATALOG_PORT']);
  assert.ok(port > 0, 'run the tests with with-catalog.mjs: CATALOG_PORT is not set');
  await new Promise<void>(resolve => service.listen(port, '127.0.0.1', resolve));
  otherUrl = `${await listen(other)}/catalog`;
});

after(() => {
  service.close();
  other.close();
  for (const socket of sockets) socket.destroy();
});

describe('openapi', () => {
  test('calls the service Encore gives, with the trace of its context', async () => {
    received.length = 0;
    const got = await withContext(traced, () => catalog.openapi.getUser(1));
    assert.equal(got.name, 'Ada');
    assert.equal(received[0]?.path, '/catalog/users/1');
    assert.match(String(received[0]?.headers['traceparent']), new RegExp(TRACE_ID));
  });

  test('sends optional parameters and the call headers', async () => {
    received.length = 0;
    const list = await openapi.listUsers({
      limit: 10,
      tags: ['a', 'b'],
      xRequestId: 'r1',
      headers: {'x-tenant': 'acme'},
    });
    assert.equal(list.total, 1);
    assert.equal(received[0]?.path, '/catalog/users?limit=10&tags=a&tags=b');
    assert.equal(received[0]?.headers['x-request-id'], 'r1');
    assert.equal(received[0]?.headers['x-tenant'], 'acme');
  });

  test("fails with the service's code, or the one its status means", async () => {
    let err = await failure(catalog.openapi.getUser(404));
    assert.deepEqual([err.code, err.status, err.message], ['not_found', 404, 'no user 404']);
    err = await failure(catalog.openapi.getUser(503));
    assert.deepEqual([err.code, err.status], ['unavailable', 503]);
  });

  test('is undefined through unlessNotFound when the service answers not_found', async () => {
    assert.equal(await unlessNotFound(catalog.openapi.getUser(404)), undefined);
    const err = await failure(unlessNotFound(catalog.openapi.getUser(503)));
    assert.equal(err.code, 'unavailable');
  });

  test('fails with deadline_exceeded past its timeout, and canceled when aborted', async () => {
    let err = await failure(catalog.openapi.getUser(999, {timeout: 50}));
    assert.equal(err.code, 'deadline_exceeded');
    const slow = new catalog.openapi.Client({timeout: 50});
    err = await failure(slow.getUser(999));
    assert.equal(err.code, 'deadline_exceeded');
    const abort = new AbortController();
    setTimeout(() => abort.abort(), 50);
    err = await failure(catalog.openapi.getUser(999, {signal: abort.signal}));
    assert.equal(err.code, 'canceled');
  });

  test('a client with a base URL of its own calls it, without the context', async () => {
    otherReceived.length = 0;
    const mocked = new catalog.openapi.Client({baseUrl: otherUrl, headers: {'x-client': 'a'}});
    await withContext(traced, () => mocked.getUser(1));
    assert.equal(otherReceived[0]?.path, '/catalog/users/1');
    assert.equal(otherReceived[0]?.headers['x-client'], 'a');
    assert.equal(otherReceived[0]?.headers['traceparent'], undefined);
  });
});

describe('graphql', () => {
  test('sends the operation, leaving out variables not given', async () => {
    received.length = 0;
    const me = await catalog.storefront.me();
    assert.equal(me.me.name, 'Ada');
    const users = await catalog.storefront.users({first: 5});
    assert.deepEqual((users.users[0] as unknown as {variables: unknown}).variables, {first: 5});
    const raw = await catalog.storefront.execute<{me: {name: string}}>('query Me { me { name } }');
    assert.equal(raw.me.name, 'Ada');
  });

  test("fails with the first error's code", async () => {
    const err = await failure(catalog.storefront.user('u2'));
    assert.deepEqual([err.code, err.message], ['not_found', 'no such user']);
    assert.equal(err.graphqlErrors.length, 1);
  });
});

describe('grpc', () => {
  test('unary, over h2c, with the trace of its context', async () => {
    received.length = 0;
    const got = await withContext(traced, () =>
      catalog.grpc.productService.getProduct({id: 'p1'}, {headers: {'x-tenant': 'acme'}}),
    );
    assert.deepEqual([got.id, got.displayName], ['p1', 'Product p1']);
    // The answer is protoc-gen-es's message type: protobuf-es unwraps a
    // wrapper, and makes a Struct a JSON object.
    const product: Product = got;
    const description: string | undefined = product.description;
    const metadata: JsonObject | undefined = product.metadata;
    assert.equal(description, 'About p1');
    assert.deepEqual(metadata, {source: 'mock'});
    assert.equal(received[0]?.headers['x-tenant'], 'acme');
    assert.equal(received[0]?.headers['content-type'], 'application/grpc+proto');
    assert.match(String(received[0]?.headers['traceparent']), new RegExp(TRACE_ID));
    const err = await failure(catalog.grpc.productService.getProduct({id: 'missing'}));
    assert.deepEqual([err.code, err.message], ['not_found', 'no product missing']);
  });

  test('server stream', async () => {
    const names: string[] = [];
    for await (const p of catalog.grpc.productService.watchProducts({ids: ['a', 'b']})) {
      names.push(p.displayName);
    }
    assert.deepEqual(names, ['Watched a', 'Watched b']);
  });

  test('client stream, of inits and of messages made with their schema', async () => {
    const res = await catalog.grpc.productService.uploadProducts(
      from([{id: 'a'}, create(ProductSchema, {id: 'b'}), {id: 'c'}]),
    );
    assert.equal(res.count, 3n);
  });

  test('bidi stream', async () => {
    const texts: string[] = [];
    for await (const m of catalog.grpc.productService.chat(from([{text: 'hi'}, {text: 'there'}]))) {
      texts.push(m.text);
    }
    assert.deepEqual(texts, ['HI', 'THERE']);
  });

  test('a client with a base URL of its own, without the context', async () => {
    otherReceived.length = 0;
    const mocked = new catalog.grpc.Client({baseUrl: otherUrl});
    await withContext(traced, () => mocked.productService.getProduct({id: 'p2'}));
    assert.equal(otherReceived[0]?.path, '/catalog/shop.v1.ProductService/GetProduct');
    assert.equal(otherReceived[0]?.headers['traceparent'], undefined);
  });
});

describe('the index', () => {
  test('loads through require(), having no top-level await', () => {
    // In a process of its own, where nothing has loaded it yet.
    const index = fileURLToPath(new URL('./encore_gen/clients/index.js', import.meta.url));
    const out = execFileSync(
      process.execPath,
      ['-e', `console.log(Object.keys(require(${JSON.stringify(index)}).catalog).sort().join(','))`],
      {encoding: 'utf8'},
    );
    assert.equal(out.trim(), 'api,grpc,openapi,storefront');
  });
});

describe('streams', () => {
  /** A server of the catalog's stream endpoints. */
  let server: Server;
  let client: InstanceType<typeof catalog.api.Client>;

  before(async () => {
    const wss = new WebSocketServer({noServer: true});
    const http = createHttp1Server();
    http.on('upgrade', (req, socket, head) => {
      const url = new URL(req.url ?? '/', 'http://localhost');
      if (url.pathname === '/chat/none') {
        const body = '{"code":"not_found","message":"no such room"}';
        socket.end(
          `HTTP/1.1 404 Not Found\r\nContent-Length: ${body.length}\r\nConnection: close\r\n\r\n${body}`,
        );
        return;
      }
      wss.handleUpgrade(req, socket, head, ws => {
        ws.on('message', data => {
          const msg = JSON.parse(data.toString()) as {text: string};
          if (url.pathname === '/feed') return ws.close(1011, 'internal: full');
          if (url.pathname === '/sum') {
            ws.send('{"total":42}');
            return ws.close(1000);
          }
          const by = `${url.pathname}${url.search} ${req.headers['x-token']}`;
          ws.send(JSON.stringify({by, text: msg.text}));
        });
        if (url.pathname === '/logs') {
          for (const text of ['a', 'b']) ws.send(JSON.stringify({by: 'l', text}));
          ws.close(1000);
        }
      });
    });
    server = http;
    await new Promise<void>(resolve => http.listen(0, '127.0.0.1', resolve));
    const {port} = http.address() as AddressInfo;
    client = new catalog.api.Client({baseUrl: `http://127.0.0.1:${port}`});
  });

  after(() => void server.close());

  test('both ways', async () => {
    const stream = await client.chat('a b', {name: 'ada', xToken: 't'});
    await stream.send({text: 'hi'});
    assert.deepEqual(await stream.recv(), {by: '/chat/a%20b?name=ada t', text: 'hi'});
    await stream.close();
  });

  test('to and from the client', async () => {
    const texts: string[] = [];
    for await (const msg of await client.logs()) texts.push(msg.text);
    assert.deepEqual(texts, ['a', 'b']);
    const sum = await client.sum();
    await sum.send(1);
    assert.deepEqual(await sum.response(), {total: 42});
  });

  test('fail with a CallError', async () => {
    await assert.rejects(
      client.chat('none', {xToken: 't'}),
      err => err instanceof CallError && err.code === 'not_found' && err.status === 404,
    );
    const feed = await client.feed();
    await feed.send({by: 'x', text: 'y'});
    await assert.rejects(
      feed.response(),
      err => err instanceof CallError && err.code === 'internal' && err.message === 'full',
    );
  });
});

describe('graphql subscriptions', () => {
  let server: ReturnType<typeof createHttp1Server>;
  let gqlClient: InstanceType<typeof catalog.storefront.Client>;

  before(async () => {
    const wss = new WebSocketServer({noServer: true});
    const http = createHttp1Server();
    http.on('upgrade', (req, socket, head) => {
      assert.equal(req.headers['sec-websocket-protocol'], 'graphql-transport-ws');
      wss.handleUpgrade(req, socket, head, ws => {
        ws.on('message', data => {
          const msg = JSON.parse(data.toString()) as {
            type: string;
            id?: string;
            payload?: {query?: string; variables?: Record<string, unknown>};
          };
          if (msg.type === 'connection_init') {
            ws.send(JSON.stringify({type: 'ping'}));
            return;
          }
          if (msg.type === 'pong') {
            ws.send(JSON.stringify({type: 'connection_ack'}));
            return;
          }
          if (msg.type === 'subscribe') {
            const id = msg.id ?? '1';
            const vars = msg.payload?.variables ?? {};
            if (vars['authorId'] === 'denied') {
              ws.send(
                JSON.stringify({
                  type: 'error',
                  id,
                  payload: [{message: 'denied', extensions: {code: 'PERMISSION_DENIED'}}],
                }),
              );
              return;
            }
            if (msg.payload?.query?.includes('tick')) {
              ws.send(JSON.stringify({type: 'next', id, payload: {data: {tick: 1}}}));
              ws.send(JSON.stringify({type: 'next', id, payload: {data: {tick: 2}}}));
              ws.send(JSON.stringify({type: 'complete', id}));
              return;
            }
            ws.send(
              JSON.stringify({
                type: 'next',
                id,
                payload: {
                  data: {
                    onPostCreated: {
                      id: 'p1',
                      title: `Hello ${String(vars['authorId'] ?? 'all')}`,
                      author: {id: 'u1', name: 'Ada'},
                    },
                  },
                },
              }),
            );
            ws.send(JSON.stringify({type: 'complete', id}));
          }
        });
      });
    });
    server = http;
    await new Promise<void>(resolve => http.listen(0, '127.0.0.1', resolve));
    const {port} = http.address() as AddressInfo;
    gqlClient = new catalog.storefront.Client({baseUrl: `http://127.0.0.1:${port}`});
  });

  after(() => void server.close());

  test('streams typed and raw subscriptions and surfaces GraphQL errors', async () => {
    const info = new ResponseInfo();
    const titles: string[] = [];
    for await (const ev of await gqlClient.onPostCreated({authorId: 'u1', responseInfo: info})) {
      titles.push(ev.onPostCreated.title);
    }
    assert.deepEqual(titles, ['Hello u1']);
    assert.equal(info.status, 101);

    const ticks: number[] = [];
    for await (const ev of await gqlClient.subscribe<{tick: number}>('subscription { tick }')) {
      ticks.push(ev.tick);
    }
    assert.deepEqual(ticks, [1, 2]);

    const sub = await gqlClient.onPostCreated({authorId: 'denied'});
    const err = await failure(sub.recv());
    assert.equal(err.code, 'permission_denied');
    assert.equal(err.graphqlErrors?.[0]?.message, 'denied');
  });
});
