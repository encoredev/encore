/**
 * The `fetch` of `@encore.dev/sdk/clients`, which sends the app's services
 * the trace and Request Context: apart from the module looking services up,
 * so what sends calls loads without the runtime, as a generated client
 * pointed at a mock server does.
 *
 * @module
 */

import {
  isSpanContextValid,
  ROOT_CONTEXT,
  SpanKind,
  SpanStatusCode,
  trace,
  TraceFlags,
  type Attributes,
  type Context,
  type Span,
} from '@opentelemetry/api';
import {activeContext} from './otel/context';
import {W3CPropagator} from './otel/propagator';
import {SDK_SCOPE} from './otel/scope';
import * as reqfields from './reqfields';
import {outgoingContext, outgoingContextIfKnown} from './testing/carry';

/**
 * The global `fetch`, carrying the trace and Request Context of the active
 * context to the app's services.
 *
 * A request for one of the app's services gets the active context's Request
 * Context fields, in place of any its headers carried. Unless it already
 * carries a `traceparent`, it gets the active trace context, using a child
 * CLIENT span if the active span is valid and sampled. A request to anything
 * else goes without Request Context headers, even those copied from a
 * request the service received.
 *
 * A request is for the app's services when its URL is at the origin of a
 * service URL that `service` of `@encore.dev/sdk/env` (or `serviceClient` of
 * `@encore.dev/sdk/clients`) returned in this process, as every service URL
 * is made from one.
 *
 * In a system test (`system` of `@encore.dev/sdk/testing`) a request also
 * carries the test it is made for: the test's id, as a Request Context
 * field, and the test's span where the context has none.
 *
 * A request made in a context with a trace or Request Context follows its
 * redirects here, rather than in the global `fetch`, so that each is sent
 * what its own URL is due: a redirect away from the app's services carries
 * no Request Context, nor the trace set for them, and one to them carries
 * the context's. It follows them by fetch's own rules for each status, and
 * its response's `url` and `redirected` say where it ended. A `Request`'s
 * body is streamed, not read first, so a 307 or 308 that would send it again
 * fails, as fetch's does for a streamed body.
 *
 * @example
 *  import {fetch} from "@encore.dev/sdk/clients";
 *  import {service} from "@encore.dev/sdk/env";
 *  const res = await fetch(`${service("orders").url}/orders/1`);
 */
export const fetch: typeof globalThis.fetch = wrapFetch();

/**
 * `base`, sending the trace and Request Context of the active context to the
 * app's services as {@link fetch} does: for a `fetch` of the app's own, as an
 * instrumented or retrying one. Without `base`, the global `fetch`, looked up
 * at each call.
 *
 * @example
 *  import {wrapFetch} from "@encore.dev/sdk/clients";
 *  const tracedFetch = wrapFetch(instrumentedFetch);
 */
export function wrapFetch(
  base?: typeof globalThis.fetch,
): typeof globalThis.fetch {
  const send = contextualFetch(base);
  return withMembersOfGlobalFetch(
    (input, init) => send(input, init),
    base ?? globalThis.fetch,
  );
}

/** A fetch that sends trace and Request Context to internal origins. */
export function contextualFetch(base?: typeof globalThis.fetch): Send {
  const send: Send = base ?? ((input, init) => globalThis.fetch(input, init));
  return async (input, init) => {
    const request = input instanceof Request ? input : undefined;
    const url = request?.url ?? String(input);
    const headers = new Headers(init?.headers ?? request?.headers);
    const ownTrace = headers.has('traceparent');
    const requestedMethod = init?.method ?? request?.method ?? 'GET';
    const method =
      typeof requestedMethod === 'string'
        ? requestedMethod.toUpperCase()
        : '_OTHER';
    const knownMethod = HTTP_METHODS.has(method);
    const call = prepareClientCall(
      url,
      headers,
      activeContext(),
      knownMethod ? method : 'HTTP',
      {'http.request.method': knownMethod ? method : '_OTHER'},
    );
    const {ctx, span} = call instanceof Promise ? await call : call;
    try {
      const redirect = init?.redirect ?? request?.redirect ?? 'follow';
      const res = await (hasContext(ctx) && redirect === 'follow'
        ? followRedirects(
            send,
            url,
            initOf(request, init),
            headers,
            ctx,
            ownTrace,
          )
        : send(input, {...init, headers}));
      if (span && res.status >= 100 && res.status <= 599) {
        span.setAttribute('http.response.status_code', res.status);
        if (res.status >= 400) span.setStatus({code: SpanStatusCode.ERROR});
      }
      return res;
    } catch (err) {
      span?.setStatus({code: SpanStatusCode.ERROR});
      throw err;
    } finally {
      span?.end();
    }
  };
}

const HTTP_METHODS = new Set([
  'CONNECT',
  'DELETE',
  'GET',
  'HEAD',
  'OPTIONS',
  'PATCH',
  'POST',
  'PUT',
  'QUERY',
  'TRACE',
]);

/** How a wrapped fetch sends each request. */
type Send = (
  input: string | URL | Request,
  init?: RequestInit,
) => Promise<Response>;

/** `fn` with the members `base` has besides its call, as Bun's global
 * `preconnect`, so it is a `typeof fetch` wherever the global is. */
function withMembersOfGlobalFetch(
  fn: (input: string | URL | Request, init?: RequestInit) => Promise<Response>,
  base: typeof globalThis.fetch,
): typeof globalThis.fetch {
  const global = base as unknown as Record<string, unknown>;
  const out = fn as unknown as Record<string, unknown>;
  for (const key of Object.getOwnPropertyNames(global)) {
    if (!(key in out)) out[key] = global[key];
  }
  return fn as unknown as typeof globalThis.fetch;
}

/** The origins of the base URLs looked up in this process: where the app's
 * services are reached. Every service URL is the egress endpoint's, or
 * locally the run proxy's, plus the service's path; nothing else is served
 * at either. */
const origins = new Set<string>();

/** Records a discovered origin for context propagation and client spans. */
export function recordOrigin(base: string): void {
  const origin = originOf(base);
  if (origin !== undefined) origins.add(origin);
}

const DEFAULT_PORTS: Record<string, string> = {'http:': '80', 'https:': '443'};

function parseUrl(url: string): URL | undefined {
  try {
    return new URL(url);
  } catch {
    return undefined;
  }
}

/** `url`'s scheme, host and port, with the scheme's default port when it
 * has none; `undefined` when it is not a URL. */
function originOf(url: string): string | undefined {
  const u = parseUrl(url);
  if (u === undefined) return undefined;
  if (u.hostname === '') return undefined;
  const port = u.port || DEFAULT_PORTS[u.protocol] || '';
  return `${u.protocol}//${u.hostname}:${port}`;
}

/**
 * Propagates trace and Request Context without starting a span. Strips
 * Request Context headers for external destinations.
 */
export function setContextHeaders(
  url: string,
  headers: Headers,
  ctx: Context,
): void {
  // As wrapFetch makes it: a system test's context with the test added.
  const outgoing = origins.has(originOf(url) ?? '')
    ? outgoingContext(ctx)
    : outgoingContextIfKnown(ctx);
  prepare(url, headers, outgoing);
}

interface ClientCall {
  ctx: Context;
  span?: Span;
}

/** Prepares one HTTP or gRPC call. Only its initial destination can start a
 * span. A system test's fallback parent is propagated but is not active. */
export function prepareClientCall(
  url: string,
  headers: Headers,
  active: Context,
  name: string,
  attributes: Attributes,
): ClientCall | Promise<ClientCall> {
  const internal = origins.has(originOf(url) ?? '');
  const ctx = internal
    ? outgoingContext(active)
    : outgoingContextIfKnown(active);
  const parent = trace.getSpan(active);
  const parentContext = parent?.spanContext();
  const prepared = (span?: Span): ClientCall => {
    const outgoing = span ? trace.setSpan(ctx, span) : ctx;
    prepare(url, headers, outgoing);
    return {ctx: outgoing, span};
  };
  if (
    internal &&
    !headers.has('traceparent') &&
    parent &&
    parentContext &&
    isSpanContextValid(parentContext) &&
    (parentContext.traceFlags & TraceFlags.SAMPLED) !== 0
  ) {
    // Request Context goes on the wire, not on the SDK span.
    return startClientSpan(
      name,
      attributes,
      trace.setSpan(ROOT_CONTEXT, parent),
    ).then(prepared);
  }
  return prepared();
}

async function startClientSpan(
  name: string,
  attributes: Attributes,
  ctx: Context,
): Promise<Span | undefined> {
  try {
    // Generated clients can run against mock servers without the runtime.
    const {tracerProvider} = await import('../otel');
    return tracerProvider()
      .getTracer(SDK_SCOPE)
      .startSpan(name, {kind: SpanKind.CLIENT, attributes}, ctx);
  } catch {
    // Telemetry must not fail the call. Propagate the original context.
    return undefined;
  }
}

const w3c = new W3CPropagator();
const setter = {set: (h: Headers, k: string, v: string) => h.set(k, v)};

/**
 * Sets the trace and Request Context of `ctx` on a request to `url`: drops
 * the Request Context headers it carried, then, when it is for one of the
 * app's services, sets the context's fields and, unless it carries one, its
 * `traceparent`.
 */
function prepare(url: string, headers: Headers, ctx: Context): void {
  if (!origins.has(originOf(url) ?? '')) {
    const stale: string[] = [];
    headers.forEach((_, name) => {
      if (name.toLowerCase().startsWith(reqfields.HEADER_PREFIX))
        stale.push(name);
    });
    for (const name of stale) headers.delete(name);
    return;
  }
  reqfields.toHeaders(headers, ctx);
  const span = trace.getSpanContext(ctx);
  if (!headers.has('traceparent') && span && isSpanContextValid(span)) {
    // A tracestate the request carried belongs to another trace's
    // traceparent: the span's own, with Encore's mark, replaces it.
    headers.delete('tracestate');
    w3c.inject(ctx, headers, setter);
  }
}

/** Whether `ctx` holds a trace or Request Context to send. */
function hasContext(ctx: Context): boolean {
  const span = trace.getSpanContext(ctx);
  return (
    (span !== undefined && isSpanContextValid(span)) ||
    Object.keys(reqfields.current(ctx)).length > 0
  );
}

/** The statuses a redirect is answered with. */
const REDIRECTS = new Set([301, 302, 303, 307, 308]);

/** As many redirects as fetch follows. */
const MAX_REDIRECTS = 20;

/** The headers that describe a body, dropped with it. */
const BODY_HEADERS = [
  'content-encoding',
  'content-language',
  'content-location',
  'content-type',
  'content-length',
];

/** The headers a redirect to another origin drops, as fetch does. */
const CREDENTIAL_HEADERS = ['authorization', 'cookie', 'proxy-authorization'];

/** `init` with what `request`, if any, says and `init` does not. Its body
 * is streamed, not read first: a redirect that would send it again fails, as
 * fetch's does for a streamed body. */
function initOf(
  request: Request | undefined,
  init: RequestInit | undefined,
): RequestInit {
  if (request === undefined) return {...init};
  const out: Record<string, unknown> = {
    method: request.method,
    signal: request.signal,
    credentials: request.credentials,
    keepalive: request.keepalive,
    body: init?.body === undefined ? request.body : undefined,
  };
  // The fetch policies a Request has where the runtime has them: Node's and
  // Bun's types disagree on which.
  const policies = request as unknown as Record<string, unknown>;
  for (const key of POLICIES) {
    if (policies[key] !== undefined) out[key] = policies[key];
  }
  // An option set to `undefined` is not given, as fetch takes it.
  for (const [key, value] of Object.entries(init ?? {})) {
    if (value !== undefined) out[key] = value;
  }
  return out as RequestInit;
}

/** The fetch policies of a Request a redirect followed here keeps. */
const POLICIES = ['cache', 'integrity', 'mode', 'referrer', 'referrerPolicy'];

/** `res`, the answer to the last of a request's redirects, at `url`, saying
 * so as fetch's own would. */
function redirected(res: Response, url: string): Response {
  return Object.defineProperties(res, {
    url: {value: url, enumerable: true},
    redirected: {value: true, enumerable: true},
  });
}

/**
 * Sends a request and follows the redirects it is answered with, as fetch's
 * `redirect: "follow"` does, preparing the headers of each for its own URL
 * in `ctx`, the context the call was made in. Unless `ownTrace`, the request
 * carried a `traceparent` of its own, the trace set for the app's services
 * is not sent on to anything else.
 */
async function followRedirects(
  send: Send,
  url: string,
  init: RequestInit,
  headers: Headers,
  ctx: Context,
  ownTrace: boolean,
): Promise<Response> {
  let method = (init.method ?? 'GET').toUpperCase();
  let body = init.body ?? null;
  for (let redirects = 0; ; redirects++) {
    const res = await send(url, {
      ...init,
      method,
      body,
      headers,
      redirect: 'manual',
      // Node sends a streamed body only half-duplex, and says so.
      ...(body instanceof ReadableStream ? {duplex: 'half'} : {}),
    } as RequestInit);
    const location = res.headers.get('location');
    if (!REDIRECTS.has(res.status) || location === null) {
      return redirects === 0 ? res : redirected(res, url);
    }
    if (redirects === MAX_REDIRECTS) {
      await res.body?.cancel();
      throw new TypeError(`fetch failed: more than ${MAX_REDIRECTS} redirects`);
    }
    const next = new URL(location, url).href;
    if (
      ((res.status === 301 || res.status === 302) && method === 'POST') ||
      (res.status === 303 && method !== 'GET' && method !== 'HEAD')
    ) {
      method = 'GET';
      body = null;
      for (const name of BODY_HEADERS) headers.delete(name);
    } else if (body instanceof ReadableStream) {
      await res.body?.cancel();
      throw new TypeError(
        'fetch failed: a redirect cannot send a streamed body again',
      );
    }
    if (originOf(next) !== originOf(url)) {
      for (const name of CREDENTIAL_HEADERS) headers.delete(name);
    }
    await res.body?.cancel();
    url = next;
    if (!ownTrace && !origins.has(originOf(url) ?? '')) {
      headers.delete('traceparent');
      headers.delete('tracestate');
    }
    prepare(url, headers, ctx);
  }
}
