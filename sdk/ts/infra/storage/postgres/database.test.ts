import {beforeEach, expect, mock, test} from 'bun:test';

let rows: Record<string, unknown>[];
let affected: bigint;
let reads: number;
let closes: number;
let failAt: number;
let failWith: Error;
let conversionFails: boolean;
// The most rows one nextBatch returns, as when the rows arrive in pieces.
let batchSize: number;
let calls: {sql: string; params: unknown[]}[];
let committed: boolean;
let rolledBack: boolean;
let transactionClosed: boolean;
let transactionBusy: boolean;
let connectionClosed: boolean;
let begins: unknown[];

const transaction = {
  query,
  isClosed: () => transactionClosed,
  async commit() {
    if (transactionBusy) throw new Error('busy');
    committed = true;
    transactionClosed = true;
  },
  async rollback() {
    if (transactionBusy) throw new Error('busy');
    rolledBack = true;
    transactionClosed = true;
  },
};
const connection = {
  query,
  isReadOnly: () => false,
  async begin(options: unknown) {
    begins.push(options);
    return transaction;
  },
  async close() {
    connectionClosed = true;
  },
};
let accesses: number[];
const database = {
  query,
  connString: () => 'postgres://test',
  isReadOnly: () => false,
  async acquire() {
    return connection;
  },
  async begin(options: unknown) {
    begins.push(options);
    return transaction;
  },
  withAccess(access: number) {
    accesses.push(access);
    const readOnly = access !== SQLAccess.ReadWrite;
    return {
      ...database,
      connString: () => `postgres://access-${access}`,
      isReadOnly: () => readOnly,
      async acquire() {
        return {...connection, isReadOnly: () => readOnly};
      },
    };
  },
};
const SQLAccess = {ReadWrite: 0, Read: 1, ReadPrimary: 2};
const SQLIsolationLevel = {
  ReadCommitted: 0,
  RepeatableRead: 1,
  Serializable: 2,
};
async function query(sql: string, args: {params: unknown[]}) {
  calls.push({sql, params: args.params});
  let index = 0;
  let drained = false;
  return {
    async nextBatch(max?: number) {
      reads++;
      if (index === failAt) throw failWith;
      if (index === rows.length) {
        drained = true;
        return null;
      }
      // The rows that have arrived, up to the cap, and up to a failure.
      const end = Math.min(
        rows.length,
        index + Math.min(batchSize, max ?? Infinity),
        failAt > index ? failAt : Infinity,
      );
      const batch = rows.slice(index, end);
      index = end;
      if (conversionFails) throw new Error('invalid column');
      return batch;
    },
    async rowsAffected() {
      if (!drained) throw new Error('query not drained');
      return affected;
    },
    async close() {
      closes++;
    },
  };
}
mock.module('../../internal/runtime/mod', () => ({
  RT: {sqlDatabase: () => database},
  QueryArgs: class {
    constructor(public params: unknown[]) {}
  },
  SQLAccess,
  SQLIsolationLevel,
}));
mock.module('../../internal/otel/index', () => ({
  activeCtxBytes: () => undefined,
}));
const {
  Database,
  DatabaseError,
  DatabaseRef,
  ErrorCode,
  Queryable,
  TooManyRowsError,
} = await import('./mod');

beforeEach(() => {
  rows = [];
  affected = 0n;
  reads = 0;
  closes = 0;
  failAt = -1;
  failWith = new Error('query failed');
  conversionFails = false;
  batchSize = Infinity;
  calls = [];
  committed = false;
  rolledBack = false;
  transactionClosed = false;
  transactionBusy = false;
  connectionClosed = false;
  accesses = [];
  begins = [];
});

test('access handles are queryable; declarations are not', async () => {
  const db = new Database('orders');
  expect(db instanceof Queryable).toBe(false);
  for (const handle of [
    db.read(),
    db.read({primary: true}),
    db.write(),
    db.admin(),
  ]) {
    expect(handle instanceof DatabaseRef).toBe(true);
    expect(handle instanceof Queryable).toBe(true);
    await handle.rawQueryAll('SELECT 1');
  }
  expect(calls).toHaveLength(4);
});

test("a handle's connection string is its access's", () => {
  const db = new Database('orders');
  expect(db.connectionString).toBe('postgres://test');
  expect(db.write().connectionString).toBe('postgres://test');
  expect(db.admin().connectionString).toBe('postgres://test');
  expect(db.read().connectionString).toBe(
    `postgres://access-${SQLAccess.Read}`,
  );
  expect(db.read({primary: true}).connectionString).toBe(
    `postgres://access-${SQLAccess.ReadPrimary}`,
  );
});

test("read handles run with read access; write and admin handles with the declaration's", () => {
  const db = new Database('orders');
  db.write();
  db.admin();
  expect(accesses).toEqual([]);
  const reader = db.read();
  const primaryReader = db.read({primary: true});
  expect(accesses).toEqual([SQLAccess.Read, SQLAccess.ReadPrimary]);
  // Made once each.
  expect(db.read()).toBe(reader);
  expect(db.read({primary: true})).toBe(primaryReader);
  expect(accesses).toHaveLength(2);
});

test('tagged queries bind values and normalize undefined', async () => {
  const db = new Database('orders');
  rows = [{id: 1}];
  expect(
    await db.read().queryAll`SELECT ${'user input'}, ${undefined}`,
  ).toEqual(rows);
  expect(calls).toEqual([{sql: 'SELECT $1, $2', params: ['user input', null]}]);
  expect(closes).toBe(1);
});

test('a Temporal.Duration parameter goes as its ISO 8601 string', async () => {
  const db = new Database('test');
  // Bun has Temporal; TypeScript's lib here doesn't type it yet.
  const {Temporal} = globalThis as unknown as {
    Temporal: {Duration: {from(d: object): object}};
  };
  const d = Temporal.Duration.from({months: 1, hours: 2});
  await db.rawExec('SELECT $1::interval, $2::interval[]', d, [d, undefined]);
  expect(calls).toEqual([
    {
      sql: 'SELECT $1::interval, $2::interval[]',
      params: ['P1MT2H', ['P1MT2H', null]],
    },
  ]);
});

test('single-row queries accept zero or one and reject multiple rows', async () => {
  const db = new Database('orders');
  expect(await db.queryRow`SELECT 1`).toBeNull();
  rows = [{id: 1}];
  expect(await db.rawQueryRow('SELECT 1')).toEqual({id: 1});
  rows = [{id: 1}, {id: 2}];
  const err = await db.queryRow`SELECT id`.catch(e => e);
  expect(err).toBeInstanceOf(TooManyRowsError);
  expect(err.name).toBe('TooManyRowsError');
  expect(err.message).toBe('query returned more than one row');
  expect(closes).toBe(3);
});

/** What the native module rejects with for a `DatabaseError`. */
function nativeDatabaseError(fields: Record<string, unknown>): Error {
  const err = new Error(
    'encore:postgres.DatabaseError:' + JSON.stringify(fields),
  );
  return Object.assign(err, {code: 'GenericFailure'});
}

const uniqueViolation = {
  message:
    'ERROR: duplicate key value violates unique constraint "users_email_key" (Code unique_violation: SQLSTATE 23505)',
  code: 'unique_violation',
  sqlState: '23505',
  severity: 'ERROR',
  detail: 'Key (email)=(a@example.com) already exists.',
  hint: null,
  schemaName: 'public',
  tableName: 'users',
  columnName: null,
  dataTypeName: null,
  constraintName: 'users_email_key',
};

test("the native module's database errors are DatabaseErrors", async () => {
  failAt = 0;
  failWith = nativeDatabaseError(uniqueViolation);
  const err = await new Database('orders').write()
    .exec`INSERT INTO users`.catch(e => e);
  expect(err).toBeInstanceOf(DatabaseError);
  expect(err).toBeInstanceOf(Error);
  expect(err.name).toBe('DatabaseError');
  expect(err.message).toBe(uniqueViolation.message);
  expect(err.code).toBe(ErrorCode.UniqueViolation);
  expect(err.sqlState).toBe('23505');
  expect(err.severity).toBe('ERROR');
  expect(err.detail).toBe(uniqueViolation.detail);
  expect(err.hint).toBeUndefined();
  expect(err.schemaName).toBe('public');
  expect(err.tableName).toBe('users');
  expect(err.columnName).toBeUndefined();
  expect(err.constraintName).toBe('users_email_key');
  expect(String(err)).toBe(`DatabaseError: ${uniqueViolation.message}`);
  expect(closes).toBe(1);
});

test('every native call converts database errors; other errors stay plain', async () => {
  const connectionFailure = nativeDatabaseError({
    message:
      'ERROR: connection refused (Code connection_failure: SQLSTATE 08001)',
    code: 'connection_failure',
    sqlState: '08001',
    severity: 'ERROR',
  });
  const failing = async () => {
    throw connectionFailure;
  };
  const saved = {...database};
  const savedTx = {...transaction};
  Object.assign(database, {query: failing, acquire: failing, begin: failing});
  try {
    const db = new Database('orders');
    for (const call of [
      () => db.rawExec('SELECT 1'),
      () => db.queryAll`SELECT 1`,
      () => db.acquire(),
      () => db.begin(),
      () => db.write().acquire(),
      () => db.write().begin(),
    ]) {
      const err = await call().catch(e => e);
      expect(err).toBeInstanceOf(DatabaseError);
      expect(err.code).toBe('connection_failure');
      expect(err.sqlState).toBe('08001');
      expect(err.detail).toBeUndefined();
    }
  } finally {
    Object.assign(database, saved);
  }
  Object.assign(transaction, {commit: failing, rollback: failing});
  try {
    const tx = await new Database('orders').begin();
    await expect(tx.commit()).rejects.toBeInstanceOf(DatabaseError);
    await expect(tx.rollback()).rejects.toBeInstanceOf(DatabaseError);
  } finally {
    Object.assign(transaction, savedTx);
  }

  // A failure that is no database error is the native module's own.
  failAt = 0;
  const plain = await new Database('orders').rawExec('SELECT 1').catch(e => e);
  expect(plain).not.toBeInstanceOf(DatabaseError);
  expect(plain.message).toBe('query failed');
});

// The core writes the codes it has; the SDK's are the same.
test('ErrorCode has every code the core has', async () => {
  const fixture = await Bun.file(
    `${import.meta.dir}/../../../../../crates/encore_sdk_core/src/postgres/testdata/error_codes.json`,
  ).json();
  expect(Object.values(ErrorCode)).toEqual(fixture.codes);
});

test('exec drains RETURNING rows and preserves exact affected counts', async () => {
  const db = new Database('orders');
  rows = [{id: 1}, {id: 2}];
  affected = 9007199254740993n;
  expect(
    await db.write().exec`UPDATE orders SET paid = ${true} RETURNING id`,
  ).toEqual({rowsAffected: affected});
  expect(reads).toBe(2);
  expect(closes).toBe(1);
});

test('exec propagates errors after returned rows and closes the cursor', async () => {
  rows = [{id: 1}];
  failAt = 1;
  await expect(
    new Database('orders').rawExec('UPDATE orders RETURNING id'),
  ).rejects.toThrow('query failed');
  expect(closes).toBe(1);
});

test('early iteration exit and column conversion failures close cursors', async () => {
  const db = new Database('orders');
  rows = [{id: 1}, {id: 2}];
  for await (const _row of db.query`SELECT id`) break;
  expect(closes).toBe(1);
  conversionFails = true;
  await expect(db.rawQueryAll('SELECT id')).rejects.toThrow('invalid column');
  expect(closes).toBe(2);
});

test('connections begin queryable transactions and dispose explicitly', async () => {
  const conn = await new Database('orders').write().acquire();
  const tx = await conn.begin();
  expect(conn instanceof Queryable).toBe(true);
  expect(tx instanceof Queryable).toBe(true);
  await tx.rawExec('UPDATE orders');
  await tx.commit();
  await tx[Symbol.asyncDispose]();
  expect(committed).toBe(true);
  expect(rolledBack).toBe(false);
  await conn[Symbol.asyncDispose]();
  expect(connectionClosed).toBe(true);
});

test('a failed busy commit does not disable automatic rollback', async () => {
  const tx = await new Database('orders').begin();
  transactionBusy = true;
  await expect(tx.commit()).rejects.toThrow('busy');
  transactionBusy = false;
  await tx[Symbol.asyncDispose]();
  expect(rolledBack).toBe(true);
});

test('await using rolls back on normal exit and exceptions, then closes the connection', async () => {
  async function scope(fail: boolean) {
    await using conn = await new Database('orders').acquire();
    await using tx = await conn.begin();
    await tx.rawExec('UPDATE orders');
    if (fail) throw new Error('application error');
  }
  await scope(false);
  expect(rolledBack).toBe(true);
  expect(connectionClosed).toBe(true);
  expect(committed).toBe(false);
  rolledBack = false;
  connectionClosed = false;
  transactionClosed = false;
  await expect(scope(true)).rejects.toThrow('application error');
  expect(rolledBack).toBe(true);
  expect(connectionClosed).toBe(true);
});

test('begin passes transaction options to the native call', async () => {
  const db = new Database('orders');
  await db.begin();
  await db.begin({isolation: 'serializable', readOnly: true, deferrable: true});
  await db.write().begin({isolation: 'read_committed'});
  await (await db.acquire()).begin({isolation: 'repeatable_read'});
  // A read handle may ask for what it gets anyway.
  await db.read().begin({readOnly: true});
  expect(begins).toEqual([
    undefined,
    {
      isolation: SQLIsolationLevel.Serializable,
      readOnly: true,
      deferrable: true,
    },
    {isolation: SQLIsolationLevel.ReadCommitted},
    {isolation: SQLIsolationLevel.RepeatableRead},
    {readOnly: true},
  ]);
});

test('begin refuses unknown isolation levels and read-write on a read handle', async () => {
  const db = new Database('orders');
  for (const isolation of ['snapshot', 'toString', 'SERIALIZABLE']) {
    await expect(
      db.begin({isolation: isolation as 'serializable'}),
    ).rejects.toThrow(TypeError);
  }
  for (const reader of [db.read(), db.read({primary: true})]) {
    await expect(reader.begin({readOnly: false})).rejects.toThrow(TypeError);
    const conn = await reader.acquire();
    await expect(conn.begin({readOnly: false})).rejects.toThrow(TypeError);
  }
  await db.write().begin({readOnly: false});
  expect(begins).toEqual([{readOnly: false}]);
});

test('rows that arrive in several batches come out whole and in order', async () => {
  rows = [{id: 1}, {id: 2}, {id: 3}, {id: 4}, {id: 5}];
  batchSize = 2;
  const db = new Database('orders');
  expect(await db.rawQueryAll('SELECT id')).toEqual(rows);
  // 3 batches (2 + 2 + 1 rows), then the end.
  expect(reads).toBe(4);
  expect(closes).toBe(1);
  const seen: unknown[] = [];
  for await (const row of db.query`SELECT id`) {
    seen.push(row);
    if (seen.length === 3) break;
  }
  expect(seen).toEqual(rows.slice(0, 3));
  expect(closes).toBe(2);
});

test('an error after some rows comes after those rows', async () => {
  rows = [{id: 1}, {id: 2}, {id: 3}];
  failAt = 2;
  const got: unknown[] = [];
  await expect(
    (async () => {
      for await (const row of new Database('orders').rawQuery('SELECT id')) {
        got.push(row);
      }
    })(),
  ).rejects.toThrow('query failed');
  expect(got).toEqual([{id: 1}, {id: 2}]);
  expect(closes).toBe(1);
});
