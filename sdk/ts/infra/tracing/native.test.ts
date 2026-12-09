import {expect, test} from 'bun:test';
import {join} from 'node:path';

// The native runtime exports completed public spans without global registration.
test('public spans reach the native OTLP destination with parents, errors, and log correlation', async () => {
  const received: Buffer[] = [];
  const server = Bun.serve({
    port: 0,
    async fetch(request) {
      if (new URL(request.url).pathname === '/v1/traces') {
        received.push(Buffer.from(await request.arrayBuffer()));
      }
      return new Response(new Uint8Array(), {
        headers: {'content-type': 'application/x-protobuf'},
      });
    },
  });
  const proc = Bun.spawn({
    cmd: [
      process.execPath,
      '-e',
      `
      import { instrumentHTTP, span, tracerProvider } from ${JSON.stringify(join(import.meta.dir, 'mod'))};
      import log from ${JSON.stringify(join(import.meta.dir, '..', 'log', 'index'))};
      import { begin, completed } from ${JSON.stringify(join(import.meta.dir, '..', 'shutdown', 'mod'))};
      await instrumentHTTP(() => span("order_request", async () => {
        await new Promise(resolve => setTimeout(resolve, 1));
        span("validate_order", current => {
          log.info("native correlation", {expected_span_id: current.spanContext().spanId});
          return 3;
        });
        try {
          await span("rejected_order", async () => { throw "invalid order"; });
        } catch {}
        return new Response("placed");
      }))(new Request("http://shop.test:8080/reset/PATH_SECRET?token=QUERY_SECRET", {
        method: "POST",
        headers: {traceparent: "00-0123456789abcdef0123456789abcdef-1234567890abcdef-01", "user-agent": "AGENT_SECRET"},
      }));
      for (const [url, status, method] of [
        ["https://[::1]:8443/fail?token=private", 500, "GET"],
        ["http://shop.test/missing", 404, "GET"],
        ["http://shop.test/custom", 200, "PROPFIND"],
        ["http://shop.test/search", 200, "QUERY"],
      ]) {
        await instrumentHTTP(() => new Response("", {status}))(new Request(url, {method}));
      }
      try {
        await instrumentHTTP(() => {throw new TypeError("handler failed");})(new Request("https://shop.test/throw"));
      } catch {}
      tracerProvider().getTracer("user-instrumentation", "1.2.3").startSpan("user span").end();
      console.log("ready");
      // The shutdown flushes the spans, begun here rather than by a signal,
      // which Windows has none of to send.
      begin();
      process.exit((await completed()) === "success" ? 0 : 1);
    `,
    ],
    cwd: import.meta.dir,
    env: {
      ...process.env,
      NODE_ENV: 'production',
      ENCORE_RUNTIME_CONFIG: runtimeConfig(`http://127.0.0.1:${server.port}`),
      OTEL_BSP_SCHEDULE_DELAY: '60000',
    },
    stdout: 'pipe',
    stderr: 'pipe',
  });
  const timeout = setTimeout(() => proc.kill('SIGKILL'), 10_000);
  try {
    const reader = proc.stdout.getReader();
    let stdout = '';
    for (;;) {
      const {done, value} = await reader.read();
      if (done) break;
      stdout += new TextDecoder().decode(value);
      if (stdout.includes('ready')) break;
    }
    const exitCode = await proc.exited;
    const stderr = await new Response(proc.stderr).text();
    if (exitCode !== 0) throw new Error(stderr);
    expect(stdout).toContain('ready');
    const scopes = received.flatMap(body =>
      fields(body, 1).flatMap(rs => fields(rs, 2)),
    );
    const exported = scopes.flatMap(ss => {
      const scope = fields(ss, 1)[0]!;
      const spans = fields(ss, 2);
      for (const span of spans) {
        const name = fields(span, 5)[0]!.toString();
        expect(fields(scope, 1)[0]!.toString()).toBe(
          name === 'user span' ? 'user-instrumentation' : 'encore.sdk',
        );
        if (name === 'user span') {
          expect(fields(scope, 2)[0]!.toString()).toBe('1.2.3');
        }
      }
      return spans;
    });
    const named = new Map(
      exported.map(span => [fields(span, 5)[0]!.toString(), span]),
    );
    expect(exported).toHaveLength(10);
    expect([...named.keys()].sort()).toEqual([
      'GET',
      'HTTP',
      'POST /reset/{id}',
      'QUERY',
      'order_request',
      'rejected_order',
      'user span',
      'validate_order',
    ]);
    const http = exported.filter(span => fields(span, 6)[0]?.[0] === 2);
    expect(http).toHaveLength(6);
    const request = http.find(
      span => attributes(span)['http.request.method'] === 'POST',
    )!;
    expect(fields(request, 1)[0]!.toString('hex')).toBe(
      '0123456789abcdef0123456789abcdef',
    );
    expect(fields(request, 4)[0]!.toString('hex')).toBe('1234567890abcdef');
    expect(attributes(request)).toMatchObject({
      'http.request.method': 'POST',
      'http.response.status_code': 200,
      'url.scheme': 'http',
      'server.address': 'shop.test',
      'server.port': 8080,
      'http.route': '/reset/{id}',
      'url.path': '/reset/REDACTED',
      'url.query': 'token=REDACTED',
      'user_agent.original': '[REDACTED]',
    });
    const failure = http.find(
      span => attributes(span)['http.response.status_code'] === 500,
    )!;
    expect(attributes(failure)).toMatchObject({
      'http.response.status_code': 500,
      'error.type': '500',
      'url.scheme': 'https',
      'server.address': '::1',
      'server.port': 8443,
    });
    expect(fields(fields(failure, 15)[0]!, 3)[0]).toEqual(Buffer.from([2]));
    const missing = http.find(
      span => attributes(span)['http.response.status_code'] === 404,
    )!;
    expect(attributes(missing)).toMatchObject({
      'http.response.status_code': 404,
      'server.port': 80,
    });
    expect(fields(fields(missing, 15)[0]!, 3)[0]).not.toEqual(Buffer.from([2]));
    const custom = http.find(
      span => attributes(span)['http.request.method'] === '_OTHER',
    )!;
    expect(attributes(custom)).toMatchObject({
      'http.request.method': '_OTHER',
      'http.request.method_original': 'PROPFIND',
    });
    const query = attributes(named.get('QUERY')!);
    expect(query['http.request.method']).toBe('QUERY');
    expect(query['http.request.method_original']).toBeUndefined();
    const thrown = http.find(
      span => attributes(span)['error.type'] === 'TypeError',
    )!;
    expect(attributes(thrown)).toMatchObject({
      'error.type': 'TypeError',
      'server.port': 443,
    });
    for (const span of http) {
      const recorded = attributes(span);
      if (span !== request) expect(recorded['url.path']).toBeUndefined();
      expect(recorded['url.full']).toBeUndefined();
      if (span !== request) {
        expect(recorded['url.query']).toBeUndefined();
        expect(recorded['user_agent.original']).toBeUndefined();
      }
      expect(JSON.stringify(recorded)).not.toContain('private');
    }
    for (const body of received) {
      expect(body.includes(Buffer.from('PATH_SECRET'))).toBe(false);
      expect(body.includes(Buffer.from('QUERY_SECRET'))).toBe(false);
      expect(body.includes(Buffer.from('AGENT_SECRET'))).toBe(false);
    }
    const outer = named.get('order_request')!;
    for (const name of ['validate_order', 'rejected_order']) {
      const child = named.get(name)!;
      expect(fields(child, 1)[0]).toEqual(fields(outer, 1)[0]);
      expect(fields(child, 4)[0]).toEqual(fields(outer, 2)[0]);
      expect(fields(child, 8)[0]!.some(byte => byte !== 0)).toBe(true);
    }
    const failed = named.get('rejected_order')!;
    expect(fields(fields(failed, 15)[0]!, 3)[0]).toEqual(Buffer.from([2]));
    const event = fields(failed, 11)[0]!;
    expect(fields(event, 2)[0]!.toString()).toBe('exception');
    const record = stderr
      .split('\n')
      .filter(line => line.startsWith('{'))
      .map(line => JSON.parse(line))
      .find(record => record.message === 'native correlation');
    expect(record.trace_id).toBe(fields(outer, 1)[0]!.toString('hex'));
    expect(record.span_id).toBe(
      fields(named.get('validate_order')!, 2)[0]!.toString('hex'),
    );
    expect(record.span_id).toBe(record.expected_span_id);
  } finally {
    clearTimeout(timeout);
    proc.kill();
    server.stop(true);
  }
}, 15_000);

const routes: RouteSpec[] = [
  ['/orders/{schema_id}', 'GET', 'schema_id'],
  ['/graphql', 'POST'],
  ['/orders.Orders/Get', 'POST'],
];

for (const runtime of ['node', 'bun']) {
  for (const schema of [true, false]) {
    test(`${runtime} exports protocol SERVER spans (${schema ? 'with' : 'without'} schema)`, async () => {
      const executable =
        runtime === 'bun' ? process.execPath : Bun.which('node');
      if (!executable)
        throw new Error('Node is required for the SDK protocol matrix');
      const received: Buffer[] = [];
      const receiver = Bun.serve({
        hostname: '127.0.0.1',
        port: 0,
        async fetch(request) {
          expect(new URL(request.url).pathname).toBe('/v1/traces');
          expect(request.method).toBe('POST');
          expect(request.headers.get('content-type')).toBe(
            'application/x-protobuf',
          );
          received.push(Buffer.from(await request.arrayBuffer()));
          return new Response(new Uint8Array(), {
            headers: {'content-type': 'application/x-protobuf'},
          });
        },
      });
      const proc = Bun.spawn({
        cmd: [executable, join(import.meta.dir, 'protocol.fixture.mjs')],
        cwd: import.meta.dir,
        env: {
          ...process.env,
          NODE_ENV: 'production',
          ENCORE_RUNTIME_CONFIG: runtimeConfig(
            `http://127.0.0.1:${receiver.port}`,
            schema ? routes : [],
          ),
          OTEL_BSP_SCHEDULE_DELAY: '60000',
        },
        stdout: 'pipe',
        stderr: 'pipe',
      });
      const timeout = setTimeout(() => proc.kill('SIGKILL'), 10_000);
      try {
        const [exitCode, stdout, stderr] = await Promise.all([
          proc.exited,
          new Response(proc.stdout).text(),
          new Response(proc.stderr).text(),
        ]);
        if (exitCode !== 0)
          throw new Error(`${runtime} fixture exited ${exitCode}: ${stderr}`);
        const requests: Record<string, {port: number; traceId: string}> =
          JSON.parse(stdout);
        const exported = received.flatMap(body =>
          fields(body, 1).flatMap(rs =>
            fields(rs, 2).flatMap(ss => fields(ss, 2)),
          ),
        );
        const cases: [string, string, string | null, string | null][] = [
          ['Node GET', 'GET', '/orders/{schema_id}', '/orders/REDACTED'],
          ['Node GraphQL', 'POST', '/graphql', '/graphql'],
          ['Node gRPC', 'POST', '/orders.Orders/Get', '/orders.Orders/Get'],
        ];
        if (runtime === 'bun')
          cases.push(
            [
              'Bun Routes GET',
              'GET',
              '/orders/{schema_id}',
              '/orders/REDACTED',
            ],
            ['Bun Routes GraphQL', 'POST', '/graphql', '/graphql'],
            ['Bun Fallback', 'GET', null, null],
            ['Bun Upgrade', 'GET', null, null],
          );
        expect(exported).toHaveLength(cases.length);
        for (const [row, method, template, path] of cases) {
          const {port, traceId} = requests[row]!;
          const resolved = schema && !!template;
          const matches = exported.filter(
            span => fields(span, 1)[0]?.toString('hex') === traceId,
          );
          expect(matches).toHaveLength(1);
          const [span] = matches;
          expect(fields(span!, 6)[0]?.[0]).toBe(2); // SERVER
          expect(fields(span!, 5)[0]?.toString()).toBe(
            resolved ? `${method} ${template}` : method,
          );
          expect(fields(span!, 4)[0]?.toString('hex')).toBe('1234567890abcdef');
          const attrs = attributes(span!);
          expect(attrs['http.route']).toBe(resolved ? template : undefined);
          expect(attrs['url.path']).toBe(resolved ? path : undefined);
          expect(
            Object.keys(attrs).filter(key =>
              /^(rpc|graphql|encore)\./.test(key),
            ),
          ).toEqual([]);
          expect(attrs).toEqual({
            'http.request.method': method,
            ...(row !== 'Bun Upgrade'
              ? {
                  'http.response.status_code':
                    row === 'Bun Fallback' ? 404 : 200,
                }
              : {}),
            'url.scheme': 'http',
            'server.address': '127.0.0.1',
            'server.port': port,
            ...(resolved
              ? {
                  'http.route': template,
                  'url.path': path,
                  'user_agent.original': '[REDACTED]',
                  ...(method === 'GET' ? {'url.query': 'token=REDACTED'} : {}),
                }
              : {}),
          });
        }
        for (const body of received) {
          expect(body.toString()).not.toMatch(
            /\/orders\/synthetic|GetOrder|QUERY_SECRET|AGENT_SECRET/,
          );
        }
      } finally {
        clearTimeout(timeout);
        proc.kill();
        receiver.stop(true);
      }
    }, 15_000);
  }
}

/** Raw values of protobuf field `want`. */
function fields(buf: Buffer, want: number): Buffer[] {
  const out: Buffer[] = [];
  let i = 0;
  const varint = (): number => {
    let n = 0;
    let shift = 1;
    for (;;) {
      const b = buf[i++]!;
      n += (b & 0x7f) * shift;
      if (b < 0x80) return n;
      shift *= 128;
    }
  };
  while (i < buf.length) {
    const key = varint();
    const field = Math.floor(key / 8);
    const start = i;
    switch (key & 7) {
      case 0:
        varint();
        break;
      case 1:
        i += 8;
        break;
      case 2: {
        const len = varint();
        if (field === want) out.push(buf.subarray(i, i + len));
        i += len;
        continue;
      }
      case 5:
        i += 4;
        break;
      default:
        throw new Error(`unsupported wire type ${key & 7}`);
    }
    if (field === want) out.push(buf.subarray(start, i));
  }
  return out;
}

/** String and integer OTLP span attributes. */
function attributes(span: Buffer): Record<string, string | number> {
  return Object.fromEntries(
    fields(span, 9).map(entry => {
      const key = fields(entry, 1)[0]!.toString();
      const value = fields(entry, 2)[0]!;
      const string = fields(value, 1)[0];
      if (string) return [key, string.toString()];
      const integer = fields(value, 3)[0]!;
      return [
        key,
        [...integer].reduce(
          (sum, byte, i) => sum + (byte & 0x7f) * 2 ** (7 * i),
          0,
        ),
      ];
    }),
  );
}

type RouteSpec = [template: string, method: string, param?: string];

/** RuntimeConfig hosting shop with an explicit TracingProvider OTLP/HTTP sink. */
function runtimeConfig(
  endpoint: string,
  routes: RouteSpec[] = [['/reset/{id}', 'POST', 'id']],
): string {
  const varint = (n: number): number[] => {
    const bytes: number[] = [];
    do {
      const byte = n & 0x7f;
      n >>>= 7;
      bytes.push(n ? byte | 0x80 : byte);
    } while (n);
    return bytes;
  };
  const msg = (field: number, body: number[]): number[] => [
    ...varint((field << 3) | 2),
    ...varint(body.length),
    ...body,
  ];
  const str = (field: number, value: string) =>
    msg(field, [...Buffer.from(value)]);
  // RuntimeConfig{environment=1, deployment=3}; Deployment{hosted_services=5,
  // observability=7}; Observability{tracing=1}; TracingProvider{rid=1, otlp_http=12}.
  const tracing = [...str(1, 'traces'), ...msg(12, str(1, endpoint))];
  const hosted = str(1, 'shop');
  for (const [template, method, param] of routes) {
    const policy = [
      ...str(3, 'user-agent'),
      ...str(5, 'token'),
      ...(param ? str(6, param) : []),
    ];
    const endpointPolicy = [...str(1, 'endpoint'), ...msg(3, policy)];
    const route = [
      ...str(1, template),
      ...str(2, method),
      ...msg(3, endpointPolicy),
    ];
    hosted.push(...msg(4, route));
  }
  const deployment = [...msg(5, hosted), ...msg(7, msg(1, tracing))];
  return Buffer.from([
    ...msg(1, str(1, 'app')),
    ...msg(3, deployment),
  ]).toString('base64');
}
