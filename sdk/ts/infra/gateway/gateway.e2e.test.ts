// A gateway program in a process of its own, on the runtime's gateway
// variant: it serves its Middleware through the real gateway core in front of
// a fake runtime proxy, and is stopped as Encore stops it.
//
// The program runs on Node, from the SDK's dist/, as an app's does. It needs
// `cargo xtask build-ts-runtime`, which builds both and the gateway variant.

import {afterAll, beforeAll, expect, test} from 'bun:test';
import {spawn, type ChildProcess} from 'node:child_process';
import {existsSync, mkdtempSync, readFileSync, writeFileSync} from 'node:fs';
import {createServer, type IncomingHttpHeaders, type Server} from 'node:http';
import {createConnection, createServer as createNetServer} from 'node:net';
import {tmpdir} from 'node:os';
import {join} from 'node:path';

const SDK = join(import.meta.dir, '..');
const DIST = join(SDK, 'dist', 'gateway', 'mod.js');
const RUNTIME = join(SDK, 'dist', 'encore-runtime-gateway.node');
const ready =
  process.platform !== 'win32' && existsSync(DIST) && existsSync(RUNTIME);

const PROGRAM = `
import {appendFileSync} from 'node:fs';
import * as gateway from ${JSON.stringify(DIST)};
const {ErrCode, match} = gateway;
const log = line => appendFileSync(process.argv[2], JSON.stringify(line) + '\\n');

class Auth {
  timeoutMs = 500;
  async onRequest(req) {
    const token = req.header('authorization');
    if (!token?.startsWith('Bearer ')) {
      return gateway.reject(ErrCode.Unauthenticated, 'missing token');
    }
    const user = token.slice('Bearer '.length);
    if (req.pathParam('id') === 'slow') {
      // Past its timeout: undone, and the gateway answers 503.
      req.state = {user, body: ''};
      await new Promise(resolve => setTimeout(resolve, 5000));
    }
    if (req.pathParam('id') === 'moved') {
      throw gateway.respond(308, {location: '/users/7'});
    }
    req.setHeader('x-user', user);
    req.setAttributes({'user.id': user});
    req.state = {user, body: '', theme: req.cookie('theme'), verbose: req.query('verbose')};
  }
  onRequestBody(req, chunk) {
    req.state.body += Buffer.from(chunk).toString();
  }
  onResponse(req, resp) {
    resp.setHeader('x-authenticated-as', req.state.user);
    resp.setHeader('x-upstream-type', resp.header('Content-Type') ?? 'none');
  }
  onComplete(done) {
    const state = done.request.state ?? {};
    log({
      middleware: 'auth',
      path: done.request.path,
      status: done.status ?? null,
      rejectedBy: done.rejectedBy ?? null,
      user: state.user ?? null,
      body: state.body ?? '',
      theme: state.theme ?? null,
      verbose: state.verbose ?? null,
    });
  }
}

const audit = {
  name: 'audit',
  match: match.header('x-tenant'),
  onComplete(done) {
    log({middleware: 'audit', tenant: done.request.header('x-tenant')});
  },
};

await gateway.serve(new Auth(), audit);
log({stopped: true});
`;

interface Seen {
  method: string;
  path: string;
  headers: IncomingHttpHeaders;
  body: string;
}

const seen: Seen[] = [];
let proxy: Server;
let proxyUrl = '';
let program: ChildProcess;
let port = 0;
let logPath = '';
let stderr = '';

function runtimeConfig(proxy: string): string {
  return JSON.stringify({
    environment: {
      app_id: 'test-app',
      app_slug: 'test-app',
      env_id: 'test-env',
      env_name: 'test',
      env_type: 'development',
      cloud: 'local',
    },
    deployment: {
      deploy_id: 'test-deploy',
      hosted_services: [{name: 'edge'}],
      hosted_gateways: ['edge'],
      service_discovery: {services: {users: {base_url: `${proxy}/users`}}},
    },
    infra: {
      resources: {
        gateways: [
          {
            rid: 'gw:edge',
            encore_name: 'edge',
            routes: [
              {path: '/users/{id}', methods: ['GET', 'POST'], service: 'users'},
            ],
          },
        ],
      },
    },
  });
}

async function freePort(): Promise<number> {
  const server = createNetServer();
  await new Promise<void>(resolve => server.listen(0, '127.0.0.1', resolve));
  const {port} = server.address() as {port: number};
  await new Promise(resolve => server.close(resolve));
  return port;
}

async function listening(): Promise<void> {
  const deadline = Date.now() + 30_000;
  while (Date.now() < deadline) {
    if (program.exitCode !== null) {
      throw new Error(
        `the gateway program exited ${program.exitCode}:\n${stderr}`,
      );
    }
    const ok = await new Promise<boolean>(resolve => {
      const socket = createConnection({host: '127.0.0.1', port}, () => {
        socket.end();
        resolve(true);
      });
      socket.on('error', () => resolve(false));
    });
    if (ok) return;
    await new Promise(resolve => setTimeout(resolve, 50));
  }
  throw new Error(`the gateway program never listened:\n${stderr}`);
}

beforeAll(async () => {
  if (!ready) return;
  proxy = createServer((req, res) => {
    let body = '';
    req.on('data', chunk => (body += chunk));
    req.on('end', () => {
      seen.push({
        method: req.method!,
        path: req.url!,
        headers: req.headers,
        body,
      });
      res.setHeader('content-type', 'text/plain');
      res.end(`hello from ${req.headers['x-encore-service']}`);
    });
  });
  await new Promise<void>(resolve => proxy.listen(0, '127.0.0.1', resolve));
  proxyUrl = `http://127.0.0.1:${(proxy.address() as {port: number}).port}`;

  const dir = mkdtempSync(join(tmpdir(), 'encore-gateway-'));
  const script = join(dir, 'program.mjs');
  writeFileSync(script, PROGRAM);
  logPath = join(dir, 'completed.jsonl');
  writeFileSync(logPath, '');
  port = await freePort();
  const env = Object.fromEntries(
    Object.entries(process.env).filter(
      ([k]) => !k.startsWith('ENCORE_') && k !== 'NODE_ENV',
    ),
  );
  program = spawn('node', [script, logPath], {
    env: {
      ...env,
      ENCORE_RUNTIME_CONFIG: runtimeConfig(proxyUrl),
      ENCORE_GATEWAY_LISTEN: `tcp:127.0.0.1:${port}`,
    },
    stdio: ['ignore', 'ignore', 'pipe'],
  });
  program.stderr!.on('data', chunk => (stderr += chunk));
  await listening();
}, 40_000);

afterAll(async () => {
  if (!ready) return;
  program?.kill('SIGKILL');
  proxy?.close();
});

const gw = (path: string, init?: RequestInit) =>
  fetch(`http://127.0.0.1:${port}${path}`, {redirect: 'manual', ...init});

test.skipIf(!ready)(
  'a gateway program serves its Middleware through the gateway core',
  async () => {
    // Refused by the Middleware: never forwarded.
    let res = await gw('/users/7');
    expect(res.status).toBe(401);
    expect(((await res.json()) as {code: string}).code).toBe('unauthenticated');
    expect(seen).toEqual([]);

    // Let through, edited, with its response edited too.
    res = await gw('/users/7?verbose=yes', {
      headers: {
        Authorization: 'Bearer ada',
        'X-Tenant': 'acme',
        Cookie: 'session=abc; theme="dark"',
      },
    });
    expect(res.status).toBe(200);
    expect(await res.text()).toBe('hello from users');
    expect(res.headers.get('x-authenticated-as')).toBe('ada');
    expect(res.headers.get('x-upstream-type')).toBe('text/plain');
    expect(seen[0]!.headers['x-user']).toBe('ada');

    // Answered with a response of its own, thrown.
    res = await gw('/users/moved', {headers: {Authorization: 'Bearer ada'}});
    expect(res.status).toBe(308);
    expect(res.headers.get('location')).toBe('/users/7');
    expect(seen).toHaveLength(1);

    // A hook past its timeout: a timeout, retryable, never forwarded.
    res = await gw('/users/slow', {headers: {Authorization: 'Bearer eve'}});
    expect(res.status).toBe(503);
    expect(((await res.json()) as {code: string}).code).toBe('unavailable');
    expect(seen).toHaveLength(1);

    // Its body observed on its way.
    res = await gw('/users/8', {
      method: 'POST',
      headers: {Authorization: 'Bearer bob'},
      body: 'payload',
    });
    expect(res.status).toBe(200);
    expect(seen[1]!.body).toBe('payload');

    // Stopped as Encore stops it: it drains, calls the hooks still due, and
    // exits once the shutdown completes.
    const exited = new Promise<number | null>(resolve =>
      program.on('exit', code => resolve(code)),
    );
    program.kill('SIGTERM');
    expect(await exited).toBe(0);

    const lines = readFileSync(logPath, 'utf8')
      .trim()
      .split('\n')
      .map(line => JSON.parse(line));
    const auth = Object.fromEntries(
      lines
        .filter(l => l.middleware === 'auth')
        .map(l => [`${l.path} ${l.user}`, l]),
    );
    expect(auth['/users/7 null']).toMatchObject({
      status: 401,
      rejectedBy: 'auth',
    });
    expect(auth['/users/7 ada']).toMatchObject({
      status: 200,
      theme: 'dark',
      verbose: 'yes',
    });
    expect(auth['/users/moved null']).toMatchObject({
      status: 308,
      rejectedBy: 'auth',
    });
    // What the timed-out hook kept for the request was undone.
    expect(auth['/users/slow null']).toMatchObject({
      status: 503,
      rejectedBy: 'auth',
    });
    expect(auth['/users/8 bob']).toMatchObject({body: 'payload', theme: null});
    // Only for the request it matches.
    expect(lines.filter(l => l.middleware === 'audit')).toEqual([
      {middleware: 'audit', tenant: 'acme'},
    ]);
    // Serving returned once every hook had been called.
    expect(lines.at(-1)).toEqual({stopped: true});
  },
  60_000,
);
