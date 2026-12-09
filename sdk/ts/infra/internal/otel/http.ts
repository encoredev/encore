import {
  ROOT_CONTEXT,
  SpanKind,
  SpanStatusCode,
  trace,
  type Attributes,
  type Span,
  type TextMapGetter,
} from '@opentelemetry/api';
import {tracerProvider} from '../../otel';
import {redactor} from '../../redaction/mod';
import {extract, type HeaderSource} from '../../reqctx/mod';
import {W3CPropagator} from './propagator';
import {SDK_SCOPE} from './scope';

const propagator = new W3CPropagator();
const methods = new Set([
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

/** Record only request values approved by the deployed route policy. */
export function recordSafeHTTPRequest(
  attributes: Attributes,
  method: string,
  target: string,
  userAgent?: string,
): void {
  try {
    const http = redactor().http(method, target);
    const {route, path, query} = http.requestUrl();
    if (route !== null) attributes['http.route'] = route;
    if (path !== null) attributes['url.path'] = path;
    if (query) attributes['url.query'] = query;
    if (userAgent) {
      const {headers} = http.request({headers: [['user-agent', userAgent]]});
      const safe = headers.find(([name]) => name === 'user-agent')?.[1];
      if (safe) attributes['user_agent.original'] = safe;
    }
  } catch {
    // Invalid or unavailable policy must not fall back to raw values.
  }
}

export function startHTTPSpan<Headers extends HeaderSource>(
  headers: Headers,
  getter: TextMapGetter<Headers>,
  requestMethod: string,
  url: URL,
  target = url.pathname + url.search,
) {
  const parent = extract(
    headers,
    propagator.extract(ROOT_CONTEXT, headers, getter),
  );
  const method = methods.has(requestMethod) ? requestMethod : '_OTHER';
  const attributes: Attributes = {
    'http.request.method': method,
    'url.scheme': url.protocol.slice(0, -1),
    'server.address': url.hostname.startsWith('[')
      ? url.hostname.slice(1, -1)
      : url.hostname,
  };
  if (method === '_OTHER') {
    attributes['http.request.method_original'] = requestMethod;
  }
  const port =
    url.port ||
    (url.protocol === 'https:' ? '443' : url.protocol === 'http:' ? '80' : '');
  if (port) attributes['server.port'] = Number(port);
  const agent = getter.get(headers, 'user-agent');
  recordSafeHTTPRequest(
    attributes,
    requestMethod,
    target,
    Array.isArray(agent) ? agent[0] : agent,
  );

  const route = attributes['http.route'] as string | undefined;
  const span = tracerProvider()
    .getTracer(SDK_SCOPE)
    .startSpan(
      httpSpanName(method, route),
      {kind: SpanKind.SERVER, attributes},
      parent,
    );
  return {span, context: trace.setSpan(parent, span)};
}

function httpSpanName(method: string, route?: string): string {
  const name = method === '_OTHER' ? 'HTTP' : method;
  return route === undefined ? name : `${name} ${route}`;
}

export function recordHTTPStatus(span: Span, status: number): void {
  span.setAttribute('http.response.status_code', status);
  if (status >= 500 && status <= 599) {
    span.setStatus({code: SpanStatusCode.ERROR});
    span.setAttribute('error.type', String(status));
  }
}

export function recordHTTPError(span: Span, error: unknown): void {
  span.setStatus({code: SpanStatusCode.ERROR});
  span.setAttribute('error.type', 'Error');
  try {
    span.setAttribute(
      'error.type',
      error instanceof Error ? error.name || 'Error' : typeof error,
    );
    span.recordException(error instanceof Error ? error : String(error));
  } catch {
    span.recordException('Unserializable thrown value');
  }
}

export function recordHTTPConnectionClosed(span: Span): void {
  span.setStatus({code: SpanStatusCode.ERROR});
  span.setAttribute('error.type', 'connection_closed');
}
