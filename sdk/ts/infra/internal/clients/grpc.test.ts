import {afterAll, beforeEach, describe, expect, mock, test} from 'bun:test';
import http from 'node:http';
import http2 from 'node:http2';
import net from 'node:net';
import type {AddressInfo} from 'node:net';
import zlib from 'node:zlib';
import {
  create,
  createFileRegistry,
  fromBinary,
  toBinary,
} from '@bufbuild/protobuf';
import {
  base64Decode,
  base64Encode,
  BinaryWriter,
  WireType,
} from '@bufbuild/protobuf/wire';
import {
  FieldDescriptorProto_Label,
  FieldDescriptorProto_Type,
  FileDescriptorSetSchema,
} from '@bufbuild/protobuf/wkt';
import {
  createTraceState,
  ROOT_CONTEXT,
  SpanKind,
  SpanStatusCode,
  trace,
  TraceFlags,
} from '@opentelemetry/api';
import {Field} from '../../reqctx/mod';
import {recordSpans} from '../otel/client.fixture.test';
import {withContext} from '../otel/context';
import type {DescMessage, DescMethod} from '@bufbuild/protobuf';
import {CallError, service} from './mod';
import {ServiceClient, type Method} from './grpc';

const {backend, spans} = recordSpans();
const services: Record<string, string> = {};
mock.module('../runtime/mod', () => ({
  runtimeConfig: () => ({services}),
  RT: {telemetry: () => backend},
  Runtime: {},
}));
beforeEach(() => (spans.length = 0));

/** echo.v1: a message of one string, a Detail no RPC names, and an Echo
 * service with an RPC of each kind. */
const text = {
  name: 'text',
  number: 1,
  type: FieldDescriptorProto_Type.STRING,
  label: FieldDescriptorProto_Label.OPTIONAL,
  jsonName: 'text',
};
const data = base64Encode(
  toBinary(
    FileDescriptorSetSchema,
    create(FileDescriptorSetSchema, {
      file: [
        {
          name: 'echo/v1/echo.proto',
          package: 'echo.v1',
          syntax: 'proto3',
          messageType: [
            {name: 'Msg', field: [text]},
            {name: 'Detail', field: [{...text, name: 'reason'}]},
          ],
          service: [
            {
              name: 'Echo',
              method: [
                {
                  name: 'Say',
                  inputType: '.echo.v1.Msg',
                  outputType: '.echo.v1.Msg',
                },
                {
                  name: 'Repeat',
                  inputType: '.echo.v1.Msg',
                  outputType: '.echo.v1.Msg',
                  serverStreaming: true,
                },
                {
                  name: 'Join',
                  inputType: '.echo.v1.Msg',
                  outputType: '.echo.v1.Msg',
                  clientStreaming: true,
                },
                {
                  name: 'Chat',
                  inputType: '.echo.v1.Msg',
                  outputType: '.echo.v1.Msg',
                  clientStreaming: true,
                  serverStreaming: true,
                },
              ],
            },
          ],
        },
      ],
    }),
  ),
);

// The set decoded, as protoc-gen-es's code embeds a file.
const files = createFileRegistry(
  fromBinary(FileDescriptorSetSchema, base64Decode(data)),
);
const Msg = files.getMessage('echo.v1.Msg')!;
const Detail = files.getMessage('echo.v1.Detail')!;
const Echo = files.getService('echo.v1.Echo')!;

/** Echo's method `name`, as a generated `GenService` has it, of `kind`. */
function method<K extends DescMethod['methodKind']>(
  name: string,
  kind: K,
): Method<K, DescMessage, DescMessage> {
  const m = Echo.method[name]!;
  if (m.methodKind !== kind) throw new Error(`${name} is ${m.methodKind}`);
  return m as Method<K, DescMessage, DescMessage>;
}
const Say = method('say', 'unary');
const Repeat = method('repeat', 'server_streaming');
const Join = method('join', 'client_streaming');
const Chat = method('chat', 'bidi_streaming');

const encode = (text: string) => toBinary(Msg, create(Msg, {text} as never));
const decode = (bytes: Uint8Array) =>
  (fromBinary(Msg, bytes) as unknown as {text: string}).text;

/** What the server last received. */
let lastHeaders: http2.IncomingHttpHeaders = {};

/** One call to the mock: its requests' texts, and how to answer them. */
interface Call {
  requests: AsyncIterable<string>;
  /** Sends an answer, compressed with gzip when the call accepts it. */
  send(text: string): void;
  /** Ends the call with a status, and details of `[type, bytes]`. */
  end(
    code?: number,
    message?: string,
    details?: [string, Uint8Array][],
    extraTrailers?: http2.OutgoingHttpHeaders,
  ): void;
  extraHeaders?: http2.OutgoingHttpHeaders;
  stream: http2.ServerHttp2Stream;
}

/** A gRPC server over h2c, answering each RPC as `routes` says. */
function grpcServer(
  routes: Record<string, (call: Call) => Promise<void>>,
): http2.Http2Server {
  const server = http2.createServer();
  server.on('stream', (stream, headers) => {
    lastHeaders = headers;
    stream.on('error', () => {});
    const gzip = /\bgzip\b/.test(String(headers['grpc-accept-encoding']));
    let started = false;
    let ended = false;
    let trailers: http2.OutgoingHttpHeaders = {};
    stream.on('wantTrailers', () => stream.sendTrailers(trailers));
    const start = () => {
      if (started) return;
      started = true;
      stream.respond(
        {
          ':status': 200,
          'content-type': 'application/grpc',
          ...(gzip ? {'grpc-encoding': 'gzip'} : {}),
          ...call.extraHeaders,
        },
        {waitForTrailers: true},
      );
    };
    const call: Call = {
      requests: frames(stream),
      send(text) {
        start();
        const msg = encode(text);
        const body = gzip ? zlib.gzipSync(msg) : msg;
        const head = Buffer.alloc(5);
        head[0] = gzip ? 1 : 0;
        head.writeUInt32BE(body.length, 1);
        stream.write(Buffer.concat([head, body]));
      },
      end(code = 0, message = '', details = [], extraTrailers = {}) {
        // Only the first end ends the call, and none one answered otherwise.
        if (ended || stream.closed || (stream.headersSent && !started)) return;
        ended = true;
        const status: http2.OutgoingHttpHeaders = {
          'grpc-status': String(code),
          ...extraTrailers,
        };
        if (message !== '')
          status['grpc-message'] = encodeURIComponent(message);
        if (details.length > 0) {
          status['grpc-status-details-bin'] = Buffer.from(
            statusBytes(code, message, details),
          ).toString('base64');
        }
        if (!started) {
          started = true;
          stream.respond(
            {
              ':status': 200,
              'content-type': 'application/grpc',
              ...call.extraHeaders,
              ...status,
            },
            {endStream: true},
          );
          return;
        }
        trailers = status;
        stream.end();
      },
      stream,
    };
    const route = routes[String(headers[':path'])];
    if (route === undefined) return call.end(12, 'no route');
    route(call).then(
      () => call.end(),
      () => stream.close(http2.constants.NGHTTP2_INTERNAL_ERROR),
    );
  });
  return server;
}

/** The texts of the messages a gRPC request body sends, as they arrive: a
 * reader that stops early leaves the stream open, for its status. */
function frames(stream: http2.ServerHttp2Stream): AsyncIterable<string> {
  const queue: string[] = [];
  let ended = false;
  let wake = () => {};
  let buf = Buffer.alloc(0);
  stream.on('data', (chunk: Buffer) => {
    buf = Buffer.concat([buf, chunk]);
    while (buf.length >= 5 && buf.length >= 5 + buf.readUInt32BE(1)) {
      const length = buf.readUInt32BE(1);
      queue.push(decode(buf.subarray(5, 5 + length)));
      buf = buf.subarray(5 + length);
    }
    wake();
  });
  for (const event of ['end', 'close']) {
    stream.on(event, () => {
      ended = true;
      wake();
    });
  }
  return (async function* () {
    for (;;) {
      const next = queue.shift();
      if (next !== undefined) {
        yield next;
      } else if (ended) {
        return;
      } else {
        await new Promise<void>(resolve => (wake = resolve));
      }
    }
  })();
}

/** A google.rpc.Status, encoded. */
function statusBytes(
  code: number,
  message: string,
  details: [string, Uint8Array][],
): Uint8Array {
  const w = new BinaryWriter();
  w.tag(1, WireType.Varint).int32(code);
  w.tag(2, WireType.LengthDelimited).string(message);
  for (const [type, value] of details) {
    w.tag(3, WireType.LengthDelimited).fork();
    w.tag(1, WireType.LengthDelimited).string(`type.googleapis.com/${type}`);
    w.tag(2, WireType.LengthDelimited).bytes(value);
    w.join();
  }
  return w.finish();
}

const sleep = (ms: number) => new Promise(resolve => setTimeout(resolve, ms));

let resetRepeat: () => Promise<void>;
const srv = grpcServer({
  '/echo.v1.Echo/Say': async call => {
    for await (const text of call.requests) {
      if (text === 'missing') {
        const why = toBinary(Detail, create(Detail, {reason: 'why'} as never));
        return call.end(5, 'no such thing', [
          ['echo.v1.Detail', why],
          ['other.v1.Unknown', new Uint8Array([10, 1, 120])],
        ]);
      }
      if (text === 'proxied') {
        // A proxy's answer, which is no gRPC answer.
        call.stream.respond({':status': 503, 'content-type': 'text/plain'});
        call.stream.end('upstream 10.0.0.7:8080 down');
        return;
      }
      if (text === 'malformed') return call.end(99, 'invalid status');
      if (text === 'initial status only') {
        call.stream.respond({
          ':status': 200,
          'content-type': 'application/grpc',
          'grpc-status': '0',
        });
        const body = encode('said hi');
        const head = Buffer.alloc(5);
        head.writeUInt32BE(body.length, 1);
        call.stream.end(Buffer.concat([head, body]));
        return;
      }
      if (text === 'slow') await sleep(500);
      call.send(text === 'big' ? 'x'.repeat(100_000) : `said ${text}`);
    }
  },
  '/echo.v1.Echo/Repeat': async call => {
    for await (const text of call.requests) {
      if (text === 'trailers-only error') return call.end(5);
      if (text === 'initial error status followed by DATA') {
        call.stream.respond({
          ':status': 200,
          'content-type': 'application/grpc',
          'grpc-status': '5',
        });
        const body = encode('one');
        const head = Buffer.alloc(5);
        head.writeUInt32BE(body.length, 1);
        call.stream.end(Buffer.concat([head, body]));
        return;
      }
      if (text === 'fail') {
        call.send('one');
        return call.end(8, 'enough');
      }
      if (text === 'reset') {
        const closed = new Promise<void>(resolve =>
          call.stream.once('close', resolve),
        );
        resetRepeat = () => {
          call.stream.close(http2.constants.NGHTTP2_INTERNAL_ERROR);
          return closed;
        };
        call.send('one');
        return closed;
      }
      if (text === 'stall') {
        call.send('one');
        await sleep(500);
        call.send('two');
        return;
      }
      for (const n of [1, 2, 3]) call.send(`${text}${n}`);
    }
  },
  '/echo.v1.Echo/Join': async call => {
    const texts: string[] = [];
    for await (const text of call.requests) texts.push(text);
    if (texts[0] === 'no replies') return;
    call.send(texts.join('+'));
    if (texts[0] === 'two replies') call.send('extra');
  },
  '/echo.v1.Echo/Chat': async call => {
    // Each answer as its request arrives, before the next is read.
    for await (const text of call.requests) {
      if (text === 'fail') {
        call.send('A');
        return call.end(8, 'enough');
      }
      call.send(text.toUpperCase());
    }
  },
});

/** The port `server` listens on, a free one. */
async function listen(server: net.Server): Promise<number> {
  await new Promise<void>(resolve => server.listen(0, '127.0.0.1', resolve));
  return (server.address() as AddressInfo).port;
}

const port = await listen(srv);
services.echo = `http://127.0.0.1:${port}`;
// A server resetting every connection, one closing every stream with CANCEL
// (as Bun does to the streams of a connection that was reset), one answering
// HTTP/1.1's 502, and one that never answers.
const reset = net.createServer(socket => socket.resetAndDestroy());
const cancel = net.createServer(socket => {
  // Written frame by frame: Bun's HTTP/2 server sends NO_ERROR for a stream
  // closed with CANCEL. Its SETTINGS, then for each HEADERS frame the client
  // sends, a RST_STREAM of that stream with CANCEL (0x8).
  const frame = (
    type: number,
    flags: number,
    stream: number,
    payload: Buffer,
  ) => {
    const head = Buffer.alloc(9);
    head.writeUIntBE(payload.length, 0, 3);
    head.writeUInt8(type, 3);
    head.writeUInt8(flags, 4);
    head.writeUInt32BE(stream, 5);
    return Buffer.concat([head, payload]);
  };
  socket.write(frame(0x4, 0, 0, Buffer.alloc(0)));
  let buf = Buffer.alloc(0);
  let preface = false;
  socket.on('data', chunk => {
    buf = Buffer.concat([buf, chunk]);
    if (!preface) {
      if (buf.length < 24) return;
      buf = buf.subarray(24);
      preface = true;
    }
    while (buf.length >= 9) {
      const length = buf.readUIntBE(0, 3);
      if (buf.length < 9 + length) return;
      const [type, flags, stream] = [
        buf[3],
        buf[4],
        buf.readUInt32BE(5) & 0x7fffffff,
      ];
      if (type === 0x4 && (flags & 0x1) === 0)
        socket.write(frame(0x4, 0x1, 0, Buffer.alloc(0)));
      if (type === 0x1)
        socket.write(frame(0x3, 0, stream, Buffer.from([0, 0, 0, 8])));
      buf = buf.subarray(9 + length);
    }
  });
  socket.on('error', () => {});
});
const http1 = http.createServer((_, res) => {
  res.writeHead(502, {'Content-Type': 'text/plain'});
  res.end('bad gateway');
});
const silent = net.createServer(() => {});
const resetPort = await listen(reset);
const cancelPort = await listen(cancel);
const http1Port = await listen(http1);
const silentPort = await listen(silent);
afterAll(() => {
  for (const s of [srv, reset, cancel, http1, silent]) s.close();
});

function client(base: string, headers?: Record<string, string>) {
  return new ServiceClient(
    service('echo'),
    {baseUrl: base, ...(headers ? {headers} : {})},
    Echo,
    [Echo.file],
  );
}

const echo = client(`http://127.0.0.1:${port}`, {'x-client': 'a'});

async function* from<T>(items: T[]): AsyncGenerator<T> {
  for (const item of items) yield item;
}

/** The text of `msg`, an echo.v1.Msg. */
const textOf = (msg: unknown) => (msg as {text: string}).text;

async function collect(stream: AsyncIterable<unknown>): Promise<string[]> {
  const out: string[] = [];
  for await (const m of stream) out.push(textOf(m));
  return out;
}

/** The error `promise` fails with. */
async function failure(promise: Promise<unknown>): Promise<CallError> {
  try {
    await promise;
  } catch (err) {
    if (err instanceof CallError) return err;
    throw err;
  }
  throw new Error('the call did not fail');
}

/** What `promise` fails with, whatever it is. */
async function thrown(promise: Promise<unknown>): Promise<unknown> {
  try {
    await promise;
  } catch (err) {
    return err;
  }
  throw new Error('the call did not fail');
}

describe('a gRPC call', () => {
  test('unary: sends the request over HTTP/2 with its headers, and returns the answer', async () => {
    const res = await echo.unary(Say, {text: 'hi'}, {headers: {'x-call': 'b'}});
    expect(textOf(res)).toBe('said hi');
    expect(lastHeaders['x-client']).toBe('a');
    expect(lastHeaders['x-call']).toBe('b');
    expect(lastHeaders['content-type']).toBe('application/grpc+proto');
    expect(lastHeaders['te']).toBe('trailers');
  });

  test('unary: reads an answer compressed with gzip', async () => {
    const res = await echo.unary(Say, {text: 'big'});
    expect(textOf(res)).toBe('x'.repeat(100_000));
    expect(String(lastHeaders['grpc-accept-encoding'])).toContain('gzip');
  });

  test("unary: fails with the service's status, its details decoded", async () => {
    const err = await failure(echo.unary(Say, {text: 'missing'}));
    expect(err).toBeInstanceOf(CallError);
    expect([err.code, err.status, err.message]).toEqual([
      'not_found',
      404,
      'no such thing',
    ]);
    const [known, unknown] = err.grpcDetails;
    expect(known).toMatchObject({$typeName: 'echo.v1.Detail', reason: 'why'});
    // One of a type the descriptors lack stays the Any it came in.
    expect(unknown).toMatchObject({
      $typeName: 'google.protobuf.Any',
      typeUrl: 'type.googleapis.com/other.v1.Unknown',
      value: new Uint8Array([10, 1, 120]),
    });
  });

  test("unary: fails with invalid_argument on a header it can't send", async () => {
    const err = await failure(
      echo.unary(Say, {text: 'hi'}, {headers: {'x-call': 'a\nb'}}),
    );
    expect([err.code, err.status]).toEqual(['invalid_argument', 0]);
  });

  test("unary: fails with the code a proxy's error status means", async () => {
    const err = await failure(echo.unary(Say, {text: 'proxied'}));
    expect([err.code, err.status]).toEqual(['unavailable', 0]);
  });

  test('unary: fails with deadline_exceeded past its timeout, sent as its deadline', async () => {
    const err = await failure(echo.unary(Say, {text: 'slow'}, {timeout: 50}));
    expect(err.code).toBe('deadline_exceeded');
    expect(lastHeaders['grpc-timeout']).toMatch(/^\d+m$/);
  });

  test('unary: fails with canceled when its signal aborts it', async () => {
    const abort = new AbortController();
    setTimeout(() => abort.abort(), 50);
    const err = await failure(
      echo.unary(Say, {text: 'slow'}, {signal: abort.signal}),
    );
    expect(err.code).toBe('canceled');
  });

  test('server stream: yields each answer', async () => {
    expect(await collect(echo.serverStream(Repeat, {text: 'x'}))).toEqual([
      'x1',
      'x2',
      'x3',
    ]);
  });

  test("server stream: fails with its end's code", async () => {
    const err = await failure(
      collect(echo.serverStream(Repeat, {text: 'fail'})),
    );
    expect([err.code, err.message]).toEqual(['resource_exhausted', 'enough']);
  });

  test('server stream: its timeout covers every answer', async () => {
    const got: string[] = [];
    const err = await failure(
      (async () => {
        const stream = echo.serverStream(
          Repeat,
          {text: 'stall'},
          {timeout: 150},
        );
        for await (const m of stream) got.push(textOf(m));
      })(),
    );
    expect([got, err.code]).toEqual([['one'], 'deadline_exceeded']);
  });

  test('client stream: sends every request, and returns the answer', async () => {
    const res = await echo.clientStream(
      Join,
      from([{text: 'a'}, {text: 'b'}, {text: 'c'}]),
      {headers: {'x-call': 'stream'}},
    );
    expect(textOf(res)).toBe('a+b+c');
    expect(lastHeaders['x-call']).toBe('stream');
  });

  test('bidi stream: answers each request before the next is sent', async () => {
    // Each request waits for the answer to the one before: a stream that
    // is not full duplex never answers.
    let answered = () => {};
    async function* pingPong() {
      for (const text of ['a', 'b', 'c']) {
        yield {text};
        await new Promise<void>(resolve => (answered = resolve));
      }
    }
    const got: string[] = [];
    const stream = echo.bidiStream(Chat, pingPong(), {timeout: 2_000});
    for await (const m of stream) {
      got.push(textOf(m));
      answered();
    }
    expect(got).toEqual(['A', 'B', 'C']);
  });

  test("bidi stream: fails with its end's code", async () => {
    const err = await failure(
      collect(echo.bidiStream(Chat, from([{text: 'a'}, {text: 'fail'}]))),
    );
    expect([err.code, err.message]).toEqual(['resource_exhausted', 'enough']);
  });

  test('client and bidi streams: fail with what their requests threw, as it was thrown', async () => {
    const boom = new Error('boom');
    async function* throwing() {
      yield {text: 'a'};
      throw boom;
    }
    expect(await thrown(echo.clientStream(Join, throwing()))).toBe(boom);
    expect(await thrown(collect(echo.bidiStream(Chat, throwing())))).toBe(boom);
  });

  test('fails with unavailable when no answer comes', async () => {
    for (const base of [
      // Nothing listening, a reset, streams closed with CANCEL, and an
      // HTTP/1.1 server's 502.
      'http://127.0.0.1:1',
      `http://127.0.0.1:${resetPort}`,
      `http://127.0.0.1:${cancelPort}`,
      `http://127.0.0.1:${http1Port}`,
    ]) {
      const down = client(base);
      for (const err of [
        await failure(down.unary(Say, {text: 'hi'}, {timeout: 1_000})),
        await failure(
          collect(down.bidiStream(Chat, from([{text: 'a'}]), {timeout: 1_000})),
        ),
      ]) {
        expect([base, err.code, err.status]).toEqual([base, 'unavailable', 0]);
      }
    }
  });

  test('fails with deadline_exceeded when a server never answers', async () => {
    const started = Date.now();
    const err = await failure(
      client(`http://127.0.0.1:${silentPort}`).unary(
        Say,
        {text: 'hi'},
        {timeout: 100},
      ),
    );
    expect(err.code).toBe('deadline_exceeded');
    expect(Date.now() - started).toBeLessThan(1_000);
  });
});

describe('gRPC client spans', () => {
  const traceId = '0af7651916cd43dd8448eb211c80319c';
  const spanId = 'b7ad6b7169203331';
  const traced = trace.setSpanContext(ROOT_CONTEXT, {
    traceId,
    spanId,
    traceFlags: TraceFlags.SAMPLED,
    traceState: createTraceState('encore=rc,vendor=1'),
  });
  const internal = new ServiceClient(service('echo'), {}, Echo);
  const plan = new Field<string>('plan', {trace: true});

  test('records one caller CLIENT span without the Request Context it sends', async () => {
    await withContext(plan.context('pro', traced), () =>
      internal.unary(Say, {text: 'hi'}),
    );
    expect(lastHeaders['x-encore-meta-ctx-plan']).toBe('InBybyI');
    const tp = lastHeaders['traceparent'];
    expect(tp).toStartWith(`00-${traceId}-`);
    expect(tp).not.toBe(`00-${traceId}-${spanId}-01`);
    expect(lastHeaders['tracestate']).toBe('encore=rc,vendor=1');
    expect(spans).toEqual([
      {
        name: 'echo.v1.Echo/Say',
        scope: 'encore.sdk',
        kind: SpanKind.CLIENT,
        parent: spanId,
        traceparent: tp,
        status: SpanStatusCode.UNSET,
        events: 0,
        attributes: {
          'encore.grpc.status_code': 0,
        },
      },
    ]);
  });

  test('does not record initial OK for a response with a message and no trailers', async () => {
    const res = await withContext(traced, () =>
      internal.unary(Say, {text: 'initial status only'}),
    );
    expect(textOf(res)).toBe('said hi');
    expect(spans).toHaveLength(1);
    expect(spans[0]!.status).toBe(SpanStatusCode.UNSET);
    expect(spans[0]!.attributes['encore.grpc.status_code']).toBeUndefined();
  });

  test('does not trace external origins or calls with explicit traceparent', async () => {
    const other = client(`http://localhost:${port}`);
    await withContext(traced, () => other.unary(Say, {text: 'hi'}));
    expect(lastHeaders['traceparent']).toBeUndefined();
    const own = `00-${'1'.repeat(32)}-${'2'.repeat(16)}-01`;
    await withContext(traced, () =>
      internal.unary(
        Say,
        {text: 'hi'},
        {
          headers: {TraceParent: own, Tracestate: 'other=2'},
        },
      ),
    );
    expect(lastHeaders['traceparent']).toBe(own);
    expect(lastHeaders['tracestate']).toBe('other=2');
    expect(spans).toHaveLength(0);
  });

  test('traces routing and base URL overrides on a discovered origin', async () => {
    await withContext(traced, () =>
      client(services.echo!).unary(Say, {text: 'hi'}),
    );
    const overrideTraceparent = lastHeaders['traceparent'];
    await withContext(traced, () =>
      internal.unary(
        Say,
        {text: 'hi'},
        {headers: {'X-Encore-Service': 'other'}},
      ),
    );
    expect(lastHeaders['x-encore-service']).toBe('other');
    expect(spans).toEqual(
      [overrideTraceparent, lastHeaders['traceparent']].map(traceparent => ({
        name: 'echo.v1.Echo/Say',
        scope: 'encore.sdk',
        kind: SpanKind.CLIENT,
        parent: spanId,
        traceparent,
        status: SpanStatusCode.UNSET,
        events: 0,
        attributes: {'encore.grpc.status_code': 0},
      })),
    );
  });

  test('records only trustworthy wire status on failure', async () => {
    const call = (text: string) =>
      withContext(traced, () => internal.unary(Say, {text}));
    expect((await failure(call('missing'))).code).toBe('not_found');
    expect((await failure(call('proxied'))).code).toBe('unavailable');
    expect((await failure(call('malformed'))).code).toBe('internal');
    expect(
      spans.map(s => [
        s.status,
        s.attributes['encore.grpc.status_code'],
        s.events,
      ]),
    ).toEqual([
      [SpanStatusCode.ERROR, 5, 0],
      [SpanStatusCode.ERROR, undefined, 0],
      [SpanStatusCode.ERROR, undefined, 0],
    ]);
  });

  test('server stream keeps its caller parent and ends on terminal status, not headers', async () => {
    const stream = withContext(traced, () =>
      internal.serverStream(Repeat, {text: 'fail'}),
    );
    const reader = stream[Symbol.asyncIterator]();
    expect(textOf((await reader.next()).value)).toBe('one');
    expect(spans).toHaveLength(0);
    expect((await failure(reader.next())).code).toBe('resource_exhausted');
    expect(spans).toHaveLength(1);
    expect(spans[0]).toMatchObject({
      kind: SpanKind.CLIENT,
      parent: spanId,
      traceparent: lastHeaders['traceparent'],
      status: SpanStatusCode.ERROR,
      attributes: {'encore.grpc.status_code': 8},
    });
  });

  test.each(['initial error status followed by DATA', 'trailers-only error'])(
    'does not record ambiguous streaming error status: %s',
    async text => {
      const stream = withContext(traced, () =>
        internal.serverStream(Repeat, {text}),
      );
      const reader = stream[Symbol.asyncIterator]();
      expect((await failure(reader.next())).code).toBe('not_found');
      expect(spans).toHaveLength(1);
      expect(spans[0]!.status).toBe(SpanStatusCode.ERROR);
      expect(spans[0]!.attributes['encore.grpc.status_code']).toBeUndefined();
    },
  );

  test.each([
    ['no replies', 0, undefined],
    ['two replies', 2, 0],
  ])(
    'client stream marks %s as an error and records OK only from trailers',
    async (text, count, status) => {
      const err = await failure(
        withContext(traced, () => internal.clientStream(Join, from([{text}]))),
      );
      expect(err.code).toBe('unimplemented');
      expect(err.message).toContain(
        `was answered with ${count} messages, not one`,
      );
      expect(spans).toHaveLength(1);
      expect(spans[0]).toMatchObject({
        name: 'echo.v1.Echo/Join',
        status: SpanStatusCode.ERROR,
      });
      expect(spans[0]!.attributes['encore.grpc.status_code']).toBe(status);
    },
  );

  test('server stream ends when the reader observes a remote reset', async () => {
    const stream = withContext(traced, () =>
      internal.serverStream(Repeat, {text: 'reset'}),
    );
    const reader = stream[Symbol.asyncIterator]();
    expect(textOf((await reader.next()).value)).toBe('one');
    await resetRepeat();
    expect(spans).toHaveLength(0);
    await failure(reader.next());
    expect(spans).toHaveLength(1);
    expect(spans[0]!.status).toBe(SpanStatusCode.ERROR);
    expect(spans[0]!.attributes['encore.grpc.status_code']).toBeUndefined();
  });

  test('server stream ends once when canceled or returned early', async () => {
    for (const abortEarly of [true, false]) {
      const abort = new AbortController();
      const stream = withContext(traced, () =>
        internal.serverStream(Repeat, {text: 'stall'}, {signal: abort.signal}),
      );
      const reader = stream[Symbol.asyncIterator]();
      const n = spans.length;
      expect(textOf((await reader.next()).value)).toBe('one');
      expect(spans).toHaveLength(n);
      if (abortEarly) {
        abort.abort();
        expect(spans).toHaveLength(n + 1);
      }
      await reader.return!();
      expect(spans).toHaveLength(n + 1);
      expect(spans[n]!.status).toBe(SpanStatusCode.ERROR);
      expect(spans[n]!.attributes['encore.grpc.status_code']).toBeUndefined();
    }
  });
  test('captures responseInfo headers and trailers on unary, streaming, and error RPCs', async () => {
    const {ResponseInfo} = await import('./call');
    const metaSrv = grpcServer({
      '/echo.v1.Echo/Say': async call => {
        for await (const text of call.requests) {
          if (text === 'fail') {
            call.end(7, 'denied', [], {'x-err-meta': 'blocked'});
            return;
          }
          call.extraHeaders = {'x-grpc-hdr': 'h1'};
          call.send(text);
          call.end(0, '', [], {'x-grpc-trl': 't1'});
          return;
        }
      },
      '/echo.v1.Echo/Repeat': async call => {
        for await (const text of call.requests) {
          call.extraHeaders = {'x-stream-hdr': 'sh1'};
          call.send(`${text}:1`);
          call.send(`${text}:2`);
          call.end(0, '', [], {'x-stream-trl': 'st1'});
          return;
        }
      },
    });
    const metaPort = await new Promise<number>(resolve =>
      metaSrv.listen(0, '127.0.0.1', () =>
        resolve((metaSrv.address() as {port: number}).port),
      ),
    );
    try {
      const metaClient = client(`http://127.0.0.1:${metaPort}`);
      const info = new ResponseInfo();

      const res = await metaClient.unary(
        Say,
        {text: 'hi'},
        {responseInfo: info},
      );
      expect(textOf(res)).toBe('hi');
      expect(info.status).toBe(200);
      expect(info.headers.get('x-grpc-hdr')).toBe('h1');
      expect(info.trailers.get('x-grpc-trl')).toBe('t1');

      // Error response metadata
      const err = await failure(
        metaClient.unary(Say, {text: 'fail'}, {responseInfo: info}),
      );
      expect(err.code).toBe('permission_denied');
      expect(info.status).toBe(200);
      expect(info.headers.get('x-err-meta')).toBe('blocked');
      expect(info.trailers.get('x-grpc-trl')).toBeNull();

      // Server stream: headers during iteration, trailers after completion
      const got: string[] = [];
      for await (const m of metaClient.serverStream(
        Repeat,
        {text: 'a'},
        {responseInfo: info},
      )) {
        expect(info.status).toBe(200);
        expect(info.headers.get('x-stream-hdr')).toBe('sh1');
        got.push(textOf(m));
      }
      expect(got).toEqual(['a:1', 'a:2']);
      expect(info.trailers.get('x-stream-trl')).toBe('st1');
    } finally {
      metaSrv.close();
    }
  });
});

describe('the gRPC module', () => {
  test('imports without connect-es, which only a call needs', async () => {
    // A process where @connectrpc/connect-node fails to load, as one that
    // never installed it: the module and its clients still load, and the
    // call fails saying what to install.
    const script = `
      Bun.plugin({
        setup(build) {
          build.onLoad({filter: /@connectrpc.connect-node./}, () => {
            throw new Error('not installed');
          });
        },
      });
      const {ServiceClient} = await import(${JSON.stringify(`${import.meta.dir}/grpc.ts`)});
      const {service} = await import(${JSON.stringify(`${import.meta.dir}/mod.ts`)});
      const {createFileRegistry, fromBinary} = await import('@bufbuild/protobuf');
      const {base64Decode} = await import('@bufbuild/protobuf/wire');
      const {FileDescriptorSetSchema} = await import('@bufbuild/protobuf/wkt');
      const Echo = createFileRegistry(
        fromBinary(FileDescriptorSetSchema, base64Decode(${JSON.stringify(data)})),
      ).getService('echo.v1.Echo');
      const echo = new ServiceClient(
        service('echo'),
        {baseUrl: 'http://127.0.0.1:1'},
        Echo,
      );
      console.log('imported');
      try {
        await echo.unary(Echo.method.say, {text: 'hi'});
      } catch (err) {
        console.log(err.message);
      }
    `;
    const proc = Bun.spawn([process.execPath, '-e', script], {
      stdout: 'pipe',
      stderr: 'pipe',
    });
    const out = await new Response(proc.stdout).text();
    expect(await proc.exited).toBe(0);
    expect(out).toContain('imported');
    expect(out).toContain(
      'npm install @bufbuild/protobuf@^2.17 @connectrpc/connect@^2.2 @connectrpc/connect-node@^2.2',
    );
  });
});
