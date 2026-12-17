/**
 * Request Context in its wire form, as the OpenTelemetry context holds it.
 *
 * A request's fields (ADR 0009) travel with the context of the code handling
 * it: each field's name, and its value as it travels, base64url (without
 * padding) of its JSON. They are kept in that form, so moving them costs
 * nothing; only reading one decodes it. Every field a request carries is kept
 * and sent on, those this process declares nothing about included, so a
 * service passes on the fields of the services it sits between.
 *
 * `@encore.dev/sdk/reqctx` reads and sets fields and takes them from and puts
 * them on requests; `pubsub` hands the runtime every field a message is
 * published with, and the runtime carries those declared with `pubsub`.
 *
 * How a field travels is its declaration's, wherever it is: the runtime
 * config lists every field the app declares ({@link configOf}).
 */
import {
  createContextKey,
  type Context,
  type TextMapGetter,
  type TextMapPropagator,
} from '@opentelemetry/api';
import {activeContext} from './otel/context';

/** The header a field travels in on a request, before its name. */
export const HEADER_PREFIX = 'x-encore-meta-ctx-';
/** The attribute a field travels in on a Pub/Sub message, before its name. */
export const ATTRIBUTE_PREFIX = 'encore_ctx_';
/** The span attribute a field declared with `trace` is, before its name. */
export const SPAN_ATTRIBUTE_PREFIX = 'encore.ctx.';
/** Encore's own field under test: the id of the test a request is made for. */
export const TEST_FIELD = 'encore-test';
/** The span attribute the test's id is, on every span of what it caused. */
export const TEST_ID_ATTRIBUTE = 'encore.test.id';

/** The most one field encodes to, in bytes. */
export const MAX_VALUE_SIZE = 4096;
/** The most a field declared with `pubsub` encodes to, in bytes: GCP
 * Pub/Sub's limit on an attribute's value. */
export const MAX_PUBSUB_VALUE_SIZE = 1024;
/** The most all of a request's fields encode to, in bytes. */
export const MAX_SIZE = 8192;

/** A context's fields: name to wire form. Never changed once in a context,
 * but those of a gateway hook's ({@link withLiveFields}). */
export type Fields = Readonly<Record<string, string>>;

const KEY = createContextKey('encore-request-context');

const NAME = /^[a-z](?:[a-z0-9-]{0,61}[a-z0-9])?$/;
const BASE64URL = /^[A-Za-z0-9_-]*$/;

/** How a field travels, as its declaration says. */
export interface Config {
  /** Carried on the Pub/Sub messages published with it set. */
  pubsub: boolean;
  /** Put on the spans started with it set. */
  trace: boolean;
}

const NONE: Config = {pubsub: false, trace: false};

/** The configs of the fields this process declares. */
const configs = new Map<string, Config>();

/** The configs the runtime config lists, memoised by name. */
const declared = new Map<string, Config | null>();
let lookup: ((name: string) => Config | null) | undefined;

/** Whether `name` can be a field's: what the parser lets a declaration
 * have, kebab-case, 1 to 63 lowercase letters, digits and hyphens, starting
 * with a letter and ending with a letter or digit. The parser checks the
 * declarations; this only keeps what a request or message carries to names a
 * field could have. */
export function validName(name: unknown): name is string {
  return typeof name === 'string' && NAME.test(name);
}

/** Records the config of the field `name`, declared in this process. */
export function declare(name: string, config: Config): void {
  configs.set(name, config);
}

/** Where {@link configOf} reads the runtime config's fields: set by the
 * runtime as it loads, so this module needs no native code. */
export function setDeclaredLookup(fn: (name: string) => Config | null): void {
  lookup = fn;
  declared.clear();
}

/**
 * The config of the field `name`, as the app declares it.
 *
 * The runtime config lists every field the app declares, so a field this
 * process only binds by name travels as declared. A field it does not list,
 * as without Encore's tooling, has the config this process declares it with,
 * or none.
 */
export function configOf(name: string): Config {
  if (lookup !== undefined) {
    let config = declared.get(name);
    if (config === undefined) {
      config = lookup(name);
      declared.set(name, config);
    }
    if (config !== null) return config;
  }
  return configs.get(name) ?? NONE;
}

/** The wire form of a JSON value. Throws a `TypeError` when it has none. */
export function encode(value: unknown): string {
  const json = JSON.stringify(value);
  if (json === undefined) {
    throw new TypeError(`a ${typeOf(value)} has no JSON form`);
  }
  return Buffer.from(json, 'utf8').toString('base64url');
}

function typeOf(value: unknown): string {
  return value === null ? 'null' : typeof value;
}

// A request can read the same field in many layers. Reuse primitives,
// but keep only the JSON text for objects and arrays so every caller
// gets its own mutable copy. Gateway hooks can change a live field.
type Decoded = {wire: string; value: unknown} | {wire: string; json: string};
const decoded = new WeakMap<Fields, Map<string, Decoded>>();
const utf8 = new TextDecoder('utf-8', {fatal: true});

/** Read a field without keeping its value alive beyond its context. */
export function read(fields: Fields, name: string): unknown {
  const wire = fields[name];
  if (wire === undefined) return undefined;
  let cache = decoded.get(fields);
  const entry = cache?.get(name);
  if (entry?.wire === wire) {
    return 'value' in entry ? entry.value : JSON.parse(entry.json);
  }
  const json = decodeText(wire);
  let value: unknown;
  try {
    value = JSON.parse(json);
  } catch {
    throw new Error('it is not valid JSON');
  }
  if (!cache) {
    cache = new Map();
    decoded.set(fields, cache);
  }
  cache.set(
    name,
    value !== null && typeof value === 'object' ? {wire, json} : {wire, value},
  );
  return value;
}

/**
 * The JSON text of a field's wire form. Throws when it is not base64url
 * without padding, or what that holds is not UTF-8. Says where it is wrong,
 * never what it holds: a field may hold who a request is made for.
 */
function decodeText(value: string): string {
  if (!BASE64URL.test(value) || value.length % 4 === 1) {
    throw new Error('it is not base64url without padding');
  }
  try {
    return utf8.decode(Buffer.from(value, 'base64url'));
  } catch {
    throw new Error('it is not UTF-8');
  }
}

/** The fields of `ctx`, or of the active context: name to wire form. */
export function current(ctx: Context = activeContext()): Fields {
  const fields = ctx.getValue(KEY);
  return isFields(fields) ? fields : {};
}

function isFields(value: unknown): value is Fields {
  return typeof value === 'object' && value !== null;
}

/** A copy of `ctx` holding exactly `fields`. */
export function withFields(
  fields: Record<string, string>,
  ctx: Context = activeContext(),
): Context {
  return ctx.setValue(KEY, Object.freeze({...fields}));
}

/**
 * A copy of `ctx` with each of `fields` set, over the value it had for it:
 * the fields `ctx` has and `fields` does not are kept. `ctx` itself without
 * any. The limits on size are checked where a field is set
 * ({@link withValue}), not here: fields read off the wire are taken as they
 * are.
 */
export function withFieldsOver(
  fields: Record<string, string>,
  ctx: Context = activeContext(),
): Context {
  if (Object.keys(fields).length === 0) return ctx;
  return withFields({...current(ctx), ...fields}, ctx);
}

/**
 * A copy of `ctx` holding `fields` itself, not a copy of them: a field set
 * in `fields` later shows in the context, and in every context made from
 * it, until one of those sets a field of its own. A gateway Middleware's
 * hook runs in one, so its calls carry what it has set on its request so
 * far.
 */
export function withLiveFields(
  fields: Record<string, string>,
  ctx: Context = activeContext(),
): Context {
  return ctx.setValue(KEY, fields);
}

/**
 * A copy of `ctx` with the field `name` set to `value`, a wire form.
 *
 * Throws a `RangeError`, saying what the value does, when it is bigger than
 * the field may be, or makes the fields bigger than a request's may be.
 */
export function withValue(
  name: string,
  value: string,
  ctx: Context = activeContext(),
): Context {
  if (value.length > MAX_VALUE_SIZE) {
    throw new RangeError(
      `encodes to ${value.length} bytes, more than the ${MAX_VALUE_SIZE} a field may`,
    );
  }
  if (configOf(name).pubsub && value.length > MAX_PUBSUB_VALUE_SIZE) {
    throw new RangeError(
      `encodes to ${value.length} bytes, more than the ${MAX_PUBSUB_VALUE_SIZE} ` +
        'a field carried on Pub/Sub messages may',
    );
  }
  const fields = {...current(ctx), [name]: value};
  const size = Object.values(fields).reduce((n, v) => n + v.length, 0);
  if (size > MAX_SIZE) {
    throw new RangeError(
      `makes the request's fields encode to ${size} bytes, more than the ${MAX_SIZE} they may`,
    );
  }
  return withFields(fields, ctx);
}

/** A copy of `ctx` without the field `name`. */
export function without(name: string, ctx: Context = activeContext()): Context {
  const fields = current(ctx);
  if (!Object.hasOwn(fields, name)) return ctx;
  const rest: Record<string, string> = {...fields};
  delete rest[name];
  return withFields(rest, ctx);
}

/** The field the header `name` carries, if it carries one. */
export function headerField(name: string): string | undefined {
  const lowered = name.toLowerCase();
  if (!lowered.startsWith(HEADER_PREFIX)) return undefined;
  const field = lowered.slice(HEADER_PREFIX.length);
  return validName(field) ? field : undefined;
}

/** A fetch `Headers`, or anything with its methods. */
export interface HeadersLike {
  get(name: string): string | null;
  set(name: string, value: string): void;
  delete(name: string): void;
  forEach(fn: (value: string, name: string) => void): void;
}

/** A request's headers: a fetch `Headers`, Node's `IncomingHttpHeaders`, or
 * a plain record. */
export type HeaderSource =
  | HeadersLike
  | Readonly<Record<string, string | readonly string[] | undefined>>;

/** An outbound request's headers: a fetch `Headers`, or a plain record. */
export type HeaderSink = HeadersLike | Record<string, string | string[]>;

function isHeadersLike(headers: object): headers is HeadersLike {
  return (
    typeof (headers as HeadersLike).forEach === 'function' &&
    typeof (headers as HeadersLike).get === 'function'
  );
}

/** The fields a request's headers carry: the first value of each, under a
 * name in any case. */
export function fromHeaders(headers: HeaderSource): Record<string, string> {
  const fields: Record<string, string> = {};
  const take = (
    name: string,
    value: string | readonly string[] | undefined,
  ) => {
    const field = headerField(name);
    if (field === undefined || Object.hasOwn(fields, field)) return;
    // Fetch joins a repeated header's values with ", ".
    const first = typeof value === 'string' ? value.split(',')[0] : value?.[0];
    if (first !== undefined) fields[field] = first.trim();
  };
  if (isHeadersLike(headers)) {
    headers.forEach((value, name) => take(name, value));
  } else {
    for (const [name, value] of Object.entries(headers)) take(name, value);
  }
  return fields;
}

/** Sets the fields of `ctx` on a request's headers, in place of any it
 * carried. */
export function toHeaders(headers: HeaderSink, ctx: Context): void {
  const fields = current(ctx);
  if (isHeadersLike(headers)) {
    const stale: string[] = [];
    headers.forEach((_, name) => {
      if (name.toLowerCase().startsWith(HEADER_PREFIX)) stale.push(name);
    });
    for (const name of stale) headers.delete(name);
    for (const [name, value] of Object.entries(fields)) {
      headers.set(HEADER_PREFIX + name, value);
    }
    return;
  }
  for (const name of Object.keys(headers)) {
    if (name.toLowerCase().startsWith(HEADER_PREFIX)) delete headers[name];
  }
  for (const [name, value] of Object.entries(fields)) {
    headers[HEADER_PREFIX + name] = value;
  }
}

/** Whether the message attribute `key` carries a field. */
export function isAttribute(key: string): boolean {
  return key.startsWith(ATTRIBUTE_PREFIX);
}

/**
 * `attributes`, with the fields of `ctx` in place of any field attributes
 * they had: every field `ctx` holds. The runtime publishes the message with
 * those the app declares with `pubsub`, and leaves the rest off it.
 */
export function messageAttributes(
  attributes: Record<string, string> | undefined,
  ctx: Context = activeContext(),
): Record<string, string> | undefined {
  const fields = current(ctx);
  const names = Object.keys(fields);
  if (names.length === 0 && attributes === undefined) return undefined;
  const out: Record<string, string> = {};
  for (const [key, value] of Object.entries(attributes ?? {})) {
    if (!isAttribute(key)) out[key] = value;
  }
  for (const name of names) out[ATTRIBUTE_PREFIX + name] = fields[name]!;
  return out;
}

/**
 * The fields a delivered message carries, and its other attributes.
 *
 * A message's attributes are its publisher's to write, and nothing signs
 * them: the runtime hands a handler only those of fields the app declares
 * with `pubsub`, and of those only ones under a valid name and within their
 * limit are taken, so a forged attribute can at most claim a field the app
 * chose to carry on messages.
 */
export function fromMessageAttributes(attributes: Record<string, string>): {
  fields: Record<string, string>;
  rest: Record<string, string>;
} {
  const fields: Record<string, string> = {};
  const rest: Record<string, string> = {};
  for (const [key, value] of Object.entries(attributes)) {
    if (!isAttribute(key)) {
      rest[key] = value;
      continue;
    }
    const name = key.slice(ATTRIBUTE_PREFIX.length);
    if (validName(name) && value.length <= MAX_PUBSUB_VALUE_SIZE) {
      fields[name] = value;
    }
  }
  return {fields, rest};
}

/**
 * The span attributes of the fields of `ctx` declared with `trace`: each
 * `encore.ctx.<name>`, the value's JSON, as a string. Encore's own field
 * under test is `encore.test.id`, the test's id as it is: one name and one
 * form, whichever SDK's process records the span, is what a test's spans are
 * found by.
 */
export function spanAttributes(ctx: Context): Record<string, string> {
  const out: Record<string, string> = {};
  for (const [name, value] of Object.entries(current(ctx))) {
    if (!configOf(name).trace || !BASE64URL.test(value)) continue;
    const json = Buffer.from(value, 'base64url').toString('utf8');
    if (name === TEST_FIELD) {
      const id = testId(json);
      if (id !== undefined) out[TEST_ID_ATTRIBUTE] = id;
      continue;
    }
    out[SPAN_ATTRIBUTE_PREFIX + name] = json;
  }
  return out;
}

/** The test's id the field under test holds: its JSON is a string's. */
function testId(json: string): string | undefined {
  try {
    const id: unknown = JSON.parse(json);
    return typeof id === 'string' ? id : undefined;
  } catch {
    return undefined;
  }
}

/**
 * An OpenTelemetry propagator that extracts the fields a request carries into
 * its context, and injects none. The propagator `run` and `start` register
 * as the global one, when the app has registered none, includes it. Compose it
 * into a global propagator of the app's own, so a server instrumented for
 * tracing has them:
 *
 * ```ts
 * propagation.setGlobalPropagator(
 *   new CompositePropagator({
 *     propagators: [new W3CTraceContextPropagator(), new reqctx.Propagator()],
 *   }),
 * );
 * ```
 *
 * It never injects: an instrumented client sends whatever the global
 * propagator injects to whatever it calls, the app's own services or not, so
 * fields are sent only where the app asks. Send them to the app's services
 * with `reqctx.inject`.
 */
export class Propagator implements TextMapPropagator {
  /**
   * `ctx` with each field `carrier` carries set, over the value `ctx` had for
   * it. The fields `ctx` has and `carrier` does not carry are kept.
   */
  extract(ctx: Context, carrier: unknown, getter: TextMapGetter): Context {
    const fields: Record<string, string> = {};
    for (const key of getter.keys(carrier)) {
      const name = headerField(key);
      if (name === undefined || Object.hasOwn(fields, name)) continue;
      const value = getter.get(carrier, key);
      const first = Array.isArray(value) ? value[0] : value;
      if (typeof first === 'string') fields[name] = first;
    }
    return withFieldsOver(fields, ctx);
  }

  /** Injects nothing: see the class's documentation. */
  inject(): void {}

  /** None: {@link inject} sets nothing. */
  fields(): string[] {
    return [];
  }
}
