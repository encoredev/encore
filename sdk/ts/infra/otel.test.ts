import {describe, expect, test} from 'bun:test';
import {join} from 'node:path';

/** A module of this package, as a string literal for the probe to import:
 * joined, not spliced. On Windows, Bun loads a module again under a path with
 * a `/` where the package's own imports have a backslash, and the probe would
 * set the context in a copy of the module the SDK doesn't read. */
const here = (path: string) => JSON.stringify(join(import.meta.dir, path));

/**
 * The runtime registers no OpenTelemetry API global; Encore's providers are
 * reached through `tracerProvider()` and `meterProvider()`, and requests are
 * tracked without a global context manager. Runs in a child process, which
 * starts with the runtime config in its environment and no globals
 * registered by other test files.
 */
const probe = `
  import { context, metrics, propagation, ROOT_CONTEXT, createContextKey, trace } from "@opentelemetry/api";
  import { meterProvider, tracerProvider } from ${here('mod')};
  import { TracerProvider, MeterProvider, activeCtxBytes } from ${here('internal/otel/index')};
  import { withContext } from ${here('internal/otel/context')};
  import { Field } from ${here('reqctx/mod')};

  const key = createContextKey("probe");
  const ctx = Buffer.alloc(25, 1);
  const user = new Field("probe-user");
  const delivery = trace.setSpanContext(ROOT_CONTEXT, {
    traceId: ctx.toString("hex", 0, 16),
    spanId: ctx.toString("hex", 16, 24),
    traceFlags: 1,
    isRemote: true,
  });
  const tracked = await withContext(user.context("ada", delivery), async () => {
    await new Promise((r) => setTimeout(r, 1));
    return {
      user: user.get(),
      ctxBytes: activeCtxBytes()?.toString("hex")
    };
  });

  console.log(JSON.stringify({
    tracer: trace.getTracer("app").startSpan("s").spanContext().traceId,
    meterProvider: metrics.getMeterProvider() === meterProvider(),
    propagatorFields: propagation.fields(),
    contextManager: context.with(ROOT_CONTEXT.setValue(key, 1), () => context.active().getValue(key)) === 1,
    tracerProvider: tracerProvider() instanceof TracerProvider && tracerProvider() === tracerProvider(),
    encoreMeterProvider: meterProvider() instanceof MeterProvider && meterProvider() === meterProvider(),
    tracked,
    expectedCtxBytes: ctx.toString("hex")
  }));
`;

const result = (() => {
  const proc = Bun.spawnSync({
    cmd: [process.execPath, '-e', probe],
    cwd: import.meta.dir,
    env: {...process.env, ENCORE_RUNTIME_CONFIG: runtimeConfig()},
  });
  const stdout = proc.stdout.toString();
  if (proc.exitCode !== 0) {
    throw new Error(
      `otel probe failed (exit ${proc.exitCode}):\n${stdout}\n${proc.stderr.toString()}`,
    );
  }
  const lines = stdout.trim().split('\n');
  return JSON.parse(lines[lines.length - 1]!);
})();

describe('OpenTelemetry globals', () => {
  test('the runtime registers none', () => {
    expect(result.tracer).toBe('00000000000000000000000000000000');
    expect(result.meterProvider).toBe(false);
    expect(result.propagatorFields).toEqual([]);
    expect(result.contextManager).toBe(false);
  });

  test("Encore's providers are reached through their accessors", () => {
    expect(result.tracerProvider).toBe(true);
    expect(result.encoreMeterProvider).toBe(true);
  });

  test('the active context is tracked without a global context manager', () => {
    expect(result.tracked).toEqual({
      user: 'ada',
      ctxBytes: result.expectedCtxBytes,
    });
  });
});

/** A serialized `encore.runtime.v1.RuntimeConfig` with an app id, base64. */
function runtimeConfig(): string {
  const appId = [...new TextEncoder().encode('app-id')];
  // RuntimeConfig{environment=1: Environment{app_id=1}}
  const environment = [0x0a, appId.length, ...appId];
  return Buffer.from([0x0a, environment.length, ...environment]).toString(
    'base64',
  );
}
