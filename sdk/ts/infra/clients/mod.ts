/**
 * Calling other services within your Encore application.
 *
 * {@link serviceClient} creates a client for a target service whose `fetch` method
 * accepts service-relative paths:
 *
 * ```ts
 * import {serviceClient} from '@encore.dev/sdk/clients';
 *
 * const billing = serviceClient('billing');
 *
 * export async function invoices(): Promise<Invoice[]> {
 *   const res = await billing.fetch('/invoices?limit=10');
 *   if (!res.ok) throw new Error(`billing: ${res.status}`);
 *   return res.json();
 * }
 * ```
 *
 * Calls made with {@link serviceClient} or this module's {@link fetch} automatically
 * propagate the active trace context and Request Context
 * (`@encore.dev/sdk/reqctx`) to other services in the app. Requests to external
 * URLs never receive Request Context headers so internal context is not leaked
 * to third parties. Pass {@link fetch} to any HTTP library or generated client
 * that accepts a custom fetch implementation.
 *
 * ## Generated clients
 *
 * When a service lists another service in `encore.service.json` under
 * `clients`, Encore generates typed clients under `encore_gen/clients` (one
 * module per service and API). Each endpoint is exported as a plain function,
 * so no manual client setup is needed:
 *
 * ```ts
 * import {catalog} from "./encore_gen/clients/index.js";
 *
 * const product = await catalog.openapi.getProduct("xyz");
 * const users = await catalog.openapi.listUsers({limit: 10});
 * const stuff = await catalog.grpc.stuffService.doStuff({});
 * ```
 *
 * Importing the top-level index is lightweight — gRPC clients lazily load
 * connect-es on their first call. You can also deep-import a single API:
 * `import * as openapi from "./encore_gen/clients/catalog/openapi.js"`.
 *
 * gRPC clients use protobuf-es messages generated in `encore_gen/protos` (one
 * module per `.proto` file, shared across all clients of the service). Calls
 * accept either a message instance or a plain init object (like protobuf-es's
 * `create`) and return a message:
 *
 * ```ts
 * import {create} from "@bufbuild/protobuf";
 * import {anyPack} from "@bufbuild/protobuf/wkt";
 * import {NoteSchema} from "./encore_gen/protos/catalog/v1/catalog_pb.js";
 *
 * const note = anyPack(NoteSchema, create(NoteSchema, {text: "hi"}));
 * const stuff = await catalog.grpc.stuffService.doStuff({id: "x", note});
 * ```
 *
 * ## Error handling
 *
 * Failed generated calls throw a {@link CallError} regardless of protocol. Its
 * `code` reflects the callee's response and is not automatically forwarded to
 * your own callers — an uncaught `CallError` in an `@encore.dev/framework`
 * handler becomes an internal error just like any non-`APIError` exception.
 * Convert it explicitly when appropriate, or use {@link unlessNotFound} to turn
 * `not_found` errors into `undefined`:
 *
 * ```ts
 * import {APIError} from "@encore.dev/framework";
 * import {CallError, unlessNotFound} from "@encore.dev/sdk/clients";
 *
 * try {
 *   await catalog.openapi.deleteProduct("xyz");
 * } catch (err) {
 *   if (err instanceof CallError && err.code === "not_found") {
 *     throw APIError.notFound("no such product");
 *   }
 *   throw err; // internal
 * }
 *
 * const product = await unlessNotFound(catalog.openapi.getProduct("xyz"));
 * ```
 *
 * ## Options and transport
 *
 * Every generated call accepts {@link CallOptions} (per-call `timeout` in
 * milliseconds, extra `headers`, and an `AbortSignal`), which override client
 * defaults. Construct a module's `Client` with {@link ClientOptions} to share
 * settings across calls:
 *
 * ```ts
 * const fresh = await catalog.openapi.getProduct("xyz", {timeout: 2_000});
 * const slow = new catalog.openapi.Client({timeout: 10_000});
 * const mocked = new catalog.openapi.Client({baseUrl: mockServer.url});
 * ```
 *
 * HTTP generated clients use this module's {@link fetch}, propagating traces
 * and Request Context automatically. gRPC clients speak gRPC over HTTP/2
 * (h2c for `http://`, TLS for `https://`), sharing one connection per base URL
 * and propagating traces and Request Context the same way; gRPC status details
 * are exposed on {@link CallError.grpcDetails}. Client instances hold only
 * configuration, so creating one is cheap and requires no cleanup.
 *
 * Manual and generated HTTP calls (including OpenAPI and GraphQL), and
 * generated gRPC calls, record one caller-side OpenTelemetry CLIENT span
 * under `encore.sdk` when the initial origin is discovered by Encore, the
 * active parent is valid and sampled, and no `traceparent` was supplied.
 * The call sends the child span's `traceparent` and preserves `tracestate`.
 * The discovered origin gates instrumentation and propagation. SDK client
 * spans do not identify the destination Encore service.
 * Request Context fields are sent but not recorded on the SDK span.
 * HTTP spans end at response headers. Unary gRPC spans end when the call
 * settles. `encore.grpc.status_code` records a known wire status; OK is
 * recorded only from response trailers. For gRPC streams, the SDK ends
 * the span when it reads the end of the response or encounters an error. A remote reset can leave the span open while the
 * reader is paused; local cancellation or a deadline can end it without
 * another read.
 *
 * ## Streams
 *
 * A generated client of an `@encore.dev/framework` service has a function per
 * stream endpoint, which connects to it: a {@link StreamInOut}, {@link StreamIn}
 * or {@link StreamOut}, by the direction its messages go for the client. Under
 * Node they need the `ws` package. A `timeout` limits connecting alone; abort
 * the `signal` or close the stream to end it. A stream that fails throws a
 * {@link CallError}.
 *
 * ```ts
 * const chat = await rooms.api.chat("lobby", {name: "ada"});
 * await chat.send({text: "hi"});
 * for await (const msg of chat) console.log(msg.text);
 * ```
 *
 * ## Static dependencies and testing
 *
 * Calling {@link serviceClient} (or `service` of `@encore.dev/sdk/env`, which
 * describes a service and its base URL) registers a static dependency from
 * the calling service to the target service. Therefore, the service name must
 * be a string literal, the function must be called directly (not aliased or
 * passed around), and the call must occur inside a service.
 *
 * Under `encore test` (unit tests), no other services are running; service
 * calls receive `501 Not Implemented` identifying the target service and path
 * so you can mock them. In system tests (`system` from
 * `@encore.dev/sdk/testing`), calls reach real services, which start on demand.
 *
 * @module
 */

import * as env from '../env/mod';
import {contextualFetch} from '../internal/fetch';

export {fetch, wrapFetch} from '../internal/fetch';
export {
  CallError,
  ResponseInfo,
  httpStatus,
  isErrCode,
  unlessNotFound,
  type CallOptions,
  type ClientOptions,
  type ErrCode,
  type GraphQLError,
  type GrpcDetail,
} from '../internal/clients/call';
export type {
  StreamIn,
  StreamInOut,
  StreamOut,
} from '../internal/clients/stream';

/** HTTP client scoped to a single Encore service. */
export interface ServiceClient {
  /**
   * Base URL of the target service without a trailing slash (the same as
   * `service(name).url` of `@encore.dev/sdk/env`).
   */
  readonly baseUrl: string;
  /**
   * Calls the service using this module's {@link fetch}. Relative `path` values
   * are joined to `baseUrl` with a single `/` (so `'/invoices'` and
   * `'invoices'` are equivalent); absolute URLs are used as-is.
   */
  fetch(path: string, init?: RequestInit): Promise<Response>;
}

const serviceFetch = contextualFetch();

/**
 * Returns a {@link ServiceClient} for `service` whose `fetch` accepts
 * service-relative paths and propagates the active trace and Request Context.
 *
 * Registers a static dependency on `service`, so the name must be a string
 * literal and the function must be called directly inside a service. Throws
 * if `service` is unknown to this process.
 *
 * @example
 *  import {serviceClient} from "@encore.dev/sdk/clients";
 *  const orders = serviceClient("orders");
 *  const res = await orders.fetch("/orders/1");
 */
export function serviceClient(service: string): ServiceClient {
  const base = env.service(service).url;
  return {
    baseUrl: base,
    fetch(path, init) {
      if (/^[a-z][a-z0-9+.-]*:/i.test(path)) return serviceFetch(path, init);
      return serviceFetch(`${base}/${path.replace(/^\/+/, '')}`, init);
    },
  };
}
