import {describe, expect, test} from 'bun:test';

/**
 * `appMeta()` reads the native runtime, which is constructed from the ambient
 * `ENCORE_*` environment when `internal/runtime/mod` is first imported. Setting
 * `process.env` in-process is not enough: unlike Node, Bun does not propagate
 * those writes to the real process environment, so the Rust core would not see
 * them. Run the lookup in a child process that starts with the config already in
 * its environment, and assert on what it reports.
 */
const md = (() => {
  const probe = `
    import { appMeta } from ${JSON.stringify(`${import.meta.dir}/app_meta`)};
    import { frontend, gateway } from ${JSON.stringify(`${import.meta.dir}/env/mod`)};
    const md = appMeta();
    // Identity is asserted in here because caching is per-process.
    console.log(JSON.stringify({
      ...md,
      cached: appMeta() === md,
      env: {
        api: gateway("api"),
        admin: gateway("admin"),
        web: frontend("web"),
        cached: gateway("api") === gateway("api"),
      },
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
      `metadata probe failed (exit ${proc.exitCode}):\n${stdout}\n${proc.stderr.toString()}`,
    );
  }
  // The core logs to stdout as it initializes; the probe's JSON is the last line.
  const lines = stdout.trim().split('\n');
  return JSON.parse(lines[lines.length - 1]!);
})();

describe('appMeta', () => {
  test('reports the app identity and environment', () => {
    expect(md.appId).toBe('app-id-opaque');
    expect(md.appSlug).toBe('my-app');
    expect(md.environment.name).toBe('staging');
    expect(md.environment.type).toBe('development');
    expect(md.environment.cloud).toBe('gcp');
    expect(md.build.revision).toBe('abc123');
    expect(md.deploy.id).toBe('deploy-1');
    expect(Object.keys(md.deploy.hostedServices)).toEqual(['orders']);
    // Serialized through JSON, so a Date arrives as an ISO string.
    expect(Number.isNaN(Date.parse(md.deploy.time))).toBe(false);
  });

  test('has no gateways or frontends: env looks those up', () => {
    expect(md.gateways).toBeUndefined();
    expect(md.frontends).toBeUndefined();
  });

  test('caches: the same object every call', () => {
    expect(md.cached).toBe(true);
  });
});

// The components come from the runtime apart from the metadata.
describe('env lookups of the runtime components', () => {
  test('gateway describes each gateway by name', () => {
    expect(md.env.api).toEqual({
      name: 'api',
      url: 'https://api.example.com',
      origins: ['https://api.example.com', '*'],
    });
    expect(md.env.admin).toEqual({
      name: 'admin',
      url: 'https://admin.example.com',
      origins: ['https://admin.example.com'],
    });
    expect(md.env.cached).toBe(true);
  });

  test('frontend describes each frontend by name', () => {
    expect(md.env.web).toEqual({
      name: 'web',
      url: 'https://example.com',
      origins: ['https://example.com', 'https://*.example.com'],
    });
  });
});

/**
 * A serialized `encore.runtime.v1.RuntimeConfig`, base64-encoded as the runtime
 * expects it.
 *
 * Hand-encoded rather than built with a protobuf library: the package has no
 * protobuf dependency, and the handful of fields needed here are small enough to
 * emit directly.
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
  const enumField = (field: number, value: number): number[] => [
    ...tag(field, 0),
    ...varint(value),
  ];

  // Environment{app_id=1, app_slug=2, env_id=3, env_name=4, env_type=5, cloud=6}
  const environment = [
    ...str(1, 'app-id-opaque'),
    ...str(2, 'my-app'),
    ...str(3, 'env-1'),
    ...str(4, 'staging'),
    ...enumField(5, 1), // TYPE_DEVELOPMENT
    ...enumField(6, 4), // CLOUD_GCP
  ];
  // Gateway{rid=1, encore_name=2, origins=7}
  const api = [
    ...str(1, 'gw:api'),
    ...str(2, 'api'),
    ...str(7, 'https://api.example.com'),
    ...str(7, '*'),
  ];
  const admin = [
    ...str(1, 'gw:admin'),
    ...str(2, 'admin'),
    ...str(7, 'https://admin.example.com'),
  ];
  // Frontend{rid=1, encore_name=2, origins=3}
  const web = [
    ...str(1, 'fe:web'),
    ...str(2, 'web'),
    ...str(3, 'https://example.com'),
    ...str(3, 'https://*.example.com'),
  ];
  // Infrastructure.Resources{gateways=1, frontends=11}; Infrastructure{resources=1}
  const infra = msg(1, [...msg(1, api), ...msg(1, admin), ...msg(11, web)]);
  // Deployment{deploy_id=1, hosted_services=5, revision=11}
  const deployment = [
    ...str(1, 'deploy-1'),
    ...msg(5, str(1, 'orders')),
    ...str(11, 'abc123'),
  ];

  // RuntimeConfig{environment=1, infra=2, deployment=3}
  const cfg = [...msg(1, environment), ...msg(2, infra), ...msg(3, deployment)];
  return Buffer.from(Uint8Array.from(cfg)).toString('base64');
}
