import {beforeEach, expect, expectTypeOf, spyOn, test} from 'bun:test';
import {
  context,
  ROOT_CONTEXT,
  SpanKind,
  SpanStatusCode,
  trace,
  type Span,
} from '@opentelemetry/api';
import type {Backend} from '../internal/otel/backend';

class RecordingBackend implements Backend {
  n = 0;
  starts: {name: string; kind: number; parent?: Buffer}[] = [];
  ends: Buffer[] = [];

  startSpan(
    name: string,
    kind: number,
    parent: Buffer | undefined,
    tracestate?: string,
  ) {
    this.starts.push({name, kind, parent});
    const ctx = Buffer.alloc(25);
    if (parent) parent.copy(ctx, 0, 0, 16);
    else ctx.fill(++this.n, 0, 16);
    ctx.writeUInt32BE(++this.n, 20);
    ctx[24] = parent?.[24] ?? 1;
    return {
      ctx,
      tracestate: tracestate ?? '',
      startUnixNanos: 1000n,
      startMonoNanos: 7n,
    };
  }

  endSpan(packed: Buffer) {
    this.ends.push(packed);
  }
}

const mode = process.env.ENCORE_TRACING_TEST_MODE;

// Each process starts with native runtime configuration and untouched globals.
if (!mode) {
  for (const manager of ['private', 'external']) {
    test(`public tracing with ${manager} context manager`, () => {
      const environment = [0x0a, 3, ...Buffer.from('app')];
      const proc = Bun.spawnSync({
        cmd: [process.execPath, 'test', import.meta.path],
        cwd: import.meta.dir,
        env: {
          ...process.env,
          ENCORE_TRACING_TEST_MODE: manager,
          ENCORE_RUNTIME_CONFIG: Buffer.from([
            0x0a,
            environment.length,
            ...environment,
          ]).toString('base64'),
        },
      });
      if (proc.exitCode !== 0) {
        throw new Error(proc.stderr.toString() + proc.stdout.toString());
      }
      if (manager !== 'private') return;
      const record = proc.stderr
        .toString()
        .split('\n')
        .filter(line => line.startsWith('{'))
        .map(line => JSON.parse(line))
        .find(record => record.message === 'tracing correlation');
      expect(record).toMatchObject({
        trace_id: record.expected_trace_id,
        span_id: record.expected_span_id,
      });
    });
  }
} else {
  const {ContextManager} = await import('../internal/otel/context_manager');
  if (mode === 'external') {
    context.setGlobalContextManager(new ContextManager());
  }
  const apiRegistry = () => ({
    ...((globalThis as Record<symbol, unknown>)[
      Symbol.for('opentelemetry.js.api.1')
    ] as Record<string, unknown> | undefined),
  });
  const originalRegistry = apiRegistry();
  const {RT} = await import('../internal/runtime/mod');
  const backend = new RecordingBackend();
  spyOn(RT, 'telemetry').mockReturnValue(
    backend as unknown as ReturnType<typeof RT.telemetry>,
  );
  const {instrumentHTTP, span, tracerProvider} =
    await import('@encore.dev/sdk/tracing');
  const {activeContext} = await import('../internal/otel/context');
  const active = () => trace.getSpan(activeContext());
  beforeEach(() => {
    backend.starts = [];
    backend.ends = [];
  });

  if (mode === 'private') {
    test('sync results and throws preserve values and complete once', () => {
      let captured!: Span;
      const value = span(
        'place_order',
        {attributes: {'order.id': 'one'}},
        current => {
          captured = current;
          expect(active()).toBe(current);
          expect(current.isRecording()).toBe(true);
          expect(backend.ends).toHaveLength(0);
          return 42;
        },
      );
      expectTypeOf(value).toEqualTypeOf<number>();
      expect(value).toBe(42);
      expect(captured.isRecording()).toBe(false);
      const error = new Error('invalid order');
      let caught: unknown;
      try {
        span('validate_order', () => {
          throw error;
        });
      } catch (original) {
        caught = original;
      }
      expect(caught).toBe(error);
      expect(backend.ends).toHaveLength(2);
      expect(backend.ends[0]![2]).toBe(SpanStatusCode.UNSET);
      expect(backend.ends[1]![2]).toBe(SpanStatusCode.ERROR);
      expect(active()).toBeUndefined();
    });

    test('async results and rejections complete only at settlement', async () => {
      let finish!: (value: number) => void;
      let captured!: Span;
      const result = span('place_order', current => {
        captured = current;
        return new Promise<number>(resolve => {
          finish = resolve;
        });
      });
      expectTypeOf(result).toEqualTypeOf<Promise<number>>();
      expect(captured.isRecording()).toBe(true);
      expect(backend.ends).toHaveLength(0);
      finish(7);
      expect(await result).toBe(7);
      expect(captured.isRecording()).toBe(false);
      expect(backend.ends).toHaveLength(1);
      for (const reason of [new Error('invalid order'), 'rejected']) {
        const completed = backend.ends.length;
        let reject!: (reason: unknown) => void;
        const rejected = span(
          'validate_order',
          () =>
            new Promise<never>((_resolve, fail) => {
              reject = fail;
            }),
        );
        expect(backend.ends).toHaveLength(completed);
        reject(reason);
        await expect(rejected).rejects.toBe(reason);
        expect(backend.ends.at(-1)![2]).toBe(SpanStatusCode.ERROR);
      }
      expect(backend.ends).toHaveLength(3);
      const union = span('union', (): string | PromiseLike<number> =>
        Promise.resolve(3),
      );
      expectTypeOf(union).toEqualTypeOf<string | Promise<number>>();
      expect(await union).toBe(3);
    });

    test('PromiseLike success and rejection read then once and complete once', async () => {
      const error = new Error('then failed');
      for (const reason of [undefined, error]) {
        let reads = 0;
        const value: PromiseLike<number> = {
          get then() {
            reads++;
            return ((resolve, reject) => {
              if (reason) reject!(reason);
              else resolve!(9);
            }) as PromiseLike<number>['then'];
          },
        };
        const result = span('thenable', () => value);
        expectTypeOf(result).toEqualTypeOf<Promise<number>>();
        if (reason) await expect(result).rejects.toBe(reason);
        else expect(await result).toBe(9);
        expect(reads).toBe(1);
      }
      expect(backend.ends).toHaveLength(2);
    });
  }

  test('HTTP handlers continue incoming traces and request fields across awaits', async () => {
    const {Field} = await import('../reqctx/mod');
    const tenant = Field.named<string>('tenant');
    const traceId = '0123456789abcdef0123456789abcdef';
    const parentId = '1234567890abcdef';
    const request = new Request('http://shop.test/orders/one', {
      method: 'POST',
      headers: {
        traceparent: `00-${traceId}-${parentId}-01`,
        tracestate: 'vendor=value',
        'x-encore-meta-ctx-tenant': Buffer.from(
          JSON.stringify('acme'),
        ).toString('base64url'),
      },
    });
    const response = new Response('placed', {status: 201});
    let server!: Span;
    const handler = instrumentHTTP(async (received: Request) => {
      expect(received).toBe(request);
      server = active()!;
      expect(server.spanContext().traceId).toBe(traceId);
      expect(server.spanContext().traceState?.serialize()).toBe('vendor=value');
      expect(backend.starts[0]!.kind).toBe(SpanKind.SERVER);
      expect(backend.starts[0]!.parent?.toString('hex', 16, 24)).toBe(parentId);
      await new Promise(resolve => setTimeout(resolve, 1));
      expect(active()).toBe(server);
      expect(tenant.get()).toBe('acme');
      await span('place_order', async child => {
        expect(child.spanContext().traceId).toBe(traceId);
        expect(backend.starts[1]!.parent?.toString('hex', 16, 24)).toBe(
          server.spanContext().spanId,
        );
      });
      return response;
    });
    expect(await handler(request)).toBe(response);
    expect(backend.ends).toHaveLength(2);
    expect(server.isRecording()).toBe(false);
    expect(active()).toBeUndefined();
    expect(tenant.get()).toBeUndefined();
    expect(apiRegistry()).toEqual(originalRegistry);
  });

  test('HTTP status and thrown failures end once without consuming responses', async () => {
    for (const status of [201, 404, 500]) {
      const response = new Response('body', {status});
      const handler = instrumentHTTP(() => response);
      const result = handler(new Request('http://shop.test/'));
      expectTypeOf(result).toEqualTypeOf<Promise<Response>>();
      expect(await result).toBe(response);
      expect(response.bodyUsed).toBe(false);
      expect(backend.ends.at(-1)![2]).toBe(
        status === 500 ? SpanStatusCode.ERROR : SpanStatusCode.UNSET,
      );
    }
    expect(backend.ends).toHaveLength(3);
    for (const error of [
      new Error('failed'),
      'failed',
      {
        toString() {
          throw new Error('unprintable');
        },
      },
    ]) {
      for (const asyncFailure of [false, true]) {
        const handler = instrumentHTTP(() => {
          if (asyncFailure) return Promise.reject(error);
          throw error;
        });
        const ended = backend.ends.length;
        await expect(handler(new Request('http://shop.test/'))).rejects.toBe(
          error,
        );
        expect(backend.ends).toHaveLength(ended + 1);
        expect(backend.ends.at(-1)![2]).toBe(SpanStatusCode.ERROR);
        expect(active()).toBeUndefined();
      }
    }
  });

  test('HTTP handlers preserve receivers, arguments and response stream identity', async () => {
    const body = new ReadableStream({
      start(controller) {
        controller.enqueue(new Uint8Array([1]));
      },
    });
    const response = new Response(body);
    const owner = {
      value: 'ok',
      handle: instrumentHTTP(function (
        this: {value: string},
        request: Request,
        suffix: string,
      ) {
        expect(this.value + suffix).toBe('ok!');
        expect(request.method).toBe('GET');
        return response;
      }),
    };
    const returned = await owner.handle(new Request('http://shop.test/'), '!');
    expect(returned).toBe(response);
    expect(returned.body).toBe(response.body);
    expect(returned.bodyUsed).toBe(false);
    expect(backend.ends).toHaveLength(1);
    await returned.body!.cancel();
  });

  test('HTTP context isolates concurrent requests and never inherits ambient parents or fields', async () => {
    const {Field} = await import('../reqctx/mod');
    const tenant = Field.named<string>('http-tenant');
    await tenant.with('ambient', () =>
      span('unrelated', async ambient => {
        const handler = instrumentHTTP(async () => {
          const server = active()!;
          expect(server.spanContext().traceId).not.toBe(
            ambient.spanContext().traceId,
          );
          expect(tenant.get()).toBeUndefined();
          await new Promise(resolve => setTimeout(resolve, 1));
          expect(active()).toBe(server);
          return new Response();
        });
        await Promise.all([
          handler(new Request('http://shop.test/one')),
          handler(
            new Request('http://shop.test/two', {
              headers: {traceparent: 'invalid'},
            }),
          ),
        ]);
        expect(
          backend.starts
            .filter(s => s.kind === SpanKind.SERVER)
            .every(s => !s.parent),
        ).toBe(true);
        expect(active()).toBe(ambient);
        expect(tenant.get()).toBe('ambient');
      }),
    );
    expect(active()).toBeUndefined();
  });

  test('HTTP preserves remote sampling and bounds names for unknown methods', async () => {
    await instrumentHTTP(async () => {
      expect(active()!.spanContext().traceFlags).toBe(0);
      await span('child', child =>
        expect(child.spanContext().traceFlags).toBe(0),
      );
      return new Response();
    })(
      new Request('http://shop.test/orders/private-id?token=private', {
        method: 'PROPFIND',
        headers: {
          traceparent:
            '00-0123456789abcdef0123456789abcdef-1234567890abcdef-00',
        },
      }),
    );
    expect(backend.starts[0]!.name).toBe('HTTP');
  });

  test('Node HTTP spans cover streamed responses and incoming body callbacks', async () => {
    const http = await import('node:http');
    const {instrumentHTTP: instrumentNodeHTTP} =
      await import('@encore.dev/sdk/tracing/node');
    const {Field} = await import('../reqctx/mod');
    const tenant = Field.named<string>('tenant');
    let finish!: () => void;
    const gate = new Promise<void>(resolve => {
      finish = resolve;
    });
    let ready!: () => void;
    const streaming = new Promise<void>(resolve => {
      ready = resolve;
    });
    const observed: {span: Span | undefined; tenant: string | undefined}[] = [];
    let serverSpan!: Span;
    const server = http.createServer(
      instrumentNodeHTTP(function (request, response) {
        expect(this).toBe(server);
        expect(request).toBeInstanceOf(http.IncomingMessage);
        expect(response).toBeInstanceOf(http.ServerResponse);
        serverSpan = active()!;
        request.on('data', () => {
          observed.push({span: active(), tenant: tenant.get()});
        });
        request.on('end', () => {
          void (async () => {
            observed.push({span: active(), tenant: tenant.get()});
            await span('body_processed', async () => {
              await Promise.resolve();
            });
            response.writeHead(201);
            response.write('first');
            ready();
            await gate;
            response.end('second');
          })();
        });
      }),
    );
    await new Promise<void>(resolve => server.listen(0, '127.0.0.1', resolve));
    const address = server.address() as {port: number};
    try {
      const result = fetch(
        `http://127.0.0.1:${address.port}/orders/one?token=private`,
        {
          method: 'POST',
          headers: {
            connection: 'close',
            traceparent:
              '00-0123456789abcdef0123456789abcdef-1234567890abcdef-01',
            'x-encore-meta-ctx-tenant': 'ImFjbWUi',
          },
          body: 'order body',
        },
      );
      await streaming;
      expect(serverSpan.spanContext().traceId).toBe(
        '0123456789abcdef0123456789abcdef',
      );
      expect(serverSpan.isRecording()).toBe(true);
      expect(backend.ends).toHaveLength(1);
      finish();
      const response = await result;
      expect(response.status).toBe(201);
      expect(await response.text()).toBe('firstsecond');
      expect(observed.length).toBeGreaterThan(0);
      expect(
        observed.every(
          value => value.span === serverSpan && value.tenant === 'acme',
        ),
      ).toBe(true);
      expect(serverSpan.isRecording()).toBe(false);
      expect(backend.ends).toHaveLength(2);
      expect(active()).toBeUndefined();
    } finally {
      finish();
      server.closeAllConnections();
      await new Promise<void>(resolve => server.close(() => resolve()));
    }
  });

  test('Node HTTP listeners preserve throws and settle thenables once', async () => {
    const http = await import('node:http');
    const {instrumentHTTP: instrumentNodeHTTP} =
      await import('@encore.dev/sdk/tracing/node');
    const error = new Error('handler failed');
    const failures: unknown[] = [];
    const values: unknown[] = [];
    let reads = 0;
    const listener = instrumentNodeHTTP((request, _response) => {
      if (request.url === '/sync') throw error;
      if (request.url === '/async') return Promise.reject(error);
      return {
        get then() {
          reads++;
          return ((resolve: (value: number) => void) =>
            resolve(7)) as PromiseLike<number>['then'];
        },
      };
    });
    const server = http.createServer((request, response) => {
      try {
        const value = listener.call(server, request, response);
        Promise.resolve(value).then(
          result => {
            values.push(result);
            response.end('ok');
          },
          rejected => {
            failures.push(rejected);
            response.writeHead(500).end();
          },
        );
      } catch (caught) {
        failures.push(caught);
        response.writeHead(500).end();
      }
    });
    await new Promise<void>(resolve => server.listen(0, '127.0.0.1', resolve));
    const address = server.address() as {port: number};
    try {
      for (const path of ['/sync', '/async', '/thenable']) {
        const response = await fetch(
          `http://127.0.0.1:${address.port}${path}`,
          {headers: {connection: 'close'}},
        );
        expect(response.status).toBe(path === '/thenable' ? 200 : 500);
        await response.text();
      }
      expect(failures).toEqual([error, error]);
      expect(values).toEqual([7]);
      expect(reads).toBe(1);
      expect(backend.ends).toHaveLength(3);
      expect(
        backend.ends.slice(0, 2).every(end => end[2] === SpanStatusCode.ERROR),
      ).toBe(true);
    } finally {
      server.closeAllConnections();
      await new Promise<void>(resolve => server.close(() => resolve()));
    }
  });

  test('Node HTTP spans end once on response errors and premature disconnects and restore emitters', async () => {
    const http = await import('node:http');
    const {instrumentHTTP: instrumentNodeHTTP} =
      await import('@encore.dev/sdk/tracing/node');
    const originals: {
      request: import('node:http').IncomingMessage;
      response: import('node:http').ServerResponse;
      requestEmit: unknown;
      responseEmit: unknown;
    }[] = [];
    const closed: Promise<void>[] = [];
    const listener = instrumentNodeHTTP((request, response) => {
      if (request.url === '/abort') response.destroy();
      else if (request.url === '/error')
        response.emit('error', new Error('response failed'));
      else response.end('ok');
    });
    const server = http.createServer((request, response) => {
      originals.push({
        request,
        response,
        requestEmit: request.emit,
        responseEmit: response.emit,
      });
      closed.push(new Promise(resolve => response.once('close', resolve)));
      response.on('error', () => {
        response.writeHead(500).end();
      });
      listener.call(server, request, response);
    });
    await new Promise<void>(resolve => server.listen(0, '127.0.0.1', resolve));
    const address = server.address() as {port: number};
    try {
      for (const path of ['/ok', '/error']) {
        const response = await fetch(
          `http://127.0.0.1:${address.port}${path}`,
          {headers: {connection: 'close'}},
        );
        expect(response.status).toBe(path === '/ok' ? 200 : 500);
        await response.text();
      }
      await expect(
        fetch(`http://127.0.0.1:${address.port}/abort`, {
          headers: {connection: 'close'},
        }),
      ).rejects.toThrow();
      await Promise.all(closed);
      expect(backend.ends).toHaveLength(3);
      expect(
        backend.ends.slice(1).every(end => end[2] === SpanStatusCode.ERROR),
      ).toBe(true);
      for (const original of originals) {
        expect(original.request.emit).toBe(original.requestEmit);
        expect(original.response.emit).toBe(original.responseEmit);
        expect(original.response.listenerCount('error')).toBe(1);
      }
      expect(active()).toBeUndefined();
    } finally {
      server.closeAllConnections();
      await new Promise<void>(resolve => server.close(() => resolve()));
    }
  });

  for (const depth of [2, 3]) {
    test(`Node HTTP ${depth} nested wrappers restore emitters after completion`, async () => {
      const http = await import('node:http');
      const {instrumentHTTP: instrumentNodeHTTP} =
        await import('@encore.dev/sdk/tracing/node');
      let originalRequest!: import('node:http').IncomingMessage;
      let originalResponse!: import('node:http').ServerResponse;
      let requestEmit!: typeof originalRequest.emit;
      let responseEmit!: typeof originalResponse.emit;
      let requestDescriptor: PropertyDescriptor | undefined;
      let responseDescriptor: PropertyDescriptor | undefined;
      let replacement: import('node:events').EventEmitter['emit'] | undefined;
      const spans: Span[] = [];
      let listener: import('node:http').RequestListener = (
        request,
        response,
      ) => {
        expect(request).toBe(originalRequest);
        expect(response).toBe(originalResponse);
        for (const emitter of [request, response]) {
          emitter.once('active', () => expect(active()).toBe(spans.at(-1)));
          emitter.emit('active');
        }
        if (request.url === '/replace') {
          const bound: import('node:events').EventEmitter['emit'] =
            response.emit;
          replacement = function (
            this: import('node:http').ServerResponse,
            ...args
          ) {
            return bound.apply(this, args);
          };
          response.emit = replacement;
        }
        if (request.url === '/close') response.destroy();
        else if (request.url === '/error')
          response.emit('error', new Error('response failed'));
        else if (request.url !== '/outer-error') response.end('ok');
      };
      for (let i = 0; i < depth; i++) {
        const inner = listener;
        listener = instrumentNodeHTTP(function (request, response) {
          spans.push(active()!);
          inner.call(this, request, response);
          if (i === depth - 1 && request.url === '/outer-error')
            throw new Error('outer failed');
        });
      }
      let closed!: Promise<void>;
      const server = http.createServer((request, response) => {
        originalRequest = request;
        originalResponse = response;
        requestEmit = request.emit;
        responseEmit = response.emit;
        if (request.url === '/error') {
          for (const emitter of [request, response])
            Object.defineProperty(emitter, 'emit', {
              value: emitter.emit,
              writable: true,
              enumerable: false,
              configurable: true,
            });
        }
        requestDescriptor = Object.getOwnPropertyDescriptor(request, 'emit');
        responseDescriptor = Object.getOwnPropertyDescriptor(response, 'emit');
        closed = new Promise(resolve => response.once('close', resolve));
        response.on('error', () => response.writeHead(500).end());
        try {
          listener.call(server, request, response);
        } catch {
          for (const emitter of [request, response]) {
            emitter.once('pending', () => {
              expect(active()).toBe(spans.at(-1));
              expect(active()!.isRecording()).toBe(true);
            });
            emitter.emit('pending');
          }
          response.writeHead(500).end();
        }
      });
      await new Promise<void>(resolve =>
        server.listen(0, '127.0.0.1', resolve),
      );
      const address = server.address() as {port: number};
      try {
        for (const path of [
          '/ok',
          '/error',
          '/close',
          '/replace',
          '/outer-error',
        ]) {
          replacement = undefined;
          const result = fetch(`http://127.0.0.1:${address.port}${path}`, {
            headers: {connection: 'close'},
          });
          if (path === '/close') await expect(result).rejects.toThrow();
          else await (await result).text();
          await closed;
          const observed: (Span | undefined)[] = [];
          originalRequest.once('late', () => observed.push(active()));
          originalResponse.once('late', () => observed.push(active()));
          originalRequest.emit('late');
          originalResponse.emit('late');
          expect(observed).toEqual([undefined, undefined]);
          expect(originalRequest.emit).toBe(requestEmit);
          expect(originalResponse.emit).toBe(replacement ?? responseEmit);
          expect(
            Object.getOwnPropertyDescriptor(originalRequest, 'emit'),
          ).toEqual(requestDescriptor);
          expect(
            Object.getOwnPropertyDescriptor(originalResponse, 'emit'),
          ).toEqual(
            replacement
              ? {
                  value: replacement,
                  writable: true,
                  enumerable: true,
                  configurable: true,
                }
              : responseDescriptor,
          );
          expect(spans.every(current => !current.isRecording())).toBe(true);
          expect(backend.ends).toHaveLength(spans.length);
          expect(
            new Set(spans.map(current => current.spanContext().spanId)).size,
          ).toBe(spans.length);
          originalResponse.emit('finish');
          originalResponse.emit('close');
          expect(backend.ends).toHaveLength(spans.length);
        }
      } finally {
        server.closeAllConnections();
        await new Promise<void>(resolve => server.close(() => resolve()));
      }
    });
  }

  test('Node HTTP metadata does not reject malformed Host headers', async () => {
    const http = await import('node:http');
    const {instrumentHTTP: instrumentNodeHTTP} =
      await import('@encore.dev/sdk/tracing/node');
    const listener = instrumentNodeHTTP((request, response) => {
      response.end(request.url);
    });
    const server = http.createServer((request, response) => {
      try {
        listener.call(server, request, response);
      } catch {
        response.writeHead(500).end();
      }
    });
    await new Promise<void>(resolve => server.listen(0, '127.0.0.1', resolve));
    const address = server.address() as {port: number};
    try {
      const response = await fetch(
        `http://127.0.0.1:${address.port}/orders/one`,
        {
          headers: {host: '[', connection: 'close'},
        },
      );
      expect(response.status).toBe(200);
      expect(await response.text()).toBe('/orders/one');
      expect(backend.ends).toHaveLength(1);
    } finally {
      server.closeAllConnections();
      await new Promise<void>(resolve => server.close(() => resolve()));
    }
  });

  test('Node HTTP instrumentation preserves unhandled response errors', async () => {
    const http = await import('node:http');
    const {instrumentHTTP: instrumentNodeHTTP} =
      await import('@encore.dev/sdk/tracing/node');
    const error = new Error('unhandled response error');
    let observed: unknown;
    const listener = instrumentNodeHTTP((_request, response) => {
      response.emit('error', error);
    });
    const server = http.createServer((request, response) => {
      try {
        listener.call(server, request, response);
        response.end('not thrown');
      } catch (caught) {
        observed = caught;
        response.writeHead(500).end();
      }
    });
    await new Promise<void>(resolve => server.listen(0, '127.0.0.1', resolve));
    const address = server.address() as {port: number};
    try {
      const response = await fetch(`http://127.0.0.1:${address.port}`, {
        headers: {connection: 'close'},
      });
      expect(response.status).toBe(500);
      await response.text();
      expect(observed).toBe(error);
      expect(backend.ends).toHaveLength(1);
      expect(backend.ends[0]![2]).toBe(SpanStatusCode.ERROR);
    } finally {
      server.closeAllConnections();
      await new Promise<void>(resolve => server.close(() => resolve()));
    }
  });

  test('Node HTTP instrumentation cannot leak a span on an already closed response', async () => {
    const http = await import('node:http');
    const {instrumentHTTP: instrumentNodeHTTP} =
      await import('@encore.dev/sdk/tracing/node');
    let done!: () => void;
    const closed = new Promise<void>(resolve => {
      done = resolve;
    });
    let restored = false;
    const server = http.createServer((request, response) => {
      response.once('close', () => {
        const requestEmit = request.emit;
        const responseEmit = response.emit;
        instrumentNodeHTTP(() => undefined).call(server, request, response);
        restored =
          request.emit === requestEmit && response.emit === responseEmit;
        done();
      });
      response.end('already complete');
    });
    await new Promise<void>(resolve => server.listen(0, '127.0.0.1', resolve));
    const address = server.address() as {port: number};
    try {
      const response = await fetch(`http://127.0.0.1:${address.port}`, {
        headers: {connection: 'close'},
      });
      await response.text();
      await closed;
      expect(backend.ends).toHaveLength(1);
      expect(restored).toBe(true);
    } finally {
      server.closeAllConnections();
      await new Promise<void>(resolve => server.close(() => resolve()));
    }
  });

  test('nested spans survive awaits and timers, with parallel isolation and restoration', async () => {
    await Promise.all(
      [1, 2].map(async branch => {
        await span('order_request', async outer => {
          await new Promise(resolve => setTimeout(resolve, branch));
          expect(active()).toBe(outer);
          await span('validate_order', async inner => {
            const start = backend.starts.at(-1)!;
            expect(start.parent?.toString('hex', 16, 24)).toBe(
              outer.spanContext().spanId,
            );
            expect(inner.spanContext().traceId).toBe(
              outer.spanContext().traceId,
            );
            await new Promise(resolve => setTimeout(resolve, 3 - branch));
            expect(active()).toBe(inner);
          });
          expect(active()).toBe(outer);
          await expect(
            span('rejected_order', async () => {
              throw 'invalid';
            }),
          ).rejects.toBe('invalid');
          expect(active()).toBe(outer);
        });
        expect(active()).toBeUndefined();
      }),
    );
    expect(backend.ends).toHaveLength(6);
    expect(
      backend.starts
        .filter(start => start.name === 'order_request')
        .every(start => !start.parent),
    ).toBe(true);
    expect(active()).toBeUndefined();
  });

  test('Encore and OTel spans nest in both directions under the selected manager', async () => {
    const tracer = tracerProvider().getTracer('app');
    await tracer.startActiveSpan('otel_parent', async outer => {
      try {
        await span('encore_child', async native => {
          expect(backend.starts[1]!.parent?.toString('hex', 16, 24)).toBe(
            outer.spanContext().spanId,
          );
          await new Promise(resolve => setTimeout(resolve, 1));
          await tracer.startActiveSpan('otel_child', async inner => {
            try {
              expect(backend.starts[2]!.parent?.toString('hex', 16, 24)).toBe(
                native.spanContext().spanId,
              );
              await Promise.resolve();
              expect(active()).toBe(inner);
              if (mode !== 'private') expect(trace.getActiveSpan()).toBe(inner);
            } finally {
              inner.end();
            }
          });
          expect(active()).toBe(native);
        });
        expect(active()).toBe(outer);
      } finally {
        outer.end();
      }
    });
    expect(context.active()).toBe(ROOT_CONTEXT);
    expect(active()).toBeUndefined();
    expect(apiRegistry()).toEqual(originalRegistry);
  });

  if (mode === 'private') {
    test('HTTP spans correlate logs, metric exemplars and outgoing service requests', async () => {
      const log = (await import('../log/index')).default;
      let exemplar: Buffer | undefined;
      const meters = {
        instrument() {
          return {
            id: 1,
            record(_value: number, _attrs?: string, ctx?: Buffer) {
              exemplar = ctx;
            },
          };
        },
        addCollector() {},
      };
      spyOn(RT, 'meters').mockReturnValue(
        meters as unknown as ReturnType<typeof RT.meters>,
      );
      spyOn(RT, 'runtimeConfig').mockReturnValue({
        services: {billing: 'https://billing.test'},
      });
      const {Counter} = await import('../metrics/mod');
      const {serviceClient, wrapFetch} = await import('../clients/mod');
      const billing = serviceClient('billing');
      let headers!: Headers;
      const fetch = wrapFetch((async (_input, init) => {
        headers = new Headers(init?.headers);
        return new Response('ok');
      }) as typeof globalThis.fetch);
      const orders = new Counter('orders_completed', {unit: '{order}'});
      const handler = instrumentHTTP(() =>
        span('place_order', async current => {
          await new Promise(resolve => setTimeout(resolve, 1));
          const sc = current.spanContext();
          log.info('tracing correlation', {
            expected_trace_id: sc.traceId,
            expected_span_id: sc.spanId,
          });
          orders.increment();
          expect(exemplar?.toString('hex', 0, 24)).toBe(sc.traceId + sc.spanId);
          await fetch(`${billing.baseUrl}/orders`);
          const outbound = backend.starts.at(-1)!;
          expect(outbound.kind).toBe(SpanKind.CLIENT);
          expect(outbound.parent?.toString('hex', 16, 24)).toBe(sc.spanId);
          const sent = backend.ends.at(-1)!.toString('hex', 64, 72);
          expect(sent).not.toBe(sc.spanId);
          expect(headers.get('traceparent')).toBe(
            `00-${sc.traceId}-${sent}-01`,
          );
          expect(headers.get('x-encore-meta-ctx-tenant')).toBe('ImFjbWUi');
          return new Response();
        }),
      );
      await handler(
        new Request('http://shop.test/orders', {
          headers: {'x-encore-meta-ctx-tenant': 'ImFjbWUi'},
        }),
      );
    });

    test('the wrappers ignore a foreign global provider', async () => {
      const foreign = new RecordingBackend();
      const {TracerProvider} = await import('../internal/otel/provider');
      trace.disable();
      expect(trace.setGlobalTracerProvider(new TracerProvider(foreign))).toBe(
        true,
      );
      trace.getTracer('foreign').startSpan('foreign_span').end();
      expect(foreign.ends).toHaveLength(1);
      span('encore_owned', () => 1);
      await instrumentHTTP(() => new Response())(
        new Request('http://shop.test/'),
      );
      expect(backend.starts.map(start => start.name)).toEqual([
        'encore_owned',
        'GET',
      ]);
      expect(backend.ends).toHaveLength(2);
      expect(foreign.ends).toHaveLength(1);
    });
  }
}
