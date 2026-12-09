import {
  copyFileSync,
  cpSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {describe, expect, test} from 'bun:test';

const script = new URL('./postprocess-docs.mjs', import.meta.url);

describe('postprocess-docs', () => {
  test.each([false, true])(
    'tracing docs with existing frontmatter: %s',
    existing => {
      const root = mkdtempSync(join(tmpdir(), 'encore-docs-'));
      const sdkScripts = join(root, 'sdk/ts/infra/scripts');
      const docs = join(root, 'docs/ts/runtime');
      mkdirSync(sdkScripts, {recursive: true});
      mkdirSync(docs, {recursive: true});
      copyFileSync(script, join(sdkScripts, 'postprocess-docs.mjs'));
      cpSync(new URL('./pages/', import.meta.url), join(sdkScripts, 'pages'), {
        recursive: true,
      });
      writeFileSync(
        join(docs, 'tracing.mod.mdx'),
        existing ? '---\nlang: ts\n---\n# Tracing\n' : '# Tracing\n',
      );
      writeFileSync(
        join(docs, 'other.mdx'),
        '[Tracing](tracing.mod.mdx)\n[CronJob](cron.mod.mdx#cronjob)\n',
      );

      try {
        const result = Bun.spawnSync({
          cmd: [process.execPath, join(sdkScripts, 'postprocess-docs.mjs')],
        });
        expect(result.exitCode).toBe(0);
        const page = readFileSync(join(docs, 'tracing.mdx'), 'utf8');
        expect(Bun.YAML.parse(page.split('---\n')[1]!)).toMatchObject({
          title: '@encore.dev/sdk/tracing',
        });
        expect(readFileSync(join(docs, 'other.mdx'), 'utf8')).toContain(
          '[Tracing](/ts/runtime/tracing)',
        );
        expect(readFileSync(join(docs, 'other.mdx'), 'utf8')).toContain(
          '[CronJob](/ts/runtime/cron#cronjob)',
        );
      } finally {
        rmSync(root, {recursive: true, force: true});
      }
    },
  );
});
