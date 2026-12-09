import {afterAll, describe, expect, test} from 'bun:test';
import {mkdtempSync, rmSync, writeFileSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {pathToFileURL} from 'node:url';

/**
 * Measurements reach the metrics destination: Encore metrics under the
 * meter `encore.sdk`, a service's own named `<service>.<name>`, without any
 * global, and the OpenTelemetry API's under their own once Encore's meter
 * provider is the global, from the main thread and a worker. The app runs
 * in a child process (the runtime reads its config from the real
 * environment at first import) on the built dist, under Bun and, when
 * installed, Node, exporting to an OTLP/HTTP receiver served here.
 */

const infra = join(import.meta.dir, '..');
const dir = mkdtempSync(join(tmpdir(), 'encore-metrics-'));
afterAll(() => rmSync(dir, {recursive: true, force: true}));

const api = Bun.resolveSync('@opentelemetry/api', infra);
const mod = join(infra, 'dist', 'metrics', 'mod.js');
const root = join(infra, 'dist', 'mod.js');
/** The module at `path` as a string literal for a script to import: a file
 * URL, as Node takes no Windows path for an ES module. */
const specifier = (path: string) => JSON.stringify(pathToFileURL(path).href);

writeFileSync(
  join(dir, 'worker.mjs'),
  `
  import { parentPort } from "node:worker_threads";
  import { metrics } from ${specifier(api)};
  import * as m from ${specifier(mod)};
  new m.Counter("orders_placed", { unit: "{order}" }).add(2);
  metrics.setGlobalMeterProvider(m.meterProvider());
  metrics.getMeter("app").createObservableGauge("worker_depth")
    .addCallback((r) => r.observe(3));
  // Also observed on the main thread: the threads' observations add up.
  metrics.getMeter("app").createObservableGauge("jobs_queued")
    .addCallback((r) => r.observe(4, { queue: "q" }));
  metrics.getMeter("app").createObservableCounter("jobs_done")
    .addCallback((r) => r.observe(40));
  parentPort.postMessage("ready");
  setInterval(() => {}, 1000);
  `,
);
writeFileSync(
  join(dir, 'main.mjs'),
  `
  import { Worker } from "node:worker_threads";
  import { metrics } from ${specifier(api)};
  import { meterProvider } from ${specifier(root)};
  import * as m from ${specifier(mod)};
  new m.Counter("orders_placed", { unit: "{order}" }).increment();
  // Not exported: the runtime registers no global meter provider.
  metrics.getMeter("app").createCounter("before_registration").add(1);
  metrics.setGlobalMeterProvider(meterProvider());
  new m.HistogramGroup("request_latency", { unit: "s", buckets: [0.1, 1] })
    .with({ method: "GET", statusCode: 200 })
    .record(0.5);
  metrics.getMeter("app").createObservableGauge("queue_depth")
    .addCallback((r) => r.observe(7, { queue: "main" }));
  metrics.getMeter("app").createObservableGauge("jobs_queued")
    .addCallback((r) => r.observe(5, { queue: "q" }));
  metrics.getMeter("app").createObservableCounter("jobs_done")
    .addCallback((r) => r.observe(2));
  // Attributes text past what the runtime reads without allocating: 512
  // bytes, a character cut at the end of them.
  const long = metrics.getMeter("app").createCounter("long_attrs");
  for (const v of ["a".repeat(501), "a".repeat(502), "a".repeat(503) + "\u{1F600}", "\u00e9".repeat(400)]) {
    long.add(1, { v });
  }
  metrics.getMeter("app").createObservableGauge("async_depth")
    .addCallback(async (r) => {
      await new Promise((resolve) => setTimeout(resolve, 20));
      r.observe(6);
    });
  const worker = new Worker(${JSON.stringify(join(dir, 'worker.mjs'))});
  await new Promise((resolve) => worker.once("message", resolve));
  await new Promise((resolve) => setTimeout(resolve, 1500));
  process.exit(0);
  `,
);

/** Runs the app under `runtime`, returning every export's body. */
async function run(runtime: string): Promise<Buffer[]> {
  const bodies: Buffer[] = [];
  const server = Bun.serve({
    port: 0,
    async fetch(req) {
      if (new URL(req.url).pathname === '/v1/metrics') {
        bodies.push(Buffer.from(await req.arrayBuffer()));
      }
      return new Response(new Uint8Array(), {
        headers: {'content-type': 'application/x-protobuf'},
      });
    },
  });
  try {
    const proc = Bun.spawn({
      cmd: [runtime, join(dir, 'main.mjs')],
      env: {
        ...process.env,
        // Under test, metrics are not exported.
        NODE_ENV: 'production',
        ENCORE_RUNTIME_CONFIG: runtimeConfig(`http://127.0.0.1:${server.port}`),
      },
      stdout: 'pipe',
      stderr: 'pipe',
    });
    const code = await proc.exited;
    if (code !== 0) {
      throw new Error(
        `app failed (exit ${code}):\n${await new Response(proc.stderr).text()}`,
      );
    }
  } finally {
    server.stop(true);
  }
  return bodies;
}

const node = Bun.which('node');
const runtimes: [string, string | null][] = [
  ['bun', process.execPath],
  ['node', node],
];

describe('exported metrics', () => {
  for (const [name, path] of runtimes) {
    test.skipIf(path === null)(
      `reach the destination under ${name}`,
      async () => {
        const points = latest(await run(path!));

        const orders = points.get('encore.sdk/svc.orders_placed')!;
        expect(orders.unit).toBe('{order}');
        expect(orders.version).not.toBe('');
        expect(orders.points).toEqual([{attrs: {}, value: 3}]);

        const latency = points.get('encore.sdk/svc.request_latency')!;
        expect(latency.points).toEqual([
          {
            attrs: {method: 'GET', status_code: 200},
            count: 1,
            sum: 0.5,
            bounds: [0.1, 1],
          },
        ]);

        expect(points.get('app/queue_depth')!.points).toEqual([
          {attrs: {queue: 'main'}, value: 7},
        ]);
        expect(points.get('app/worker_depth')!.points).toEqual([
          {attrs: {}, value: 3},
        ]);
        expect(points.get('app/jobs_queued')!.points).toEqual([
          {attrs: {queue: 'q'}, value: 9},
        ]);
        expect(points.get('app/jobs_done')!.points).toEqual([
          {attrs: {}, value: 42},
        ]);
        expect(points.get('app/async_depth')!.points).toEqual([
          {attrs: {}, value: 6},
        ]);
        const long = points.get('app/long_attrs')!.points as {
          attrs: {v: string};
        }[];
        expect(long.map(p => p.attrs.v).sort()).toEqual(
          [
            'a'.repeat(501),
            'a'.repeat(502),
            'a'.repeat(503) + '\u{1F600}',
            '\u00e9'.repeat(400),
          ].sort(),
        );
        expect(points.has('app/before_registration')).toBe(false);
      },
      20_000,
    );
  }
});

// --- OTLP decoding: the fields read here, by number ---

type Field = number | bigint | Buffer;

/** A message's fields, by number, in order. */
function fields(buf: Buffer): Map<number, Field[]> {
  const out = new Map<number, Field[]>();
  let off = 0;
  const varint = (): bigint => {
    let v = 0n;
    let shift = 0n;
    for (;;) {
      const b = buf[off++]!;
      v |= BigInt(b & 0x7f) << shift;
      if (!(b & 0x80)) return v;
      shift += 7n;
    }
  };
  while (off < buf.length) {
    const key = Number(varint());
    let value: Field;
    switch (key & 7) {
      case 0:
        value = varint();
        break;
      case 1:
        value = buf.subarray(off, off + 8);
        off += 8;
        break;
      case 2: {
        const len = Number(varint());
        value = buf.subarray(off, off + len);
        off += len;
        break;
      }
      case 5:
        value = buf.subarray(off, off + 4);
        off += 4;
        break;
      default:
        throw new Error(`wire type ${key & 7}`);
    }
    const n = key >> 3;
    out.set(n, [...(out.get(n) ?? []), value]);
  }
  return out;
}

const msgs = (m: Map<number, Field[]>, n: number) =>
  (m.get(n) ?? []).map(f => fields(f as Buffer));
const str = (m: Map<number, Field[]>, n: number) =>
  ((m.get(n)?.[0] as Buffer | undefined) ?? Buffer.alloc(0)).toString();

function attrs(m: Map<number, Field[]>, n: number) {
  const out: Record<string, unknown> = {};
  for (const kv of msgs(m, n)) {
    const v = msgs(kv, 2)[0]!;
    out[str(kv, 1)] = v.has(1)
      ? str(v, 1)
      : v.has(2)
        ? v.get(2)![0] === 1n
        : v.has(3)
          ? Number(v.get(3)![0])
          : (v.get(4)![0] as Buffer).readDoubleLE();
  }
  return out;
}

function numberPoint(p: Map<number, Field[]>) {
  const value = p.has(4)
    ? (p.get(4)![0] as Buffer).readDoubleLE()
    : Number((p.get(6)![0] as Buffer).readBigInt64LE());
  return {attrs: attrs(p, 7), value};
}

function histogramPoint(p: Map<number, Field[]>) {
  const bounds = p.get(7)![0] as Buffer;
  return {
    attrs: attrs(p, 9),
    count: Number((p.get(4)![0] as Buffer).readBigUInt64LE()),
    sum: (p.get(5)![0] as Buffer).readDoubleLE(),
    bounds: Array.from({length: bounds.length / 8}, (_, i) =>
      bounds.readDoubleLE(i * 8),
    ),
  };
}

interface Exported {
  version: string;
  unit: string;
  points: unknown[];
}

/** Each metric's points in the last export holding it, by
 * `scope/name`. */
function latest(bodies: Buffer[]): Map<string, Exported> {
  const out = new Map<string, Exported>();
  for (const body of bodies) {
    for (const rm of msgs(fields(body), 1)) {
      for (const sm of msgs(rm, 2)) {
        const scope = msgs(sm, 1)[0]!;
        for (const metric of msgs(sm, 2)) {
          const data = metric.has(9)
            ? msgs(msgs(metric, 9)[0]!, 1).map(histogramPoint)
            : msgs(msgs(metric, metric.has(7) ? 7 : 5)[0]!, 1).map(numberPoint);
          out.set(`${str(scope, 1)}/${str(metric, 1)}`, {
            version: str(scope, 2),
            unit: str(metric, 3),
            points: data,
          });
        }
      }
    }
  }
  return out;
}

// --- The runtime config: a service exporting metrics every 200ms ---

function runtimeConfig(endpoint: string): string {
  const varint = (n: number): number[] => {
    const out: number[] = [];
    for (;;) {
      const b = n & 0x7f;
      n >>>= 7;
      out.push(n ? b | 0x80 : b);
      if (!n) return out;
    }
  };
  const tag = (field: number, wire: number) => varint((field << 3) | wire);
  const str = (field: number, value: string): number[] => {
    const raw = [...new TextEncoder().encode(value)];
    return [...tag(field, 2), ...varint(raw.length), ...raw];
  };
  const msg = (field: number, body: number[]): number[] => [
    ...tag(field, 2),
    ...varint(body.length),
    ...body,
  ];
  const int = (field: number, value: number): number[] => [
    ...tag(field, 0),
    ...varint(value),
  ];

  // Environment{app_id=1, env_name=4}
  const environment = [...str(1, 'app'), ...str(4, 'test')];
  // MetricsProvider{rid=1, collection_interval=2{nanos=2}, otlp_http=16{endpoint=1}}
  const metrics = [
    ...str(1, 'metrics'),
    ...msg(2, int(2, 200_000_000)),
    ...msg(16, str(1, endpoint)),
  ];
  // Deployment{hosted_services=5{name=1}, observability=7{metrics=2}}
  const deployment = [...msg(5, str(1, 'svc')), ...msg(7, msg(2, metrics))];
  // RuntimeConfig{environment=1, deployment=3}
  const cfg = [...msg(1, environment), ...msg(3, deployment)];
  return Buffer.from(Uint8Array.from(cfg)).toString('base64');
}
