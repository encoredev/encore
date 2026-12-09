import {afterAll, describe, expect, test} from 'bun:test';
import http2 from 'node:http2';
import type {AddressInfo} from 'node:net';
import {join} from 'node:path';
import {pathToFileURL} from 'node:url';

/**
 * Spans reach the collector when the process is stopped with a signal. The app
 * runs in a child process exporting to an OTLP/gRPC receiver here, and is
 * stopped with SIGTERM.
 */

/** Spans received, as (name, finished). */
const received: {name: string; finished: boolean}[] = [];

const receiver = http2.createServer((req, res) => {
  const chunks: Buffer[] = [];
  req.on('data', (c: Buffer) => chunks.push(c));
  req.on('end', () => {
    // gRPC frame: 1 byte compression flag, 4 bytes length, message.
    const body = Buffer.concat(chunks).subarray(5);
    if (req.url.endsWith('TraceService/Export')) received.push(...spans(body));
    res.writeHead(200, {
      'content-type': 'application/grpc',
      'grpc-accept-encoding': 'identity',
    });
    res.addTrailers({'grpc-status': '0'});
    res.end(Buffer.alloc(5));
  });
});
receiver.listen(0, '127.0.0.1');
await new Promise(resolve => receiver.once('listening', resolve));
const collector = `http://127.0.0.1:${(receiver.address() as AddressInfo).port}`;

afterAll(() => {
  receiver.close();
});

/** With `SHUTDOWN_TEST_RUNTIME=node`, the apps run under Node, on the built
 * package (`cargo xtask build-ts-runtime`), as an app bundled for Node does;
 * else under Bun, on the sources. */
const node = process.env.SHUTDOWN_TEST_RUNTIME === 'node';
const sdkRoot = join(import.meta.dir, '../..', node ? 'dist' : '');

/** The SDK's module at `path`, as an app's script imports it. */
function sdk(path: string): string {
  return JSON.stringify(pathToFileURL(join(sdkRoot, path)).href);
}

const APP = `
  import { tracerProvider } from ${sdk('otel.js')};
  import { watchSignals } from ${sdk('shutdown/mod.js')};

  watchSignals();
  tracerProvider().getTracer("app").startSpan("ended before signal").end();
  // Keeps the process alive, as a server does.
  setInterval(() => {}, 1000);
  console.log("ready");
`;

const DRAINING = `
  import { tracerProvider } from ${sdk('otel.js')};
  import { onShutdown } from ${sdk('shutdown/mod.js')};

  const span = tracerProvider().getTracer("app").startSpan("in flight at signal");
  const timer = setInterval(() => {}, 1000);
  onShutdown(async () => {
    await new Promise((resolve) => setTimeout(resolve, 300));
    span.end();
    clearInterval(timer);
  });
  console.log("ready");
`;

// Shuts down as NestJS's enableShutdownHooks() does: its own listener awaits
// the app's hooks, then removes itself and re-raises the signal.
const OWN_HOOKS = `
  import { watchSignals } from ${sdk('shutdown/mod.js')};

  watchSignals();
  const timer = setInterval(() => {}, 1000);
  const onSignal = async (signal) => {
    await new Promise((resolve) => setTimeout(resolve, 300));
    clearInterval(timer);
    console.log("hooks done");
    process.off("SIGTERM", onSignal);
    process.kill(process.pid, signal);
  };
  process.on("SIGTERM", onSignal);
  console.log("ready");
`;

// Shuts down in its own listener, then exits with a code of its own.
const OWN_EXIT = `
  import { watchSignals } from ${sdk('shutdown/mod.js')};

  watchSignals();
  setInterval(() => {}, 1000);
  process.on("SIGTERM", async () => {
    await new Promise((resolve) => setTimeout(resolve, 300));
    console.log("hooks done");
    process.exit(3);
  });
  console.log("ready");
`;

// Closes everything it has open in its own listener, setting an exit code.
const OWN_IDLE = `
  import { watchSignals } from ${sdk('shutdown/mod.js')};

  watchSignals();
  const timer = setInterval(() => {}, 1000);
  process.on("SIGTERM", async () => {
    await new Promise((resolve) => setTimeout(resolve, 300));
    clearInterval(timer);
    console.log("hooks done");
    process.exitCode = 4;
  });
  console.log("ready");
`;

// Shuts down as OWN_HOOKS does, beside a drain Encore registered itself, as
// its API framework's server does.
const OWN_HOOKS_SERVED = `
  import { watchSignals } from ${sdk('shutdown/mod.js')};
  import { onShutdownInternal } from ${sdk('internal/runtime/shutdown.js')};

  watchSignals();
  onShutdownInternal(() => {});
  const timer = setInterval(() => {}, 1000);
  const onSignal = async (signal) => {
    await new Promise((resolve) => setTimeout(resolve, 300));
    clearInterval(timer);
    console.log("hooks done");
    process.off("SIGTERM", onSignal);
    process.kill(process.pid, signal);
  };
  process.on("SIGTERM", onSignal);
  console.log("ready");
`;

// Handles the signal itself, holding the shutdown back until it is done; a
// timer it leaves running doesn't keep the process alive.
const OWN_HOLD = `
  import * as shutdown from ${sdk('shutdown/mod.js')};

  setInterval(() => {}, 1000);
  const held = shutdown.hold();
  process.on("SIGTERM", async () => {
    await new Promise((resolve) => setTimeout(resolve, 300));
    console.log("hooks done");
    held.release();
  });
  console.log("ready");
`;

// A job in flight at the signal holds the shutdown back for its scope.
const USING = `
  import * as shutdown from ${sdk('shutdown/mod.js')};

  async function job() {
    using _ = shutdown.hold();
    await new Promise((resolve) => setTimeout(resolve, 600));
    console.log("job done");
  }
  void job();
  console.log("ready");
`;

// A callback is told the shutdown began, and when cleanup does.
const CONTEXT = `
  import * as shutdown from ${sdk('shutdown/mod.js')};

  setInterval(() => {}, 1000);
  shutdown.onShutdown(({ signal, deadline }) => {
    console.log("began", shutdown.signal.aborted, deadline > Date.now());
    signal.addEventListener("abort", () => console.log("cleanup"));
  });
  console.log("ready");
`;

// Never releases its hold: only the deadline or a second Ctrl-C ends it.
const STUCK = `
  import * as shutdown from ${sdk('shutdown/mod.js')};

  setInterval(() => {}, 1000);
  shutdown.hold();
  console.log("ready");
`;

// Runs the runtime as encore.dev's \`run\` does, which handles the signals.
const HOSTED = `
  import { tracerProvider } from ${sdk('otel.js')};
  import { RT, runUntilShutdown } from ${sdk('internal/runtime/mod.js')};
  import { onShutdown } from ${sdk('shutdown/mod.js')};

  const span = tracerProvider().getTracer("app").startSpan("in flight at signal");
  onShutdown(async () => {
    await new Promise((resolve) => setTimeout(resolve, 300));
    span.end();
  });
  const exited = runUntilShutdown(RT);
  // The runtime listens for the signal once it runs.
  setTimeout(() => console.log("ready"), 500);
  process.exit(await exited);
`;

// Runs the runtime as HOSTED does, with SIGTERM heard by the runtime alone,
// as on Windows it alone hears the console close. Not under Node on POSIX,
// which dies of a SIGTERM no JavaScript listens for.
const HOSTED_RUNTIME_ONLY = `
  const on = process.on;
  process.on = function (event, listener) {
    return event === "SIGTERM" ? this : on.call(this, event, listener);
  };
  const { tracerProvider } = await import(${sdk('otel.js')});
  const { RT, runUntilShutdown } = await import(${sdk('internal/runtime/mod.js')});
  const { onShutdown } = await import(${sdk('shutdown/mod.js')});

  const span = tracerProvider().getTracer("app").startSpan("in flight at signal");
  onShutdown(async () => {
    await new Promise((resolve) => setTimeout(resolve, 300));
    span.end();
  });
  const exited = runUntilShutdown(RT);
  setTimeout(() => console.log("ready"), 500);
  process.exit(await exited);
`;

// Runs the runtime without a cooperative shutdown, with an onBegin callback,
// and SIGTERM heard by the runtime alone, saying whether the callback had run
// by the time runForever resolved: its caller exits the process then.
const NON_COOPERATIVE_ON_BEGIN = `
  const on = process.on;
  process.on = function (event, listener) {
    return event === "SIGTERM" ? this : on.call(this, event, listener);
  };
  const { RT } = await import(${sdk('internal/runtime/mod.js')});

  let began = false;
  const exited = RT.runForever(false, () => {
    began = true;
  });
  setTimeout(() => console.log("ready"), 500);
  const code = await exited;
  console.log(began ? "onBegin ran first" : "resolved before onBegin ran");
  process.exit(code);
`;

type Signal = 'SIGTERM' | 'SIGINT';

const windows = process.platform === 'win32';

/** Runs `script` as the app, stops it with `signals` of `kind` (or the
 * signals listed, in order), `gap` ms apart, once it prints `ready`, and returns its exit code and how long it
 * took to exit after the first signal. On Windows, which has no signals to
 * send it, it asks the app to stop as the daemon does, through the event the
 * app listens for: as one SIGTERM. */
async function runApp(
  script: string,
  signals = 1,
  telemetry = true,
  kind: Signal | Signal[] = 'SIGTERM',
  gap = 100,
): Promise<{
  code: number | null;
  signal: string | null;
  out: string;
  ms: number;
}> {
  const kinds = Array.isArray(kind) ? kind : Array<Signal>(signals).fill(kind);
  if (windows && kinds.join() !== 'SIGTERM') {
    throw new Error('on Windows, an app can only be asked to stop once');
  }
  const stop = windows ? await stopEvent() : undefined;
  const proc = Bun.spawn({
    cmd: node
      ? ['node', '--input-type=module', '-e', script]
      : [process.execPath, '-e', script],
    cwd: import.meta.dir,
    env: {
      ...process.env,
      NODE_ENV: 'production',
      ENCORE_RUNTIME_CONFIG: runtimeConfig(collector, telemetry),
      // Nothing is exported on a timer while the test runs.
      OTEL_BSP_SCHEDULE_DELAY: '60000',
      ...(stop && {ENCORE_STOP_EVENT: stop.name}),
    },
    stdout: 'pipe',
    stderr: 'inherit',
  });
  const decoder = new TextDecoder();
  const reader = proc.stdout.getReader();
  let out = '';
  const read = async (): Promise<boolean> => {
    const {done, value} = await reader.read();
    if (!done) out += decoder.decode(value);
    return !done;
  };
  while (!out.split('\n').some(l => l.trim() === 'ready') && (await read()));
  const start = performance.now();
  for (const [i, k] of kinds.entries()) {
    if (i > 0) await Bun.sleep(gap);
    if (!stop) proc.kill(k);
    else if (!(await stop.set())) {
      proc.kill();
      throw new Error('the app does not listen for the stop request');
    }
  }
  const timeout = setTimeout(() => proc.kill('SIGKILL'), 20_000);
  while (await read());
  await proc.exited;
  clearTimeout(timeout);
  stop?.close();
  const ms = performance.now() - start;
  return {code: proc.exitCode, signal: proc.signalCode, out, ms};
}

/** The event a process is asked to stop through on Windows, made as the
 * daemon makes it, with the event the process sets once it listens. */
interface StopEvent {
  /** Its name, for `ENCORE_STOP_EVENT`. */
  name: string;
  /** Sets it, saying whether a process listened for it. */
  set(): Promise<boolean>;
  close(): void;
}

let stopEvents = 0;

/** Makes a {@link StopEvent}, in a PowerShell process that holds it open. */
async function stopEvent(): Promise<StopEvent> {
  const name = `Local\\encore-test-stop-${process.pid}-${++stopEvents}`;
  const ps = Bun.spawn({
    cmd: [
      'powershell.exe',
      '-NoProfile',
      '-NonInteractive',
      '-Command',
      STOP_EVENT_PS,
    ],
    env: {...process.env, STOP_EVENT: name},
    stdin: 'pipe',
    stdout: 'pipe',
    stderr: 'inherit',
  });
  const reader = ps.stdout.getReader();
  const decoder = new TextDecoder();
  let buf = '';
  const line = async (): Promise<string | undefined> => {
    for (;;) {
      const nl = buf.indexOf('\n');
      if (nl >= 0) {
        const l = buf.slice(0, nl).trim();
        buf = buf.slice(nl + 1);
        return l;
      }
      const {done, value} = await reader.read();
      if (done) return undefined;
      buf += decoder.decode(value);
    }
  };
  const created = await line();
  if (created !== 'created') throw new Error(`no stop event: ${created}`);
  return {
    name,
    async set() {
      void ps.stdin.write('set\n');
      void ps.stdin.flush();
      return (await line()) === 'listening=True';
    },
    close() {
      void ps.stdin.end();
    },
  };
}

/** Makes the events `STOP_EVENT` names, manual-reset as the daemon's are,
 * then sets the stop event for each line read, writing first whether a
 * process listened for it. */
const STOP_EVENT_PS = `
  $m = [System.Threading.EventResetMode]::ManualReset
  $stop = New-Object System.Threading.EventWaitHandle($false, $m, $env:STOP_EVENT)
  $listening = New-Object System.Threading.EventWaitHandle($false, $m, "$($env:STOP_EVENT)-listening")
  [Console]::Out.WriteLine('created')
  while ($null -ne [Console]::In.ReadLine()) {
    [Console]::Out.WriteLine("listening=$($listening.WaitOne(0))")
    [void]$stop.Set()
  }
`;

/** A test that stops its app with signals of its own, or the app with one:
 * POSIX only. Windows has no signals to send: there `kill()` ends the
 * process at once, and Ctrl-Break, the one signal a child can be sent alone,
 * ends a Bun process whatever it listens for. */
const posixTest = test.skipIf(windows);

describe('shutdown', () => {
  test('SIGTERM flushes ended spans', async () => {
    const {code} = await runApp(APP);
    expect(received).toContainEqual({
      name: 'ended before signal',
      finished: true,
    });
    expect(code).toBe(0);
  }, 30_000);

  test('SIGTERM waits for the app to drain', async () => {
    received.length = 0;
    const {code} = await runApp(DRAINING);
    expect(received).toContainEqual({
      name: 'in flight at signal',
      finished: true,
    });
    expect(code).toBe(0);
  }, 30_000);

  test('a host running the runtime runs the drains on SIGTERM', async () => {
    received.length = 0;
    const {code} = await runApp(HOSTED);
    expect(received).toContainEqual({
      name: 'in flight at signal',
      finished: true,
    });
    expect(code).toBe(0);
  }, 30_000);

  test.skipIf(node && !windows)(
    'a host running the runtime runs the drains on a signal only it hears',
    async () => {
      received.length = 0;
      const {code, ms} = await runApp(HOSTED_RUNTIME_ONLY);
      expect(received).toContainEqual({
        name: 'in flight at signal',
        finished: true,
      });
      expect(code).toBe(0);
      // The app told the runtime it drained: it didn't wait for the deadline.
      expect(ms).toBeLessThan(4000);
    },
    30_000,
  );

  test.skipIf(node && !windows)(
    'runForever resolves only once onBegin has run',
    async () => {
      const {code, out} = await runApp(NON_COOPERATIVE_ON_BEGIN);
      expect(out).toContain('onBegin ran first');
      expect(code).toBe(0);
    },
    30_000,
  );

  posixTest(
    "an app's own signal handling finishes before cleanup",
    async () => {
      received.length = 0;
      const {code, signal, out} = await runApp(OWN_HOOKS, 1, false);
      expect(out).toContain('hooks done');
      // It dies of the signal it re-raised, as it meant to.
      expect(code).toBeNull();
      expect(signal).toBe('SIGTERM');
    },
    30_000,
  );

  posixTest(
    "an app's own signal handling is waited for beside Encore's drain",
    async () => {
      const {code, signal, out} = await runApp(OWN_HOOKS_SERVED, 1, false);
      expect(out).toContain('hooks done');
      expect(code).toBeNull();
      expect(signal).toBe('SIGTERM');
    },
    30_000,
  );

  posixTest(
    "another signal isn't taken for the app's own raised again",
    async () => {
      const {code, signal, out} = await runApp(OWN_HOOKS, 2, false, [
        'SIGTERM',
        'SIGINT',
      ]);
      // The SIGINT came while its hooks ran; it still dies of its own SIGTERM.
      expect(out).toContain('hooks done');
      expect(code).toBeNull();
      expect(signal).toBe('SIGTERM');
    },
    30_000,
  );

  test('an app that exits itself keeps its exit code', async () => {
    received.length = 0;
    const {code, out} = await runApp(OWN_EXIT, 1, false);
    expect(out).toContain('hooks done');
    expect(code).toBe(3);
  }, 30_000);

  test('an app that closes everything keeps its exit code', async () => {
    received.length = 0;
    const {code, out} = await runApp(OWN_IDLE, 1, false);
    expect(out).toContain('hooks done');
    expect(code).toBe(4);
  }, 30_000);

  test('an app holding the shutdown is done once it releases it', async () => {
    const {code, out, ms} = await runApp(OWN_HOLD, 1, false);
    expect(out).toContain('hooks done');
    expect(code).toBe(0);
    // Its timer is left running: Encore exits, well before the deadline.
    expect(ms).toBeLessThan(4000);
  }, 30_000);

  test('a hold taken with using is released at the end of its scope', async () => {
    const {code, out} = await runApp(USING, 1, false);
    expect(out).toContain('job done');
    expect(code).toBe(0);
  }, 30_000);

  test('a shutdown callback is told when shutdown and cleanup begin', async () => {
    const {code, out} = await runApp(CONTEXT, 1, false);
    expect(out).toContain('began true true');
    expect(out).toContain('cleanup');
    expect(code).toBe(0);
  }, 30_000);

  test('a hold never released is cut off at the deadline', async () => {
    const {code} = await runApp(STUCK, 1, false);
    expect(code).toBe(1);
  }, 30_000);

  posixTest(
    'a second Ctrl-C stops waiting for the app',
    async () => {
      const {code, ms} = await runApp(STUCK, 2, false, 'SIGINT', 1500);
      // Forced, cleanup finishes in time.
      expect(code).toBe(0);
      expect(ms).toBeLessThan(4000);
    },
    30_000,
  );

  posixTest(
    'a repeated signal does not cut shutdown short',
    async () => {
      received.length = 0;
      const {code} = await runApp(DRAINING, 2);
      expect(received).toContainEqual({
        name: 'in flight at signal',
        finished: true,
      });
      expect(code).toBe(0);
    },
    30_000,
  );
});

/** The spans of an `ExportTraceServiceRequest`. */
function spans(buf: Uint8Array): {name: string; finished: boolean}[] {
  const out: {name: string; finished: boolean}[] = [];
  // ExportTraceServiceRequest{resource_spans=1}, ResourceSpans{scope_spans=2},
  // ScopeSpans{spans=2}, Span{name=5, end_time_unix_nano=8}.
  for (const rs of fields(buf, 1))
    for (const ss of fields(rs, 2))
      for (const span of fields(ss, 2)) {
        const [name] = fields(span, 5);
        const [end] = fields(span, 8);
        out.push({
          name: new TextDecoder().decode(name),
          finished: !!end && end.some(b => b !== 0),
        });
      }
  return out;
}

/** The raw values of field `want` in protobuf message `buf`. */
function fields(buf: Uint8Array, want: number): Uint8Array[] {
  const out: Uint8Array[] = [];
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
        throw new Error(`unsupported wire type in key ${key}`);
    }
    if (field === want) out.push(buf.subarray(start, i));
  }
  return out;
}

/** A serialized `encore.runtime.v1.RuntimeConfig` exporting to `collector`,
 * base64-encoded. */
/** A runtime config hosting `svc`, exporting spans to `collector` if
 * `telemetry`. */
function runtimeConfig(collector: string, telemetry: boolean): string {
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
  const environment = [...str(1, 'app'), ...str(4, 'test')];
  // Deployment{hosted_services=5, observability=7}; HostedService{name=1};
  // Observability{tracing=1}; TracingProvider{otlp_grpc=11};
  // OtlpGrpc{endpoint=1}
  const provider = msg(11, str(1, collector));
  const deployment = [
    ...msg(5, str(1, 'svc')),
    ...(telemetry ? msg(7, msg(1, provider)) : []),
  ];
  // RuntimeConfig{environment=1, deployment=3}
  const cfg = [...msg(1, environment), ...msg(3, deployment)];
  return Buffer.from(Uint8Array.from(cfg)).toString('base64');
}
