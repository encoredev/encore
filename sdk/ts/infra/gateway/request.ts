import {AsyncLocalStorage} from 'node:async_hooks';
import type {SpanContext} from '@opentelemetry/api';
import {createTraceState, ROOT_CONTEXT} from '@opentelemetry/api';
import {parseTraceparent} from '../internal/otel/propagator';
import * as reqfields from '../internal/reqfields';
import {Field} from '../reqctx/mod';

/**
 * Native request view whose headers, query parameters, and cookies are loaded
 * into JavaScript lazily on read.
 * @internal
 */
export interface NativeView {
  readonly gateway: string;
  readonly service: string;
  readonly route: string;
  readonly method: string;
  readonly path: string;
  readonly host?: string | null;
  readonly clientIp?: string | null;
  readonly traceparent?: string | null;
  readonly tracestate?: string | null;
  /** Encoded Request Context fields set by earlier middleware. */
  readonly context?: readonly NativeField[] | null;
  pathParam(name: string): string | null | undefined;
  headerValues(name: string): string[];
  queryValues(name: string): string[];
  cookie(name: string): string | null | undefined;
}

/** Native response header view. @internal */
export interface NativeHeaders {
  values(name: string): string[];
}

/**
 * Bitmask flags identifying later middleware hooks that can be skipped with
 * {@link Request.skip}, combined with `|` (e.g.
 * `Hook.Response | Hook.Complete`). `onRequest` is omitted because it is the
 * hook that calls `skip`.
 */
export const Hook = {
  /** `onRequestBody`. */
  RequestBody: 1 << 1,
  /** `onResponse`. */
  Response: 1 << 2,
  /** `onResponseBody`. */
  ResponseBody: 1 << 3,
  /** `onComplete`. */
  Complete: 1 << 4,
} as const;

/** A {@link Hook} flag or bitwise-OR combination of flags. */
export type Hooks = number;

/** Allowed value type for request span attributes. */
export type AttributeValue = string | boolean | number;

/** Header mutation sent to the native gateway (op 0 = set, 1 = add, 2 = remove). @internal */
export interface HeaderEdit {
  op: number;
  name: string;
  value: string;
}

/** Encoded Request Context field passed across the native boundary (`null` clears it). @internal */
export interface NativeField {
  name: string;
  value?: string | null;
}

/** Span attribute passed across the native boundary. @internal */
export interface NativeAttribute {
  key: string;
  value: AttributeValue;
  integer: boolean;
}

const SET = 0;
const ADD = 1;
const REMOVE = 2;

/**
 * Reports whether a lowercase header name is reserved by Encore (internal
 * `x-encore-*` headers, trace context, HTTP framing, and CORS headers).
 * @internal
 */
export function isProtected(name: string): boolean {
  return (
    name.startsWith('x-encore-') ||
    name.startsWith('access-control-') ||
    PROTECTED.has(name)
  );
}

const PROTECTED = new Set([
  'traceparent',
  'tracestate',
  'content-length',
  'transfer-encoding',
  'connection',
  'keep-alive',
  'proxy-connection',
  'te',
  'trailer',
  'upgrade',
]);

/** Header values edited by a middleware, keyed by lowercase name. */
type Overrides = Map<string, string[]>;

function overridden(
  overrides: Overrides | undefined,
  op: number,
  name: string,
  value: string,
  current: string[],
): Overrides {
  const out = overrides ?? new Map();
  if (op === SET) out.set(name, [value]);
  else if (op === ADD) out.set(name, [...current, value]);
  else out.set(name, []);
  return out;
}

/** Per-middleware, per-request state shared across hooks. @internal */
export interface Lane {
  state: unknown;
}

/** Tracks whether an active timed hook (`onRequest` or `onResponse`) has expired. @internal */
export interface HookRun {
  expired: boolean;
}

/**
 * Tracks the currently running timed hook across async continuations so a
 * timed-out hook cannot mutate `Request.state` after the gateway has moved on.
 * @internal
 */
export const hookRuns = new AsyncLocalStorage<HookRun>();

/** Never aborts; used as the signal for untimed hooks. */
const NEVER = new AbortController().signal;

/**
 * Represents an incoming public request passed to a middleware's hooks. The
 * same instance is reused across all hooks of a single middleware for a given
 * request.
 *
 * Headers, query parameters, and cookies are read lazily and reflect edits
 * made by earlier middleware as well as this middleware. Internal `x-encore-*`
 * headers are never exposed. Mutating methods are only permitted inside
 * `onRequest` and throw if called elsewhere.
 */
export class Request {
  /** Identifier unique among currently in-flight requests. */
  readonly id: number;

  /** @internal */ readonly middleware: string;
  /** @internal */ readonly view: NativeView | undefined;
  /** @internal */ readonly lane: Lane;
  /** @internal */ overrides: Overrides | undefined;
  /** @internal */ deciding = false;
  /** @internal */ edits: HeaderEdit[] = [];
  /** @internal Encoded Request Context fields, mutated in place so active hook contexts see updates immediately. */
  readonly fields: Record<string, string> = {};
  /** @internal Field mutations queued for the native gateway. */
  fieldEdits: NativeField[] = [];
  /** @internal */ attributes: NativeAttribute[] = [];
  /** @internal */ skipped = 0;
  /** @internal */ hookSignal: AbortSignal = NEVER;

  /** @internal Created by Encore. */
  constructor(
    middleware: string,
    id: number,
    view: NativeView | undefined,
    lane: Lane,
  ) {
    this.middleware = middleware;
    this.id = id;
    this.view = view;
    this.lane = lane;
    for (const {name, value} of view?.context ?? []) {
      if (typeof value === 'string') this.fields[name] = value;
    }
  }

  /** Uppercase HTTP method (e.g. `"GET"`). */
  get method(): string {
    return this.view?.method ?? '';
  }

  /** Value of the client's `Host` header, if present. */
  get host(): string | undefined {
    return this.view?.host ?? undefined;
  }

  /** Raw request path as sent by the client (not percent-decoded, without query string). */
  get path(): string {
    return this.view?.path ?? '';
  }

  /** Target service name that the gateway routes this request to. */
  get service(): string {
    return this.view?.service ?? '';
  }

  /** Matched route template (e.g. `/users/{id}`). */
  get route(): string {
    return this.view?.route ?? '';
  }

  /** Client IP address observed by the gateway, if known. */
  get clientIp(): string | undefined {
    return this.view?.clientIp ?? undefined;
  }

  /**
   * Aborts when the current hook exceeds its timeout (`onRequest` and
   * `onResponse` only). Pass this signal to async operations such as `fetch`
   * so they cancel cleanly if the gateway moves on. Never aborts in other hooks.
   */
  get signal(): AbortSignal {
    return this.hookSignal;
  }

  /**
   * Returns the raw (non-percent-decoded) value of path parameter `name`, or
   * `undefined` if the matched route has no parameter with that name.
   */
  pathParam(name: string): string | undefined {
    return this.view?.pathParam(name) ?? undefined;
  }

  /**
   * Returns the first value of request header `name` (case-insensitive), or
   * `undefined` if absent. Reflects edits by earlier middleware and this hook.
   */
  header(name: string): string | undefined {
    return this.headerValues(name)[0];
  }

  /** Returns all values of request header `name` (case-insensitive) in order. */
  headerValues(name: string): string[] {
    const lower = name.toLowerCase();
    const edited = this.overrides?.get(lower);
    if (edited !== undefined) return [...edited];
    return this.view?.headerValues(lower) ?? [];
  }

  /**
   * Returns the first percent-decoded value of query parameter `name`, or
   * `undefined` if absent.
   */
  query(name: string): string | undefined {
    return this.queryValues(name)[0];
  }

  /** Returns all percent-decoded values of query parameter `name` in order. */
  queryValues(name: string): string[] {
    return this.view?.queryValues(name) ?? [];
  }

  /**
   * Returns the value of cookie `name` from the current `Cookie` headers, or
   * `undefined` if absent.
   */
  cookie(name: string): string | undefined {
    return this.view?.cookie(name) ?? undefined;
  }

  /**
   * Span context for this request at the gateway (parent of spans started by
   * hooks), or `undefined` if the request is not traced.
   */
  get spanContext(): SpanContext | undefined {
    const tp = this.view?.traceparent;
    if (!tp) return undefined;
    const sc = parseTraceparent(tp);
    if (sc && this.view?.tracestate) {
      sc.traceState = createTraceState(this.view.tracestate);
    }
    return sc;
  }

  private mustDecide(method: string): void {
    if (!this.deciding) {
      throw new Error(
        `middleware ${JSON.stringify(this.middleware)}: Request.${method} is only for onRequest`,
      );
    }
  }

  private edit(method: string, op: number, name: string, value: string): void {
    this.mustDecide(method);
    const lower = name.toLowerCase();
    if (isProtected(lower)) {
      throw new Error(
        `middleware ${JSON.stringify(this.middleware)}: Request.${method}(${JSON.stringify(name)}): ` +
          "the header is Encore's to set",
      );
    }
    const current = op === ADD ? this.headerValues(lower) : [];
    this.edits.push({op, name, value});
    this.overrides = overridden(this.overrides, op, lower, value, current);
  }

  /**
   * Sets request header `name` to `value`, replacing any existing values, for
   * downstream middleware and the target service. Only valid in `onRequest`.
   * Throws if `name` is reserved by Encore (`x-encore-*`, trace context,
   * HTTP framing, or CORS headers).
   */
  setHeader(name: string, value: string): void {
    this.edit('setHeader', SET, name, String(value));
  }

  /**
   * Appends `value` to request header `name` without removing existing values.
   * Only valid in `onRequest`; see {@link Request.setHeader}.
   */
  addHeader(name: string, value: string): void {
    this.edit('addHeader', ADD, name, String(value));
  }

  /**
   * Removes request header `name`. Only valid in `onRequest`; see
   * {@link Request.setHeader}.
   */
  delHeader(name: string): void {
    this.edit('delHeader', REMOVE, name, '');
  }

  /**
   * Attaches attributes to the gateway's request span (for example, a user or
   * tenant ID for trace search — never secrets). Only valid in `onRequest`.
   * Safe integers are recorded as integers; other numbers are recorded as floats.
   */
  setAttributes(attributes: Record<string, AttributeValue>): void {
    this.mustDecide('setAttributes');
    for (const [key, value] of Object.entries(attributes)) {
      switch (typeof value) {
        case 'string':
        case 'boolean':
          this.attributes.push({key, value, integer: false});
          break;
        case 'number':
          this.attributes.push({
            key,
            value,
            integer: Number.isSafeInteger(value),
          });
          break;
        default:
          throw new TypeError(
            `span attribute ${JSON.stringify(key)} has type ${typeof value}; ` +
              'expected a string, boolean, or number',
          );
      }
    }
  }

  /**
   * Skips the specified later `hooks` of this middleware for this request
   * (e.g. `req.skip(Hook.Response | Hook.Complete)`). Only valid in `onRequest`.
   */
  skip(hooks: Hooks): void {
    this.mustDecide('skip');
    if (!Number.isInteger(hooks) || hooks < 0 || hooks > 0xff) {
      throw new TypeError(
        'skip expects Hook flags (e.g. Hook.Response | Hook.Complete)',
      );
    }
    this.skipped |= hooks & ~1;
  }

  /**
   * Returns the current value of Request Context `field` for this request, or
   * `undefined` if unset. Hooks can equivalently call `field.get()`. In
   * `onComplete`, reflects the value as forwarded. Invalid JSON values are
   * treated as unset.
   */
  get<T>(field: Field<T>): T | undefined {
    checkField('get', field);
    return field.get(reqfields.withLiveFields(this.fields, ROOT_CONTEXT));
  }

  /**
   * Sets Request Context `field` to `value` for this request. Subsequent
   * middleware, the target service, downstream services called with the
   * request's context, and calls made by this hook afterward will read it via
   * `field.get()`.
   *
   * ```ts
   * export const currentUser = new Field<User>('user');
   *
   * class Auth implements gateway.Middleware {
   *   async onRequest(req: gateway.Request) {
   *     const user = await verify(req.header('authorization'), req.signal);
   *     if (user === undefined) {
   *       return gateway.reject(ErrCode.Unauthenticated, 'invalid token');
   *     }
   *     req.set(currentUser, user);
   *   }
   * }
   * ```
   *
   * Only valid in `onRequest`. Changes are applied only if `onRequest` lets
   * the request through; they are discarded if the hook fails or rejects.
   *
   * @throws TypeError If `value` cannot be serialized to JSON or `field` is
   * not a {@link Field}.
   * @throws RangeError If the encoded value exceeds the per-field limit (4 KiB,
   * or 1 KiB for fields with `pubsub` enabled) or pushes total request fields
   * past 8 KiB.
   */
  set<T>(field: Field<T>, value: T): void {
    this.mustDecide('set');
    checkField('set', field);
    const ctx = field.context(
      value,
      reqfields.withFields(this.fields, ROOT_CONTEXT),
    );
    const encoded = reqfields.current(ctx)[field.name]!;
    this.fields[field.name] = encoded;
    this.fieldEdits.push({name: field.name, value: encoded});
  }

  /**
   * Clears Request Context `field` for this request (including values set by
   * earlier middleware). Only valid in `onRequest`.
   */
  unset(field: Field<unknown>): void {
    this.mustDecide('unset');
    checkField('unset', field);
    delete this.fields[field.name];
    this.fieldEdits.push({name: field.name, value: null});
  }

  /**
   * Per-request state private to this middleware, shared across its hooks
   * (for example, saving an authenticated user in `onRequest` for `onComplete`
   * to record). Starts as `undefined` and is dropped when the request finishes.
   *
   * If `onRequest` or `onResponse` fails or times out, `state` reverts to its
   * reference before the hook ran. Because Encore does not deep-copy `state`,
   * assign a new object (e.g. `req.state = {...req.state, billed: true}`)
   * rather than mutating in place if the hook might fail later. Setting `state`
   * after a hook has timed out throws an error.
   */
  get state(): unknown {
    return this.lane.state;
  }

  set state(value: unknown) {
    if (hookRuns.getStore()?.expired) {
      throw new Error(
        `middleware ${JSON.stringify(this.middleware)}: cannot set Request.state after the hook timed out`,
      );
    }
    this.lane.state = value;
  }
}

function checkField(method: string, field: unknown): void {
  if (!(field instanceof Field)) {
    const what =
      field === null
        ? 'null'
        : typeof field === 'object'
          ? `a ${field.constructor?.name ?? 'object'}`
          : `a ${typeof field}`;
    throw new TypeError(
      `Request.${method} takes a Field of @encore.dev/sdk/reqctx, not ${what}`,
    );
  }
}

/**
 * Represents the HTTP response passed to `onResponse`. Headers are read lazily
 * and reflect edits made by downstream middleware as well as this middleware.
 */
export class Response {
  /** The HTTP status code. */
  readonly status: number;

  /** @internal */ readonly middleware: string;
  /** @internal */ readonly headers: NativeHeaders | undefined;
  /** @internal */ overrides: Overrides | undefined;
  /** @internal */ editing = false;
  /** @internal */ edits: HeaderEdit[] = [];

  /** @internal Created by Encore. */
  constructor(
    middleware: string,
    status: number,
    headers: NativeHeaders | undefined,
  ) {
    this.middleware = middleware;
    this.status = status;
    this.headers = headers;
  }

  /** Returns the first value of response header `name` (case-insensitive), or `undefined` if absent. */
  header(name: string): string | undefined {
    return this.headerValues(name)[0];
  }

  /** Returns all values of response header `name` (case-insensitive) in order. */
  headerValues(name: string): string[] {
    const lower = name.toLowerCase();
    const edited = this.overrides?.get(lower);
    if (edited !== undefined) return [...edited];
    return this.headers?.values(lower) ?? [];
  }

  private edit(method: string, op: number, name: string, value: string): void {
    if (!this.editing) {
      throw new Error(
        `middleware ${JSON.stringify(this.middleware)}: Response.${method} is only for onResponse`,
      );
    }
    const lower = name.toLowerCase();
    if (isProtected(lower)) {
      throw new Error(
        `middleware ${JSON.stringify(this.middleware)}: Response.${method}(${JSON.stringify(name)}): ` +
          "the header is Encore's to set",
      );
    }
    const current = op === ADD ? this.headerValues(lower) : [];
    this.edits.push({op, name, value});
    this.overrides = overridden(this.overrides, op, lower, value, current);
  }

  /**
   * Sets response header `name` to `value`, replacing any existing values,
   * before the response is sent to the client. Rejects the same reserved
   * headers as {@link Request.setHeader}.
   */
  setHeader(name: string, value: string): void {
    this.edit('setHeader', SET, name, String(value));
  }

  /** Appends `value` to response header `name`. */
  addHeader(name: string, value: string): void {
    this.edit('addHeader', ADD, name, String(value));
  }

  /** Removes response header `name`. */
  delHeader(name: string): void {
    this.edit('delHeader', REMOVE, name, '');
  }
}

/** Summary of a completed request passed to `onComplete`. */
export interface Completed {
  /** The request with its forwarded headers and the `state` stored by earlier hooks. */
  readonly request: Request;
  /** HTTP status code sent to the client, or `undefined` if no response was sent (e.g. client disconnected). */
  readonly status: number | undefined;
  /**
   * Name of the middleware that rejected the request, `"gateway"` if the
   * gateway rejected it (e.g. unexposed route), or `undefined` if the service
   * handled it.
   */
  readonly rejectedBy: string | undefined;
  /** Error message if the request failed due to a hook error or unreachable service. */
  readonly error: string | undefined;
  /** Timestamp when the gateway received the request. */
  readonly received: Date;
  /** Total time spent by the gateway handling the request, in milliseconds. */
  readonly durationMs: number;
  /** Time spent waiting for the upstream service, in milliseconds (if forwarded). */
  readonly upstreamDurationMs: number | undefined;
  /** Size of the request body in bytes. */
  readonly requestBodySize: number;
  /** Size of the response body in bytes. */
  readonly responseBodySize: number;
}
