import {afterAll, beforeAll, expect, test} from 'bun:test';
import {mkdtempSync, rmSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';

// The SDK's runtime, which serve() starts, reads its runtime config from the
// process's environment, which Bun's process.env does not write to: the suite
// runs in a child process started with it, under Bun and under Node, whose
// `ws` are different implementations.
const api = join(import.meta.dir, '..');
const script = join(api, 'testdata', 'streams.mjs');
const env = {
  ...process.env,
  NODE_ENV: 'production',
  ENCORE_LOG: 'off',
  ENCORE_RUNTIME_CONFIG: JSON.stringify({environment: {app_id: 'app-id'}}),
  ENCORE_LISTEN_ADDR: '127.0.0.1:0',
};

let dir: string;
beforeAll(() => {
  dir = mkdtempSync(join(tmpdir(), 'encore-streams-'));
});
afterAll(() => rmSync(dir, {recursive: true, force: true}));

function run(cmd: string[], extra: Record<string, string> = {}): void {
  const proc = Bun.spawnSync({cmd, env: {...env, ...extra}});
  const output = proc.stdout.toString() + proc.stderr.toString();
  if (proc.exitCode !== 0) throw new Error(output);
  expect(output).toContain('streams: ok');
}

test('streams, under Bun', () => run([process.execPath, script]), 60_000);

test.if(Bun.which('node') !== null)(
  'streams, under Node',
  async () => {
    // Node cannot load the package's sources: what it runs is a bundle.
    const built = await Bun.build({
      entrypoints: [script],
      target: 'node',
      format: 'esm',
      outdir: dir,
      naming: 'streams.mjs',
    });
    expect(built.success).toBe(true);
    run(['node', join(dir, 'streams.mjs')], {
      ENCORE_API_RUNTIME_LIB: join(api, 'dist', 'encore-api.node'),
      ENCORE_RUNTIME_LIB: join(api, '../../ts/infra/dist/encore-runtime.node'),
    });
  },
  60_000,
);
