import {afterAll, describe, expect, test} from 'bun:test';
import {createServer, type Socket} from 'node:net';

/**
 * The SDK on the native runtime, against a server that is no Redis: it
 * records the commands the core sends and answers each from a script, so that
 * this checks what crosses napi and the core, both ways, and nothing of how a
 * server behaves, which the core's own tests check against miniredis.
 *
 * The runtime reads its config from the environment it starts with, which Bun
 * does not let a test change for the process it runs in (see
 * `app_meta.test.ts`), so the SDK runs in a child process given the server's
 * address.
 */

/** Commands received, as their arguments joined by spaces. */
const received: string[] = [];

/** Replies by command name, in RESP; `+OK` for the rest. */
const replies: Record<string, string> = {
  GET: '$3\r\nada\r\n',
  MGET: '*2\r\n$3\r\nada\r\n$-1\r\n',
  INCRBY: ':2\r\n',
  HGETALL: '*2\r\n$1\r\nf\r\n$1\r\nv\r\n',
  LPUSH:
    '-WRONGTYPE Operation against a key holding the wrong kind of value\r\n',
  XREAD:
    '*1\r\n*2\r\n$6\r\np/jobs\r\n*1\r\n*2\r\n$3\r\n1-0\r\n*2\r\n$1\r\nf\r\n$1\r\nv\r\n',
  SCAN: '*2\r\n$1\r\n0\r\n*1\r\n$6\r\np/name\r\n',
  BLPOP: '*2\r\n$6\r\np/jobs\r\n$3\r\njob\r\n',
  OBJECT: ':3\r\n',
};

const bulk = (s: string) => `$${Buffer.byteLength(s)}\r\n${s}\r\n`;

/** Reads the commands, each an array of bulk strings, from a connection. */
function serve(socket: Socket) {
  let buf = Buffer.alloc(0);
  socket.on('data', chunk => {
    buf = Buffer.concat([buf, chunk]);
    for (;;) {
      const parsed = parseCommand(buf);
      if (!parsed) return;
      const [args, rest] = parsed;
      buf = rest;
      const name = args[0].toUpperCase();
      if (name === 'CLIENT' || name === 'HELLO') {
        socket.write('+OK\r\n');
        continue;
      }
      if (name === 'PING') {
        socket.write('+PONG\r\n');
        continue;
      }
      received.push(args.join(' '));
      if (name === 'SUBSCRIBE') {
        const channel = args[1];
        // Hold the first reply until both commands arrive, then disconnect
        // before the second reply. The client must pipeline and wait for both.
        if (channel === 'p/first') {
          socket.setTimeout(2000, () => socket.destroy());
          continue;
        }
        if (channel === 'p/second') {
          socket.end(`*3\r\n${bulk('subscribe')}${bulk('p/first')}:1\r\n`);
          continue;
        }
        socket.write(`*3\r\n${bulk('subscribe')}${bulk(channel)}:1\r\n`);
        if (channel === 'p/burst') {
          // Cross multiple yield boundaries and then end the stream.
          const messages = Array.from(
            {length: 150},
            (_, i) =>
              `*3\r\n${bulk('message')}${bulk(channel)}${bulk(String(i))}`,
          );
          socket.end(messages.join(''));
          continue;
        }
        // Published as soon as it is subscribed to, so that the child has one
        // message to read.
        socket.write(
          `*3\r\n${bulk('message')}${bulk(channel)}${bulk('hello')}`,
        );
        continue;
      }
      if (name === 'MULTI') {
        socket.write('+OK\r\n');
        continue;
      }
      if (name === 'EXEC') {
        socket.write('*2\r\n+OK\r\n:2\r\n');
        continue;
      }
      // Inside MULTI each command is queued.
      const inMulti = received.includes('MULTI') && !received.includes('EXEC');
      socket.write(inMulti ? '+QUEUED\r\n' : (replies[name] ?? '+OK\r\n'));
    }
  });
}

function parseCommand(buf: Buffer): [string[], Buffer] | null {
  let at = 0;
  const line = () => {
    const end = buf.indexOf('\r\n', at);
    if (end < 0) return null;
    const out = buf.subarray(at, end).toString();
    at = end + 2;
    return out;
  };
  const head = line();
  if (head === null) return null;
  const n = Number(head.slice(1));
  const args: string[] = [];
  for (let i = 0; i < n; i++) {
    const size = line();
    if (size === null) return null;
    const len = Number(size.slice(1));
    if (buf.length < at + len + 2) return null;
    const arg = buf.subarray(at, at + len);
    args.push(
      arg.every(c => c >= 0x20 && c < 0x7f)
        ? arg.toString()
        : `0x${arg.toString('hex')}`,
    );
    at += len + 2;
  }
  return [args, buf.subarray(at)];
}

const server = createServer(serve);
await new Promise<void>(resolve => server.listen(0, '127.0.0.1', resolve));
afterAll(() => server.close());
const address = server.address();
if (!address || typeof address === 'string') throw new Error('no address');

/** A runtime config, as JSON (`crates/encore_runtimecfg/src/encoding.rs`). */
const runtimeConfig = JSON.stringify({
  environment: {
    app_id: 'test-app',
    app_slug: 'test-app',
    env_id: 'test-env',
    env_name: 'test',
    env_type: 'development',
    cloud: 'local',
  },
  infra: {
    resources: {
      redis_clusters: [
        {
          rid: 'redis',
          servers: [
            {
              rid: 'redis-server',
              host: `127.0.0.1:${address.port}`,
              kind: 'primary',
            },
          ],
          databases: [
            {
              rid: 'redis-db',
              encore_name: 'test-db',
              key_prefix: 'p/',
              conn_pools: [{role_rid: 'redis-role', max_connections: 4}],
            },
          ],
        },
      ],
    },
    credentials: {redis_roles: [{rid: 'redis-role'}]},
  },
  deployment: {deploy_id: 'test-deploy', hosted_services: [{name: 'svc'}]},
});

/** What the child does, and prints as JSON on its last line. */
const probe = `
  import { Database, ServerError } from ${JSON.stringify(`${import.meta.dir}/mod`)};
  const DB = new Database("test-db");
  const out = {};
  await DB.string.set("name", Buffer.from([0, 0xff]));
  out.get = await DB.string.get("name").text();
  out.mget = await DB.string.mget("name", "nobody").optionalTexts();
  out.incr = await DB.string.incr("visits", 2);
  out.hgetall = await DB.hash.hgetall("user").textMap();
  try {
    await DB.list.lpush("name", "x");
  } catch (err) {
    out.error = err instanceof ServerError ? err.code : String(err);
  }
  out.streams = await DB.stream.xread(["jobs"], ["0"]).streams();
  const popped = await DB.list.blpop("jobs", 1);
  out.popped = [popped.key, popped.value.text()];
  out.freq = await DB.command("OBJECT").arg("FREQ").key("hot").invoke().number();
  const refused = await DB.command("FLUSHALL").invoke().value().catch((err) => err);
  out.refused = [refused instanceof TypeError, refused.message];
  out.keys = [];
  for await (const key of DB.generic.scan()) out.keys.push(key);
  const tx = DB.transaction();
  tx.string.set("a", 1);
  tx.string.incr("a", 1);
  out.tx = (await tx.exec()).map((r) => r.value());
  const sub = await DB.pubsub.subscribe("events");
  const message = await sub.next();
  out.message = [message.channel, message.text()];
  const waiting = [sub.next(), sub.next()];
  await sub.close();
  out.closed = await Promise.all([...waiting, sub.next()]);

  const burst = await DB.pubsub.subscribe("burst");
  out.burst = [];
  for await (const event of burst) {
    out.burst.push([event.channel, event.text()]);
  }
  out.ended = await burst.next();
  out.disconnected = await DB.pubsub.subscribe("first", "second").then(
    async sub => { await sub.close(); return false; },
    () => true,
  );
  console.log(JSON.stringify(out));
  process.exit(0);
`;

describe('the native runtime', () => {
  test('prefixes the keys, runs the commands and decodes their replies', async () => {
    const env: Record<string, string | undefined> = {
      ...process.env,
      ENCORE_RUNTIME_CONFIG: runtimeConfig,
    };
    const proc = Bun.spawn({
      cmd: [process.execPath, '-e', probe],
      cwd: import.meta.dir,
      env,
      stdout: 'pipe',
      stderr: 'pipe',
    });
    const [stdout, stderr, code] = await Promise.all([
      new Response(proc.stdout).text(),
      new Response(proc.stderr).text(),
      proc.exited,
    ]);
    if (code !== 0)
      throw new Error(`the probe failed (exit ${code}):\n${stdout}\n${stderr}`);
    // The core logs to stdout as it initializes; the probe's JSON is the last line.
    const lines = stdout.trim().split('\n');
    const out = JSON.parse(lines[lines.length - 1]);

    expect(out).toEqual({
      get: 'ada',
      mget: ['ada', null],
      incr: 2,
      hgetall: {f: 'v'},
      error: 'WRONGTYPE',
      streams: [{key: 'jobs', entries: [{id: '1-0', fields: {f: 'v'}}]}],
      popped: ['jobs', 'job'],
      freq: 3,
      refused: [
        true,
        "redis: FLUSHALL can't be sent as a command: it reaches beyond the database's own keys",
      ],
      keys: ['name'],
      tx: ['OK', 2],
      message: ['events', 'hello'],
      closed: [null, null, null],
      burst: Array.from({length: 150}, (_, i) => ['burst', String(i)]),
      ended: null,
      disconnected: true,
    });
    expect(received).toEqual([
      'SET p/name 0x00ff',
      'GET p/name',
      'MGET p/name p/nobody',
      'INCRBY p/visits 2',
      'HGETALL p/user',
      'LPUSH p/name x',
      'XREAD STREAMS p/jobs 0',
      'BLPOP p/jobs 1',
      'OBJECT FREQ p/hot',
      'SCAN 0 MATCH p/*',
      'MULTI',
      'SET p/a 1',
      'INCRBY p/a 1',
      'EXEC',
      'SUBSCRIBE p/events',
      'SUBSCRIBE p/burst',
      'SUBSCRIBE p/first',
      'SUBSCRIBE p/second',
    ]);
  });
});
