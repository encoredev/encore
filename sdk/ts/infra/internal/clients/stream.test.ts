import {afterAll, beforeAll, describe, expect, test} from 'bun:test';
import {EventEmitter} from 'node:events';
import {createServer, type Server} from 'node:http';
import type {AddressInfo} from 'node:net';
import {WebSocketServer, type WebSocket} from 'ws';
import {CallError, service} from './mod';
import {Connection} from './stream';

// A server answering each path as a stream endpoint would.
let server: Server;
let baseUrl: string;

beforeAll(async () => {
  const wss = new WebSocketServer({
    noServer: true,
    handleProtocols: p => (p.has('encore-ws') ? 'encore-ws' : false),
  });
  server = createServer((_req, res) => res.end());
  server.on('upgrade', (req, socket, head) => {
    const url = new URL(req.url!, 'http://x');
    if (url.pathname === '/refused') {
      const body = '{"code":"not_found","message":"no such room"}';
      socket.end(
        `HTTP/1.1 404 Not Found\r\nContent-Length: ${body.length}\r\nConnection: close\r\n\r\n${body}`,
      );
      return;
    }
    if (url.pathname === '/slow') return;
    wss.handleUpgrade(req, socket, head, ws => {
      const send = (v: unknown) => ws.send(JSON.stringify(v));
      switch (url.pathname) {
        case '/echo':
          ws.on('message', d => ws.send(d.toString()));
          break;
        case '/head':
          send([
            url.search,
            req.headers['x-a'],
            req.headers['x-b'],
            ws.protocol,
          ]);
          ws.close(1000);
          break;
        case '/many':
          for (let i = 0; i < 500; i++) send('x'.repeat(1000));
          ws.close(1000);
          break;
        case '/sum': {
          let n = 0;
          ws.on('message', d => {
            const v = Number(d.toString());
            n += v;
            if (v !== 0) return;
            send({n});
            ws.close(1000);
          });
          break;
        }
        case '/take':
          ws.on('message', () => ws.close(1000));
          break;
        case '/fail':
          send('first');
          ws.close(1008, 'not_found: no such log: 7');
          break;
        case '/internal':
          ws.close(1011, 'internal: an internal error occurred');
          break;
        case '/shutdown':
          send('first');
          ws.close(1001, 'the service is shutting down');
          break;
        case '/lost':
          ws.send('"first"');
          setTimeout(() => ws.terminate(), 20);
          break;
        case '/bad':
          ws.send('{');
          break;
      }
    });
  });
  await new Promise<void>(r => server.listen(0, '127.0.0.1', r));
  baseUrl = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
});
afterAll(() => void server.close());

const svc = service('nowhere');
const client = () => ({baseUrl});

async function failure(p: Promise<unknown>): Promise<CallError> {
  const err = await p.then(
    v => expect.unreachable(`resolved with ${JSON.stringify(v)}`),
    e => e as unknown,
  );
  expect(err).toBeInstanceOf(CallError);
  return err as CallError;
}

async function collect<T>(stream: AsyncIterable<T>): Promise<T[]> {
  const out: T[] = [];
  for await (const msg of stream) out.push(msg);
  return out;
}

describe('streams', () => {
  test('both ways', async () => {
    const s = await svc.streamInOut<{a: string}, {a: string}>(
      client(),
      undefined,
      {path: '/echo'},
    );
    for (const a of ['x', 'y'.repeat(1 << 20)]) {
      await s.send({a});
      expect(await s.recv()).toEqual({a});
    }
    await s.close();
    expect((await failure(s.recv())).code).toBe('canceled');
    expect((await failure(s.send({a: 'z'}))).code).toBe('canceled');
  });

  test('a handshake carries its parameters', async () => {
    const s = await svc.streamIn(
      {baseUrl, headers: {'X-A': 'client', 'X-B': 'client'}},
      {headers: {'X-A': 'call'}},
      {
        path: '/head',
        query: [
          ['q', 'x y'],
          ['left', undefined],
        ],
        headers: [['x-b', 'param']],
      },
    );
    expect(await collect(s)).toEqual([
      ['?q=x+y', 'call', 'param', 'encore-ws'],
    ]);
  });

  test('every message is received, however slowly', async () => {
    const s = await svc.streamIn<string>(client(), undefined, {path: '/many'});
    let n = 0;
    for await (const _ of s) {
      if (n++ % 100 === 0) await new Promise(r => setTimeout(r, 5));
    }
    expect(n).toBe(500);
  });

  test('breaking out of a loop closes it', async () => {
    const s = await svc.streamIn<string>(client(), undefined, {path: '/many'});
    for await (const _ of s) break;
    expect((await failure(s.recv())).code).toBe('canceled');
  });

  test('from the client, with a response and without', async () => {
    const s = await svc.streamOut<number, {n: number}>(client(), undefined, {
      path: '/sum',
      response: true,
    });
    for (const n of [1, 2, 3, 0]) await s.send(n);
    expect(await s.response()).toEqual({n: 6});
    expect(await s.response()).toEqual({n: 6});

    const missing = await svc.streamOut<number, {n: number}>(
      client(),
      undefined,
      {path: '/take', response: true},
    );
    await missing.send(1);
    expect((await failure(missing.response())).code).toBe('unavailable');

    const quiet = await svc.streamOut<number, void>(client(), undefined, {
      path: '/take',
    });
    await quiet.send(1);
    expect(await quiet.response()).toBeUndefined();
  });

  test.each([
    ['/fail', 'not_found', 404, 'no such log: 7'],
    ['/internal', 'internal', 500, 'an internal error occurred'],
    ['/shutdown', 'unavailable', 0, 'the service is shutting down'],
    ['/lost', 'unavailable', 0, 'connection was lost'],
    ['/bad', 'internal', 0, 'decoding a message'],
  ])('%s fails as its endpoint did', async (path, code, status, text) => {
    const s = await svc.streamIn(client(), undefined, {path});
    const err = await failure(collect(s));
    expect(err.code as string).toBe(code);
    expect(err.status).toBe(status);
    expect(err.message).toContain(text);

    const out = await svc.streamOut(client(), undefined, {path});
    expect((await failure(out.response())).code as string).toBe(code);
  });

  test('a refused handshake is its answer', async () => {
    const err = await failure(
      svc.streamIn(client(), undefined, {path: '/refused'}),
    );
    expect([err.code, err.status, err.message]).toEqual([
      'not_found',
      404,
      'no such room',
    ]);
    const none = await failure(
      svc.streamIn({baseUrl: 'http://127.0.0.1:1'}, undefined, {
        path: '/x',
        query: [['token', 's3cret']],
      }),
    );
    expect(none.code).toBe('unavailable');
    expect(none.message).not.toContain('s3cret');
  });

  test('a timeout limits connecting alone', async () => {
    const err = await failure(
      svc.streamIn(client(), {timeout: 30}, {path: '/slow'}),
    );
    expect(err.code).toBe('deadline_exceeded');
    const s = await svc.streamInOut<number, number>(
      client(),
      {timeout: 100},
      {path: '/echo'},
    );
    await new Promise(r => setTimeout(r, 200));
    await s.send(1);
    expect(await s.recv()).toBe(1);
    await s.close();
  });

  test('a signal ends it', async () => {
    const early = AbortSignal.abort();
    expect(
      (await failure(svc.streamIn(client(), {signal: early}, {path: '/echo'})))
        .code,
    ).toBe('canceled');
    const ctl = new AbortController();
    const s = await svc.streamIn(
      client(),
      {signal: ctl.signal},
      {path: '/echo'},
    );
    setTimeout(() => ctl.abort(), 10);
    expect((await failure(s.recv())).code).toBe('canceled');
  });

  test('Connection enforces maxQueue and maxQueueBytes when ws cannot pause', async () => {
    const fakeWs = () => {
      const ee = new EventEmitter();
      const closed: [number, string | undefined][] = [];
      return Object.assign(ee, {
        closed,
        close(code: number, reason?: string) {
          closed.push([code, reason]);
        },
        terminate() {},
      });
    };

    const ws1 = fakeWs();
    const conn1 = new Connection(ws1 as unknown as WebSocket, undefined, 2);
    ws1.emit('message', Buffer.from('{"n":1}'));
    ws1.emit('message', Buffer.from('{"n":2}'));
    ws1.emit('message', Buffer.from('{"n":3}'));
    expect(ws1.closed).toEqual([[1008, 'message queue overflow']]);
    expect((await failure(conn1.recv())).code).toBe('resource_exhausted');

    const ws2 = fakeWs();
    const conn2 = new Connection(
      ws2 as unknown as WebSocket,
      undefined,
      100,
      16,
    );
    ws2.emit('message', Buffer.from('{"a":"1234"}'));
    ws2.emit('message', Buffer.from('{"b":"1234"}'));
    expect(ws2.closed).toEqual([[1008, 'message queue overflow']]);
    expect((await failure(conn2.recv())).code).toBe('resource_exhausted');
  });
});
