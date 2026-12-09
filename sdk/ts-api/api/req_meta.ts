import {createContextKey, type Context} from '@opentelemetry/api';
import {activeContext} from '@encore.dev/sdk/internal/otel/context';
import type {Method} from './api';

/** Describes the endpoint handling an API call. */
export interface APIDesc {
  /** Name of the service that owns the endpoint. */
  service: string;
  /** Name of the endpoint. */
  endpoint: string;
  /** Whether this is a raw endpoint. */
  raw: boolean;
  /** Key/value tags effective on the endpoint (domain -> service -> endpoint). */
  tags: Readonly<Record<string, string>>;
}

/** Incoming trace context attached to the request. */
export interface TraceData {
  /** Trace ID (32 lowercase hex characters). */
  traceId: string;
  /** Parent span ID (16 lowercase hex characters). */
  spanId: string;
}

/** Metadata for the API call currently being handled. */
export interface APICallMeta {
  type: 'api-call';
  /** The matched endpoint. */
  api: APIDesc;
  /** HTTP request method. */
  method: Method;
  /** Request path without the query string (e.g. `/users/5`). */
  path: string;
  /** Request path including the query string (e.g. `/users/5?fields=name`). */
  pathAndQuery: string;
  /** Matched path parameters keyed by name (e.g. `{ id: "5" }`). */
  pathParams: Record<string, string>;
  /** Lowercased request headers; repeated headers are stored as string arrays. */
  headers: Record<string, string | string[]>;
  /** Decoded request payload for typed endpoints. */
  parsedPayload?: Record<string, any>;
  /** Data attached by middleware via `MiddlewareRequest.data`. */
  middlewareData?: Record<string, any>;
  /** Trace context from the incoming request, if present. */
  trace?: TraceData;
}

/** Context key storing the active API call metadata. */
const KEY = createContextKey('encore.dev/api.call');

/** Returns a copy of `ctx` with `meta` stored as the active API call. */
export function withCall(ctx: Context, meta: APICallMeta): Context {
  return ctx.setValue(KEY, meta);
}

/**
 * Returns metadata for the API call currently being handled within a
 * `@encore.dev/framework` handler or middleware, or `undefined` outside of one.
 * (Pub/Sub handlers receive their message directly, with Request Context fields
 * available in the active context.)
 */
export function currentRequest(): APICallMeta | undefined {
  return activeContext().getValue(KEY) as APICallMeta | undefined;
}
