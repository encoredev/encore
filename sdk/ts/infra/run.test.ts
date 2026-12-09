import {describe, expect, expectTypeOf, test} from 'bun:test';
import {
  create,
  createFileRegistry,
  fromBinary,
  toBinary,
} from '@bufbuild/protobuf';
import {
  FieldDescriptorProto_Label,
  FieldDescriptorProto_Type,
  FileDescriptorSetSchema,
} from '@bufbuild/protobuf/wkt';
import {createClient} from '@connectrpc/connect';
import {
  connectNodeAdapter,
  createGrpcTransport,
} from '@connectrpc/connect-node';
import {existsSync, readFileSync} from 'node:fs';
import http2 from 'node:http2';
import {connect, createServer} from 'node:net';
import {join} from 'node:path';
import {pathToFileURL} from 'node:url';
import type {App} from './run';

const sdkRoot = join(import.meta.dir);
function sdk(path: string): string {
  return JSON.stringify(pathToFileURL(join(sdkRoot, path)).href);
}

/** Minimal runtime config in development mode (so signal watchers can be tested). */
function runtimeConfig(): string {
  const varint = (n: number): number[] => {
    const out: number[] = [];
    for (;;) {
      const b = n & 0x7f;
      n >>>= 7;
      out.push(n ? b | 0x80 : b);
      if (!n) return out;
    }
  };
  const msg = (field: number, body: number[]): number[] => [
    ...varint((field << 3) | 2),
    ...varint(body.length),
    ...body,
  ];
  const str = (field: number, value: string): number[] =>
    msg(field, [...new TextEncoder().encode(value)]);

  // Environment{app_id=1, env_name=4}
  const environment = [...str(1, 'app'), ...str(4, 'dev')];
  // Deployment{hosted_services=5}; HostedService{name=1}
  const deployment = [...msg(5, str(1, 'svc'))];
  // RuntimeConfig{environment=1, deployment=3}
  const cfg = [...msg(1, environment), ...msg(3, deployment)];
  return Buffer.from(Uint8Array.from(cfg)).toString('base64');
}

async function freeAddr(): Promise<string> {
  const srv = createServer();
  await new Promise<void>(resolve => srv.listen(0, '127.0.0.1', resolve));
  const addr = srv.address() as {port: number};
  await new Promise<void>(resolve => srv.close(() => resolve()));
  return `127.0.0.1:${addr.port}`;
}

describe('entrypoints', () => {
  test('listenAddr reads ENCORE_LISTEN_ADDR, PORT, or defaults to 0.0.0.0:8080', async () => {
    const {listenAddr} = await import('./listen_addr');
    const origListen = process.env.ENCORE_LISTEN_ADDR;
    const origPort = process.env.PORT;
    try {
      process.env.ENCORE_LISTEN_ADDR = '127.0.0.1:4321';
      process.env.PORT = '9000';
      expect(listenAddr()).toBe('127.0.0.1:4321');

      delete process.env.ENCORE_LISTEN_ADDR;
      expect(listenAddr()).toBe('0.0.0.0:9000');

      delete process.env.PORT;
      expect(listenAddr()).toBe('0.0.0.0:8080');
    } finally {
      if (origListen === undefined) delete process.env.ENCORE_LISTEN_ADDR;
      else process.env.ENCORE_LISTEN_ADDR = origListen;
      if (origPort === undefined) delete process.env.PORT;
      else process.env.PORT = origPort;
    }
  });

  test('start() does not install SIGTERM listeners and shutdown.finish() completes cleanly', async () => {
    const script = `
      import { start } from ${sdk('mod.ts')};
      import { finish } from ${sdk('shutdown/mod.ts')};

      const before = process.listenerCount('SIGTERM');
      await start({ subscriptions: false });
      const mid = process.listenerCount('SIGTERM');
      await start();
      const after = process.listenerCount('SIGTERM');
      if (before !== mid || before !== after) {
        console.error('SIGTERM listeners changed:', before, mid, after);
        process.exit(2);
      }
      const res = await finish();
      if (res !== 'success') {
        console.error('unexpected shutdown result:', res);
        process.exit(3);
      }
      console.log('ok');
    `;
    const proc = Bun.spawn({
      cmd: [process.execPath, '-e', script],
      env: {
        ...process.env,
        NODE_ENV: 'production',
        ENCORE_RUNTIME_CONFIG: runtimeConfig(),
      },
      stdout: 'pipe',
      stderr: 'pipe',
    });
    const [out, err, code] = await Promise.all([
      new Response(proc.stdout).text(),
      new Response(proc.stderr).text(),
      proc.exited,
    ]);
    expect(code, err).toBe(0);
    expect(out.trim()).toBe('ok');
  });

  test('run() serves a Node RequestListener and drains cleanly on SIGTERM', async () => {
    const addr = await freeAddr();
    const script = `
      import { run } from ${sdk('mod.ts')};

      await run((req, res) => {
        res.statusCode = 200;
        res.setHeader('content-type', 'text/plain');
        res.end('node:' + req.url);
      });
      console.log('returned');
    `;
    const proc = Bun.spawn({
      cmd: [process.execPath, '-e', script],
      env: {
        ...process.env,
        NODE_ENV: 'production',
        ENCORE_RUNTIME_CONFIG: runtimeConfig(),
        ENCORE_LISTEN_ADDR: addr,
      },
      stdout: 'pipe',
      stderr: 'pipe',
    });

    const deadline = Date.now() + 10_000;
    let body = '';
    while (Date.now() < deadline) {
      try {
        const resp = await fetch(`http://${addr}/hello`);
        expect(resp.status).toBe(200);
        body = await resp.text();
        break;
      } catch {
        await Bun.sleep(25);
      }
    }
    expect(body).toBe('node:/hello');

    proc.kill('SIGTERM');
    const [out, err, code] = await Promise.all([
      new Response(proc.stdout).text(),
      new Response(proc.stderr).text(),
      proc.exited,
    ]);
    expect(code, err).toBe(0);
    expect(out.trim()).toBe('returned');
  });

  /** Runs `script` as a service, and sends it GET requests until `/stop`. */
  async function served(
    script: string,
    paths: string[],
  ): Promise<{replies: [number, string][]; out: string; err: string}> {
    const addr = await freeAddr();
    const proc = Bun.spawn({
      cmd: [process.execPath, '-e', script],
      env: {
        ...process.env,
        NODE_ENV: 'production',
        ENCORE_RUNTIME_CONFIG: runtimeConfig(),
        ENCORE_LISTEN_ADDR: addr,
      },
      stdout: 'pipe',
      stderr: 'pipe',
    });
    const replies: [number, string][] = [];
    const deadline = Date.now() + 10_000;
    for (const path of [...paths, '/stop']) {
      for (;;) {
        try {
          const resp = await fetch(`http://${addr}${path}`);
          replies.push([resp.status, await resp.text()]);
          break;
        } catch (e) {
          if (replies.length > 0 || Date.now() > deadline) throw e;
          await Bun.sleep(25);
        }
      }
    }
    const [out, err, code] = await Promise.all([
      new Response(proc.stdout).text(),
      new Response(proc.stderr).text(),
      proc.exited,
    ]);
    expect(code, err).toBe(0);
    return {replies: replies.slice(0, -1), out: out.trim(), err};
  }

  const REFUSAL = 'pass a Fetch handler as run({fetch: handler})';

  test('run() serves a function as a Node listener, whatever parameters it declares', async () => {
    // By the path: a listener declaring no parameters, a bound one, one
    // returning a promise whose rejection the app handles, and a Fetch
    // handler's Response, which run() refuses.
    const {replies, out, err} = await served(
      `
      import { run } from ${sdk('mod.ts')};
      import { begin } from ${sdk('shutdown/mod.ts')};

      const rest = (...args) => args[1].end('rest:' + args[0].url);
      const bound = function (prefix, req, res) {
        res.end(prefix + req.url);
      }.bind(null, 'bound:');

      await run((...args) => {
        const [req, res] = args;
        if (req.url === '/stop') {
          res.end('stopping');
          setTimeout(() => begin(), 10);
          return;
        }
        if (req.url === '/bound') return bound(...args);
        if (req.url === '/handled') {
          const failing = Promise.reject(new Error('handled by the app'));
          failing.catch(() => res.end('handled'));
          return failing;
        }
        if (req.url === '/fetch') return new Response('never sent');
        return rest(...args);
      }, { signals: false, tracing: false });
      console.log('returned');
    `,
      ['/rest', '/bound', '/handled', '/fetch', '/fetch'],
    );
    expect(replies).toEqual([
      [200, 'rest:/rest'],
      [200, 'bound:/bound'],
      [200, 'handled'],
      [500, 'Internal Server Error'],
      [500, 'Internal Server Error'],
    ]);
    expect(out).toBe('returned');
    // Said once, not for every request.
    expect(err.split(REFUSAL)).toHaveLength(2);
  });

  test('run() refuses an async Fetch handler passed as a function', async () => {
    const {replies, out, err} = await served(
      `
      import { run } from ${sdk('mod.ts')};
      import { begin } from ${sdk('shutdown/mod.ts')};

      await run(async (req, res) => {
        if (req.url === '/stop') {
          res.end('stopping');
          setTimeout(() => begin(), 10);
          return;
        }
        return new Response('never sent');
      }, { signals: false, tracing: false });
      console.log('returned');
    `,
      ['/fetch'],
    );
    expect(replies).toEqual([[500, 'Internal Server Error']]);
    expect(out).toBe('returned');
    expect(err).toContain(REFUSAL);
  });

  test('run() serves a Web Fetch { fetch } app and respects signals: false', async () => {
    const addr = await freeAddr();
    const script = `
      import { run } from ${sdk('mod.ts')};
      import { begin } from ${sdk('shutdown/mod.ts')};

      const app = {
        async fetch(req) {
          const url = new URL(req.url);
          if (url.pathname === '/stop') {
            setTimeout(() => begin(), 10);
          }
          return new Response('fetch:' + url.pathname, {
            headers: { 'x-served': 'yes' },
          });
        },
      };
      const before = process.listenerCount('SIGTERM');
      const done = run(app, { signals: false, tracing: false });
      if (process.listenerCount('SIGTERM') !== before) {
        console.error('SIGTERM listener installed despite signals: false');
        process.exit(2);
      }
      await done;
      console.log('returned');
    `;
    const proc = Bun.spawn({
      cmd: [process.execPath, '-e', script],
      env: {
        ...process.env,
        NODE_ENV: 'production',
        ENCORE_RUNTIME_CONFIG: runtimeConfig(),
        ENCORE_LISTEN_ADDR: addr,
      },
      stdout: 'pipe',
      stderr: 'pipe',
    });

    const deadline = Date.now() + 10_000;
    let body = '';
    let header = '';
    while (Date.now() < deadline) {
      try {
        const resp = await fetch(`http://${addr}/stop`);
        expect(resp.status).toBe(200);
        body = await resp.text();
        header = resp.headers.get('x-served') ?? '';
        break;
      } catch {
        await Bun.sleep(25);
      }
    }
    expect(body).toBe('fetch:/stop');
    expect(header).toBe('yes');

    const [out, err, code] = await Promise.all([
      new Response(proc.stdout).text(),
      new Response(proc.stderr).text(),
      proc.exited,
    ]);
    expect(code, err).toBe(0);
    expect(out.trim()).toBe('returned');
  });

  test('run() streams a Fetch response no faster than its client reads it', async () => {
    const addr = await freeAddr();
    const script = `
      import { run } from ${sdk('mod.ts')};
      import { begin } from ${sdk('shutdown/mod.ts')};

      const chunk = new Uint8Array(64 * 1024);
      const total = 4096; // 256 MiB
      let pulled = 0;
      let cancelled = false;
      let lateCancelled = false;
      const app = {
        async fetch(req) {
          const path = new URL(req.url).pathname;
          if (path === '/state') {
            return Response.json({ pulled, cancelled, lateCancelled });
          }
          if (path === '/late') {
            // Answers once its client has gone.
            await new Promise(resolve => setTimeout(resolve, 300));
            return new Response(
              new ReadableStream({
                pull(controller) {
                  controller.enqueue(chunk);
                },
                cancel() {
                  lateCancelled = true;
                },
              }),
            );
          }
          if (path === '/cookies') {
            const headers = new Headers();
            headers.append('set-cookie', 'a=1; Expires=Wed, 21 Oct 2026 07:28:00 GMT');
            headers.append('set-cookie', 'b=2; Path=/');
            return new Response('ok', { headers });
          }
          if (path === '/stop') {
            setTimeout(() => begin(), 10);
            return new Response('stopping');
          }
          return new Response(
            new ReadableStream({
              pull(controller) {
                if (pulled === total) return controller.close();
                pulled++;
                controller.enqueue(chunk);
              },
              cancel() {
                cancelled = true;
              },
            }),
          );
        },
      };
      await run(app, { signals: false, tracing: false });
    `;
    const proc = Bun.spawn({
      cmd: [process.execPath, '-e', script],
      env: {
        ...process.env,
        NODE_ENV: 'production',
        ENCORE_RUNTIME_CONFIG: runtimeConfig(),
        ENCORE_LISTEN_ADDR: addr,
      },
      stdout: 'pipe',
      stderr: 'pipe',
    });
    type State = {pulled: number; cancelled: boolean; lateCancelled: boolean};
    const state = async (): Promise<State> =>
      (await fetch(`http://${addr}/state`)).json() as Promise<State>;
    const deadline = Date.now() + 10_000;
    for (;;) {
      try {
        await state();
        break;
      } catch (err) {
        if (Date.now() > deadline) throw err;
        await Bun.sleep(25);
      }
    }

    // Each Set-Cookie is a header of its own.
    const cookies = await fetch(`http://${addr}/cookies`);
    expect(cookies.headers.getSetCookie()).toEqual([
      'a=1; Expires=Wed, 21 Oct 2026 07:28:00 GMT',
      'b=2; Path=/',
    ]);

    // A client that asks for the body and reads none of it.
    const [host, port] = addr.split(':');
    const client = connect(Number(port), host!);
    await new Promise<void>(resolve => client.once('connect', resolve));
    client.pause();
    client.write(`GET /body HTTP/1.1\r\nHost: ${addr}\r\n\r\n`);

    // What the app is asked for settles well short of the whole body.
    let pulled = -1;
    for (;;) {
      await Bun.sleep(200);
      const now = (await state()).pulled;
      if (now === pulled) break;
      pulled = now;
    }
    expect(pulled).toBeGreaterThan(0);
    expect(pulled).toBeLessThan(2048);

    // And once the client has gone, for no more of it.
    client.destroy();
    const gone = Date.now() + 5_000;
    while (!(await state()).cancelled && Date.now() < gone) await Bun.sleep(25);
    expect((await state()).cancelled).toBe(true);

    // A body answered to a client that had already gone is cancelled too.
    const early = connect(Number(port), host!);
    await new Promise<void>(resolve => early.once('connect', resolve));
    early.write(`GET /late HTTP/1.1\r\nHost: ${addr}\r\n\r\n`);
    await Bun.sleep(50);
    early.destroy();
    const late = Date.now() + 5_000;
    while (!(await state()).lateCancelled && Date.now() < late) {
      await Bun.sleep(25);
    }
    expect((await state()).lateCancelled).toBe(true);

    await fetch(`http://${addr}/stop`);
    const [err, code] = await Promise.all([
      new Response(proc.stderr).text(),
      proc.exited,
    ]);
    expect(code, err).toBe(0);
  });

  test('connectNodeAdapter is assignable to App', () => {
    const adapter = connectNodeAdapter({routes: () => {}});
    expectTypeOf(adapter).toExtend<App>();
  });

  // `cargo xtask build-ts-runtime` runs `tsc-esm-fix` so `dist/` is runnable
  // directly under Node ESM; skip Node runs if `dist/` has not been built for
  // Node yet.
  const distModPath = join(sdkRoot, 'dist/mod.js');
  const hasNodeDist =
    existsSync(distModPath) &&
    existsSync(join(sdkRoot, 'dist/internal/runtime/napi/napi.cjs')) &&
    readFileSync(distModPath, 'utf8').includes('./run.js');
  const runtimes: {
    name: string;
    cmd: (script: string) => string[];
    mod: (p: string) => string;
  }[] = [
    {
      name: 'Bun',
      cmd: script => [process.execPath, '-e', script],
      mod: p => sdk(p),
    },
    ...(hasNodeDist
      ? [
          {
            name: 'Node',
            cmd: (script: string) => [
              'node',
              '--input-type=module',
              '-e',
              script,
            ],
            mod: (p: string) =>
              JSON.stringify(
                pathToFileURL(join(sdkRoot, 'dist', p.replace(/\.ts$/, '.js')))
                  .href,
              ),
          },
        ]
      : []),
  ];

  /** Minimal protobuf descriptor for `echo.v1.Echo` (unary `Say` + server-streaming `Repeat`). */
  const echoFdsBytes: number[] = Array.from(
    toBinary(
      FileDescriptorSetSchema,
      create(FileDescriptorSetSchema, {
        file: [
          {
            name: 'echo/v1/echo.proto',
            package: 'echo.v1',
            syntax: 'proto3',
            messageType: [
              {
                name: 'Msg',
                field: [
                  {
                    name: 'text',
                    number: 1,
                    type: FieldDescriptorProto_Type.STRING,
                    label: FieldDescriptorProto_Label.OPTIONAL,
                    jsonName: 'text',
                  },
                ],
              },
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
                ],
              },
            ],
          },
        ],
      }),
    ),
  );
  const echoRegistry = createFileRegistry(
    fromBinary(FileDescriptorSetSchema, Uint8Array.from(echoFdsBytes)),
  );
  const EchoService = echoRegistry.getService('echo.v1.Echo')!;

  /** Sends one HTTP/2 request over `session` and collects status, body, and trailers. */
  function h2Request(
    session: http2.ClientHttp2Session,
    headers: http2.OutgoingHttpHeaders,
    body?: string,
  ): Promise<{
    status: number;
    headers: http2.IncomingHttpHeaders;
    body: string;
    trailers: http2.IncomingHttpHeaders;
  }> {
    return new Promise((resolve, reject) => {
      const req = session.request(headers);
      let status = 0;
      let respHeaders: http2.IncomingHttpHeaders = {};
      let trailers: http2.IncomingHttpHeaders = {};
      const chunks: Buffer[] = [];
      req.on('response', h => {
        status = Number(h[':status'] ?? 0);
        respHeaders = h;
      });
      req.on('trailers', t => {
        trailers = t;
      });
      req.on('data', (c: Buffer) => chunks.push(c));
      req.on('end', () =>
        resolve({
          status,
          headers: respHeaders,
          body: Buffer.concat(chunks).toString(),
          trailers,
        }),
      );
      req.on('error', reject);
      if (body !== undefined) req.write(body);
      req.end();
    });
  }

  for (const rt of runtimes) {
    test(`run() serves HTTP/1.1 and HTTP/2 (h2c) on the same port and drains in-flight h2c streams (${rt.name})`, async () => {
      const addr = await freeAddr();
      const script = `
        import { run } from ${rt.mod('mod.ts')};
        import { begin } from ${rt.mod('shutdown/mod.ts')};

        await run((req, res) => {
          if (req.url === '/slow') {
            setTimeout(() => {
              res.writeHead(200, { 'content-type': 'text/plain' });
              res.end('slow:' + req.httpVersion);
            }, 150);
            return;
          }
          if (req.url === '/trailers') {
            res.writeHead(200, { 'content-type': 'application/grpc' });
            res.addTrailers({ 'grpc-status': '0', 'x-trailer': 'ok' });
            res.end('body');
            return;
          }
          if (req.url === '/stop') {
            res.writeHead(200, { 'content-type': 'text/plain' });
            res.end('stopping');
            setTimeout(() => begin(), 10);
            return;
          }
          res.writeHead(200, { 'content-type': 'text/plain' });
          res.end('proto:' + req.httpVersion + ':' + req.url);
        }, { signals: false });
        console.log('returned');
      `;
      const proc = Bun.spawn({
        cmd: rt.cmd(script),
        cwd: sdkRoot,
        env: {
          ...process.env,
          NODE_ENV: 'production',
          ENCORE_RUNTIME_CONFIG: runtimeConfig(),
          ENCORE_LISTEN_ADDR: addr,
        },
        stdout: 'pipe',
        stderr: 'pipe',
      });

      const deadline = Date.now() + 10_000;
      let h1Body = '';
      while (Date.now() < deadline) {
        if (proc.exitCode !== null) {
          throw new Error(
            `server exited early (${proc.exitCode}): ${await new Response(proc.stderr).text()}`,
          );
        }
        try {
          const resp = await fetch(`http://${addr}/one`);
          expect(resp.status).toBe(200);
          h1Body = await resp.text();
          break;
        } catch {
          await Bun.sleep(25);
        }
      }
      expect(h1Body).toBe('proto:1.1:/one');

      const client = http2.connect(`http://${addr}`);
      try {
        const h2 = await h2Request(client, {':method': 'GET', ':path': '/two'});
        expect(h2.status).toBe(200);
        expect(h2.body).toBe('proto:2.0:/two');

        const tr = await h2Request(client, {
          ':method': 'GET',
          ':path': '/trailers',
        });
        expect(tr.status).toBe(200);
        expect(tr.body).toBe('body');
        expect(tr.trailers['grpc-status']).toBe('0');
        expect(tr.trailers['x-trailer']).toBe('ok');

        // Start a slow h2c stream, trigger shutdown while it is in flight,
        // and verify the stream drains cleanly with 200 before the server exits.
        const slow = h2Request(client, {':method': 'GET', ':path': '/slow'});
        await Bun.sleep(30);
        const stopResp = await fetch(`http://${addr}/stop`);
        expect(stopResp.status).toBe(200);

        const slowRes = await slow;
        expect(slowRes.status).toBe(200);
        expect(slowRes.body).toBe('slow:2.0');
      } finally {
        client.close();
      }

      const [out, err, code] = await Promise.all([
        new Response(proc.stdout).text(),
        new Response(proc.stderr).text(),
        proc.exited,
      ]);
      expect(code, err).toBe(0);
      expect(out.trim()).toBe('returned');
    });

    test(`run() serves a @connectrpc/connect-node gRPC service over h2c with tracing, Request Context, streaming, and graceful drain (${rt.name})`, async () => {
      const addr = await freeAddr();
      const script = `
        import { createFileRegistry, fromBinary } from '@bufbuild/protobuf';
        import { FileDescriptorSetSchema } from '@bufbuild/protobuf/wkt';
        import { connectNodeAdapter } from '@connectrpc/connect-node';
        import { trace } from '@opentelemetry/api';
        import { run } from ${rt.mod('mod.ts')};
        import { Field } from ${rt.mod('reqctx/mod.ts')};
        import { begin } from ${rt.mod('shutdown/mod.ts')};

        const tenant = new Field('tenant');
        const reg = createFileRegistry(
          fromBinary(
            FileDescriptorSetSchema,
            Uint8Array.from(${JSON.stringify(echoFdsBytes)}),
          ),
        );
        const EchoService = reg.getService('echo.v1.Echo');

        const adapter = connectNodeAdapter({
          routes(router) {
            router.service(EchoService, {
              async say(req) {
                if (req.text === 'slow') {
                  setTimeout(() => begin(), 20);
                  await new Promise(resolve => setTimeout(resolve, 150));
                }
                const span = trace.getActiveSpan();
                const traceId = span ? span.spanContext().traceId : 'none';
                const t = tenant.get() ?? 'missing';
                return { text: req.text + '|trace=' + traceId + '|tenant=' + t };
              },
              async *repeat(req) {
                for (let i = 1; i <= 3; i++) {
                  yield { text: req.text + ':' + i };
                }
              },
            });
          },
          fallback(req, res) {
            if (req.url === '/health') {
              res.writeHead(200);
              res.end('ok');
              return;
            }
            res.writeHead(404);
            res.end();
          },
        });

        await run(adapter, { signals: false });
        console.log('returned');
      `;
      const proc = Bun.spawn({
        cmd: rt.cmd(script),
        cwd: sdkRoot,
        env: {
          ...process.env,
          NODE_ENV: 'production',
          ENCORE_RUNTIME_CONFIG: runtimeConfig(),
          ENCORE_LISTEN_ADDR: addr,
        },
        stdout: 'pipe',
        stderr: 'pipe',
      });

      const deadline = Date.now() + 10_000;
      while (Date.now() < deadline) {
        if (proc.exitCode !== null) {
          throw new Error(
            `server exited early (${proc.exitCode}): ${await new Response(proc.stderr).text()}`,
          );
        }
        try {
          const r = await fetch(`http://${addr}/health`);
          if (r.ok) break;
        } catch {
          await Bun.sleep(25);
        }
      }

      const transport = createGrpcTransport({
        baseUrl: `http://${addr}`,
      });
      type EchoClient = {
        say(
          req: {text: string},
          opts?: {headers?: Record<string, string>},
        ): Promise<{text: string}>;
        repeat(req: {text: string}): AsyncIterable<{text: string}>;
      };
      const client = createClient(
        EchoService,
        transport,
      ) as unknown as EchoClient;

      const traceId = '0123456789abcdef0123456789abcdef';
      const sayResp = await client.say(
        {text: 'hello'},
        {
          headers: {
            traceparent: `00-${traceId}-1234567890abcdef-01`,
            'x-encore-meta-ctx-tenant': Buffer.from(
              JSON.stringify('acme'),
            ).toString('base64url'),
          },
        },
      );
      expect(sayResp.text).toBe(`hello|trace=${traceId}|tenant=acme`);

      const streamed: string[] = [];
      for await (const msg of client.repeat({text: 'ping'})) {
        streamed.push(msg.text);
      }
      expect(streamed).toEqual(['ping:1', 'ping:2', 'ping:3']);

      // In-flight unary gRPC call triggers shutdown mid-call and must still complete.
      const slowResp = await client.say({text: 'slow'});
      expect(slowResp.text.startsWith('slow|trace=')).toBe(true);

      const [out, err, code] = await Promise.all([
        new Response(proc.stdout).text(),
        new Response(proc.stderr).text(),
        proc.exited,
      ]);
      expect(code, err).toBe(0);
      expect(out.trim()).toBe('returned');
    });

    test(`run() serves a Web Fetch { fetch } app over h2c with POST bodies (${rt.name})`, async () => {
      const addr = await freeAddr();
      const script = `
        import { run } from ${rt.mod('mod.ts')};
        import { begin } from ${rt.mod('shutdown/mod.ts')};

        await run({
          async fetch(req) {
            const url = new URL(req.url);
            if (url.pathname === '/stop') {
              setTimeout(() => begin(), 10);
              return new Response('stopping');
            }
            const body = await req.text();
            return Response.json({
              method: req.method,
              url: req.url,
              custom: req.headers.get('x-custom'),
              body,
            }, {
              headers: {
                'x-reply': 'h2-fetch',
                // Hop-by-hop headers must be stripped on HTTP/2 instead of throwing.
                connection: 'keep-alive',
                te: 'gzip',
              },
            });
          },
        }, { signals: false, tracing: false });
        console.log('returned');
      `;
      const proc = Bun.spawn({
        cmd: rt.cmd(script),
        cwd: sdkRoot,
        env: {
          ...process.env,
          NODE_ENV: 'production',
          ENCORE_RUNTIME_CONFIG: runtimeConfig(),
          ENCORE_LISTEN_ADDR: addr,
        },
        stdout: 'pipe',
        stderr: 'pipe',
      });

      const deadline = Date.now() + 10_000;
      while (Date.now() < deadline) {
        if (proc.exitCode !== null) {
          throw new Error(
            `server exited early (${proc.exitCode}): ${await new Response(proc.stderr).text()}`,
          );
        }
        try {
          const r = await fetch(`http://${addr}/ready`, {
            method: 'POST',
            body: 'warmup',
          });
          if (r.ok) break;
        } catch {
          await Bun.sleep(25);
        }
      }

      const client = http2.connect(`http://${addr}`);
      try {
        const res = await h2Request(
          client,
          {
            ':method': 'POST',
            ':path': '/echo?q=1',
            'content-type': 'text/plain',
            'x-custom': 'abc',
          },
          'hello h2c',
        );
        expect(res.status).toBe(200);
        expect(res.headers['x-reply']).toBe('h2-fetch');
        expect(res.headers['connection']).toBeUndefined();
        expect(res.headers['te']).toBeUndefined();
        expect(JSON.parse(res.body)).toEqual({
          method: 'POST',
          url: `http://${addr}/echo?q=1`,
          custom: 'abc',
          body: 'hello h2c',
        });

        const stop = await h2Request(client, {
          ':method': 'GET',
          ':path': '/stop',
        });
        expect(stop.status).toBe(200);
      } finally {
        client.close();
      }

      const [out, err, code] = await Promise.all([
        new Response(proc.stdout).text(),
        new Response(proc.stderr).text(),
        proc.exited,
      ]);
      expect(code, err).toBe(0);
      expect(out.trim()).toBe('returned');
    });
  }
});
