/**
 * Request Context: typed fields that propagate with a request across every
 * service it reaches, such as the authenticated user.
 *
 * Declare each field once in the app as a module-level `const` with a
 * string-literal name and a value type so Encore's parser can inspect it:
 *
 * ```ts
 * import {Field} from '@encore.dev/sdk/reqctx';
 *
 * export interface User {
 *   id: string;
 *   email: string;
 * }
 *
 * export const currentUser = new Field<User>('user', {pubsub: true});
 * ```
 *
 * Gateway middleware populates fields on incoming requests using
 * `req.set(currentUser, user)` (`@encore.dev/sdk/gateway`), and services read
 * them while handling requests:
 *
 * ```ts
 * const user = currentUser.get();
 * if (user === undefined) throw new Error('not signed in');
 * ```
 *
 * Services can also set or clear fields for a scoped block and any downstream
 * calls it makes:
 *
 * ```ts
 * await currentUser.with({id: 'system', email: ''}, () => fetchInvoices());
 * ```
 *
 * Other services (including those written in another language) can bind to a
 * field by name with `Field.named<User>('user')`.
 *
 * ## Propagation
 *
 * Fields are stored in the OpenTelemetry context alongside trace state, so they
 * automatically follow async execution across `await`, timers, and callbacks
 * (even without a global OpenTelemetry context manager).
 *
 * ## Security
 *
 * External clients cannot forge Request Context fields: Encore strips these
 * headers at application ingress and signs them between services, so services
 * can trust values they read as much as they trust other services in the app.
 *
 * ## Receiving and sending fields
 *
 * {@link extract} reads Request Context headers from an incoming request into a
 * context, and {@link Propagator} (composed into the global propagator) handles
 * this automatically for instrumented servers. {@link inject} writes context
 * fields onto outgoing request headers — use it only for calls to other Encore
 * services so internal context is never leaked to third parties. Pub/Sub
 * messages automatically carry any set fields declared with `pubsub: true` into
 * subscriber handlers.
 *
 * ## Size limits
 *
 * Each field is serialized as base64url-encoded JSON in its own header and must
 * stay small: at most 4 KiB per field (1 KiB for fields with `pubsub: true`)
 * and 8 KiB across all fields on a request. Exceeding these limits throws
 * immediately when setting the value rather than failing downstream.
 *
 * @module
 */
import type {Context} from '@opentelemetry/api';
import {sdkLogger} from '../internal/runtime/log';
import {activeContext, withContext} from '../internal/otel/context';
import * as reqfields from '../internal/reqfields';

const log = sdkLogger('@encore.dev/sdk/reqctx');

export type {
  HeaderSink,
  HeaderSource,
  HeadersLike,
} from '../internal/reqfields';

/**
 * Propagation and metadata options for a {@link Field}. Boolean and tag values
 * must be literals so Encore's parser can inspect them statically.
 */
export interface FieldConfig {
  /**
   * Propagate this field on Pub/Sub messages published while it is set, making
   * it available in subscriber handlers. Limits the encoded value to 1 KiB
   * (matching GCP Pub/Sub attribute limits).
   */
  pubsub?: boolean;
  /**
   * Attach this field's JSON value to spans started while it is set, under the
   * attribute `encore.ctx.<name>`. Useful for searchable identifiers such as
   * tenant IDs — never enable this for secrets.
   */
  trace?: boolean;
  /**
   * Static string-literal tags that classify the field for policy checks
   * (e.g. `{data: "pci"}`). Keys and values may contain lowercase letters,
   * digits, `_`, and `-`, up to 63 characters. Keys must start with a letter
   * and cannot start with the reserved prefix `encore`. At most 32 tags.
   */
  tags?: Record<string, string>;
}

/**
 * A typed Request Context field holding a JSON-serializable value of type `T`.
 *
 * Declare fields at module level (`new Field<User>("user")`). Encore extracts a
 * schema from `T` and validates cross-service `Field.named` bindings against
 * it. At runtime, values are decoded directly from JSON without custom
 * deserializers.
 */
export class Field<T> {
  /** The name this field was declared with. */
  readonly name: string;

  /**
   * Declares a Request Context field.
   *
   * @param name - Unique kebab-case field name (lowercase letters, digits, and
   * hyphens, starting with a letter and ending with a letter or digit). Must be
   * a string literal for Encore's parser.
   * @param cfg - Propagation and classification options.
   */
  constructor(name: string, cfg?: FieldConfig) {
    this.name = name;
    reqfields.declare(name, {
      pubsub: cfg?.pubsub === true,
      trace: cfg?.trace === true,
    });
  }

  /**
   * Binds to a field declared elsewhere in the app (including in another
   * language). Encore validates `T` against the declaration, and the bound
   * field inherits the declaration's `pubsub` and `trace` settings.
   */
  static named<T>(name: string): Field<T> {
    const field = Object.create(Field.prototype) as Field<T>;
    Object.defineProperty(field, 'name', {
      value: name,
      enumerable: true,
    });
    return field;
  }

  /**
   * Returns this field's value from `ctx` (or the active context if omitted),
   * or `undefined` if unset.
   *
   * Each call returns a freshly decoded value that the caller may safely
   * mutate. Invalid JSON values are treated as unset and logged once.
   */
  get(ctx?: Context): T | undefined {
    const value = reqfields.current(ctx ?? activeContext())[this.name];
    if (value === undefined) return undefined;
    try {
      return reqfields.decode(value) as T;
    } catch (err) {
      logUndecodable(this.name, err);
      return undefined;
    }
  }

  /**
   * Runs `fn` with this field set to `value` in the active context and returns
   * its result (or promise for async functions).
   *
   * @throws TypeError If `value` cannot be serialized to JSON (e.g. contains a
   * `bigint`, circular reference, or is `undefined`).
   * @throws RangeError If the encoded value exceeds the per-field limit (4 KiB,
   * or 1 KiB when `pubsub` is enabled) or pushes total request fields past
   * 8 KiB.
   */
  with<R>(value: T, fn: () => R): R {
    return withContext(this.context(value), fn);
  }

  /** Runs `fn` with this field cleared from the active context. */
  without<R>(fn: () => R): R {
    return withContext(this.contextWithout(), fn);
  }

  /**
   * Returns a copy of `ctx` (or the active context) with this field set to
   * `value`, for code passing OpenTelemetry contexts explicitly. Throws the
   * same errors as {@link Field.with}.
   */
  context(value: T, ctx?: Context): Context {
    let encoded: string;
    try {
      encoded = reqfields.encode(value);
    } catch (err) {
      throw new TypeError(
        `reqctx: field ${JSON.stringify(this.name)}: ${messageOf(err)}`,
        {cause: err},
      );
    }
    try {
      return reqfields.withValue(this.name, encoded, ctx ?? activeContext());
    } catch (err) {
      throw new RangeError(
        `reqctx: field ${JSON.stringify(this.name)}: the value ${messageOf(err)}`,
        {cause: err},
      );
    }
  }

  /** Returns a copy of `ctx` (or the active context) with this field removed. */
  contextWithout(ctx?: Context): Context {
    return reqfields.without(this.name, ctx ?? activeContext());
  }

  /** Returns `Field("name")`. */
  toString(): string {
    return `Field(${JSON.stringify(this.name)})`;
  }
}

/**
 * Extracts Request Context fields from incoming request `headers` into a copy
 * of `ctx` (or the active context). Each field the headers carry replaces the
 * value the context held for it; fields the context holds and the headers do
 * not carry are kept. Reads the first value of each field header
 * case-insensitively. Returns the base context unchanged if no fields are
 * present.
 */
export function extract(
  headers: reqfields.HeaderSource,
  ctx?: Context,
): Context {
  return reqfields.withFieldsOver(
    reqfields.fromHeaders(headers),
    ctx ?? activeContext(),
  );
}

/**
 * Writes the Request Context fields from `ctx` (or the active context) onto
 * outgoing request `headers`, replacing any existing field headers.
 *
 * Only call this for requests to other Encore services in the same app so
 * internal context is not sent to third parties.
 */
export function inject(headers: reqfields.HeaderSink, ctx?: Context): void {
  reqfields.toHeaders(headers, ctx ?? activeContext());
}

export {Propagator} from '../internal/reqfields';

function messageOf(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

const logged = new Set<string>();

function logUndecodable(name: string, err: unknown): void {
  if (logged.has(name)) return;
  logged.add(name);
  log.warn(
    `encore: cannot decode Request Context field ${JSON.stringify(name)}, so it reads as not set: ${messageOf(err)}`,
    {field: name},
  );
}
