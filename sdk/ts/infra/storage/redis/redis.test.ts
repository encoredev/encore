import {beforeEach, describe, expect, mock, test} from 'bun:test';
import {createHash} from 'node:crypto';

/**
 * The SDK over a native database that is no Redis: it decodes the commands it
 * is sent, records them, and answers each from a script, encoded as the core
 * encodes replies. What crosses the napi boundary, both ways, is what these
 * tests check; `runtime.test.ts` runs the real one.
 */

/** A reply as a test writes it. */
type R =
  | null
  | bigint
  | number
  | boolean
  | string
  | Buffer
  | R[]
  | {status: string}
  | {error: string}
  | {map: [R, R][]};

function encode(r: R): Buffer {
  const bytes = (tag: number, b: Buffer) => {
    const head = Buffer.alloc(5);
    head.writeUInt8(tag, 0);
    head.writeUInt32LE(b.length, 1);
    return Buffer.concat([head, b]);
  };
  const count = (tag: number, n: number) => {
    const head = Buffer.alloc(5);
    head.writeUInt8(tag, 0);
    head.writeUInt32LE(n, 1);
    return head;
  };
  if (r === null) return Buffer.from([0]);
  if (typeof r === 'bigint') {
    const b = Buffer.alloc(9);
    b.writeUInt8(1, 0);
    b.writeBigInt64LE(r, 1);
    return b;
  }
  if (typeof r === 'number') {
    const b = Buffer.alloc(9);
    b.writeUInt8(7, 0);
    b.writeDoubleLE(r, 1);
    return b;
  }
  if (typeof r === 'boolean') return Buffer.from([8, r ? 1 : 0]);
  if (typeof r === 'string') return bytes(2, Buffer.from(r));
  if (Buffer.isBuffer(r)) return bytes(2, r);
  if (Array.isArray(r))
    return Buffer.concat([count(4, r.length), ...r.map(encode)]);
  if ('status' in r) return bytes(3, Buffer.from(r.status));
  if ('error' in r) return bytes(9, Buffer.from(r.error));
  return Buffer.concat([count(5, r.map.length), ...r.map.flat().map(encode)]);
}

/** A command as it was sent: its name, then its arguments, keys in braces. */
function decodeCommand(
  buf: Buffer,
  at = 0,
): [string, number, {write: boolean; op: string; raw?: true; readOnly?: true}] {
  const flags = buf.readUInt8(at);
  const write = (flags & 1) === 1;
  at += 1;
  const str = () => {
    const n = buf.readUInt32LE(at);
    const s = buf.subarray(at + 4, at + 4 + n);
    at += 4 + n;
    return s;
  };
  const op = str().toString();
  const parts = [str().toString()];
  const argc = buf.readUInt32LE(at);
  at += 4;
  for (let i = 0; i < argc; i++) {
    const key = buf.readUInt8(at) === 1;
    at += 1;
    const arg = str();
    const text = arg.every(c => c >= 0x20 && c < 0x7f)
      ? arg.toString()
      : `0x${arg.toString('hex')}`;
    parts.push(key ? `{${text}}` : text);
  }
  const meta: {write: boolean; op: string; raw?: true; readOnly?: true} = {
    write,
    op,
  };
  if (flags & 2) meta.raw = true;
  if (flags & 4) meta.readOnly = true;
  return [parts.join(' '), at, meta];
}

function decodeBatch(buf: Buffer): string[] {
  const n = buf.readUInt32LE(0);
  let at = 4;
  const out: string[] = [];
  for (let i = 0; i < n; i++) {
    const [cmd, next] = decodeCommand(buf, at);
    out.push(cmd);
    at = next;
  }
  return out;
}

function decodeList(buf: Buffer): string[] {
  const n = buf.readUInt32LE(0);
  let at = 4;
  const out: string[] = [];
  for (let i = 0; i < n; i++) {
    const len = buf.readUInt32LE(at);
    out.push(buf.subarray(at + 4, at + 4 + len).toString());
    at += 4 + len;
  }
  return out;
}

/** The fake's state, reset between tests. */
const server = {
  prefix: 'p/' as string | null,
  /** Every command sent, in order. */
  sent: [] as string[],
  /** What each command was traced as, and whether it was sent as a write. */
  meta: [] as {write: boolean; op: string}[],
  /** The batches sent, as `pipeline` or `transaction` and their commands. */
  batches: [] as string[],
  /** Replies by command name, used up in order; the last answers any after. */
  replies: new Map<string, R[]>(),
  /** How many watched transactions abort before one runs. */
  aborts: 0,
  /** What a connection did: watch, unwatch, release. */
  connLog: [] as string[],
  subscribed: [] as string[],
  messages: [] as {channel: string; payload: string}[],
  subscriptionClosed: false,
  /** Commands the runtime refuses, by name, and why. */
  refuse: new Map<string, string>(),
};

function script(name: string, ...replies: R[]) {
  server.replies.set(name, replies);
}

function answer(cmd: string): R {
  const name = cmd.split(' ')[0];
  const scripted = server.replies.get(name);
  if (!scripted || scripted.length === 0) return {status: 'OK'};
  return scripted.length > 1 ? scripted.shift()! : scripted[0];
}

function execute(cmd: Buffer): Promise<Buffer> {
  const [sent, , meta] = decodeCommand(cmd);
  server.sent.push(sent);
  server.meta.push(meta);
  // The runtime refuses what Redis's command table says may not be sent, as
  // an invalid argument.
  const refusal = server.refuse.get(sent.split(' ')[0]);
  if (refusal) {
    return Promise.reject(
      Object.assign(new Error(refusal), {code: 'InvalidArg'}),
    );
  }
  return Promise.resolve(encode(answer(sent)));
}

function executeEach(batch: Buffer, atomic: boolean): Promise<Buffer> {
  const cmds = decodeBatch(batch);
  server.sent.push(...cmds);
  server.batches.push(
    `${atomic ? 'transaction' : 'pipeline'}: ${cmds.join('; ')}`,
  );
  return Promise.resolve(encode(cmds.map(answer)));
}

/** Whether each reader the runtime was asked for reads from the primary. */
const readers: boolean[] = [];

const native = {
  keyPrefix: () => server.prefix,
  // The runtime's reader refuses writes itself; here it is the same handle.
  reader: (primary: boolean) => {
    readers.push(primary);
    return native;
  },
  connectionUrl: () => 'redis://127.0.0.1:6379/0',
  execute,
  executeEach,
  acquire: async () => ({
    execute,
    executeEach: async (batch: Buffer, atomic: boolean) => {
      if (server.aborts > 0) {
        server.aborts--;
        server.connLog.push('aborted');
        return null;
      }
      return executeEach(batch, atomic);
    },
    watch: async (keys: Buffer) => {
      server.connLog.push(`watch ${decodeList(keys).join(' ')}`);
    },
    unwatch: async () => {
      server.connLog.push('unwatch');
    },
    release: async () => {
      server.connLog.push('release');
    },
  }),
  subscribe: async (channels: Buffer, patterns: Buffer) => {
    server.subscribed = [
      ...decodeList(channels),
      ...decodeList(patterns).map(p => `pattern ${p}`),
    ];
    return {
      next: async () => {
        const message = server.messages.shift();
        if (!message) return null;
        return {
          channel: Buffer.from(message.channel),
          payload: Buffer.from(message.payload),
        };
      },
      close: async () => {
        server.subscriptionClosed = true;
      },
    };
  },
};

const opened: string[] = [];

// The module, not the runtime's, so that no other test's mock of the
// runtime stands in for it.
mock.module('./native', () => ({
  openDatabase: (name: string) => {
    opened.push(name);
    return native;
  },
  testDatabase: () => null,
}));

const redis = await import('./mod');
const {Database, Script, ServerError, BatchError} = redis;

const DB = new Database('test-db');

beforeEach(() => {
  server.prefix = 'p/';
  server.sent = [];
  server.meta = [];
  server.batches = [];
  server.replies = new Map();
  server.aborts = 0;
  server.connLog = [];
  server.subscribed = [];
  server.messages = [];
  server.subscriptionClosed = false;
  server.refuse = new Map();
});

describe('commands', () => {
  test('cross with their keys marked, and their replies come back decoded', async () => {
    script('GET', 'ada', null, Buffer.from([0, 0xff, 0x0d, 0x0a]));
    script('INCRBY', 2n);
    script('INCRBYFLOAT', '2.5');
    script('MGET', ['ada', null]);

    await DB.string.set('name', 'ada');
    expect(await DB.string.get('name').text()).toBe('ada');
    expect(await DB.string.get('nobody').text()).toBeNull();
    expect(await DB.string.get('bin').bytes()).toEqual(
      Buffer.from([0, 0xff, 0x0d, 0x0a]),
    );
    expect(await DB.string.incr('visits', 2)).toBe(2);
    expect(await DB.string.incrFloat('ratio', 1.5)).toBe(2.5);
    expect(await DB.string.mget('a', 'b').optionalTexts()).toEqual([
      'ada',
      null,
    ]);
    await DB.string.set('blob', Buffer.from([0, 0xff]));
    await DB.string.mset(
      new Map<string, string | number>([
        ['a', 1],
        ['b', 'x'],
      ]),
    );

    expect(server.sent).toEqual([
      'SET {name} ada',
      'GET {name}',
      'GET {nobody}',
      'GET {bin}',
      'INCRBY {visits} 2',
      'INCRBYFLOAT {ratio} 1.5',
      'MGET {a} {b}',
      'SET {blob} 0x00ff',
      'MSET {a} 1 {b} x',
    ]);
  });

  test("are traced under the Rust SDK's names, and say whether they write", async () => {
    script('GET', null);
    await DB.string.setEx('k', 'v', 10);
    await DB.string.get('k');
    await DB.sortedSet.zrangeWithscores('z', 0, -1);
    expect(server.meta).toEqual([
      {write: true, op: 'set_ex'},
      {write: false, op: 'get'},
      {write: false, op: 'zrange_withscores'},
    ]);
    expect(server.sent[0]).toBe('SETEX {k} 10 v');
  });

  test('send numbers as Redis spells them, and refuse what it cannot take', async () => {
    script('ZADD', 1n);
    script('INCRBY', 1n);
    await DB.sortedSet.zrangebyscore('z', -Infinity, '(1.5');
    await DB.sortedSet.zadd('z', 'm', Infinity);
    await DB.string.incr('big', 9007199254740993n);
    expect(server.sent).toEqual([
      'ZRANGEBYSCORE {z} -inf (1.5',
      'ZADD {z} +inf m',
      'INCRBY {big} 9007199254740993',
    ]);

    const bad = DB.string.set('k', true as unknown as string);
    await expect(bad).rejects.toThrow('cannot send a boolean');
    await expect(
      DB.string.get(NaN as unknown as string).text(),
    ).rejects.toThrow();
    await expect(DB.sortedSet.zadd('z', 'm', NaN)).rejects.toThrow('NaN');
    expect(server.sent).toHaveLength(3);
  });

  test('fail with the error the server rejected them with', async () => {
    script('INCRBY', {
      error:
        'WRONGTYPE Operation against a key holding the wrong kind of value',
    });
    script('GET', {error: 'ERR boom'});

    const err = await DB.string.incr('k', 1).catch(e => e);
    expect(err).toBeInstanceOf(ServerError);
    expect(err.code).toBe('WRONGTYPE');

    const reply = DB.string.get('k');
    await expect(reply.text()).rejects.toThrow('ERR boom');
    await expect(Promise.resolve(reply)).rejects.toBeInstanceOf(ServerError);
  });

  test('read their replies as the caller asks', async () => {
    script('HGETALL', ['name', 'ada', 'age', '36'], {map: [['k', 'v']]});
    script(
      'ZRANGE',
      ['a', '1', 'b', '2.5'],
      [
        ['a', 1],
        ['b', 2.5],
      ],
    );
    script('SMEMBERS', ['x', 'y']);
    script('LPOP', null);
    script('TTL', 5n);
    script('ZSCORE', null);
    script('SMISMEMBER', [1n, 0n]);
    script('TYPE', {status: 'string'});
    script('GET', '123', '{"a":[1,2]}');

    expect(await DB.hash.hgetall('u').textMap()).toEqual({
      name: 'ada',
      age: '36',
    });
    expect(await DB.hash.hgetall('u').textMap()).toEqual({k: 'v'});
    const scored = [
      {member: 'a', score: 1},
      {member: 'b', score: 2.5},
    ];
    // RESP2 sends members and scores flat; RESP3 in pairs.
    expect(
      await DB.sortedSet.zrangeWithscores('z', 0, -1).scoredMembers(),
    ).toEqual(scored);
    expect(
      await DB.sortedSet.zrangeWithscores('z', 0, -1).scoredMembers(),
    ).toEqual(scored);
    expect(await DB.set.smembers('s').texts()).toEqual(['x', 'y']);
    expect(await DB.list.lpop('l', 2).texts()).toEqual([]);
    expect(await DB.generic.ttl('k')).toBe(5);
    expect(await DB.sortedSet.zscore('z', 'nobody')).toBeNull();
    expect(await DB.set.smismember('s', 'x', 'z')).toEqual([true, false]);
    expect(await DB.generic.keyType('k')).toBe('string');
    expect(await DB.string.get('n').bigint()).toBe(123n);
    expect(await DB.string.get('j').json()).toEqual({a: [1, 2]});
    expect(server.sent).toContain('LPOP {l} 2');
  });

  test('read a field named __proto__ as a field like any other', async () => {
    const pairs = ['__proto__', 'a', 'constructor', 'b'];
    const map: {map: [R, R][]} = {
      map: [
        ['__proto__', 'a'],
        ['constructor', 'b'],
      ],
    };
    // RESP2 sends a hash as pairs, RESP3 as a map.
    script('HGETALL', pairs, map, {map: [['__proto__', map]]});
    script('XRANGE', [['1-0', pairs]]);

    const own = (o: object) => Object.getOwnPropertyNames(o).sort();
    for (let i = 0; i < 2; i++) {
      const fields = await DB.hash.hgetall('h').textMap();
      expect(own(fields)).toEqual(['__proto__', 'constructor']);
      expect(fields['__proto__']).toBe('a');
      expect(fields['constructor']).toBe('b');
    }
    const value = (await DB.hash.hgetall('h').value()) as Record<
      string,
      Record<string, unknown>
    >;
    expect(own(value)).toEqual(['__proto__']);
    expect(own(value['__proto__'])).toEqual(['__proto__', 'constructor']);
    expect(value['__proto__']['__proto__']).toBe('a');

    const [entry] = await DB.stream.xrange('s', '-', '+').streamEntries();
    expect(own(entry.fields)).toEqual(['__proto__', 'constructor']);
    expect(entry.fields['__proto__']).toBe('a');
    // A field the reply does not hold is not there, not an inherited one.
    expect(entry.fields['toString']).toBeUndefined();
  });

  test("take their options as Redis's arguments", async () => {
    script('SET', null);
    script('ZINTERSTORE', 0n);
    script('BITOP', 0n);
    await DB.string.setOptions('k', 'v', {
      condition: 'nx',
      get: true,
      expiry: {px: 500},
    });
    await DB.string.getEx('k', {persist: true});
    await DB.list.lmove('a', 'b', 'left', 'right');
    await DB.geo.geoRadius('g', 13.4, 52.5, 10, 'km', {
      withDist: true,
      count: 3,
      order: 'asc',
    });
    await DB.stream.xaddMaxlen('s', {maxlen: 100, approx: true}, '*', {
      a: 1,
    });
    await DB.stream.xreadGroup('g', 'c', ['s'], ['>'], 10);
    await DB.sortedSet.zinterstore('dest', 'a', 'b');
    await DB.bitmap.bitAnd('dest', 'a', 'b');
    expect(server.sent).toEqual([
      'SET {k} v NX GET PX 500',
      'GETEX {k} PERSIST',
      'LMOVE {a} {b} LEFT RIGHT',
      'GEORADIUS_RO {g} 13.4 52.5 10 km WITHDIST COUNT 3 ASC',
      'XADD {s} MAXLEN ~ 100 * a 1',
      'XREADGROUP GROUP g c COUNT 10 STREAMS {s} >',
      'ZINTERSTORE {dest} 2 {a} {b}',
      'BITOP AND {dest} {a} {b}',
    ]);
  });

  // The runtime removes the prefix from the keys a reply names (the core's
  // tests check that), so the reply comes without it.
  test('a stream read names its streams', async () => {
    const entries = [['1-0', ['f', 'v']]];
    script('XREAD', [['orders', entries]], {map: [['orders', entries]]}, null);
    const want = [{key: 'orders', entries: [{id: '1-0', fields: {f: 'v'}}]}];
    expect(await DB.stream.xread(['orders'], ['0']).streams()).toEqual(want);
    expect(await DB.stream.xread(['orders'], ['0']).streams()).toEqual(want);
    expect(await DB.stream.xread(['orders'], ['$']).streams()).toEqual([]);
    expect(server.sent[0]).toBe('XREAD STREAMS {orders} 0');
  });

  test('stream and geo replies read as their shapes', async () => {
    script('XPENDING', [2n, '1-0', '2-0', [['alice', '2']]]);
    script('XAUTOCLAIM', ['0-0', [['1-0', ['f', 'v']]], ['3-0']]);
    script('XINFO', [
      'length',
      2n,
      'groups',
      1n,
      'last-generated-id',
      '2-0',
      'first-entry',
      ['1-0', ['f', 'v']],
      'last-entry',
      null,
    ]);
    script('GEOPOS', [['13.4', '52.5'], null]);
    script('GEORADIUS_RO', [
      ['berlin', '1.5', 123n, ['13.4', '52.5']],
      'paris',
    ]);

    expect(await DB.stream.xpending('s', 'g').streamPending()).toEqual({
      count: 2,
      lowest: '1-0',
      highest: '2-0',
      consumers: [{name: 'alice', pending: 2}],
    });
    expect(
      await DB.stream.xautoclaim('s', 'g', 'c', 1000, '0').streamAutoClaim(),
    ).toEqual({
      next: '0-0',
      claimed: [{id: '1-0', fields: {f: 'v'}}],
      deleted: ['3-0'],
    });
    const info = await DB.stream.xinfoStream('s').streamInfo();
    expect(info.length).toBe(2);
    expect(info.firstEntry).toEqual({id: '1-0', fields: {f: 'v'}});
    expect(info.lastEntry).toBeNull();
    expect(
      await DB.geo.geoPos('g', 'berlin', 'nowhere').geoPositions(),
    ).toEqual([{longitude: 13.4, latitude: 52.5}, null]);
    expect(await DB.geo.geoRadius('g', 0, 0, 1, 'm').geoRadius()).toEqual([
      {
        name: 'berlin',
        dist: 1.5,
        hash: 123n,
        coord: {longitude: 13.4, latitude: 52.5},
      },
      {name: 'paris'},
    ]);
  });
});

describe('handles', () => {
  test('a read handle holds only the commands that read', async () => {
    const reader = DB.read();
    expect(typeof reader.string.get).toBe('function');
    expect((reader.string as Record<string, unknown>).set).toBeUndefined();
    expect((reader.pubsub as Record<string, unknown>).publish).toBeUndefined();
    expect(typeof reader.pubsub.subscribe).toBe('function');
    expect(typeof reader.generic.scan).toBe('function');

    // Each reads through the runtime's reader for it, made once.
    script('GET', 'v');
    expect(await reader.string.get('k').text()).toBe('v');
    expect(await DB.readPrimary().string.get('k').text()).toBe('v');
    expect(await DB.read().string.get('k').text()).toBe('v');
    expect(readers.filter(primary => !primary)).toEqual([false]);
    expect(readers.filter(primary => primary)).toEqual([true]);
    server.sent = [];

    const writer = DB.write();
    await writer.string.set('k', 'v');
    expect(server.sent).toEqual(['SET {k} v']);
  });

  test('a read handle runs only scripts that only read', async () => {
    const write = new Script("return redis.call('set', KEYS[1], 'x')");
    await expect(
      Promise.resolve(DB.read().script(write).key('k').invoke()),
    ).rejects.toThrow('Script.readOnly');
    expect(server.sent).toEqual([]);

    script('EVALSHA_RO', 1n);
    const read = Script.readOnly('return 1');
    expect(await DB.read().script(read).invoke().number()).toBe(1);
  });

  test('the database is opened once, on first use', () => {
    expect(opened.filter(name => name === 'test-db')).toEqual(['test-db']);
    expect(DB.connectionString).toBe('redis://127.0.0.1:6379/0');
  });
});

describe('scripts', () => {
  test('run by hash, and by source when the server does not have them', async () => {
    const source = "return redis.call('get', KEYS[1])";
    const sha = createHash('sha1').update(source).digest('hex');
    script('EVALSHA', {error: 'NOSCRIPT No matching script.'});
    script('EVAL', 'v');

    const s = new Script(source);
    expect(await DB.script(s).key('k').arg('a').arg(1).invoke().text()).toBe(
      'v',
    );
    expect(server.sent).toEqual([
      `EVALSHA ${sha} 1 {k} a 1`,
      `EVAL ${source} 1 {k} a 1`,
    ]);
  });
});

describe('batches', () => {
  test('a pipeline sends what it queued in one round trip', async () => {
    script('GET', 'a', 'b');
    const pipe = DB.pipeline();
    pipe.string.get('name:1').get('name:2');
    pipe.hash.hset('h', 'f', 1);
    expect(pipe.length).toBe(3);
    const replies = await pipe.exec();
    expect(replies.map(r => r.text())).toEqual(['a', 'b', 'OK']);
    expect(pipe.length).toBe(0);
    expect(server.batches).toEqual([
      'pipeline: GET {name:1}; GET {name:2}; HSET {h} f 1',
    ]);
  });

  test('a queued command sends the bytes it was given, changed after or not', async () => {
    const buf = Buffer.from('ab');
    const view = new Uint8Array([0x63, 0x64]);
    const pipe = DB.pipeline();
    pipe.string.set('b', buf);
    pipe.string.set('v', view);
    buf.write('xy');
    view.set([0x7a, 0x7a]);
    await pipe.exec();
    expect(server.batches).toEqual(['pipeline: SET {b} ab; SET {v} cd']);
  });

  test('a transaction runs atomically, and fails with what the server rejected', async () => {
    script('INCRBY', {error: 'ERR not an integer'});
    const tx = DB.transaction();
    tx.string.set('a', 1);
    tx.string.incr('a', 1);
    const s = new Script('return 1');
    tx.script(s).key('k').queue();
    const err = await tx.exec().catch(e => e);
    expect(err).toBeInstanceOf(BatchError);
    expect(err.replies.map((r: {error?: Error}) => r.error?.message)).toEqual([
      undefined,
      'redis: ERR not an integer',
      undefined,
    ]);
    expect(server.batches).toEqual([
      'transaction: SET {a} 1; INCRBY {a} 1; EVAL return 1 1 {k}',
    ]);

    const discarded = DB.transaction();
    discarded.string.set('x', 1);
    discarded.discard();
    expect(await discarded.exec()).toEqual([]);
  });

  test('watch runs its body again while a watched key changes', async () => {
    server.aborts = 2;
    script('GET', '10', '9', '8');
    let runs = 0;
    const left = await DB.watch(['balance'], async (conn, tx) => {
      runs++;
      const balance = (await conn.string.get('balance').number())!;
      tx.string.set('balance', balance - 1);
      return balance - 1;
    });
    expect(left).toBe(7);
    expect(runs).toBe(3);
    expect(server.connLog).toEqual([
      'watch balance',
      'aborted',
      'watch balance',
      'aborted',
      'watch balance',
      'release',
    ]);
    expect(server.batches).toEqual(['transaction: SET {balance} 7']);
  });

  test('watch gives up on a key that keeps changing, and releases its connection', async () => {
    server.aborts = 1000;
    script('GET', '1');
    await expect(
      DB.watch(['k'], async (_conn, tx) => {
        tx.string.set('k', 1);
      }),
    ).rejects.toThrow('gave up after 64 attempts');
    expect(server.connLog.at(-1)).toBe('release');
  });
});

describe('scans', () => {
  test("keys are scanned under the database's prefix, and returned without it", async () => {
    // A database's prefix is read once, so this one is a database of its own.
    const globbed = new Database('globbed');
    server.prefix = 'a*b/';
    script('SCAN', ['7', ['a*b/user:1', 'a*b/user:2']], ['0', ['a*b/user:3']]);
    const keys: string[] = [];
    for await (const key of globbed.generic.scan({
      pattern: 'user:*',
      count: 10,
    }))
      keys.push(key);
    expect(keys).toEqual(['user:1', 'user:2', 'user:3']);
    expect(server.sent).toEqual([
      'SCAN 0 MATCH a\\*b/user:* COUNT 10',
      'SCAN 7 MATCH a\\*b/user:* COUNT 10',
    ]);
  });

  test("a hash's fields come with their values, a sorted set's members with their scores", async () => {
    script('HSCAN', ['0', ['f', 'v', 'g', 'w']]);
    script('ZSCAN', ['0', ['m', '1.5']]);
    const fields = [];
    for await (const fv of DB.hash.hscan('h')) fields.push(fv);
    expect(fields).toEqual([
      {field: 'f', value: 'v'},
      {field: 'g', value: 'w'},
    ]);
    const members = [];
    for await (const m of DB.sortedSet.zscan('z', {pattern: 'm*'}))
      members.push(m);
    expect(members).toEqual([{member: 'm', score: 1.5}]);
    expect(server.sent).toEqual(['HSCAN {h} 0', 'ZSCAN {z} 0 MATCH m*']);
  });
});

describe('channels', () => {
  test('a subscription delivers its messages, and closes when left', async () => {
    server.messages = [
      {channel: 'orders', payload: 'one'},
      {channel: 'orders', payload: '{"n":2}'},
    ];
    const sub = await DB.pubsub.subscribe('orders', 'refunds');
    expect(server.subscribed).toEqual(['orders', 'refunds']);
    const got: string[] = [];
    for await (const message of sub) {
      got.push(`${message.channel}: ${message.text()}`);
      if (got.length === 2) break;
    }
    expect(got).toEqual(['orders: one', 'orders: {"n":2}']);
    expect(server.subscriptionClosed).toBe(true);

    await DB.pubsub.psubscribe('order*');
    expect(server.subscribed).toEqual(['pattern order*']);
    await expect(DB.pubsub.subscribe()).rejects.toThrow('at least one channel');
  });

  test('publishing names its channel as a key, so it is prefixed like one', async () => {
    script('PUBLISH', 1n);
    expect(await DB.pubsub.publish('orders', 'hi')).toBe(1);
    expect(server.sent).toEqual(['PUBLISH {orders} hi']);
  });
});

describe('blocking commands', () => {
  test('pop with the key they popped from, and null once the timeout passes', async () => {
    script('BLPOP', ['jobs', 'send'], null);
    script('BLMPOP', ['jobs', ['a', 'b']]);
    script('BZPOPMIN', ['top', 'a', '1.5']);
    script('BZMPOP', ['top', [['c', '3']]]);

    const popped = await DB.list.blpop(['none', 'jobs'], 5);
    expect(popped?.key).toBe('jobs');
    expect(popped?.value.text()).toBe('send');
    expect(await DB.list.blpop('jobs', 0.5)).toBeNull();
    const many = await DB.list.blmpop(['jobs'], 'left', 2, 0);
    expect(many?.values.map(v => v.text())).toEqual(['a', 'b']);
    const scored = await DB.sortedSet.bzpopmin('top', 1);
    expect([scored?.key, scored?.member.text(), scored?.score]).toEqual([
      'top',
      'a',
      1.5,
    ]);
    const members = await DB.sortedSet.bzmpop(['top'], 'max', 1, 1);
    expect(members?.members.map(m => [m.member.text(), m.score])).toEqual([
      ['c', 3],
    ]);
    await DB.list.blmove('a', 'b', 'left', 'right', 2);
    await DB.stream.xreadBlock(['s'], ['$'], 100, 10);
    await DB.stream.xreadGroupBlock('g', 'c', ['s'], ['>'], 0);

    expect(server.sent).toEqual([
      'BLPOP {none} {jobs} 5',
      'BLPOP {jobs} 0.5',
      'BLMPOP 0 1 {jobs} LEFT COUNT 2',
      'BZPOPMIN {top} 1',
      'BZMPOP 1 1 {top} MAX COUNT 1',
      'BLMOVE {a} {b} LEFT RIGHT 2',
      'XREAD COUNT 10 BLOCK 100 STREAMS {s} $',
      'XREADGROUP GROUP g c BLOCK 0 STREAMS {s} >',
    ]);
  });

  test('have no queued form, and a read handle has the reads among them', () => {
    const pipe = DB.pipeline() as unknown as {list: Record<string, unknown>};
    expect(pipe.list.blpop).toBeUndefined();
    expect(pipe.list.lpop).toBeDefined();
    const read = DB.read() as unknown as {
      stream: Record<string, unknown>;
      list: Record<string, unknown>;
    };
    expect(read.stream.xreadBlock).toBeDefined();
    expect(read.list.blpop).toBeUndefined();
  });
});

describe('hyperloglogs', () => {
  test('add, count and merge', async () => {
    script('PFADD', 1n);
    script('PFCOUNT', 3n);
    expect(await DB.hyperloglog.pfadd('day', 'a', 'b')).toBe(true);
    expect(await DB.read().hyperloglog.pfcount('day', 'week')).toBe(3);
    await DB.hyperloglog.pfmerge('week', 'mon', 'tue');
    const pipe = DB.pipeline();
    pipe.hyperloglog.pfadd('x', 1).pfcount('x');
    await pipe.exec();
    expect(server.sent).toEqual([
      'PFADD {day} a b',
      'PFCOUNT {day} {week}',
      'PFMERGE {week} {mon} {tue}',
      'PFADD {x} 1',
      'PFCOUNT {x}',
    ]);
  });
});

describe('bitfields', () => {
  test('send their operations in order and reply one value each', async () => {
    script('BITFIELD', [0n, 200n, null]);
    script('BITFIELD_RO', [-56n], [2n ** 60n]);
    expect(
      await DB.bitmap
        .bitfield('b')
        .set('u8', 0, 200)
        .get('u8', '#0')
        .overflow('fail')
        .incrBy('u8', 0, 100)
        .invoke(),
    ).toEqual([0, 200, null]);
    expect(
      await DB.read().bitmap.bitfieldRo('b').get('i8', 0).invoke(),
    ).toEqual([-56]);
    // A value a number can't hold exactly.
    expect(DB.bitmap.bitfieldRo('b').get('i64', 0).invoke()).rejects.toThrow(
      RangeError,
    );

    const tx = DB.transaction();
    tx.bitmap.bitfield('b').incrBy('i5', 3, 1).queue();
    await tx.exec();
    expect(server.sent).toEqual([
      'BITFIELD {b} SET u8 0 200 GET u8 #0 OVERFLOW FAIL INCRBY u8 0 100',
      'BITFIELD_RO {b} GET i8 0',
      'BITFIELD_RO {b} GET i64 0',
      'BITFIELD {b} INCRBY i5 3 1',
    ]);
    expect(server.meta.slice(0, 2)).toEqual([
      {write: true, op: 'bitfield'},
      {write: false, op: 'bitfield_ro'},
    ]);
  });
});

describe('commands the groups lack', () => {
  test('are sent by name, raw, with their keys marked', async () => {
    script('OBJECT', 3n);
    expect(
      await DB.command('OBJECT').arg('FREQ').key('hot').invoke().number(),
    ).toBe(3);
    await DB.read().command('TYPE').key('k').invoke();
    const pipe = DB.pipeline();
    pipe.command('INCRBY').key('n').arg(2).queue();
    await pipe.exec();
    expect(server.sent).toEqual([
      'OBJECT FREQ {hot}',
      'TYPE {k}',
      'INCRBY {n} 2',
    ]);
    expect(server.meta).toEqual([
      {write: true, op: '', raw: true},
      {write: false, op: '', raw: true, readOnly: true},
    ]);
  });

  test('the runtime refuses fail with a TypeError', async () => {
    server.refuse.set(
      'FLUSHALL',
      "FLUSHALL can't be sent as a command: it reaches beyond the database's own keys",
    );
    const err = await DB.command('FLUSHALL')
      .invoke()
      .value()
      .catch((err: unknown) => err);
    expect(err).toBeInstanceOf(TypeError);
    expect((err as Error).message).toContain('reaches beyond');
  });
});
