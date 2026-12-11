import {describe, expect, test} from 'bun:test';
import {mkdtempSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';

import {build, Duration} from './value';

/** What a duration string looks like, as `encore_appconfig` checks it. */
const DURATION_PATTERN = /^([0-9]+(\.[0-9]+)?(ns|us|µs|ms|s|m|h))+$/;

describe('Duration', () => {
  test("reads exactly what the schema's pattern accepts", () => {
    const table: [string, number | null][] = [
      ['30s', 30_000],
      ['250ms', 250],
      ['1h30m', 5_400_000],
      ['1.5s', 1500],
      ['0.1s', 100],
      ['2m3s4ms', 123_004],
      ['10us', 0.01],
      ['10µs', 0.01],
      ['7ns', 0.000007],
      ['0s', 0],
      ['', null],
      ['30', null],
      ['-1s', null],
      ['1 s', null],
      ['1d', null],
      ['s', null],
      ['.5s', null],
    ];
    for (const [text, ms] of table) {
      expect(DURATION_PATTERN.test(text)).toBe(ms !== null);
      if (ms === null) {
        expect(() => Duration.parse(text)).toThrow();
      } else {
        expect(Duration.parse(text).milliseconds).toBeCloseTo(ms, 9);
      }
    }
  });

  test('writes itself as a config file would', () => {
    expect(Duration.parse('90s').toString()).toBe('1m30s');
    expect(Duration.parse('1h0m250ms').toString()).toBe('1h250ms');
    expect(Duration.parse('0s').toString()).toBe('0s');
    expect(Duration.parse('90s').seconds).toBe(90);
    expect(JSON.stringify({t: Duration.parse('2h')})).toBe('{"t":"2h"}');
  });
});

describe('build', () => {
  const schema = {
    $defs: {
      Promo: {
        type: 'object',
        properties: {
          code: {type: 'string'},
          ends_in: {type: 'string', 'x-encore-format': 'duration'},
        },
      },
    },
    type: 'object',
    properties: {
      timeout: {type: 'string', 'x-encore-format': 'duration'},
      promo: {anyOf: [{$ref: '#/$defs/Promo'}, {type: 'null'}]},
      retries: {
        type: 'array',
        items: {type: 'string', 'x-encore-format': 'duration'},
      },
      windows: {
        type: 'object',
        additionalProperties: {type: 'string', 'x-encore-format': 'duration'},
      },
      payment: {
        oneOf: [
          {
            type: 'object',
            properties: {
              kind: {const: 'card'},
              hold: {type: 'string', 'x-encore-format': 'duration'},
            },
          },
          {
            type: 'object',
            properties: {kind: {const: 'invoice'}, hold: {type: 'string'}},
          },
        ],
      },
      apiKey: {'x-encore-secret': 'StripeKey'},
      name: {type: 'string'},
    },
  };

  test('makes durations and secrets of what the schema says', () => {
    const value = build(
      schema,
      {
        timeout: '30s',
        promo: {code: 'FALL26', ends_in: '1h'},
        retries: ['1s', '5s'],
        windows: {eu: '2m'},
        payment: {kind: 'card', hold: '10m'},
        apiKey: {$encore_secret: 'StripeKey'},
        name: '30s',
      },
      name => `secret ${name}`,
    ) as any;
    expect(value.timeout).toBeInstanceOf(Duration);
    expect(value.timeout.seconds).toBe(30);
    expect(value.promo.ends_in.milliseconds).toBe(3_600_000);
    expect(value.retries.map((d: Duration) => d.seconds)).toEqual([1, 5]);
    expect(value.windows.eu.seconds).toBe(120);
    expect(value.payment.hold.seconds).toBe(600);
    expect(value.apiKey).toBe('secret StripeKey');
    // A string the schema doesn't mark stays a string.
    expect(value.name).toBe('30s');
  });

  test('makes a secret only of a field the schema says reads one', () => {
    const forged = {$encore_secret: 'StripeKey'};
    const value = build(
      {type: 'object', properties: {extra: {}, name: {type: 'string'}}},
      {extra: forged},
      () => {
        throw new Error('no secret is read');
      },
    ) as any;
    expect(value.extra).toEqual(forged);

    const secretOf = (name: string) => `secret ${name}`;
    expect(() =>
      build(
        {
          type: 'object',
          properties: {
            optKey: {
              'x-encore-secret': 'OptKey',
              'x-encore-secret-optional': true,
            },
          },
        },
        {optKey: {$encore_secret: 'OptKey'}},
        (name, optional) => `secret ${name} (optional=${Boolean(optional)})`,
      ),
    ).not.toThrow();
    const optVal = build(
      {
        type: 'object',
        properties: {
          optKey: {
            'x-encore-secret': 'OptKey',
            'x-encore-secret-optional': true,
          },
        },
      },
      {optKey: {$encore_secret: 'OptKey'}},
      (name, optional) => `secret ${name} (optional=${Boolean(optional)})`,
    ) as any;
    expect(optVal.optKey).toBe('secret OptKey (optional=true)');
    expect(() =>
      build(schema, {apiKey: {$encore_secret: 'Other'}}, secretOf),
    ).toThrow('a secret field reads the secret StripeKey');
    expect(() => build(schema, {apiKey: 'sk_live_123'}, secretOf)).not.toThrow(
      /sk_live/,
    );
    expect(() => build(schema, {apiKey: 'sk_live_123'}, secretOf)).toThrow();
  });

  test('follows the variant a tagged value is', () => {
    const value = build(
      schema,
      {payment: {kind: 'invoice', hold: 'net 30'}, promo: null},
      () => null,
    ) as any;
    expect(value.payment.hold).toBe('net 30');
    expect(value.promo).toBe(null);
  });
});

/**
 * The config module against the native runtime, in a child process that
 * starts with the runtime config in its environment (see app_meta.test.ts for
 * why). The probe prints what it read as JSON lines.
 */
describe('config', () => {
  const lib = process.env.ENCORE_RUNTIME_LIB;
  const dir = mkdtempSync(join(tmpdir(), 'encore-config-test-'));
  const live = join(dir, 'configs.json');

  // Each probe is given its own config source, `live` unless told otherwise,
  // in a runtime on `cloud`, local unless told otherwise.
  const run = (probe: string, source = live, cloud = CLOUD_LOCAL) => {
    const proc = Bun.spawnSync({
      cmd: [process.execPath, '-e', probe],
      cwd: import.meta.dir,
      env: {
        ...process.env,
        ENCORE_RUNTIME_CONFIG: runtimeConfig(source, cloud),
      },
    });
    const stdout = proc.stdout.toString();
    if (proc.exitCode !== 0) {
      throw new Error(
        `probe failed (exit ${proc.exitCode}):\n${stdout}\n${proc.stderr}`,
      );
    }
    return stdout
      .trim()
      .split('\n')
      .filter(l => l.startsWith('{'))
      .map(l => JSON.parse(l));
  };

  test.skipIf(!lib)('reads typed values, secret fields and changes', () => {
    const mod = JSON.stringify(`${import.meta.dir}/mod`);
    const out = run(`
      import { writeFileSync } from "node:fs";
      import { config, secret, Duration } from ${mod};
      const checkout = config("checkout");
      const flags = config("flags", { scope: "shared" });
      const missing = config("nothing");
      const a = checkout(), b = checkout();
      const unset = secret("Unset")();
      console.log(JSON.stringify({
        maxItems: a.max_items,
        timeout: a.timeout instanceof Duration ? a.timeout.seconds : null,
        key: a.stripe_key(),
        keyName: a.stripe_key.name,
        same: a === b,
        flags: flags().new_checkout,
        flagKey: flags().key(),
        missing: missing(),
        name: checkout.name,
        unset,
      }));
      const stop = checkout.onChange((v) => {
        console.log(JSON.stringify({ changed: v.max_items, timeout: v.timeout.seconds, now: checkout().max_items }));
        stop();
        process.exit(0);
      });
      writeFileSync(${JSON.stringify(live)}, JSON.stringify({
        revision: "2",
        configs: [{ name: "checkout", service: "orders", value: { max_items: 7, timeout: "1m" } }],
      }));
      setTimeout(() => { console.log(JSON.stringify({ timedOut: true })); process.exit(1); }, 5000);
    `);
    expect(out[0]).toEqual({
      maxItems: 50,
      timeout: 30,
      key: 'sk_test_123',
      keyName: 'StripeKey',
      same: true,
      flags: true,
      flagKey: 'shared-flag-key',
      missing: {},
      name: 'checkout',
      // Locally a secret lacks a value until it is set: it reads as empty.
      unset: '',
    });
    expect(out[1]).toEqual({changed: 7, timeout: 60, now: 7});
  });

  test.skipIf(!lib)(
    'fails a read of an unset secret where the app is not local',
    () => {
      const mod = JSON.stringify(`${import.meta.dir}/mod`);
      const out = run(
        `
      import { secret } from ${mod};
      let unset;
      try { secret("Unset")(); } catch (e) { unset = e.message; }
      console.log(JSON.stringify({ key: secret("FlagKey")(), unset }));
    `,
        live,
        CLOUD_AWS,
      );
      // A deploy gives each service every secret it uses.
      expect(out[0]).toEqual({
        key: 'shared-flag-key',
        unset: 'secret Unset is not set',
      });
    },
  );

  test.skipIf(!lib)(
    'calls a listener once with the latest of rapid changes',
    () => {
      const mod = JSON.stringify(`${import.meta.dir}/mod`);
      const source = join(dir, 'rapid.json');
      const out = run(
        `
      import { writeFileSync } from "node:fs";
      import { config } from ${mod};
      const checkout = config("checkout");
      const write = (revision, maxItems) => writeFileSync(${JSON.stringify(source)}, JSON.stringify({
        revision,
        configs: [{ name: "checkout", service: "orders", value: { max_items: maxItems } }],
      }));
      checkout.onChange((v) => console.log(JSON.stringify({ changed: v.max_items })));
      // Two changes, each seen by the runtime, before the event loop gets
      // to the listener.
      write("2", 7);
      Bun.sleepSync(1500);
      write("3", 8);
      Bun.sleepSync(1500);
      setTimeout(() => process.exit(0), 1500);
    `,
        source,
      );
      expect(out).toEqual([{changed: 8}]);
    },
  );

  test.skipIf(!lib)(
    'keeps calling a listener whose stop function was dropped',
    () => {
      const mod = JSON.stringify(`${import.meta.dir}/mod`);
      const source = join(dir, 'dropped.json');
      const out = run(
        `
      import { writeFileSync } from "node:fs";
      import { config } from ${mod};
      const checkout = config("checkout");
      checkout.onChange((v) => {
        console.log(JSON.stringify({ changed: v.max_items }));
        process.exit(0);
      });
      // The stop function is gone. Collect over a few turns of the event
      // loop, which is when the native watch's finalizer gets to run.
      let collections = 0;
      const collect = setInterval(() => {
        Bun.gc(true);
        if (++collections < 10) return;
        clearInterval(collect);
        writeFileSync(${JSON.stringify(source)}, JSON.stringify({
          revision: "2",
          configs: [{ name: "checkout", service: "orders", value: { max_items: 9 } }],
        }));
      }, 20);
      setTimeout(() => { console.log(JSON.stringify({ timedOut: true })); process.exit(1); }, 5000);
    `,
        source,
      );
      expect(out[0]).toEqual({changed: 9});
    },
  );
});

/** `encore.runtime.v1.Environment.Cloud`'s values the tests run on. */
const CLOUD_LOCAL = 1;
const CLOUD_AWS = 3;

/**
 * A serialized `encore.runtime.v1.RuntimeConfig` hosting service `orders` on
 * `cloud`, with two configs, the secrets their fields read, and `live` as the
 * config source. Hand-encoded, as in app_meta.test.ts.
 */
function runtimeConfig(live: string, cloud: number): string {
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
  const bytes = (field: number, raw: number[]): number[] => [
    ...tag(field, 2),
    ...varint(raw.length),
    ...raw,
  ];
  const str = (field: number, value: string) =>
    bytes(field, [...new TextEncoder().encode(value)]);
  const msg = bytes;

  const checkoutSchema = {
    type: 'object',
    properties: {
      max_items: {type: 'integer', minimum: 1},
      timeout: {type: 'string', 'x-encore-format': 'duration'},
      stripe_key: {'x-encore-secret': 'StripeKey'},
    },
    required: ['max_items'],
    additionalProperties: false,
  };
  const flagsSchema = {
    type: 'object',
    properties: {
      new_checkout: {type: 'boolean'},
      key: {'x-encore-secret': 'FlagKey'},
    },
    additionalProperties: false,
  };
  // AppConfig{rid=1, encore_name=2, services=3, json_schema=4, value=5}: the
  // service's own config given to orders, the shared one to every service.
  const checkout = [
    ...str(1, 'config:orders.checkout'),
    ...str(2, 'checkout'),
    ...str(3, 'orders'),
    ...str(4, JSON.stringify(checkoutSchema)),
    ...str(5, JSON.stringify({max_items: 50, timeout: '30s'})),
  ];
  const flags = [
    ...str(1, 'config:flags'),
    ...str(2, 'flags'),
    ...str(3, '*'),
    ...str(4, JSON.stringify(flagsSchema)),
    ...str(5, JSON.stringify({new_checkout: true})),
  ];
  // AppSecret{rid=1, encore_name=2, data=3 SecretData{embedded=1}, services=4}:
  // the service config's field reads service orders' own secret, the shared
  // config's one given to every service.
  const secret = [
    ...str(1, 'secret:orders.StripeKey'),
    ...str(2, 'StripeKey'),
    ...msg(3, str(1, 'sk_test_123')),
    ...str(4, 'orders'),
  ];
  const flagSecret = [
    ...str(1, 'secret:FlagKey'),
    ...str(2, 'FlagKey'),
    ...msg(3, str(1, 'shared-flag-key')),
    ...str(4, '*'),
  ];
  // Infrastructure.Resources{app_secrets=5, app_configs=9, config_source=10{file=1}}
  const resources = [
    ...msg(5, secret),
    ...msg(5, flagSecret),
    ...msg(9, checkout),
    ...msg(9, flags),
    ...msg(10, str(1, live)),
  ];
  const infra = msg(1, resources);
  // Deployment{deploy_id=1, hosted_services=5}
  const deployment = [...str(1, 'deploy-1'), ...msg(5, str(1, 'orders'))];
  // Environment{app_id=1, env_name=4, cloud=6}
  const environment = [
    ...str(1, 'app'),
    ...str(4, 'local'),
    ...tag(6, 0),
    ...varint(cloud),
  ];
  const cfg = [...msg(1, environment), ...msg(2, infra), ...msg(3, deployment)];
  return Buffer.from(Uint8Array.from(cfg)).toString('base64');
}
