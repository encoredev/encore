import {expect, test} from 'bun:test';

test('lines written before process.exit all reach a piped stderr', async () => {
  const n = 2000;
  const script = `
    import log from ${JSON.stringify(`${import.meta.dir}/index.ts`)};
    const pad = "x".repeat(1000);
    for (let i = 0; i < ${n}; i++) log.info("line", { i, pad });
    process.exit(0);
  `;
  const proc = Bun.spawn([process.execPath, '-e', script], {
    stdout: 'ignore',
    stderr: 'pipe',
    env: {...process.env, ENCORE_LOG: 'info'},
  });
  // Read late: the pipe fills, and writes wait for it.
  await new Promise(r => setTimeout(r, 200));
  const out = await new Response(proc.stderr).text();
  expect(await proc.exited).toBe(0);
  const lines = out.trimEnd().split('\n');
  expect(lines).toHaveLength(n);
  expect(JSON.parse(lines[n - 1]!).i).toBe(n - 1);
});
