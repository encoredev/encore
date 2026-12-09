import {SpanStatusCode, type Attributes, type Span} from '@opentelemetry/api';
import {tracerProvider} from '../otel';
import {SDK_SCOPE} from '../internal/otel/scope';

export {tracerProvider};
export {instrumentHTTP} from './http';

/** Attributes recorded on the span. Use bounded names; put IDs in attributes. */
export interface SpanOptions {
  attributes?: Attributes;
}

/**
 * Runs a callback with an Encore-owned span active, ending it on return or
 * promise settlement. Throws and rejections record an exception and ERROR
 * status, unless the callback already set OTel's final OK status.
 *
 * The helper owns completion: do not call `end()` in the callback. Synchronous
 * results and throws stay synchronous; PromiseLike results become Promises.
 * No OpenTelemetry globals are registered.
 */
export function span<T>(
  name: string,
  callback: (span: Span) => T,
): T extends PromiseLike<unknown> ? Promise<Awaited<T>> : T;
export function span<T>(
  name: string,
  options: SpanOptions,
  callback: (span: Span) => T,
): T extends PromiseLike<unknown> ? Promise<Awaited<T>> : T;
export function span<T>(
  name: string,
  options: SpanOptions | ((span: Span) => T),
  callback?: (span: Span) => T,
): T | Promise<Awaited<T>> {
  const fn = typeof options === 'function' ? options : callback!;
  return tracerProvider()
    .getTracer(SDK_SCOPE)
    .startActiveSpan(
      name,
      typeof options === 'function' ? {} : options,
      current => {
        const fail = (error: unknown) => {
          current.setStatus({code: SpanStatusCode.ERROR});
          try {
            current.recordException(
              error instanceof Error ? error : String(error),
            );
          } catch {
            current.recordException('Unserializable thrown value');
          }
          current.end();
        };
        try {
          const value = fn(current);
          const then =
            value !== null &&
            (typeof value === 'object' || typeof value === 'function')
              ? (value as unknown as {then?: unknown}).then
              : undefined;
          if (typeof then === 'function') {
            // Capture `then` once: a getter can throw or change between reads.
            return new Promise<unknown>((resolve, reject) => {
              then.call(value, resolve, reject);
            }).then(
              result => {
                current.end();
                return result as Awaited<T>;
              },
              error => {
                fail(error);
                throw error;
              },
            );
          }
          current.end();
          return value;
        } catch (error) {
          fail(error);
          throw error;
        }
      },
    );
}
