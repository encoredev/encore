import {expect, test} from 'bun:test';

// A child process isolates native runtime initialization and other tests' mocks.
test.skipIf(!process.env.ENCORE_TS_POSTGRES_TEST_HOST)(
  'native Postgres counts, cursor leases, connection transactions, and async disposal',
  () => {
    const proc = Bun.spawnSync({
      cmd: [
        process.execPath,
        '-e',
        `
        import assert from "node:assert/strict";
        import { Database } from ${JSON.stringify(`${import.meta.dir}/mod.ts`)};
        const db = new Database("postgres-tests");
        await using conn = await db.write().acquire();
        await conn.rawExec("CREATE TEMP TABLE encore_ts_sql_test (id int)");
        const inserted = await conn.rawExec("INSERT INTO encore_ts_sql_test VALUES (1), (2) RETURNING id");
        assert.equal(inserted.rowsAffected, 2n);
        assert.equal(await conn.rawQueryRow("SELECT id FROM encore_ts_sql_test WHERE false"), null);
        await assert.rejects(conn.rawQueryRow("SELECT id FROM encore_ts_sql_test"), /more than one row/);
        assert.equal((await conn.rawQueryAll("SELECT id FROM encore_ts_sql_test")).length, 2);

        const stream = conn.rawQuery("SELECT id FROM encore_ts_sql_test");
        await stream.next();
        await assert.rejects(conn.begin(), /active operation/);
        await assert.rejects(conn.close(), /active operation/);
        await stream.return();
        {
          await using tx = await conn.begin();
          await assert.rejects(conn.rawQueryRow("SELECT 1"), /active operation/);
          await assert.rejects(conn.close(), /active operation/);
          const rows = tx.rawQuery("SELECT id FROM encore_ts_sql_test");
          await rows.next();
          await assert.rejects(tx.commit(), /active operation/);
          await rows.return();
          await tx.rawExec("INSERT INTO encore_ts_sql_test VALUES (3)");
          // A previously rejected busy commit must not prevent disposal rollback.
        }
        assert.equal((await conn.rawQueryAll("SELECT id FROM encore_ts_sql_test")).length, 2);
        {
          await using tx = await conn.begin();
          await tx.rawExec("INSERT INTO encore_ts_sql_test VALUES (3)");
          await tx.commit();
          await assert.rejects(tx.rawExec("SELECT 1"), /closed/);
        }
        assert.equal((await conn.rawQueryAll("SELECT id FROM encore_ts_sql_test")).length, 3);
        {
          await using tx = await conn.begin();
          await assert.rejects(tx.rawExec("SELECT 1 / 0"));
        }
        assert.deepEqual(await conn.rawQueryRow("SELECT 1 AS id"), { id: 1 });
        await conn.close();
        await assert.rejects(conn.rawQueryRow("SELECT 1"), /closed/);
      `,
      ],
      env: {
        ...process.env,
        NODE_ENV: 'test',
        ENCORE_RUNTIME_CONFIG: runtimeConfig(
          process.env.ENCORE_TS_POSTGRES_TEST_HOST!,
        ),
      },
      timeout: 30_000,
    });
    expect(proc.exitCode, proc.stderr.toString()).toBe(0);
  },
  35_000,
);

// Rows come back in batches: a result of many batches arrives whole and in
// order, an error comes after the rows before it, and leaving early frees the
// connection.
test.skipIf(!process.env.ENCORE_TS_POSTGRES_TEST_HOST)(
  'native Postgres rows in batches: large results, errors after rows, early exit',
  () => {
    const proc = Bun.spawnSync({
      cmd: [
        process.execPath,
        '-e',
        `
        import assert from "node:assert/strict";
        import { Database, DatabaseError } from ${JSON.stringify(`${import.meta.dir}/mod.ts`)};
        const db = new Database("postgres-tests");
        await using conn = await db.write().acquire();

        // Far more rows than one batch holds.
        const big = await conn.rawQueryAll("SELECT x AS id, 'row ' || x AS name FROM generate_series(1, 5000) AS x");
        assert.equal(big.length, 5000);
        assert.ok(big.every((r, i) => r.id === i + 1 && r.name === "row " + (i + 1)));

        // Every column type keeps its representation.
        const [typed] = await conn.rawQueryAll(\`SELECT 1::int8 AS i8, 9007199254740993::int8 AS big, 'x'::bytea AS b,
          ARRAY[1, 2] AS arr, '2026-01-02 03:04:05+00'::timestamptz AS ts, NULL::text AS nothing, 1.5::float8 AS f,
          true AS flag, '{"a": 1}'::jsonb AS j, interval '1 day' AS iv\`);
        assert.equal(typed.i8, 1);
        assert.equal(typed.big, 9007199254740993n);
        assert.ok(typed.b instanceof ArrayBuffer);
        assert.deepEqual(typed.arr, [1, 2]);
        assert.ok(typed.ts instanceof Date);
        assert.equal(typed.nothing, null);
        assert.deepEqual(typed.j, { a: 1 });

        // An error in the middle of a result comes after the rows before it.
        const got = [];
        await assert.rejects(async () => {
          for await (const row of conn.rawQuery("SELECT x, 1 / (3000 - x) AS y FROM generate_series(1, 5000) AS x")) got.push(row);
        }, (err) => err instanceof DatabaseError && /division by zero/.test(err.message));
        assert.equal(got.length, 2999);
        assert.ok(got.every((r, i) => r.x === i + 1));
        // The connection is free again.
        assert.deepEqual(await conn.rawQueryRow("SELECT 1 AS id"), { id: 1 });

        // Leaving early frees the connection too, with rows still unread.
        let n = 0;
        for await (const row of conn.rawQuery("SELECT x FROM generate_series(1, 5000) AS x")) {
          if (++n === 10) break;
        }
        assert.equal(n, 10);
        assert.deepEqual(await conn.rawQueryRow("SELECT 2 AS id"), { id: 2 });

        // Nothing returned, and one row.
        assert.deepEqual(await conn.rawQueryAll("SELECT 1 AS id WHERE false"), []);
        assert.deepEqual(await conn.rawQueryAll("SELECT 7 AS id"), [{ id: 7 }]);
      `,
      ],
      env: {
        ...process.env,
        NODE_ENV: 'test',
        ENCORE_RUNTIME_CONFIG: runtimeConfig(
          process.env.ENCORE_TS_POSTGRES_TEST_HOST!,
        ),
      },
      timeout: 30_000,
    });
    expect(proc.exitCode, proc.stderr.toString()).toBe(0);
  },
  35_000,
);

// The pool has two connections: holding one, every handle runs on the other.
test.skipIf(!process.env.ENCORE_TS_POSTGRES_TEST_HOST)(
  'native Postgres read handles refuse writes, and write handles still write on their connection',
  () => {
    const proc = Bun.spawnSync({
      cmd: [
        process.execPath,
        '-e',
        `
        import assert from "node:assert/strict";
        import { Database } from ${JSON.stringify(`${import.meta.dir}/mod.ts`)};
        const db = new Database("postgres-tests");
        const table = "encore_ts_access_" + process.pid;
        await db.rawExec("CREATE TABLE " + table + " (pid int)");
        const write = "INSERT INTO " + table + " VALUES (pg_backend_pid())";
        const refused = /cannot execute INSERT in a read-only transaction/;
        try {
          await using held = await db.write().acquire();
          for (const reader of [db.read(), db.read({ primary: true })]) {
            const { pid } = await reader.rawQueryRow("SELECT pg_backend_pid() AS pid");
            await assert.rejects(reader.rawExec(write), refused);
            {
              await using tx = await reader.begin();
              await assert.rejects(tx.rawExec(write), refused);
            }
            {
              await using conn = await reader.acquire();
              await assert.rejects(conn.rawExec(write), refused);
              await using tx = await conn.begin();
              await assert.rejects(tx.rawExec(write), refused);
            }
            for (const writer of [db.write(), db.admin(), db]) {
              assert.equal((await writer.rawExec(write)).rowsAffected, 1n);
              {
                await using tx = await writer.begin();
                await tx.rawExec(write);
                await tx.commit();
              }
            }
            // Every write ran on the connection the read handle used.
            const pids = await db.rawQueryAll("SELECT DISTINCT pid FROM " + table);
            assert.deepEqual(pids, [{ pid }]);
          }
        } finally {
          await db.rawExec("DROP TABLE " + table);
        }
      `,
      ],
      env: {
        ...process.env,
        NODE_ENV: 'test',
        ENCORE_RUNTIME_CONFIG: runtimeConfig(
          process.env.ENCORE_TS_POSTGRES_TEST_HOST!,
        ),
      },
      timeout: 30_000,
    });
    expect(proc.exitCode, proc.stderr.toString()).toBe(0);
  },
  35_000,
);

test.skipIf(!process.env.ENCORE_TS_POSTGRES_TEST_HOST)(
  'native Postgres int8 is a number within ±(2^53−1) and an exact bigint beyond',
  () => {
    const proc = Bun.spawnSync({
      cmd: [
        process.execPath,
        '-e',
        `
        import assert from "node:assert/strict";
        import { Database } from ${JSON.stringify(`${import.meta.dir}/mod.ts`)};
        const db = new Database("postgres-tests");
        // int8 inside the safe range is a number, outside it a bigint: never rounded.
        const safe = await db.rawQueryRow(
          "SELECT $1::int8 AS max, $2::int8 AS min, ARRAY[$1::int8, $2::int8] AS arr, $3::int8 AS from_bigint",
          Number.MAX_SAFE_INTEGER, -Number.MAX_SAFE_INTEGER, 42n,
        );
        assert.deepEqual(safe.max, Number.MAX_SAFE_INTEGER);
        assert.deepEqual(safe.min, -Number.MAX_SAFE_INTEGER);
        assert.deepEqual(safe.from_bigint, 42);
        assert.deepEqual(safe.arr, [Number.MAX_SAFE_INTEGER, -Number.MAX_SAFE_INTEGER]);
        assert.deepEqual(await db.rawQueryRow("SELECT $1::int8 AS v", 9007199254740993n), { v: 9007199254740993n });
        // An empty Buffer binds as an empty bytea.
        const bytes = await db.rawQueryRow(
          "SELECT octet_length($1::bytea) AS empty, $2::bytea AS b",
          Buffer.alloc(0), Buffer.from("ab"),
        );
        assert.equal(bytes.empty, 0);
        assert.equal(Buffer.from(bytes.b).toString(), "ab");
        const big = { big: 9007199254740992n };
        assert.deepEqual(await db.rawQueryRow("SELECT 9007199254740992::int8 AS big"), big);
        assert.deepEqual(await db.rawQueryAll("SELECT 9007199254740992::int8 AS big"), [big]);
        const rows = [];
        for await (const row of db.rawQuery("SELECT 9007199254740992::int8 AS big")) rows.push(row);
        assert.deepEqual(rows, [big]);
        assert.deepEqual(
          await db.rawQueryRow("SELECT (-9223372036854775808)::int8 AS min, ARRAY[1, 9223372036854775807]::int8[] AS arr"),
          { min: -9223372036854775808n, arr: [1, 9223372036854775807n] },
        );
        // A JSON number is not an int8, and converts the same way.
        assert.deepEqual(
          await db.rawQueryRow("SELECT 9223372036854775807::int8::text AS t, '9007199254740993'::jsonb AS j"),
          { t: "9223372036854775807", j: 9007199254740993n },
        );
      `,
      ],
      env: {
        ...process.env,
        NODE_ENV: 'test',
        ENCORE_RUNTIME_CONFIG: runtimeConfig(
          process.env.ENCORE_TS_POSTGRES_TEST_HOST!,
        ),
      },
      timeout: 30_000,
    });
    expect(proc.exitCode, proc.stderr.toString()).toBe(0);
  },
  35_000,
);

// citext and the domain are made in a transaction that is rolled back.
test.skipIf(!process.env.ENCORE_TS_POSTGRES_TEST_HOST)(
  'native Postgres intervals, and types the SDK does not decode',
  () => {
    const proc = Bun.spawnSync({
      cmd: [
        process.execPath,
        '-e',
        `
        import assert from "node:assert/strict";
        import { Database, Interval } from ${JSON.stringify(`${import.meta.dir}/mod.ts`)};
        const db = new Database("postgres-tests");
        const HOUR = 3_600_000_000;

        // interval comes back as ISO 8601, as Postgres writes it, and takes an
        // Interval, a Temporal.Duration where there is one, or a string.
        const iv = await db.rawQueryRow(
          "SELECT '1 year 2 mons 3 days 04:05:06.5'::interval AS lit, $1::interval AS exact, " +
          "$1::interval::text AS exact_text, $2::interval AS iso, $3::interval[] AS arr, " +
          "$4::interval[] AS strs, NULL::interval AS nothing, '1 mon -2 days'::interval AS mixed, " +
          "'2562047788:00:54.775807'::interval AS huge",
          new Interval(-1, 40, -HOUR), "P1DT2H", [new Interval(0, 1, 0), null], ["2 hours"],
        );
        assert.equal(iv.lit, "P1Y2M3DT4H5M6.5S");
        assert.deepEqual(
          [Interval.parse(iv.lit).months, Interval.parse(iv.lit).days, Interval.parse(iv.lit).microseconds],
          [14, 3, 4 * HOUR + 5 * 60_000_000 + 6_500_000],
        );
        assert.equal(iv.exact, "P-1M40DT-1H");
        assert.equal(iv.exact_text, "-1 mons +40 days -01:00:00");
        assert.equal(iv.iso, "P1DT2H");
        assert.deepEqual(iv.arr, ["P1D", null]);
        assert.deepEqual(iv.strs, ["PT2H"]);
        assert.equal(iv.nothing, null);
        assert.equal(iv.mixed, "P1M-2D");
        // Beyond what a JS number holds exactly, still exact.
        assert.equal(iv.huge, "PT2562047788H54.775807S");
        if (typeof Temporal !== "undefined") {
          const d = await db.rawQueryRow("SELECT $1::interval AS v", Temporal.Duration.from({months: 1, hours: 2}));
          assert.equal(d.v, "P1MT2H");
          assert.equal(Temporal.Duration.from(d.v).toString(), "P1MT2H");
        }
        await assert.rejects(db.rawQueryRow("SELECT $1::interval AS v", 5), /number not supported/);
        // JSON data is JSON, whatever its keys are named.
        const marked = JSON.parse('{"__encore_interval": true, "months": 1}');
        assert.deepEqual((await db.rawQueryRow("SELECT $1::jsonb AS j", marked)).j, marked);

        // Types the SDK doesn't decode are strings, as columns and parameters.
        {
          await using tx = await db.begin();
          await tx.rawExec("CREATE EXTENSION IF NOT EXISTS citext");
          await tx.rawExec("CREATE DOMAIN encore_ts_money AS money");
          await tx.rawExec("SET LOCAL lc_monetary = 'C'");
          await tx.rawExec("CREATE TEMP TABLE encore_ts_types (m money, t timetz, r int4range, b bit(3), x xml, c citext, p char(4), d encore_ts_money, rs int4range[], cs citext[]) ON COMMIT DROP");
          await tx.rawExec(
            "INSERT INTO encore_ts_types VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
            "1.50", "04:05:06+02", "[1,5)", "101", "<a>b</a>", "MiXeD", "ab", "2.25", ["[1,2)", null, "empty"], ["A", "b"],
          );
          const row = await tx.rawQueryRow("SELECT *, c = 'mixed' AS c_eq, 'a fat cat'::tsvector AS v FROM encore_ts_types");
          assert.deepEqual(row, {
            m: "$1.50", t: "04:05:06+02", r: "[1,5)", b: "101", x: "<a>b</a>", c: "MiXeD", p: "ab  ",
            d: "$2.25", rs: ["[1,2)", null, "empty"], cs: ["A", "b"], c_eq: true, v: "'a' 'cat' 'fat'",
          });
          await assert.rejects(tx.rawExec("INSERT INTO encore_ts_types (m) VALUES ($1)", 5), /as a string/);
        }
      `,
      ],
      env: {
        ...process.env,
        NODE_ENV: 'test',
        ENCORE_RUNTIME_CONFIG: runtimeConfig(
          process.env.ENCORE_TS_POSTGRES_TEST_HOST!,
        ),
      },
      timeout: 30_000,
    });
    expect(proc.exitCode, proc.stderr.toString()).toBe(0);
  },
  35_000,
);

test.skipIf(!process.env.ENCORE_TS_POSTGRES_TEST_HOST)(
  "native Postgres errors are DatabaseErrors with the server's fields",
  () => {
    const proc = Bun.spawnSync({
      cmd: [
        process.execPath,
        '-e',
        `
        import assert from "node:assert/strict";
        import { Database, DatabaseError, ErrorCode, TooManyRowsError } from ${JSON.stringify(`${import.meta.dir}/mod.ts`)};
        const db = new Database("postgres-tests");
        const table = "encore_ts_errors_" + process.pid;
        await db.rawExec("CREATE TABLE " + table + " (id int PRIMARY KEY, email text NOT NULL)");
        try {
          await db.rawExec("INSERT INTO " + table + " VALUES (1, 'a@example.com')");

          // A unique violation, with the server's fields.
          const dup = await db.write().rawExec("INSERT INTO " + table + " VALUES (1, 'b@example.com')").catch(e => e);
          assert.ok(dup instanceof DatabaseError, String(dup));
          assert.equal(dup.name, "DatabaseError");
          assert.equal(dup.code, ErrorCode.UniqueViolation);
          assert.equal(dup.sqlState, "23505");
          assert.equal(dup.severity, "ERROR");
          assert.equal(dup.schemaName, "public");
          assert.equal(dup.tableName, table);
          assert.equal(dup.constraintName, table + "_pkey");
          assert.equal(dup.detail, "Key (id)=(1) already exists.");
          assert.equal(dup.columnName, undefined);
          assert.match(dup.message, /^ERROR: duplicate key value violates unique constraint .* \\(Code unique_violation: SQLSTATE 23505\\)$/);

          // So is one in a transaction, as is the next statement in it.
          {
            await using tx = await db.begin();
            const err = await tx.rawExec("INSERT INTO " + table + " (id) VALUES (2)").catch(e => e);
            assert.ok(err instanceof DatabaseError, String(err));
            assert.equal(err.code, "not_null_violation");
            assert.equal(err.columnName, "email");
            await assert.rejects(tx.rawQueryRow("SELECT 1"), e => e instanceof DatabaseError && e.code === "transaction_failed");
          }

          // A write through a read handle.
          const ro = await db.read().rawExec("INSERT INTO " + table + " VALUES (3, 'c@example.com')").catch(e => e);
          assert.ok(ro instanceof DatabaseError, String(ro));
          assert.equal(ro.code, ErrorCode.ReadOnlyTransaction);
          assert.equal(ro.sqlState, "25006");

          // An error while reading rows.
          await assert.rejects(
            db.rawQueryAll("SELECT 1 / (id - 1) FROM " + table),
            e => e instanceof DatabaseError && e.sqlState === "22012" && e.code === "other",
          );

          // The caller's mistakes are not.
          const wrongType = await db.rawQueryRow("SELECT $1::interval AS v", 5).catch(e => e);
          assert.ok(!(wrongType instanceof DatabaseError), String(wrongType));

          await db.rawExec("INSERT INTO " + table + " VALUES (4, 'd@example.com')");
          await assert.rejects(db.rawQueryRow("SELECT id FROM " + table), TooManyRowsError);
        } finally {
          await db.rawExec("DROP TABLE " + table);
        }
      `,
      ],
      env: {
        ...process.env,
        NODE_ENV: 'test',
        ENCORE_RUNTIME_CONFIG: runtimeConfig(
          process.env.ENCORE_TS_POSTGRES_TEST_HOST!,
        ),
      },
      timeout: 30_000,
    });
    expect(proc.exitCode, proc.stderr.toString()).toBe(0);
  },
  35_000,
);

test.skipIf(!process.env.ENCORE_TS_POSTGRES_TEST_HOST)(
  'native Postgres transaction options',
  () => {
    const proc = Bun.spawnSync({
      cmd: [
        process.execPath,
        '-e',
        `
        import assert from "node:assert/strict";
        import { Database, DatabaseError, ErrorCode } from ${JSON.stringify(`${import.meta.dir}/mod.ts`)};
        const db = new Database("postgres-tests");
        const table = "encore_ts_tx_options_" + process.pid;
        await db.rawExec("CREATE TABLE " + table + " (id int PRIMARY KEY)");
        try {
          {
            await using tx = await db.begin({ isolation: "serializable", readOnly: true, deferrable: true });
            const row = await tx.rawQueryRow(
              "SELECT current_setting('transaction_isolation') AS iso, " +
              "current_setting('transaction_read_only') AS ro, current_setting('transaction_deferrable') AS d",
            );
            assert.deepEqual(row, { iso: "serializable", ro: "on", d: "on" });
            const err = await tx.rawExec("INSERT INTO " + table + " VALUES (9)").catch(e => e);
            assert.ok(err instanceof DatabaseError, String(err));
            assert.equal(err.code, ErrorCode.ReadOnlyTransaction);
          }
          {
            await using tx = await db.write().begin({ isolation: "repeatable_read", readOnly: false });
            const row = await tx.rawQueryRow("SELECT current_setting('transaction_isolation') AS iso");
            assert.equal(row.iso, "repeatable read");
            await tx.rawExec("INSERT INTO " + table + " VALUES (9)");
          }
          {
            await using conn = await db.acquire();
            await using tx = await conn.begin({ isolation: "read_committed", readOnly: true });
            assert.equal((await tx.rawQueryRow("SELECT current_setting('transaction_read_only') AS ro")).ro, "on");
          }
          // A read handle's transactions are read-only, and say so.
          for (const reader of [db.read(), db.read({ primary: true })]) {
            await assert.rejects(reader.begin({ readOnly: false }), TypeError);
            await using conn = await reader.acquire();
            await assert.rejects(conn.begin({ readOnly: false }), TypeError);
            await using tx = await reader.begin({ isolation: "serializable", readOnly: true });
            const err = await tx.rawExec("INSERT INTO " + table + " VALUES (10)").catch(e => e);
            assert.equal(err.code, ErrorCode.ReadOnlyTransaction);
          }
          await assert.rejects(db.begin({ isolation: "snapshot" }), TypeError);
        } finally {
          await db.rawExec("DROP TABLE " + table);
        }
      `,
      ],
      env: {
        ...process.env,
        NODE_ENV: 'test',
        ENCORE_RUNTIME_CONFIG: runtimeConfig(
          process.env.ENCORE_TS_POSTGRES_TEST_HOST!,
        ),
      },
      timeout: 30_000,
    });
    expect(proc.exitCode, proc.stderr.toString()).toBe(0);
  },
  35_000,
);

// Minimal RuntimeConfig protobuf, matching the Python SDK's test server setup.
function runtimeConfig(host: string): string {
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
  const server = Buffer.concat([str(1, 'sql:server'), str(2, host), num(3, 1)]);
  const pool = Buffer.concat([str(2, 'sql:role'), num(4, 2)]);
  const database = Buffer.concat([
    str(1, 'sql:db'),
    str(2, 'postgres-tests'),
    str(3, 'postgres'),
    message(4, pool),
  ]);
  const cluster = Buffer.concat([
    str(1, 'sql:cluster'),
    message(2, server),
    message(3, database),
  ]);
  const role = Buffer.concat([
    str(1, 'sql:role'),
    str(2, 'postgres'),
    message(3, str(1, 'encore-test')),
  ]);
  const infra = Buffer.concat([
    message(1, message(2, cluster)),
    message(2, message(2, role)),
  ]);
  return Buffer.concat([
    message(1, str(1, 'ts-sql-test')),
    message(2, infra),
  ]).toString('base64');
}
