import {describe, expect, test} from 'bun:test';
import {join} from 'node:path';
import {pathToFileURL} from 'node:url';

const sdkRoot = join(import.meta.dir);
function sdk(path: string): string {
  return JSON.stringify(pathToFileURL(join(sdkRoot, path)).href);
}

/** Minimal runtime config in development mode. */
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

/** What the OpenTelemetry API's globals do: whether a span from the global
 * tracer provider is recorded, what the global propagator propagates, and
 * whether the global context manager keeps a context. */
const PRELUDE = `
  import { context, createContextKey, propagation, ROOT_CONTEXT, trace } from '@opentelemetry/api';
  import { run, start } from ${sdk('mod.ts')};
  import { begin } from ${sdk('shutdown/mod.ts')};

  const KEY = createContextKey('probe');
  function say() {
    const span = trace.getTracerProvider().getTracer('app').startSpan('s');
    const records = trace.isSpanContextValid(span.spanContext());
    span.end();
    const keeps = context.with(ROOT_CONTEXT.setValue(KEY, true), () => context.active().getValue(KEY)) === true;
    console.log(JSON.stringify({ records, fields: propagation.fields(), keeps }));
  }
`;

async function runScript(body: string): Promise<unknown[]> {
  const proc = Bun.spawn({
    cmd: [process.execPath, '-e', PRELUDE + body],
    cwd: import.meta.dir,
    env: {
      ...process.env,
      NODE_ENV: 'production',
      ENCORE_RUNTIME_CONFIG: runtimeConfig(),
      ENCORE_LISTEN_ADDR: '127.0.0.1:0',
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
  return out
    .trim()
    .split('\n')
    .filter(line => line.startsWith('{'))
    .map(line => JSON.parse(line) as unknown);
}

const NONE = {records: false, fields: [], keeps: false};
const ENCORE = {
  records: true,
  fields: ['traceparent', 'tracestate'],
  keeps: true,
};

describe('OpenTelemetry globals', () => {
  test("start() registers Encore's, once", async () => {
    const said = await runScript(`
      say();
      await start({ subscriptions: false });
      say();
      await start();
      say();
    `);
    expect(said).toEqual([NONE, ENCORE, ENCORE]);
  });

  test('start({ tracing: false }) registers none', async () => {
    const said = await runScript(`
      await start({ tracing: false });
      say();
    `);
    expect(said).toEqual([NONE]);
  });

  test("start() keeps the app's own", async () => {
    const said = await runScript(`
      const tracer = trace.getTracerProvider().getTracer('own');
      const own = { getTracer: () => tracer };
      trace.setGlobalTracerProvider(own);
      propagation.setGlobalPropagator({
        inject() {},
        extract: ctx => ctx,
        fields: () => ['x-own'],
      });
      await start();
      console.log(JSON.stringify({
        own: trace.getTracerProvider().getDelegate() === own,
        fields: propagation.fields(),
      }));
    `);
    expect(said).toEqual([{own: true, fields: ['x-own']}]);
  });

  test("start() keeps the app's propagator that injects nothing", async () => {
    // It has no fields, as the API's no-op has: OpenTelemetry takes one
    // registration, so Encore's is refused.
    const said = await runScript(`
      propagation.setGlobalPropagator({
        inject() {},
        extract: ctx => ctx.setValue(KEY, 'own'),
        fields: () => [],
      });
      await start();
      console.log(JSON.stringify({
        extracted: propagation.extract(ROOT_CONTEXT, {}).getValue(KEY),
        fields: propagation.fields(),
      }));
    `);
    expect(said).toEqual([{extracted: 'own', fields: []}]);
  });

  test("run() registers Encore's unless tracing is off", async () => {
    for (const [options, expected] of [
      ['{ signals: false }', ENCORE],
      ['{ signals: false, tracing: false }', NONE],
    ] as const) {
      const said = await runScript(`
        setTimeout(() => begin(), 100);
        await run(null, ${options});
        say();
      `);
      expect(said).toEqual([expected]);
    }
  });
});
