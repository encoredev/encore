// The TypeScript driver of the conformance suite for generated gRPC clients
// (../README.md): calls the reference server at $CONFORMANCE_URL, the base
// URL service discovery gives the service `conformance`, with the client
// Encore generates in encore_gen, and prints the transcript of
// $CONFORMANCE_TARGET: one line per case, and nothing else, on stdout.

import {
  clone,
  create,
  createRegistry,
  toJson,
  type DescFile,
  type MessageInitShape,
  type Registry,
} from '@bufbuild/protobuf';
import {base64Encode} from '@bufbuild/protobuf/wire';
import {anyPack} from '@bufbuild/protobuf/wkt';
import {Field} from '@encore.dev/sdk/reqctx';
import {CallError, type GrpcDetail} from '@encore.dev/sdk/clients';
import {span} from '@encore.dev/sdk/tracing';

import {conformance} from './encore_gen/clients/index.js';
import {
  Color,
  file_conformance_v1_conformance,
  ItemSchema,
  PackedSchema,
  type Item,
  type ValuesSchema,
} from './encore_gen/protos/conformance/v1/conformance_pb.js';

const client = conformance.grpc.conformance;

/** The messages of the generated files and of the files they import. */
const types: Registry = (() => {
  const seen = new Set<DescFile>();
  const visit = (file: DescFile) => {
    if (seen.has(file)) return;
    seen.add(file);
    file.dependencies.forEach(visit);
  };
  visit(file_conformance_v1_conformance);
  return createRegistry(...seen);
})();

/** The targets that are reference servers; the others get one case. */
const SERVERS = ['grpc-go', 'connect-go', 'tonic'].flatMap(stack =>
  ['h2c', 'tls'].map(transport => `${stack} ${transport}`),
);

/** How long a call with a deadline may take to return, in milliseconds. */
const PROMPT = 2_000;

const plan = Field.named<string>('plan');

// --- The transcript's JSON ---------------------------------------------------

type Json = null | boolean | number | string | Json[] | {[key: string]: Json};

/** `value` as JSON: keys sorted by code point, no whitespace. */
function dumps(value: Json): string {
  if (Array.isArray(value)) return `[${value.map(dumps).join(',')}]`;
  if (value !== null && typeof value === 'object') {
    const keys = Object.keys(value).sort();
    return `{${keys.map(k => `${JSON.stringify(k)}:${dumps(value[k] ?? null)}`).join(',')}}`;
  }
  return JSON.stringify(value);
}

/** A message, as protobuf-es has it. */
interface AnyMessage {
  readonly $typeName: string;
}

/** The protojson of `msg`: of an Any field of a type the client cannot
 * resolve, its type URL and bytes. */
function messageJson(msg: AnyMessage): Json {
  const desc = types.getMessage(msg.$typeName);
  if (desc === undefined) throw new Error(`no descriptor of ${msg.$typeName}`);
  const copy = clone(desc, msg as never) as unknown as Record<string, unknown>;
  const unresolved: Record<string, Json> = {};
  for (const f of desc.fields) {
    if (f.fieldKind !== 'message' || f.message.typeName !== 'google.protobuf.Any') continue;
    const any = copy[f.localName] as {typeUrl: string; value: Uint8Array} | undefined;
    if (any === undefined) continue;
    const typeName = any.typeUrl.slice(any.typeUrl.lastIndexOf('/') + 1);
    if (types.getMessage(typeName) === undefined) {
      unresolved[f.jsonName] = {'@type': any.typeUrl, value: base64Encode(any.value)};
      copy[f.localName] = undefined;
    }
  }
  const json = toJson(desc, copy as never, {registry: types}) as {[key: string]: Json};
  return {...json, ...unresolved};
}

/** A message as the transcript writes it. */
function answer(msg: AnyMessage): string {
  let text = dumps(messageJson(msg));
  const unknown = (msg as {$unknown?: {no: number}[]}).$unknown ?? [];
  const numbers = [...new Set(unknown.map(u => u.no))].sort((a, b) => a - b);
  if (numbers.length > 0) text += ` unknown=[${numbers.join(',')}]`;
  return text;
}

/** A failed call's result: gRPC's name of its code. */
function error(e: CallError): string {
  return `error ${e.code === 'canceled' ? 'cancelled' : e.code}`;
}

/** A status detail as the transcript writes it: its type URL, and its
 * JSON. */
function detail(d: GrpcDetail): string {
  if (d.$typeName === 'google.protobuf.Any') {
    const any = d as unknown as {typeUrl: string; value: Uint8Array};
    return `${any.typeUrl}${dumps({value: base64Encode(any.value)})}`;
  }
  return `type.googleapis.com/${d.$typeName}${dumps(messageJson(d))}`;
}

// --- The cases -----------------------------------------------------------------

async function echo(values: MessageInitShape<typeof ValuesSchema>): Promise<string> {
  return answer(await client.echo(values));
}

async function echoPresence(): Promise<string> {
  const got = await client.echo({defaults: {z: 0}});
  return `${answer(got)} n=${got.defaults?.n} s=${got.defaults?.s}`;
}

async function newerRoundtrip(): Promise<string> {
  const newer = await client.newer({});
  // The message as it was answered, unknown fields and all.
  return answer(await client.echo(newer));
}

async function inspect(): Promise<string> {
  const seen = await span('inspect', () =>
    plan.with('pro', () => client.inspect({}, {headers: {'x-conformance': 'yes'}})),
  );
  return `traceparent=${seen.traceparent} plan=${seen.plan} header=${seen.header}`;
}

async function fail(): Promise<string> {
  try {
    await client.fail({code: 5, message: 'nope', reason: 'why'});
  } catch (e) {
    if (!(e instanceof CallError)) throw e;
    const details = e.grpcDetails.map(detail);
    return `${error(e)} ${JSON.stringify(e.message)} details=[${details.join(',')}]`;
  }
  return 'no error';
}

async function stall(): Promise<string> {
  await client.stall({stallMs: 3000n}, {timeout: 300});
  return 'no error';
}

async function items(stream: AsyncIterable<Item>): Promise<string> {
  const got: string[] = [];
  try {
    for await (const item of stream) got.push(String(item.n));
    got.push('end');
  } catch (e) {
    if (!(e instanceof CallError)) throw e;
    got.push(error(e));
  }
  return got.join(' ');
}

async function* numbers(...ns: bigint[]): AsyncGenerator<MessageInitShape<typeof ItemSchema>> {
  // A message made with its schema, or its init.
  for (const n of ns) yield n % 2n === 0n ? create(ItemSchema, {n}) : {n};
}

async function sum(): Promise<string> {
  return String((await client.sum(numbers(1n, 2n, 3n, 4n))).n);
}

async function chat(): Promise<string> {
  // Each request waits for the answer to the one before.
  let answered = () => {};
  async function* requests(): AsyncGenerator<MessageInitShape<typeof ItemSchema>> {
    for (const n of [1n, 2n, 3n]) {
      yield {n};
      await new Promise<void>(resolve => (answered = resolve));
    }
  }
  const got: string[] = [];
  try {
    for await (const item of client.chat(requests())) {
      got.push(String(item.n));
      answered();
    }
    got.push('end');
  } catch (e) {
    if (!(e instanceof CallError)) throw e;
    got.push(error(e));
  }
  return got.join(' ');
}

async function large(): Promise<string> {
  return String((await client.echo({s: 'x'.repeat(262144)})).s.length);
}

async function unreachable(): Promise<string> {
  await client.echo({}, {timeout: 300});
  return 'no error';
}

/** Each case: its name, what it does, and whether it has a deadline. */
type Case = [string, () => Promise<string>, boolean];

function serverCases(): Case[] {
  return [
    [
      'echo.scalars',
      () =>
        echo({
          d: 1.5,
          f: -2.25,
          i64: 9007199254740993n,
          u64: 18446744073709551615n,
          s64: -9007199254740993n,
          x64: 18446744073709551614n,
          i32: -7,
          b: true,
          s: 'héllo ✓',
          raw: new Uint8Array([0x00, 0xff, 0x10]),
          color: Color.GREEN,
          opt: 0,
        }),
      false,
    ],
    [
      'echo.specials',
      () =>
        echo({
          d: NaN,
          f: Infinity,
          ds: [-Infinity, NaN, 0.5],
          byFlag: {true: 't', false: 'f'},
          byId: {'-1': 'm', '9007199254740993': 'big'},
        }),
      false,
    ],
    [
      'echo.collections',
      () =>
        echo({
          i64s: [1n, -1n, 9007199254740993n],
          colors: [Color.RED, Color.GREEN],
          items: [{n: 1n}, {}],
          byName: {a: 1n, b: -2n},
          itemByName: {x: {n: 3n}},
        }),
      false,
    ],
    ['echo.oneof_empty', () => echo({choice: {case: 'choiceRaw', value: new Uint8Array()}}), false],
    [
      'echo.wellknown',
      async () =>
        echo({
          at: {seconds: BigInt(Date.UTC(2026, 0, 2, 3, 4, 5) / 1000), nanos: 500_000_000},
          took: {seconds: 1n, nanos: 500_000_000},
          doc: {a: [1, 'x', null, true], b: {c: 'd'}},
          anyValue: {kind: {case: 'stringValue', value: 'v'}},
          list: {
            values: [
              {kind: {case: 'numberValue', value: 1}},
              {kind: {case: 'stringValue', value: 'two'}},
            ],
          },
          packed: anyPack(PackedSchema, create(PackedSchema, {note: 'p'})),
          mask: {paths: ['a.b', 'c']},
          maybeText: '',
          maybeI64: 9007199254740993n,
          maybeFlag: false,
          maybeRaw: new TextEncoder().encode('hi'),
          maybeD: 0.5,
        }),
      false,
    ],
    [
      'echo.names',
      () =>
        echo({
          names: {
            field: 'field',
            classmethod: 'classmethod',
            toString$: 'to_string',
            constructor$: 'constructor',
            valueOf$: 'value_of',
            type: 'type',
            self: 'self',
            from: 'from',
            async: 'async',
            func: 'func',
            default: 'default',
            none: 'none',
            string: 'string',
            reset: 'reset',
          },
        }),
      false,
    ],
    ['echo.presence', echoPresence, false],
    ['newer', async () => answer(await client.newer({})), false],
    ['newer.roundtrip', newerRoundtrip, false],
    ['inspect', inspect, false],
    ['fail', fail, false],
    ['stall', stall, true],
    ['count', () => items(client.count({n: 3n})), false],
    ['count.fail', () => items(client.count({n: 2n, failCode: 7}, {timeout: 10_000})), true],
    ['count.stall', () => items(client.count({n: 3n, stallMs: 3000n}, {timeout: 500})), true],
    ['sum', sum, false],
    ['chat', chat, false],
    ['large', large, false],
  ];
}

async function run([name, fn, deadline]: Case): Promise<string> {
  const start = performance.now();
  let result: string;
  try {
    result = await fn();
  } catch (e) {
    if (e instanceof CallError) {
      result = error(e);
    } else {
      console.error(e);
      result = `exception ${e instanceof Error ? `${e.name}: ${e.message}` : String(e)}`;
    }
  }
  const elapsed = performance.now() - start;
  if (deadline && elapsed > PROMPT) result = `too slow (${Math.round(elapsed)}ms)`;
  return `${name}: ${result}`;
}

/** Writes `line` to stdout, once it is written. */
function print(line: string): Promise<void> {
  return new Promise((resolve, reject) =>
    process.stdout.write(`${line}\n`, err => (err ? reject(err) : resolve())),
  );
}

const target = process.env['CONFORMANCE_TARGET'] ?? '';
const cases: Case[] = SERVERS.includes(target) ? serverCases() : [['echo', unreachable, true]];
for (const c of cases) await print(await run(c));
// A connection that never answered may still be open.
process.exit(0);
