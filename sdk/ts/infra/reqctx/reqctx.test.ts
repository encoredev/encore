import {describe, expect, mock, test} from 'bun:test';
import {
  defaultTextMapGetter,
  ROOT_CONTEXT,
  type Context,
} from '@opentelemetry/api';

const warnings = mock((..._args: unknown[]) => {});
mock.module('../internal/runtime/log', () => ({
  sdkLogger: () => ({warn: warnings}),
}));

const {Field, Propagator, extract, inject} = await import('./mod');
const reqfields = await import('../internal/reqfields');

interface User {
  id: string;
  admin?: boolean;
}

const user = new Field<User>('user');
const tenant = new Field<string>('tenant-id', {pubsub: true, trace: true});

function wire(value: unknown): string {
  return Buffer.from(JSON.stringify(value)).toString('base64url');
}

describe('Field', () => {
  test('reads what was set for the code it runs, across awaits', async () => {
    expect(user.get()).toBeUndefined();
    const seen = await user.with({id: 'u1'}, async () => {
      await new Promise(r => setTimeout(r, 1));
      const inner = user.without(() => user.get());
      return {value: user.get(), inner};
    });
    expect(seen).toEqual({value: {id: 'u1'}, inner: undefined});
    expect(user.get()).toBeUndefined();
  });

  test('each read is a fresh value', () => {
    user.with({id: 'u1'}, () => {
      user.get()!.id = 'changed';
      expect(user.get()).toEqual({id: 'u1'});
    });
  });

  test('reads alternating fields and gives each caller fresh nested values', () => {
    const roles = new Field<{names: string[]}[]>('roles');
    const ctx = roles.context(
      [{names: ['admin']}],
      tenant.context('acme', ROOT_CONTEXT),
    );
    const named = Field.named<string>('tenant-id');
    for (let i = 0; i < 3; i++) {
      expect(named.get(ctx)).toBe('acme');
      const value = roles.get(ctx)!;
      expect(value).toEqual([{names: ['admin']}]);
      value[0]!.names.push('changed');
      expect(tenant.get(ctx)).toBe('acme');
    }
    const other = tenant.context('other', ctx);
    expect(tenant.get(other)).toBe('other');
    expect(tenant.get(ctx)).toBe('acme');
    expect(reqfields.current(ctx)).toEqual({
      'tenant-id': wire('acme'),
      roles: wire([{names: ['admin']}]),
    });
  });

  test('reads replacements and removals in a live gateway context', () => {
    const field = Field.named<unknown>('live');
    const fields: Record<string, string> = {};
    const ctx = reqfields.withLiveFields(fields, ROOT_CONTEXT);
    for (const value of ['one', 0, false, null, {k: 'v'}, 'two']) {
      fields.live = wire(value);
      expect(field.get(ctx)).toEqual(value);
      expect(field.get(ctx)).toEqual(value);
    }
    delete fields.live;
    expect(field.get(ctx)).toBeUndefined();
    fields.live = wire('three');
    expect(field.get(ctx)).toBe('three');
  });

  test('recovers after invalid UTF-8 replaces a live field', () => {
    const field = Field.named<string>('encoding');
    const fields = {encoding: wire('before')};
    const ctx = reqfields.withLiveFields(fields, ROOT_CONTEXT);
    expect(field.get(ctx)).toBe('before');
    fields.encoding = Buffer.from([0x22, 0xff, 0x22]).toString('base64url');
    expect(field.get(ctx)).toBeUndefined();
    fields.encoding = wire('東京');
    expect(field.get(ctx)).toBe('東京');
  });

  test('a named reference is the same field', () => {
    const byName = Field.named<User>('user');
    const ctx = user.context({id: 'u2', admin: true}, ROOT_CONTEXT);
    expect(byName.get(ctx)).toEqual({id: 'u2', admin: true});
    expect(byName.name).toBe('user');
    expect(byName.get(byName.contextWithout(ctx))).toBeUndefined();
  });

  test('explicit contexts leave the active one alone', () => {
    const ctx: Context = tenant.context('acme', ROOT_CONTEXT);
    expect(tenant.get(ctx)).toBe('acme');
    expect(tenant.get()).toBeUndefined();
    expect(reqfields.current(ctx)).toEqual({'tenant-id': wire('acme')});
  });

  test('a request carries only names a field could have', () => {
    // As the parser has them; it checks the declarations.
    for (const name of ['a', 'tenant-id', 'a--b', 'a'.repeat(63)]) {
      expect(reqfields.validName(name)).toBe(true);
    }
    for (const name of [
      'User',
      'tenant_id',
      '2fa',
      '-a',
      'a-',
      '',
      'a'.repeat(64),
    ]) {
      expect(reqfields.validName(name)).toBe(false);
    }
  });

  test('limits fail where the value is set', () => {
    expect(() => user.with({id: 'a'.repeat(4000)}, () => {})).toThrow(
      RangeError,
    );
    expect(() => user.context({id: 'a'.repeat(4000)})).toThrow(
      /^reqctx: field "user": the value encodes to \d+ bytes, more than the 4096 a field may$/,
    );
    expect(() => tenant.context('a'.repeat(1000))).toThrow(
      'carried on Pub/Sub messages',
    );
    const big = 'a'.repeat(2900);
    const ctx = ['a', 'b'].reduce(
      (c, n) => Field.named<string>(`big-${n}`).context(big, c),
      ROOT_CONTEXT,
    );
    expect(() => user.context({id: big}, ctx)).toThrow(
      "makes the request's fields encode to",
    );
  });

  test('values without a JSON form throw a TypeError', () => {
    const cycle: Record<string, unknown> = {};
    cycle.self = cycle;
    for (const value of [undefined, 1n, cycle, () => 1]) {
      expect(() => Field.named<unknown>('any').context(value)).toThrow(
        TypeError,
      );
    }
  });

  test('undecodable values read as unset and are logged once, without the value', () => {
    warnings.mockClear();
    const plan = Field.named<string>('plan');
    for (const value of ['!!', wire('x').slice(0, 1), 'eyJzZWNyZXQiOg']) {
      const ctx = reqfields.withFields({plan: value}, ROOT_CONTEXT);
      expect(plan.get(ctx)).toBeUndefined();
    }
    expect(warnings).toHaveBeenCalledTimes(1);
    expect(String(warnings.mock.calls[0]![0])).toContain('"plan"');
    expect(String(warnings.mock.calls[0]![0])).not.toContain('secret');
  });
});

describe('headers', () => {
  test('are read in any case, the first value of each', () => {
    const ctx = extract(
      {
        'X-Encore-Meta-Ctx-User': [wire({id: 'u1'}), wire({id: 'u2'})],
        'x-encore-meta-ctx-Bad_Name': wire(1),
        'x-encore-meta-caller': 'x',
      },
      ROOT_CONTEXT,
    );
    expect(user.get(ctx)).toEqual({id: 'u1'});
    expect(reqfields.current(ctx)).toEqual({user: wire({id: 'u1'})});

    const headers = new Headers({'x-encore-meta-ctx-tenant-id': wire('acme')});
    expect(tenant.get(extract(headers, ROOT_CONTEXT))).toBe('acme');
    // None carried: the context is the one given.
    expect(extract({}, ROOT_CONTEXT)).toBe(ROOT_CONTEXT);
  });

  test("set each field they carry over the context's, and keep the rest", () => {
    const had = tenant.context(
      'globex',
      user.context({id: 'u1'}, ROOT_CONTEXT),
    );
    const headers = {'x-encore-meta-ctx-tenant-id': wire('acme')};
    const want = {user: wire({id: 'u1'}), 'tenant-id': wire('acme')};

    expect(reqfields.current(extract(headers, had))).toEqual(want);
    const propagated = new Propagator().extract(
      had,
      headers,
      defaultTextMapGetter,
    );
    expect(reqfields.current(propagated)).toEqual(want);
    // The context given is as it was, and is the result when none are carried.
    expect(tenant.get(had)).toBe('globex');
    expect(extract({accept: '*/*'}, had)).toBe(had);
    expect(
      new Propagator().extract(had, {accept: '*/*'}, defaultTextMapGetter),
    ).toBe(had);

    // Fields read are taken as they are: together they may be more than
    // setting a field would let them be.
    const full = reqfields.withFields(
      {big: 'x'.repeat(reqfields.MAX_SIZE)},
      ROOT_CONTEXT,
    );
    expect(Object.keys(reqfields.current(extract(headers, full)))).toEqual([
      'big',
      'tenant-id',
    ]);
  });

  test('injecting replaces the fields a request carried', () => {
    const ctx = user.context({id: 'u1'}, ROOT_CONTEXT);
    const record: Record<string, string> = {
      'X-Encore-Meta-Ctx-Stale': 'e30',
      accept: '*/*',
    };
    inject(record, ctx);
    expect(record).toEqual({
      accept: '*/*',
      'x-encore-meta-ctx-user': wire({id: 'u1'}),
    });
    const headers = new Headers({'x-encore-meta-ctx-stale': 'e30'});
    inject(headers, ctx);
    expect([...headers.keys()]).toEqual(['x-encore-meta-ctx-user']);
  });

  test('the propagator extracts fields and injects none', () => {
    const propagator = new Propagator();
    const carrier: Record<string, string> = {
      'x-encore-meta-ctx-user': wire({id: 'u1'}),
    };
    const ctx = propagator.extract(ROOT_CONTEXT, carrier, defaultTextMapGetter);
    expect(user.get(ctx)).toEqual({id: 'u1'});
    const out: Record<string, string> = {};
    propagator.inject();
    expect(out).toEqual({});
    expect(propagator.fields()).toEqual([]);
  });
});

describe('the runtime config', () => {
  test('says how a field travels, wherever it is declared', () => {
    const plan = Field.named<string>('declared-elsewhere');
    expect(() => plan.context('a'.repeat(2000))).not.toThrow();
    reqfields.setDeclaredLookup(name =>
      name === 'declared-elsewhere' ? {pubsub: true, trace: true} : null,
    );
    try {
      expect(() => plan.context('a'.repeat(2000))).toThrow(
        'carried on Pub/Sub messages',
      );
      expect(reqfields.spanAttributes(plan.context('x', ROOT_CONTEXT))).toEqual(
        {'encore.ctx.declared-elsewhere': '"x"'},
      );
      // A field the runtime config does not list has its own declaration.
      expect(reqfields.configOf('tenant-id')).toEqual({
        pubsub: true,
        trace: true,
      });
    } finally {
      reqfields.setDeclaredLookup(() => null);
    }
  });

  test('lists the test a request is made for, which is `encore.test.id`', () => {
    // As under test, where Encore declares the field itself.
    reqfields.setDeclaredLookup(name =>
      name === 'encore-test' ? {pubsub: true, trace: true} : null,
    );
    try {
      const of = (value: string) =>
        reqfields.spanAttributes(
          reqfields.withFields({'encore-test': value}, ROOT_CONTEXT),
        );
      // The id as it is, not its JSON as another field's is.
      expect(of(wire('00f067aa0ba902b7'))).toEqual({
        'encore.test.id': '00f067aa0ba902b7',
      });
      // What is no JSON string is no test's id.
      expect(of(wire(7))).toEqual({});
      expect(of(wire({id: 'x'}))).toEqual({});
      expect(of(Buffer.from('not json').toString('base64url'))).toEqual({});
    } finally {
      reqfields.setDeclaredLookup(() => null);
    }
  });
});
