import type {Rejection} from './errors';
import type {Matcher} from './match';
import type {Completed, Request, Response} from './request';

/**
 * Determines how the gateway handles an `onRequest` failure (an uncaught error
 * that is not a {@link Rejection}, or a timeout).
 *
 * - `"failClosed"` (default): rejects the request — returning 503 Service
 *   Unavailable if the hook timed out or could not be dispatched to JavaScript
 *   (allowing clients to retry), and 500 Internal Server Error otherwise. Use
 *   this for authentication or authorization middleware so failures never grant
 *   access.
 * - `"failOpen"`: lets the request through unmodified, as if the hook had
 *   succeeded. Use this for non-critical middleware such as a rate limiter
 *   backed by an unavailable store.
 */
export type ErrorPolicy = 'failClosed' | 'failOpen';

/**
 * Return value of `onRequest`: return nothing to allow the request through, or
 * a {@link Rejection} to answer it directly.
 */
export type Decision = void | undefined | Rejection;

/**
 * Middleware executed by the gateway on public requests before they reach a
 * service, as responses return, and after requests finish.
 *
 * Provide a plain object or class instance implementing only the hooks you
 * need; unimplemented hooks incur no overhead. A middleware runs only on
 * requests matching `match`. Middleware execute in the order passed to `serve`:
 * each `onRequest` sees headers written by earlier middleware, and `onResponse`
 * hooks run in reverse order only for middleware that let the request through.
 *
 * ```typescript
 * class RateLimit implements gateway.Middleware {
 *   constructor(readonly name: string, readonly match: gateway.Matcher) {}
 *   async onRequest(req: gateway.Request) { ... }
 * }
 * ```
 *
 * Before starting, `serve` validates every middleware: it must define at least
 * one hook, have unique kebab-case names, use valid settings, and not define
 * unrecognized `on[A-Z]*` properties (catching misspelled hook names).
 */
export interface Middleware {
  /**
   * Unique kebab-case identifier for this middleware, used in logs, traces,
   * and {@link Completed.rejectedBy}. Defaults to the class name in kebab-case
   * (e.g. `RateLimit` becomes `rate-limit`); required for plain objects.
   */
  readonly name?: string;

  /** Requests that trigger this middleware. Matches all requests when unset. */
  readonly match?: Matcher;

  /**
   * Maximum time in milliseconds allowed for `onRequest` and `onResponse`,
   * measured from when the gateway enqueues the hook. Defaults to 5000 ms.
   *
   * On expiry, {@link Request.signal} aborts, the gateway moves on without
   * waiting, and `onError` decides the outcome (`"failClosed"` responds with
   * 503). Hooks that expire before starting are skipped. When a hook fails or
   * times out, its header edits and Request Context changes are discarded, and
   * `state` reverts to its previous reference (see {@link Request.state}).
   */
  readonly timeoutMs?: number;

  /** How `onRequest` failures affect the request. Defaults to `"failClosed"`. */
  readonly onError?: ErrorPolicy;

  /**
   * Runs before the request is forwarded. May modify headers
   * ({@link Request.setHeader}), set Request Context fields
   * ({@link Request.set}) or span attributes ({@link Request.setAttributes}),
   * and skip later hooks ({@link Request.skip}).
   *
   * Return nothing to let the request through, or return/throw a
   * {@link Rejection} ({@link reject} or {@link respond}) to answer the client
   * immediately without calling later middleware or forwarding the request. Any
   * other error fails the hook and is handled according to `onError`.
   */
  onRequest?(req: Request): Decision | Promise<Decision>;

  /**
   * Observes each chunk of the request body as it is forwarded (`end` is `true`
   * on the final chunk). Forwarding does not wait on this hook; under heavy
   * load, excess chunks may be dropped and logged.
   */
  onRequestBody?(
    req: Request,
    chunk: Uint8Array,
    end: boolean,
  ): void | Promise<void>;

  /**
   * Runs with the response status and headers before they are sent to the
   * client. May modify response headers ({@link Response.setHeader}).
   */
  onResponse?(req: Request, resp: Response): void | Promise<void>;

  /**
   * Observes each chunk of the response body, behaving like `onRequestBody`.
   */
  onResponseBody?(
    req: Request,
    chunk: Uint8Array,
    end: boolean,
  ): void | Promise<void>;

  /**
   * Runs asynchronously after the request completes (once the client has
   * received the response or disconnected). Invoked for every matched request,
   * even those rejected by another middleware, making it ideal for logging,
   * metrics, or billing. Under heavy load, excess events may be dropped and
   * logged.
   */
  onComplete?(done: Completed): void | Promise<void>;
}

/** Supported middleware hook names. @internal */
export const HOOKS = [
  'onRequest',
  'onRequestBody',
  'onResponse',
  'onResponseBody',
  'onComplete',
] as const;

/** Union of supported middleware hook names. @internal */
export type HookName = (typeof HOOKS)[number];
