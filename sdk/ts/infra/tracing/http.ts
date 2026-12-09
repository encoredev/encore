import type {TextMapGetter} from '@opentelemetry/api';
import {withContext} from '../internal/otel/context';
import {
  recordHTTPError,
  recordHTTPStatus,
  startHTTPSpan,
} from '../internal/otel/http';

const headersGetter: TextMapGetter<Headers> = {
  keys: headers => Array.from(headers.keys()),
  get: (headers, key) => headers.get(key) ?? undefined,
};

/**
 * Wraps a Request handler with an active SERVER span and incoming trace and
 * Request Context fields. Preserves the receiver, extra arguments and Response.
 * No OpenTelemetry globals are registered.
 *
 * The span ends when the handler produces a Response, not when its streaming
 * body completes. Uses the deployed route template when it resolves; does not
 * infer routes from the Request.
 */
export function instrumentHTTP<This, Args extends unknown[]>(
  handler: (
    this: This,
    request: Request,
    ...args: Args
  ) => Response | PromiseLike<Response>,
): (this: This, request: Request, ...args: Args) => Promise<Response> {
  return instrumentFetchHandler(handler);
}

/** @internal */
export function instrumentFetchHandler<
  This,
  Args extends unknown[],
  Result extends Response | void,
>(
  handler: (
    this: This,
    request: Request,
    ...args: Args
  ) => Result | PromiseLike<Result>,
): (this: This, request: Request, ...args: Args) => Promise<Result> {
  return async function (this: This, request: Request, ...args: Args) {
    const {span, context} = startHTTPSpan(
      request.headers,
      headersGetter,
      request.method,
      new URL(request.url),
    );
    return withContext(context, async () => {
      try {
        const response = await handler.call(this, request, ...args);
        if (response) recordHTTPStatus(span, response.status);
        return response;
      } catch (error) {
        recordHTTPError(span, error);
        throw error;
      } finally {
        span.end();
      }
    });
  };
}
