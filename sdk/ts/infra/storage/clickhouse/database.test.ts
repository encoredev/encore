import {beforeEach, expect, mock, test} from 'bun:test';

const ClickHouseAccess = {Read: 0, Write: 1, Admin: 2};

let batches: Record<string, unknown>[][];
let closes: number;
let nextArgs: (number | undefined)[];
let calls: {
  method: string;
  access: number;
  sql?: string;
  params?: Params;
  settings?: Record<string, string>;
  queryId?: string;
}[];
let failWith: Error | undefined;

class Params {
  constructor(
    public names: string[],
    public values: unknown[],
  ) {}
  types(): string[] {
    return this.values.map(v =>
      v !== null &&
      typeof v === 'object' &&
      '__encore_clickhouse_type' in (v as object)
        ? (v as {type: string}).type
        : typeof v === 'number'
          ? 'Int64'
          : 'String',
    );
  }
}

const database = {
  connectionString: (access: number) => `http://access-${access}/db`,
  async query(
    access: number,
    sql: string,
    params: Params,
    settings?: Record<string, string>,
    queryId?: string,
  ) {
    calls.push({method: 'query', access, sql, params, settings, queryId});
    if (failWith !== undefined) throw failWith;
    let i = 0;
    return {
      queryId: 'q',
      async next(max?: number) {
        nextArgs.push(max);
        return i < batches.length ? batches[i++] : null;
      },
      async close() {
        closes++;
      },
    };
  },
  async exec(
    access: number,
    sql: string,
    params: Params,
    settings?: Record<string, string>,
    queryId?: string,
  ) {
    calls.push({method: 'exec', access, sql, params, settings, queryId});
    return {
      queryId: queryId ?? 'generated',
      rowsRead: 1,
      bytesRead: 2,
      rowsWritten: 3,
      bytesWritten: 4,
    };
  },
  async insert(
    access: number,
    table: string,
    rows: {rows: unknown[]},
    settings?: Record<string, string>,
    queryId?: string,
  ) {
    calls.push({
      method: 'insert',
      access,
      sql: table,
      params: new Params([], rows.rows),
      settings,
      queryId,
    });
    return {
      queryId: 'i',
      rowsRead: 0,
      bytesRead: 0,
      rowsWritten: rows.rows.length,
      bytesWritten: 10,
    };
  },
};

mock.module('../../internal/runtime/mod', () => ({
  RT: {clickhouseDatabase: () => database},
  ClickHouseAccess,
  ClickHouseParams: Params,
  ClickHouseInsertRows: class {
    constructor(public rows: unknown[]) {}
  },
  Decimal: class {
    constructor(private readonly text: string) {}
    toString() {
      return this.text;
    }
  },
}));
mock.module('../../internal/otel/index', () => ({
  activeCtxBytes: () => undefined,
}));
const {
  Database,
  DatabaseError,
  DatabaseRef,
  Queryable,
  TooManyRowsError,
  Typed,
  typed,
} = await import('./mod');
const {Decimal} = await import('../../types/mod');
const {fromNative} = await import('./errors');

beforeEach(() => {
  batches = [];
  closes = 0;
  nextArgs = [];
  calls = [];
  failWith = undefined;
});

test('access handles are queryable with their access; declarations are not', async () => {
  const db = new Database('events');
  expect(db instanceof Queryable).toBe(false);
  expect(db.read()).toBe(db.read());
  const handles = [db, db.read(), db.write(), db.admin()];
  for (const handle of handles.slice(1)) {
    expect(handle instanceof DatabaseRef).toBe(true);
    expect(handle instanceof Queryable).toBe(true);
  }
  for (const handle of handles) await handle.rawQueryAll('SELECT 1');
  expect(calls.map(c => c.access)).toEqual([1, 0, 1, 2]);
  expect(db.connectionString).toBe('http://access-1/db');
  expect(db.read().connectionString).toBe('http://access-0/db');
  expect(db.admin().connectionString).toBe('http://access-2/db');
});

test('tagged templates bind each value as a typed placeholder', async () => {
  const db = new Database('events');
  await db.queryAll`SELECT * FROM t WHERE id = ${5} AND name = ${'x'} AND u = ${typed('abc', 'UUID')}`;
  expect(calls[0].sql).toBe(
    'SELECT * FROM t WHERE id = {p0:Int64} AND name = {p1:String} AND u = {p2:UUID}',
  );
  expect(calls[0].params!.names).toEqual(['p0', 'p1', 'p2']);
  expect(calls[0].params!.values[2]).toBeInstanceOf(Typed);

  await db.exec`INSERT INTO t VALUES (${new Decimal('12.300')}, ${[new Decimal('1')]})`;
  expect(calls[1].sql).toBe(
    'INSERT INTO t VALUES ({p0:Decimal(76, 3)}, {p1:String})',
  );
  const [dec, decs] = calls[1].params!.values as [
    {value: string; type: string},
    {value: string; type: string}[],
  ];
  expect([dec.value, dec.type]).toEqual(['12.300', 'Decimal(76, 3)']);
  expect([decs[0].value, decs[0].type]).toEqual(['1', 'Decimal(76, 0)']);
});

test('raw forms pass named parameters, settings as text, and the query id', async () => {
  const db = new Database('events');
  const res = await db.rawExec(
    'SELECT {id:UInt64}',
    {id: 5},
    {
      settings: {readonly: 2, async_insert: true, wait: false, mode: 'x'},
      queryId: 'mine',
    },
  );
  expect(calls[0].params!.names).toEqual(['id']);
  expect(calls[0].settings).toEqual({
    readonly: '2',
    async_insert: '1',
    wait: '0',
    mode: 'x',
  });
  expect(calls[0].queryId).toBe('mine');
  expect(res).toEqual({
    rowsWritten: 3,
    bytesWritten: 4,
    rowsRead: 1,
    queryId: 'mine',
  });
});

test('rows stream in batches, and the cursor is closed however iteration ends', async () => {
  const db = new Database('events');
  batches = [[{n: 1}, {n: 2}], [{n: 3}]];
  expect(await db.rawQueryAll('SELECT n')).toEqual([{n: 1}, {n: 2}, {n: 3}]);
  expect(closes).toBe(1);

  batches = [[{n: 1}, {n: 2}], [{n: 3}]];
  for await (const row of db.rawQuery('SELECT n')) {
    expect(row).toEqual({n: 1});
    break;
  }
  expect(closes).toBe(2);
});

test('queryRow returns null for no rows and throws for more than one', async () => {
  const db = new Database('events');
  expect(await db.queryRow`SELECT 1`).toBeNull();
  batches = [[{n: 1}]];
  expect(await db.rawQueryRow('SELECT 1')).toEqual({n: 1});
  batches = [[{n: 1}], [{n: 2}]];
  const err = await db.rawQueryRow('SELECT 1').catch(e => e);
  expect(err).toBeInstanceOf(TooManyRowsError);
  expect(err).toBeInstanceOf(DatabaseError);
  expect(err.kind).toBe('too_many_rows');
  expect(err.name).toBe('TooManyRowsError');
  expect(nextArgs.every(max => max === 2)).toBe(true);
  expect(closes).toBe(3);
});

test('native errors become DatabaseErrors; others pass through', async () => {
  const db = new Database('events');
  failWith = new Error(
    'encore:clickhouse.DatabaseError:' +
      JSON.stringify({
        message: 'Code: 60. DB::Exception: nope (UNKNOWN_TABLE)',
        kind: 'server',
        code: 60,
        codeName: 'UNKNOWN_TABLE',
      }),
  );
  const err = await db.rawQueryAll('SELECT * FROM nope').catch(e => e);
  expect(err).toBeInstanceOf(DatabaseError);
  expect(err.name).toBe('DatabaseError');
  expect([err.kind, err.code, err.codeName]).toEqual([
    'server',
    60,
    'UNKNOWN_TABLE',
  ]);
  expect(err.message).toBe('Code: 60. DB::Exception: nope (UNKNOWN_TABLE)');

  const plain = new Error('something else');
  expect(fromNative(plain)).toBe(plain);
});

test('insert sends the rows, and an empty insert sends nothing', async () => {
  const db = new Database('events');
  expect(await db.insert('t', [])).toEqual({
    rowsWritten: 0,
    bytesWritten: 0,
    rowsRead: 0,
    queryId: '',
  });
  expect(calls).toHaveLength(0);
  const res = await db
    .write()
    .insert('t', [{a: 1, d: new Decimal('1.5')}, new Map([['b', 2]])], {
      settings: {async_insert: true},
    });
  expect(res.rowsWritten).toBe(2);
  expect(calls[0].access).toBe(1);
  expect(calls[0].settings).toEqual({async_insert: '1'});
  const [first, second] = calls[0].params!.values as [
    {a: number; d: {value: string; type: string}},
    Map<string, number>,
  ];
  expect(first.a).toBe(1);
  expect([first.d.value, first.d.type]).toEqual(['1.5', 'Decimal(76, 1)']);
  expect(second).toBeInstanceOf(Map);
  expect(second.get('b')).toBe(2);
});
