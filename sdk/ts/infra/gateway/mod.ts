/**
 * Gateway middleware for authenticating, authorizing, rate-limiting, logging,
 * or metering public requests before they reach a service and after responses
 * return.
 *
 * A gateway with custom middleware is hosted by a service that includes a
 * `gateway` section in its `encore.service.json`. The section accepts the same
 * options as `encore.gateway.json` except `name`, since the gateway takes the
 * name of its hosting service:
 *
 * ```json
 * {
 *   "name": "edge",
 *   "lang": "typescript",
 *   "entry": "main.ts",
 *   "gateway": {}
 * }
 * ```
 *
 * Services route requests through the gateway with `api.expose` rules that
 * name it, such as `{"gateway": "edge", "path": "/users/{id}"}`. The gateway
 * section's own `expose` accepts the same rules, each naming a `service`
 * instead.
 *
 * The service's entry point serves the gateway with its middleware and nothing
 * else. Like any Encore service, it can declare its own secrets, caches,
 * databases, Pub/Sub topics, and configs, and call other services.
 *
 * ```typescript
 * import * as gateway from "@encore.dev/sdk/gateway";
 * import { ErrCode, match } from "@encore.dev/sdk/gateway";
 *
 * class Auth implements gateway.Middleware {
 *   match = match.pathPrefix("/api");
 *
 *   async onRequest(req: gateway.Request) {
 *     const user = await verify(req.header("authorization"), req.signal);
 *     if (user === undefined) {
 *       return gateway.reject(ErrCode.Unauthenticated, "invalid token");
 *     }
 *     req.setHeader("x-user-id", user.id);
 *     req.state = user;
 *   }
 * }
 *
 * await gateway.serve(new Auth());
 * ```
 *
 * ## Hooks
 *
 * A {@link Middleware} is invoked only for the hooks it defines:
 *
 * - `onRequest`: runs before the request is forwarded; can allow it through
 *   (optionally modified) or answer it directly.
 * - `onRequestBody` and `onResponseBody`: observe each chunk of the request or
 *   response body as it streams.
 * - `onResponse`: runs before the response is sent to the client; can edit
 *   response headers.
 * - `onComplete`: runs asynchronously after the request finishes; ideal for
 *   logging, metrics, or billing.
 *
 * Encore evaluates each middleware's `match` condition before dispatching to
 * JavaScript, so unmatched requests incur no JS overhead, and a middleware
 * that only defines `onComplete` adds no latency to the request path. Headers,
 * query parameters, and cookies are passed into JavaScript lazily when read.
 *
 * Middleware only sees public requests routed by the gateway. Service-to-service
 * calls, Pub/Sub pushes, and unexposed paths are handled internally by Encore,
 * as are CORS preflight requests (unless CORS is disabled via `"cors": false`,
 * in which case preflights are routed like any other request).
 *
 * ## Answering a request
 *
 * `onRequest` returns nothing (`void` / `undefined`) to allow the request
 * through, or returns or throws a {@link Rejection} to answer it immediately.
 * Use {@link reject} to respond with a standard Encore error, or {@link respond}
 * for any custom HTTP response (such as a redirect). Any other thrown error or
 * timeout fails the hook, and the middleware's `onError` policy decides what
 * happens next: `"failClosed"` rejects the request, while `"failOpen"` lets it
 * through.
 *
 * ## Request Context
 *
 * `onRequest` can populate Request Context fields (`@encore.dev/sdk/reqctx`)
 * with {@link Request.set}. Subsequent middleware, the target service, and
 * downstream services called with that request context can read them via
 * `field.get()`. Clients cannot forge Request Context fields. Every hook runs
 * inside its request's context and can read fields with either `field.get()`
 * or {@link Request.get} (in `onComplete`, reflecting the forwarded state).
 *
 * ## Concurrency
 *
 * Hooks run on the JavaScript event loop. For a single request, a middleware's
 * hooks execute sequentially in lifecycle order; hooks for different requests
 * run concurrently. Avoid blocking the event loop, as doing so stalls other
 * requests. `onRequest` and `onResponse` enforce `timeoutMs` and abort
 * {@link Request.signal} on expiry so awaited work can cancel cleanly.
 *
 * If JavaScript falls too far behind incoming traffic, the gateway rejects
 * hooks it cannot queue (handled according to `onError`) rather than buffering
 * requests unboundedly.
 *
 * While a hook executes, the request's trace context and Request Context are
 * active: newly created spans attach to the trace, `field.get()` reads the
 * request's fields, and outgoing service calls propagate both (including any
 * fields set so far in `onRequest`).
 *
 * @module
 */

import {RT} from '../internal/runtime/mod';
import * as napi from '../internal/runtime/napi/napi.cjs';
import {
  forceCleanupOnRepeat,
  hold,
  watchShutdownSignals,
} from '../internal/runtime/shutdown';
import {startSubscriptions} from '../pubsub/subscription';
import log from '../log';
import {GatewayError} from './errors';
import type {Middleware} from './middleware';
import {
  check,
  Dispatcher,
  spec,
  type GatewayNative,
  type Registered,
} from './serve';

export * as match from './match';
export type {Cond, Matcher} from './match';
export {
  ErrCode,
  GatewayError,
  Rejection,
  httpStatus,
  reject,
  respond,
  type Headers,
} from './errors';
export {Hook, Request, Response} from './request';
export type {AttributeValue, Completed, Hooks} from './request';
export type {Decision, ErrorPolicy, Middleware} from './middleware';

let served = false;

/** Returns the native gateway bindings loaded by the gateway runtime variant. */
function native(): GatewayNative {
  const n = napi as unknown as Partial<GatewayNative>;
  if (typeof n.gatewayServe !== 'function') {
    throw new GatewayError(
      'this process is not running the gateway variant of the Encore runtime: ' +
        'add a "gateway" section to encore.service.json so Encore starts it as a gateway ' +
        '(with ENCORE_GATEWAY_LISTEN set)',
    );
  }
  return n as GatewayNative;
}

/**
 * Starts serving the gateway hosted by this service with the given `middleware`
 * in order, running until Encore shuts the process down. Call this once at the
 * end of the service's entry point.
 *
 * On the first `SIGTERM`, the gateway stops accepting new connections while
 * draining in-flight hooks; a second `SIGTERM` accelerates shutdown. The
 * returned promise resolves after the gateway stops and all queued hooks have
 * finished, at which point Encore exits the process.
 *
 * Rejects with {@link GatewayError} if the process is not running as an Encore
 * gateway, if any middleware definition or matcher is invalid (such as a
 * duplicate name or invalid regex), or if `serve` has already been called.
 */
export async function serve(...middleware: Middleware[]): Promise<void> {
  const checked = check(middleware);
  const gw = native();
  if (served)
    throw new GatewayError('gateway.serve can only be called once per process');
  served = true;

  const mws = new Map<number, Registered>();
  let listen: string;
  const dispatcher = new Dispatcher(gw, mws);
  try {
    for (const reg of checked) mws.set(gw.gatewayRegister(spec(reg)), reg);
    // Encore cleans up the infrastructure the hooks use only once every hook
    // the gateway queued has been called.
    const held = hold();
    void dispatcher.closed
      .then(() => dispatcher.drained())
      .finally(() => held.release());
    try {
      listen = gw.gatewayServe(RT, events => {
        try {
          dispatcher.deliver(events);
        } catch (err) {
          log.error(err, 'failed to dispatch gateway middleware events');
        }
      });
    } catch (err) {
      held.release();
      throw err;
    }
  } catch (err) {
    throw new GatewayError(err instanceof Error ? err.message : String(err));
  }
  log.debug(`serving gateway on ${listen}`);
  watchShutdownSignals();
  startSubscriptions();
  forceCleanupOnRepeat('SIGTERM');

  await dispatcher.closed;
  await dispatcher.drained();
  const dropped = gw.gatewayDropped();
  if (dropped > 0) {
    log.warn(
      `dropped ${dropped} body chunks and completion events because middleware could not keep up`,
    );
  }
}
