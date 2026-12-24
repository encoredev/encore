import {afterAll, beforeAll, expect, test} from 'bun:test';

// A live ClickHouse server, as the core's live tests take it:
// `http://user:password@host:port`, a user that may create databases and
// users. Each run makes a database and users of its own, and drops them.
const serverUrl = process.env.ENCORE_CLICKHOUSE_TEST_URL;

const prefix = `ch_ts_${process.pid}_${Date.now() % 1_000_000}`;
const database = prefix;
const users = {read: `${prefix}_r`, write: `${prefix}_w`, admin: `${prefix}_a`};
const password = 'ch-ts-test';

/** Runs SQL as the server URL's user. */
async function admin(sql: string): Promise<string> {
  const url = new URL(serverUrl!);
  const res = await fetch(`${url.protocol}//${url.host}/`, {
    method: 'POST',
    headers: {
      'X-ClickHouse-User': decodeURIComponent(url.username || 'default'),
      'X-ClickHouse-Key': decodeURIComponent(url.password),
    },
    body: sql,
  });
  const text = await res.text();
  if (!res.ok) throw new Error(`${sql}: ${text}`);
  return text;
}

beforeAll(async () => {
  if (!serverUrl) return;
  await admin(`CREATE DATABASE ${database}`);
  for (const user of Object.values(users)) {
    await admin(
      `CREATE USER ${user} IDENTIFIED WITH plaintext_password BY '${password}'`,
    );
  }
  await admin(`GRANT SELECT, SHOW ON ${database}.* TO ${users.read}`);
  await admin(
    `GRANT SELECT, SHOW, INSERT, ALTER UPDATE, ALTER DELETE ON ${database}.* TO ${users.write}`,
  );
  await admin(`GRANT ALL ON ${database}.* TO ${users.admin}`);
  // For long and endless streams.
  await admin(
    `GRANT SELECT ON system.numbers TO ${Object.values(users).join(', ')}`,
  );
});

afterAll(async () => {
  if (!serverUrl) return;
  for (const user of Object.values(users)) {
    await admin(`DROP USER IF EXISTS ${user}`);
  }
  await admin(`DROP DATABASE IF EXISTS ${database}`);
});

/** Runs `script` in a child process whose runtime config names the test
 * database: `events` with a user per access level, and `events-write-only`,
 * the same database with only the write user. */
function run(script: string) {
  const proc = Bun.spawnSync({
    cmd: [process.execPath, '-e', script],
    env: {
      ...process.env,
      NODE_ENV: 'test',
      ENCORE_RUNTIME_CONFIG: runtimeConfig(),
    },
    timeout: 60_000,
  });
  expect(proc.exitCode, proc.stderr.toString()).toBe(0);
}

const imports = `
  import assert from "node:assert/strict";
  import { Database, DatabaseError, TooManyRowsError, typed } from ${JSON.stringify(`${import.meta.dir}/mod.ts`)};
  import { Decimal } from ${JSON.stringify(`${import.meta.dir}/../../types/mod.ts`)};
  const db = new Database("events");
  const rejects = async (p, check) => {
    try { await p; } catch (err) { check(err); return; }
    assert.fail("expected the call to fail");
  };
`;

test.skipIf(!serverUrl)(
  'ClickHouse values round-trip through inserts, parameters and rows',
  () => {
    run(`${imports}
      await db.admin().exec\`CREATE TABLE t (
        id UInt64, name String DEFAULT 'none', at DateTime64(3, 'UTC'), day Date,
        tags Array(String), attrs Map(String, UInt32), price Decimal(10, 2),
        big UInt64, uid UUID, ip IPv4, fs FixedString(2), opt Nullable(String),
        j JSON
      ) ENGINE = MergeTree ORDER BY id\`;

      const at = new Date("2024-05-01T12:34:56.789Z");
      const uid = "6ba7b810-9dad-11d1-80b4-00c04fd430c8";
      assert.deepEqual(await db.insert("t", []), { rowsWritten: 0, bytesWritten: 0, rowsRead: 0, queryId: "" });
      const res = await db.insert("t", [
        { id: 1, name: "a\\tb'c", at, day: "2024-05-01", tags: ["x", "y"], attrs: { k: 1 },
          price: new Decimal("12.30"), big: 18446744073709551615n, uid, ip: "10.0.0.1", fs: "ok",
          j: { a: { b: "c" } } },
        new Map([["id", 2], ["at", at], ["day", typed(new Date("2024-05-02T23:59:59Z"), "Date")],
          ["attrs", new Map([["m", 2]])], ["price", "1.5"], ["big", 5], ["uid", uid], ["ip", "10.0.0.2"],
          ["fs", "no"], ["opt", "set"], ["j", {}]]),
      ], { queryId: "${prefix}_insert" });
      assert.equal(res.rowsWritten, 2);
      assert.equal(res.queryId, "${prefix}_insert");
      // Bytes that aren't UTF-8 go in as a parameter.
      await db.exec\`INSERT INTO t (id, at, day, big, uid, ip, fs, j)
        VALUES (\${3}, \${at}, \${"2024-05-03"}, \${0}, \${typed(uid, "UUID")}, \${"10.0.0.3"}, \${Buffer.from([0xff, 0x00])}, \${"{}"})\`;

      const rows = await db.queryAll\`SELECT * FROM t WHERE has(\${[1, 2, 3]}, id) ORDER BY id\`;
      assert.equal(rows.length, 3);
      const [a, b, c] = rows;
      assert.equal(a.id, 1);
      assert.equal(a.name, "a\\tb'c");
      assert.ok(a.at instanceof Date);
      assert.equal(a.at.getTime(), at.getTime());
      assert.equal(a.day, "2024-05-01");
      assert.deepEqual(a.tags, ["x", "y"]);
      assert.deepEqual(a.attrs, { k: 1 });
      assert.equal(a.price, "12.30");
      assert.equal(a.big, 18446744073709551615n);
      assert.equal(a.uid, uid);
      assert.equal(a.ip, "10.0.0.1");
      assert.equal(a.fs, "ok");
      assert.equal(a.opt, null);
      assert.deepEqual(a.j, { a: { b: "c" } });
      assert.equal(b.name, "none", "a missing column takes its default");
      assert.equal(b.day, "2024-05-02");
      assert.deepEqual(b.attrs, { m: 2 });
      assert.equal(b.price, "1.50");
      assert.equal(b.big, 5);
      assert.equal(b.opt, "set");
      assert.ok(Buffer.isBuffer(c.fs), "a FixedString that isn't UTF-8 is a Buffer");
      assert.deepEqual([...c.fs], [0xff, 0x00]);

      // Streaming, and the batches a cursor reads.
      let n = 0;
      for await (const row of db.rawQuery("SELECT number FROM system.numbers LIMIT 5000")) {
        assert.equal(row.number, n++);
      }
      assert.equal(n, 5000);
      // Leaving an endless query early stops it.
      n = 0;
      for await (const _ of db.read().rawQuery("SELECT number FROM system.numbers")) {
        if (++n === 10) break;
      }

      // Decoded types.
      const v = await db.queryRow\`SELECT
        toInt128('-170141183460469231731687303715884105728') AS i128,
        toUInt256('115792089237316195423570985008687907853269984665640564039457584007913129639935') AS u256,
        toInt64(-9007199254740993) AS i64,
        toInt64(-9007199254740991) AS safe,
        map(1, 'a') AS m, tuple(1, 'a') AS tup, toFloat32(0.5) AS f32,
        toDateTime('2024-05-01 00:00:00', 'Asia/Tokyo') AS tokyo,
        CAST('b', 'Enum8(\\\\'a\\\\' = 1, \\\\'b\\\\' = 2)') AS e,
        toIPv6('::1') AS ip6, toDecimal64(-1.5, 3) AS d\`;
      assert.equal(v.i128, -(2n ** 127n));
      assert.equal(v.u256, 2n ** 256n - 1n);
      assert.equal(v.i64, -9007199254740993n);
      assert.equal(v.safe, -9007199254740991);
      assert.ok(v.m instanceof Map);
      assert.equal(v.m.get(1), "a");
      assert.deepEqual(v.tup, [1, "a"]);
      assert.equal(v.f32, 0.5);
      assert.equal(v.tokyo.toISOString(), "2024-04-30T15:00:00.000Z");
      assert.equal(v.e, "b");
      assert.equal(v.ip6, "::1");
      assert.equal(v.d, "-1.500");

      // Inferred parameter types, and values that survive the trip.
      const s = "tab\\there\\nnewline 'quote' back\\\\slash";
      const types = await db.queryRow\`SELECT
        toTypeName(\${1}) AS int, toTypeName(\${1.5}) AS float, toTypeName(\${"s"}) AS str,
        toTypeName(\${true}) AS bool, toTypeName(\${at}) AS time, toTypeName(\${[1, null]}) AS arr,
        toTypeName(\${{ k: 1 }}) AS map, toTypeName(\${null}) AS nul, toTypeName(\${2n ** 63n}) AS u64,
        toTypeName(\${new Decimal("1.25")}) AS dec, toTypeName(\${typed(uid, "UUID")}) AS uuid,
        \${s} AS s, \${at} AS at, \${-(2n ** 100n)} AS neg, \${2n ** 63n} AS big,
        \${new Decimal("1.25")} AS decv, \${[["a"], []]} AS nested,
        \${typed(new Date("2024-05-01T23:00:00Z"), "Date")} AS date,
        toUnixTimestamp(\${typed(at, "DateTime")}) AS secs,
        \${new Map([[1, "x"]])} AS imap\`;
      assert.deepEqual({ ...types, at: undefined, imap: undefined }, {
        int: "Int64", float: "Float64", str: "String", bool: "Bool",
        time: "DateTime64(6, 'UTC')", arr: "Array(Nullable(Int64))", map: "Map(String, Int64)",
        nul: "Nullable(String)", u64: "UInt64", dec: "Decimal(76, 2)", uuid: "UUID",
        s, at: undefined, neg: -(2n ** 100n), big: 2n ** 63n, decv: "1.25",
        nested: [["a"], []], date: "2024-05-01", secs: 1714566896, imap: undefined,
      });
      assert.equal(types.at.getTime(), at.getTime());
      assert.deepEqual([...types.imap], [[1, "x"]]);

      // Decimals inside other values, with the scale that holds them all.
      const [ten, price] = [new Decimal("10"), new Decimal("19.99")];
      const decs = await db.queryRow\`SELECT
        toTypeName(\${[ten, null, price]}) AS arr, toTypeName(\${[[ten], [price]]}) AS nested,
        toTypeName(\${{ a: ten, b: price }}) AS map,
        \${[[ten], [price]]} AS nestedv, \${new Map([["a", price]])} AS mapv,
        has(\${[ten, price]}, toDecimal64('19.99', 2)) AS has,
        \${typed(price, "Decimal(10, 3)")} AS scalar,
        \${typed([price], "Array(Decimal(10, 3))")} AS list\`;
      assert.deepEqual(decs, {
        arr: "Array(Nullable(Decimal(76, 2)))", nested: "Array(Array(Decimal(76, 2)))",
        map: "Map(String, Decimal(76, 2))", nestedv: [["10.00"], ["19.99"]],
        mapv: { a: "19.99" }, has: 1, scalar: "19.990", list: ["19.990"],
      });
      await db.admin().exec\`CREATE TABLE prices (id UInt8, tiers Array(Array(Decimal(10, 2))),
        by_region Map(String, Decimal(10, 2))) ENGINE = MergeTree ORDER BY id\`;
      await db.insert("prices", [
        { id: 1, tiers: [[ten], [price]], by_region: { eu: price } },
        { id: 2, by_region: new Map([["us", ten]]) },
      ]);
      assert.deepEqual(await db.queryAll\`SELECT * FROM prices ORDER BY id\`, [
        { id: 1, tiers: [["10.00"], ["19.99"]], by_region: { eu: "19.99" } },
        { id: 2, tiers: [], by_region: { us: "10.00" } },
      ]);

      // Empty bytes are an empty String, whatever holds them.
      assert.deepEqual(
        await db.queryRow\`SELECT
          toUInt8(length(\${Buffer.alloc(0)})) AS buffer, toUInt8(length(\${new Uint8Array(0)})) AS array,
          toUInt8(length(\${new ArrayBuffer(0)})) AS raw, toTypeName(\${new Uint8Array(0)}) AS type,
          toUInt8(length(\${Buffer.from("ab")})) AS full\`,
        { buffer: 0, array: 0, raw: 0, type: "String", full: 2 },
      );

      // Named parameters, options, and the one-row forms.
      assert.deepEqual(await db.rawQueryRow("SELECT {x:UInt8} + 1 AS y", { x: 4 }), { y: 5 });
      assert.equal(await db.queryRow\`SELECT 1 WHERE 0\`, null);
      await rejects(db.rawQueryRow("SELECT number FROM system.numbers LIMIT 3"), err => {
        assert.ok(err instanceof TooManyRowsError);
        assert.ok(err instanceof DatabaseError);
        assert.equal(err.kind, "too_many_rows");
      });
      const ran = await db.rawExec("SELECT 1", {}, { queryId: "${prefix}_q", settings: { use_query_cache: false } });
      assert.equal(ran.queryId, "${prefix}_q");
      await rejects(db.rawQueryAll("SELECT number FROM system.numbers LIMIT 10", {},
        { settings: { max_result_rows: 1, result_overflow_mode: "throw" } }), err => {
        assert.ok(err instanceof DatabaseError, String(err));
        assert.equal(err.codeName, "TOO_MANY_ROWS_OR_BYTES");
      });
      await db.rawExec("ALTER TABLE t DELETE WHERE id = {id:UInt64}", { id: 3 }, { settings: { mutations_sync: 1 } });
      assert.equal((await db.queryRow\`SELECT count() AS n FROM t\`).n, 2);

      // Errors.
      await rejects(db.queryAll\`SELECT * FROM nope\`, err => {
        assert.ok(err instanceof DatabaseError);
        assert.equal(err.name, "DatabaseError");
        assert.equal(err.kind, "server");
        assert.equal(err.code, 60);
        assert.equal(err.codeName, "UNKNOWN_TABLE");
      });
      await rejects(db.queryAll\`SELECT \${Symbol("x")}\`, err => {
        assert.ok(err instanceof DatabaseError, String(err));
        assert.equal(err.kind, "invalid_argument");
        assert.match(err.message, /p0/);
      });
      await rejects(db.queryAll\`SELECT \${typed(1, "Nope")}\`, err => {
        assert.equal(err.kind, "invalid_argument");
      });
      await rejects(db.insert("t", [{ id: () => 1 }]), err => {
        assert.equal(err.kind, "invalid_argument");
        assert.match(err.message, /row 0/);
      });
    `);
  },
  65_000,
);

test.skipIf(!serverUrl)(
  'ClickHouse access levels are their own users, and a missing one falls back up',
  () => {
    run(`${imports}
      await db.admin().rawExec("CREATE TABLE a (id UInt64) ENGINE = MergeTree ORDER BY id");
      await db.write().insert("a", [{ id: 1 }]);
      assert.equal((await db.read().queryRow\`SELECT count() AS n FROM a\`).n, 1);
      await rejects(db.read().insert("a", [{ id: 2 }]), err => {
        assert.equal(err.codeName, "ACCESS_DENIED");
      });
      await rejects(db.write().rawExec("CREATE TABLE b (id UInt64) ENGINE = Memory"), err => {
        assert.equal(err.codeName, "ACCESS_DENIED");
      });
      const conn = new URL(db.read().connectionString);
      assert.equal(conn.username, "${users.read}");
      assert.equal(conn.pathname, "/${database}");
      assert.equal(new URL(db.connectionString).username, "${users.write}");

      // Only the write user: reads use it with readonly = 2, and there is no admin.
      const writeOnly = new Database("events-write-only");
      assert.equal(new URL(writeOnly.read().connectionString).username, "${users.write}");
      assert.equal((await writeOnly.read().queryRow\`SELECT count() AS n FROM a\`).n, 1);
      await rejects(writeOnly.read().rawExec("INSERT INTO a VALUES (3)"), err => {
        assert.equal(err.codeName, "READONLY");
      });
      await rejects(writeOnly.admin().rawExec("DROP TABLE a"), err => {
        assert.equal(err.kind, "unavailable");
        assert.match(err.message, /no user for admin access/);
      });
      assert.throws(() => writeOnly.admin().connectionString, err => err instanceof DatabaseError);
    `);
  },
  65_000,
);

/** A runtime config, encoded as `ENCORE_RUNTIME_CONFIG` takes it. */
function runtimeConfig(): string {
  function varint(n: number): Buffer {
    const bytes: number[] = [];
    while (n > 127) {
      bytes.push((n & 127) | 128);
      n >>>= 7;
    }
    return Buffer.from([...bytes, n]);
  }
  function message(field: number, data: Buffer): Buffer {
    return Buffer.concat([varint(field * 8 + 2), varint(data.length), data]);
  }
  const str = (field: number, value: string) =>
    message(field, Buffer.from(value));
  const num = (field: number, value: number) =>
    Buffer.concat([varint(field * 8), varint(value)]);
  const url = new URL(serverUrl!);
  // ClickHouseServer{rid, url, kind: PRIMARY}
  const server = Buffer.concat([
    str(1, 'ch:server'),
    str(2, `${url.protocol}//${url.host}`),
    num(3, 1),
  ]);
  // ClickHouseDatabase{rid, encore_name, cloud_name, read/write/admin user rids}
  const events = Buffer.concat([
    str(1, 'ch:events'),
    str(2, 'events'),
    str(3, database),
    str(4, 'ch:read'),
    str(5, 'ch:write'),
    str(6, 'ch:admin'),
  ]);
  const writeOnly = Buffer.concat([
    str(1, 'ch:events-write-only'),
    str(2, 'events-write-only'),
    str(3, database),
    str(5, 'ch:write'),
  ]);
  const cluster = Buffer.concat([
    str(1, 'ch:cluster'),
    message(2, server),
    message(3, events),
    message(3, writeOnly),
  ]);
  // ClickHouseUser{rid, username, password: SecretData{embedded}}
  const user = (rid: string, name: string) =>
    message(
      4,
      Buffer.concat([str(1, rid), str(2, name), message(3, str(1, password))]),
    );
  const credentials = Buffer.concat([
    user('ch:read', users.read),
    user('ch:write', users.write),
    user('ch:admin', users.admin),
  ]);
  // Infrastructure{resources: {clickhouse_clusters = 13}, credentials}
  const infra = Buffer.concat([
    message(1, message(13, cluster)),
    message(2, credentials),
  ]);
  return Buffer.concat([
    message(1, str(1, 'ts-clickhouse-test')),
    message(2, infra),
  ]).toString('base64');
}
