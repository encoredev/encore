import type {Serve} from 'bun';
import {instrumentFetchHandler} from './http';

type Handler = (
  this: unknown,
  request: Request,
  ...args: unknown[]
) => Response | void | PromiseLike<Response | void>;

/**
 * Instruments the callable routes and fetch fallback of one Bun server.
 * Pass the returned options to Bun.serve (or server.reload). Does not mutate
 * the supplied options, patch Bun, or instrument static routes or WebSocket
 * messages. An upgrade handler may return without a Response.
 */
export function instrument<WebSocketData = undefined, R extends string = never>(
  options: Serve.Options<WebSocketData, R>,
): Serve.Options<WebSocketData, R> {
  const {fetch, routes} = options;
  return {
    ...options,
    ...(fetch && {fetch: instrumentFetchHandler(fetch)}),
    ...(routes && {
      routes: Object.fromEntries(
        Object.entries(routes).map(([path, route]: [string, unknown]) => [
          path,
          instrumentRoute(route),
        ]),
      ),
    }),
  } as Serve.Options<WebSocketData, R>;
}

function instrumentRoute(route: unknown): unknown {
  if (typeof route === 'function') {
    return instrumentFetchHandler(route as Handler);
  }
  if (route && typeof route === 'object' && !(route instanceof Response)) {
    const methods: [string, unknown][] = Object.entries(route);
    if (methods.some(([, handler]) => typeof handler === 'function')) {
      return Object.fromEntries(
        methods.map(([method, handler]) => [
          method,
          typeof handler === 'function'
            ? instrumentFetchHandler(handler as Handler)
            : handler,
        ]),
      );
    }
  }
  return route;
}
