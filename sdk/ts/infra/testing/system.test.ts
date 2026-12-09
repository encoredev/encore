import {describe, expect, test} from 'bun:test';

/**
 * What the `system` helpers say in a process that is no system test's. The
 * native runtime reads its config from the environment when it is first
 * imported, so this runs in a child process, as `app_meta.test.ts` does: a
 * service's, which runs no tests at all.
 */
const outcomes = (() => {
  const probe = `
    import { deliver, published, system } from ${JSON.stringify(`${import.meta.dir}/mod`)};
    const said = (fn) => {
      try {
        return Promise.resolve(fn()).then(() => "returned", (e) => String(e.message ?? e));
      } catch (e) {
        return String(e.message ?? e);
      }
    };
    console.log(JSON.stringify({
      settled: await said(() => system.settled()),
      url: await said(() => system.url("api")),
      headers: await said(() => system.headers()),
      telemetry: await said(() => system.telemetry({ settle: false })),
      // Its other helpers are a service test's, as before.
      published: await said(() => published({ name: "events" })),
      deliver: await said(() => deliver({})),
    }));
  `;
  const proc = Bun.spawnSync({
    cmd: [process.execPath, '-e', probe],
    cwd: import.meta.dir,
    env: {...process.env, ENCORE_RUNTIME_CONFIG: runtimeConfig()},
  });
  const stdout = proc.stdout.toString();
  if (proc.exitCode !== 0) {
    throw new Error(
      `system probe failed (exit ${proc.exitCode}):\n${stdout}\n${proc.stderr.toString()}`,
    );
  }
  // The core logs to stdout as it initializes; the probe's JSON is the last line.
  const lines = stdout.trim().split('\n');
  return JSON.parse(lines[lines.length - 1]!);
})();

describe('outside a system test', () => {
  const NOT_A_SYSTEM_TEST =
    'this is not a system test: only the tests of a system test suite, a directory ' +
    'with an `encore.systest.json`, run against the app';

  test('each helper says it is for a system test', () => {
    expect(outcomes.settled).toBe(NOT_A_SYSTEM_TEST);
    expect(outcomes.url).toBe(NOT_A_SYSTEM_TEST);
    expect(outcomes.headers).toBe(NOT_A_SYSTEM_TEST);
    expect(outcomes.telemetry).toBe(NOT_A_SYSTEM_TEST);
  });

  test('published and deliver are a service test’s', () => {
    expect(outcomes.published).toContain('not running as a test');
    expect(outcomes.deliver).toContain('not running as a test');
  });
});

/**
 * A serialized `encore.runtime.v1.RuntimeConfig` of a process that hosts a
 * service, base64-encoded as the runtime expects it. Hand-encoded, as in
 * `app_meta.test.ts`.
 */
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
  const varintField = (field: number, value: number): number[] => [
    ...tag(field, 0),
    ...varint(value),
  ];

  // Environment{app_id=1, app_slug=2, env_id=3, env_name=4, env_type=5, cloud=6}
  const environment = [
    ...str(1, 'app-id'),
    ...str(2, 'my-app'),
    ...str(3, 'env-1'),
    ...str(4, 'local'),
    ...varintField(5, 1), // TYPE_DEVELOPMENT
    ...varintField(6, 1), // CLOUD_LOCAL
  ];
  // Deployment{deploy_id=1, hosted_services=5}
  const deployment = [...str(1, 'deploy-1'), ...msg(5, str(1, 'svc'))];

  // RuntimeConfig{environment=1, deployment=3}
  const cfg = [...msg(1, environment), ...msg(3, deployment)];
  return Buffer.from(Uint8Array.from(cfg)).toString('base64');
}
