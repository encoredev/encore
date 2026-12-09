import type {Context, TextMapGetter} from '@opentelemetry/api';
import {errorMonitor, type EventEmitter} from 'node:events';
import type {
  IncomingHttpHeaders,
  IncomingMessage,
  Server,
  ServerResponse,
} from 'node:http';
import type {
  Http2Server,
  Http2ServerRequest,
  Http2ServerResponse,
} from 'node:http2';
import {withContext} from '../internal/otel/context';
import {
  recordHTTPConnectionClosed,
  recordHTTPError,
  recordHTTPStatus,
  startHTTPSpan,
} from '../internal/otel/http';

const headersGetter: TextMapGetter<IncomingHttpHeaders> = {
  keys: headers => Object.keys(headers),
  get: (headers, key) => headers[key.toLowerCase()],
};

/**
 * Traces a native Node HTTP/1.1 or HTTP/2 listener through response
 * completion. Preserves the receiver, request and response without consuming
 * bodies. Synchronous results stay synchronous; PromiseLike results become
 * Promises. The application owns error handling and error responses.
 */
export function instrumentHTTP<
  This = Server | Http2Server,
  Req extends IncomingMessage | Http2ServerRequest = IncomingMessage,
  Res extends ServerResponse | Http2ServerResponse = ServerResponse,
  Result = void,
>(
  handler: (this: This, request: Req, response: Res) => Result,
): (
  this: This,
  request: Req,
  response: Res,
) => Result extends PromiseLike<unknown> ? Promise<Awaited<Result>> : Result {
  return function (this: This, request, response) {
    const url = requestURL(request);
    const {span, context} = startHTTPSpan(
      request.headers,
      headersGetter,
      request.method || '',
      url,
      request.url ?? '/',
    );
    const restoreRequest = bindEmitter(request, context);
    const restoreResponse = bindEmitter(response, context);
    let ended = false;
    const end = (record: () => void) => {
      if (ended) return;
      ended = true;
      response.removeListener('finish', finish);
      response.removeListener('close', close);
      response.removeListener(errorMonitor, fail);
      restoreRequest();
      restoreResponse();
      try {
        if (response.headersSent) recordHTTPStatus(span, response.statusCode);
        record();
      } finally {
        span.end();
      }
    };
    const finish = () => end(() => recordHTTPStatus(span, response.statusCode));
    const close = () => {
      if (response.writableFinished) finish();
      else end(() => recordHTTPConnectionClosed(span));
    };
    const fail = (error: unknown) => end(() => recordHTTPError(span, error));
    response.once('finish', finish);
    response.once('close', close);
    response.once(errorMonitor, fail);
    if (response.writableFinished) finish();
    else if (response.destroyed) close();

    return withContext(context, () => {
      try {
        const result = handler.call(this, request, response);
        if (
          result !== null &&
          (typeof result === 'object' || typeof result === 'function')
        ) {
          const then = (result as {then?: unknown}).then;
          if (typeof then === 'function') {
            return new Promise<unknown>((resolve, reject) => {
              then.call(result, resolve, reject);
            }).then(
              value => value,
              error => {
                fail(error);
                throw error;
              },
            );
          }
        }
        return result;
      } catch (error) {
        fail(error);
        throw error;
      }
    }) as Result extends PromiseLike<unknown>
      ? Promise<Awaited<Result>>
      : Result;
  };
}

function requestURL(request: IncomingMessage | Http2ServerRequest): URL {
  const scheme =
    'scheme' in request && request.scheme
      ? request.scheme
      : 'encrypted' in request.socket && request.socket.encrypted
        ? 'https'
        : 'http';
  const rawHost = request.headers.host || request.headers[':authority'];
  const host = (Array.isArray(rawHost) ? rawHost[0] : rawHost) || 'localhost';
  let base: URL;
  try {
    base = new URL(`${scheme}://${host}`);
  } catch {
    base = new URL(`${scheme}://localhost`);
  }
  const target = request.url || '/';
  try {
    // An origin-form path starting with // is not a new authority.
    return new URL(
      target.startsWith('/') ? base.origin + target : target,
      base,
    );
  } catch {
    base.pathname = target.split('?')[0]!;
    base.search = '';
    base.hash = '';
    return base;
  }
}

interface EmitterBinding {
  active: boolean;
  original: EventEmitter['emit'];
  descriptor: PropertyDescriptor | undefined;
}

const emitterBindings = new WeakMap<EventEmitter['emit'], EmitterBinding>();
const dispatching = new WeakSet<EventEmitter>();

function bindEmitter(emitter: EventEmitter, context: Context): () => void {
  const binding: EmitterBinding = {
    active: true,
    original: emitter.emit,
    descriptor: Object.getOwnPropertyDescriptor(emitter, 'emit'),
  };
  const bound: typeof emitter.emit = function (this: EventEmitter, ...args) {
    const emit = () => binding.original.apply(this, args);
    if (!binding.active || dispatching.has(this)) return emit();
    return withContext(context, () => {
      dispatching.add(this);
      try {
        return emit();
      } finally {
        dispatching.delete(this);
      }
    });
  };
  emitterBindings.set(bound, binding);
  emitter.emit = bound;
  return () => {
    binding.active = false;
    if (emitter.emit !== bound) return;
    let previous = binding;
    for (;;) {
      const ancestor = emitterBindings.get(previous.original);
      if (!ancestor || ancestor.active) break;
      previous = ancestor;
    }
    if (previous.descriptor)
      Object.defineProperty(emitter, 'emit', previous.descriptor);
    else delete (emitter as Partial<EventEmitter>).emit;
  };
}
