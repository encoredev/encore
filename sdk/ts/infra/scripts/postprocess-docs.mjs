import {
  copyFile,
  readdir,
  readFile,
  writeFile,
  unlink,
  rename,
} from 'node:fs/promises';
import {join} from 'node:path';

const DOCS_DIR = new URL('../../../../docs/ts/runtime/', import.meta.url);

// The other packages' pages, which typedoc.framework.json and
// typedoc.frontend.json write to target/typedoc/<name>/index.mdx (one module
// each, so one page), and the page each becomes beside the SDK's. Their names
// are not ones the SDK's modules take.
const STAGED = {
  framework: 'framework.mdx',
  frontend: 'frontend.mdx',
};
const STAGING_DIR = new URL('../../../../target/typedoc/', import.meta.url);

// typedoc's file for each module (and namespace) of the package's exports,
// and the page it becomes.
const RENAMES = {
  'mod.mdx': 'encore-dev.mdx',
  'config.mod.mdx': 'config.mdx',
  'cron.mod.mdx': 'cron.mdx',
  'pubsub.mod.mdx': 'pubsub.mdx',
  'storage.postgres.mod.mdx': 'storage-postgres.mdx',
  'storage.clickhouse.mod.mdx': 'storage-clickhouse.mdx',
  'storage.objects.mod.mdx': 'storage-objects.mdx',
  'storage.redis.mod.mdx': 'storage-redis.mdx',
  'metrics.mod.mdx': 'metrics.mdx',
  'tracing.mod.mdx': 'tracing.mdx',
  'tracing.bun.mdx': 'tracing-bun.mdx',
  'tracing.node.mdx': 'tracing-node.mdx',
  'reqctx.mod.mdx': 'reqctx.mdx',
  'redaction.mod.mdx': 'redaction.mdx',
  'types.mod.mdx': 'types.mdx',
  'gateway.mod.mdx': 'gateway.mdx',
  'gateway.mod.Namespace.match.mdx': 'gateway-match.mdx',
  'clients.mod.mdx': 'clients.mdx',
  'env.mod.mdx': 'env.mdx',
  'shutdown.mod.mdx': 'shutdown.mdx',
  'testing.mod.mdx': 'testing.mdx',
  'testing.mod.Namespace.system.mdx': 'testing-system.mdx',
  'testing.playwright.mdx': 'testing-playwright.mdx',
  'testing.puppeteer.mdx': 'testing-puppeteer.mdx',
};

// Each page's title: the module as it is imported.
const TITLES = {
  'encore-dev.mdx': '@encore.dev/sdk',
  'config.mdx': '@encore.dev/sdk/config',
  'cron.mdx': '@encore.dev/sdk/cron',
  'pubsub.mdx': '@encore.dev/sdk/pubsub',
  'storage-postgres.mdx': '@encore.dev/sdk/storage/postgres',
  'storage-clickhouse.mdx': '@encore.dev/sdk/storage/clickhouse',
  'storage-objects.mdx': '@encore.dev/sdk/storage/objects',
  'storage-redis.mdx': '@encore.dev/sdk/storage/redis',
  'metrics.mdx': '@encore.dev/sdk/metrics',
  'log.mdx': '@encore.dev/sdk/log',
  'tracing.mdx': '@encore.dev/sdk/tracing',
  'tracing-bun.mdx': '@encore.dev/sdk/tracing/bun',
  'tracing-node.mdx': '@encore.dev/sdk/tracing/node',
  'reqctx.mdx': '@encore.dev/sdk/reqctx',
  'redaction.mdx': '@encore.dev/sdk/redaction',
  'types.mdx': '@encore.dev/sdk/types',
  'clients.mdx': '@encore.dev/sdk/clients',
  'env.mdx': '@encore.dev/sdk/env',
  'gateway.mdx': '@encore.dev/sdk/gateway',
  'gateway-match.mdx': '@encore.dev/sdk/gateway: match',
  'shutdown.mdx': '@encore.dev/sdk/shutdown',
  'testing.mdx': '@encore.dev/sdk/testing',
  'testing-system.mdx': '@encore.dev/sdk/testing: system',
  'testing-playwright.mdx': '@encore.dev/sdk/testing/playwright',
  'testing-puppeteer.mdx': '@encore.dev/sdk/testing/puppeteer',
  'framework.mdx': '@encore.dev/framework',
  'frontend.mdx': '@encore.dev/frontend',
};

// A page's name in /ts/runtime/ links: its renamed file's, without `.mdx`.
const pageOf = base =>
  (RENAMES[`${base}.mdx`] ?? `${base}.mdx`).replace(/\.mdx$/, '');

const dir = new URL(DOCS_DIR);

const files = await readdir(dir);

if (files.includes('index.mdx')) {
  await unlink(new URL('index.mdx', dir));
}

for (const [from, to] of Object.entries(RENAMES)) {
  if (files.includes(from)) {
    await rename(new URL(from, dir), new URL(to, dir));
  }
}

for (const [name, to] of Object.entries(STAGED)) {
  const from = new URL(`${name}/index.mdx`, STAGING_DIR);
  try {
    await copyFile(from, new URL(to, dir));
  } catch (err) {
    if (err.code !== 'ENOENT') throw err;
  }
}

const finalFiles = await readdir(dir);
for (const file of finalFiles) {
  if (!file.endsWith('.mdx')) continue;
  const path = new URL(file, dir);
  let content = await readFile(path, 'utf8');

  content = content.replace(
    /\((?:\.\/)?index\.mdx(#[^)]+)?\)/g,
    '(/ts/runtime/$1)',
  );
  // Links to pages, relative (`cron.mod.mdx#cronjob`) or already absolute
  // (`/ts/runtime/cron.mod#cronjob`), to their renamed pages.
  content = content.replace(
    /\((\.\/|\/ts\/runtime\/)?([\w.-]+?)(\.mdx)?(#[^)]+)?\)/g,
    (m, prefix, base, ext, hash) => {
      if (!prefix && !ext) return m;
      return `(/ts/runtime/${pageOf(base)}${hash ?? ''})`;
    },
  );

  // What a member inherits from outside the packages (an `Error`'s
  // constructor) has no source here to link to.
  content = content.replace(/^Defined in: [^[].*\n\n?/gm, '');
  content = content.replace(
    /^Defined in: \[([^\]]+)\]\(([^)]+)\)$/gm,
    '<!-- source: $1 -->\n[source]($2)',
  );

  // An example written out without a code block, as ` *  code`, keeps the
  // space before the code on every line but its first.
  content = content.replace(
    /^((?:#+ Examples?|```)\n\n```\w*\n)([^\n]*\n)([\s\S]*?)(?=^```$)/gm,
    (m, open, first, rest) => {
      const lines = rest.split('\n').slice(0, -1);
      if (first.startsWith(' ') || lines.some(l => l && !l.startsWith(' '))) {
        return m;
      }
      return open + first + lines.map(l => `${l.slice(1)}\n`).join('');
    },
  );

  content = content.replace(
    /```(?:ts|typescript)\n([^\n]+)\n```/g,
    (_, code) => `\`${code.replace(/;$/, '')}\``,
  );

  if (file !== 'index.md') {
    const lines = content.split('\n');
    const out = [];
    let openSymbol = null;
    for (const line of lines) {
      const h3 = line.match(/^### (.+)$/);
      const h2 = line.match(/^## .+$/);
      if (openSymbol && (h3 || h2)) {
        out.push('<!-- symbol-end -->');
        out.push('');
        openSymbol = null;
      }
      if (h3) {
        openSymbol = h3[1];
        out.push(`<!-- symbol-start: ${openSymbol} -->`);
      }
      out.push(line);
    }
    if (openSymbol) {
      out.push('');
      out.push('<!-- symbol-end -->');
    }
    content = out.join('\n');
  }

  {
    const lines = content.split('\n');
    const filtered = [];
    let headingLevel = 0;
    let headingText = '';
    let lastHeadingIndex = -1;
    // The symbol (`###`) heading the lines are under, and whether it has its
    // source link: an overloaded function's are its call signatures'.
    let symbolIndex = -1;
    let symbolSourced = false;
    let i = 0;
    while (i < lines.length) {
      const line = lines[i];
      const headingMatch = line.match(/^(#+) (.+)$/);
      if (headingMatch) {
        headingLevel = headingMatch[1].length;
        headingText = headingMatch[2];
        lastHeadingIndex = filtered.length;
        if (headingLevel <= 3) {
          symbolIndex = headingLevel === 3 ? filtered.length : -1;
          symbolSourced = false;
        }
      }
      if (
        line.startsWith('<!-- source:') &&
        (lines[i + 1] ?? '').startsWith('[source](')
      ) {
        const keep =
          headingLevel <= 3 ||
          /\(\)$/.test(headingText) ||
          headingText === 'Constructor';
        const url = lines[i + 1].match(/\[source\]\(([^)]+)\)/)?.[1];
        if (keep && lastHeadingIndex >= 0 && url) {
          filtered.splice(
            lastHeadingIndex + 1,
            0,
            `<SymbolSource href="${url}" />`,
          );
          if (lastHeadingIndex === symbolIndex) symbolSourced = true;
        } else if (
          headingText === 'Call Signature' &&
          symbolIndex >= 0 &&
          !symbolSourced &&
          url
        ) {
          filtered.splice(symbolIndex + 1, 0, `<SymbolSource href="${url}" />`);
          symbolSourced = true;
        }
        i += 2;
        if (lines[i] === '') i++;
        continue;
      }
      filtered.push(line);
      i++;
    }
    content = filtered.join('\n');
  }

  const title = TITLES[file];
  if (title) {
    if (content.startsWith('---\n')) {
      const end = content.indexOf('\n---\n', 4);
      const head = content.slice(4, end);
      const rest = content.slice(end + 5);
      content = `---\ntitle: ${JSON.stringify(title)}\n${head}\n---\n${rest}`;
    } else {
      content = `---\ntitle: ${JSON.stringify(title)}\ntoc: true\n---\n${content}`;
    }
  }

  content = repairAnchors(content);

  await writeFile(path, content);
}

/**
 * The anchor the docs site gives a heading: github-slugger's, lowercased with
 * punctuation dropped and spaces made hyphens.
 */
function slug(text) {
  return text
    .toLowerCase()
    .replace(/[^\p{L}\p{M}\p{N}\p{Pc} -]/gu, '')
    .replace(/ /g, '-');
}

/**
 * Points each link to a heading on the page at the heading's anchor. typedoc
 * numbers the anchors of same-named headings (`config()` after `Config()` is
 * `#config-1`) counting headings the page does not have, so a link can be
 * off by one or more; it is then given the heading of its base anchor named
 * by its text, or the last one.
 */
function repairAnchors(content) {
  const prose = content.replace(/^(`{3,})[\s\S]*?^\1`*$/gm, '');
  const seen = new Map();
  const headings = new Map(); // anchor → heading text
  for (const [, text] of prose.matchAll(/^#{1,6} (.+)$/gm)) {
    const plain = text.replace(/`/g, '').replace(/\\(.)/g, '$1');
    const base = slug(plain);
    let anchor = base;
    while (seen.has(anchor)) {
      const n = seen.get(base) + 1;
      seen.set(base, n);
      anchor = `${base}-${n}`;
    }
    seen.set(anchor, 0);
    headings.set(anchor, plain);
  }
  return content.replace(
    /\[([^\]\n]+)\]\(#([^)\s]+)\)/g,
    (link, text, anchor) => {
      if (headings.has(anchor)) return link;
      const base = anchor.replace(/-\d+$/, '');
      const candidates = [...headings.keys()].filter(
        a => a === base || new RegExp(`^${base}-\\d+$`).test(a),
      );
      if (candidates.length === 0) return link;
      const name = text.replace(/`/g, '');
      const named = candidates.find(
        a => headings.get(a).replace(/\(\)$/, '') === name,
      );
      return `[${text}](#${named ?? candidates[candidates.length - 1]})`;
    },
  );
}

// Pages written by hand replace typedoc's, as they are: typedoc renders the
// Redis command groups as their types' internals.
const pages = new URL('./pages/', import.meta.url);
for (const file of await readdir(pages)) {
  await copyFile(new URL(file, pages), new URL(file, dir));
}

console.log(`Post-processed ${finalFiles.length} files in ${dir.pathname}`);
