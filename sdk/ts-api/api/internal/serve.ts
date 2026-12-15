// serve(): binds the service's endpoints and serves them on node:http.

import {
  createServer,
  ServerResponse,
  type IncomingMessage,
  type Server,
  type ServerOptions,
} from 'node:http';
import type {AddressInfo, Socket} from 'node:net';
import type {Duplex} from 'node:stream';
import {
  SpanKind,
  SpanStatusCode,
  trace,
  type Attributes,
  type Context,
  type Span,
  type TextMapGetter,
  type Tracer,
  type TracerProvider,
} from '@opentelemetry/api';
import {start, tracerProvider} from '@encore.dev/sdk';
import {sdkLogger} from '@encore.dev/sdk/internal/runtime/log';
import {
  onShutdownInternal,
  watchShutdownSignals,
} from '@encore.dev/sdk/internal/runtime/shutdown';
import {
  activeContext,
  withContext,
} from '@encore.dev/sdk/internal/otel/context';
import {recordSafeHTTPRequest} from '@encore.dev/sdk/internal/otel/http';
import {W3CPropagator} from '@encore.dev/sdk/internal/otel/propagator';
import {SDK_SCOPE} from '@encore.dev/sdk/internal/otel/scope';
import * as reqfields from '@encore.dev/sdk/internal/reqfields';
import {endpointInfo, type EndpointInfo, type Method} from '../api';
import {APIError, ErrCode, httpStatus} from '../error';
import {
  HandlerResponse,
  MiddlewareRequest,
  targets,
  type Middleware,
  type MiddlewareStream,
} from '../middleware';
import {withCall, type APICallMeta} from '../req_meta';
import {isService} from '../service';
import type {StreamDirection} from '../stream';
import type {
  EndpointEntry,
  RequestEncoding,
  ResponseEncoding,
  ServeOptions,
} from './descriptor';
import {native, type NativeDecoder, type NativeMessageDecoder} from './native';
import {parsePath, Router} from './router';
import {
  checkHandshake,
  Connection,
  StreamClosedError,
  wantsWebSocket,
} from './stream';

const log = sdkLogger('@encore.dev/framework');

/** Handle returned by `serve()` once the service is listening. */
export interface Served {
  /** Port the service is listening on. */
  readonly port: number;
  /** Stops accepting new requests and resolves once all in-flight requests
   * complete. Encore's shutdown handler invokes this automatically. */
  close(): Promise<void>;
}

interface RequestDecoder {
  native: NativeDecoder;
  /** Only header and cookie parameters need the raw headers copied into Rust. */
  readsHeaders: boolean;
}

/** An endpoint bound to its compiled decoders, response encoding, and middleware. */
interface Bound {
  entry: EndpointEntry;
  info: EndpointInfo;
  /** Decoder per HTTP method, or null when the handler takes no request fields. */
  decoders: Map<string, RequestDecoder | null>;
  response: ResponseEncoding;
  middleware: Middleware[];
  /** Decodes the messages a stream's client sends. */
  messages?: NativeMessageDecoder;
}

/** A connection the client asks to upgrade. */
interface Upgrade {
  socket: Duplex;
  head: Buffer;
}

/** The open streams of a server. */
interface Streams {
  closing: boolean;
  open: Set<Connection>;
  /** The requests for a stream being served. */
  running: Set<Promise<void>>;
}

let tracerOverride: TracerProvider | undefined;

/** @internal Overrides Encore's tracer provider for request spans in tests.
 * Pass `undefined` to restore the default provider. */
export function setTracerProviderForTesting(
  tp: TracerProvider | undefined,
): void {
  tracerOverride = tp;
}

/**
 * Binds and serves the service's endpoints on the address assigned by Encore:
 * `ENCORE_LISTEN_ADDR`, falling back to `PORT`, and then port 8080. Resolves
 * once the server is listening; the generated service entry point awaits it.
 *
 * Throws immediately if the descriptors or service definition are invalid:
 * for example, an export that is not the `api()` or `api.raw()` value
 * described, a duplicate endpoint name or route, a malformed path or request
 * encoding, or a service definition that is not a `Service` with a matching
 * name.
 *
 * For each incoming request, the server routes by method and path (returning
 * 404 `not_found` if unmatched), continues the trace and records a server span
 * named after the route, decodes and validates typed requests (returning 400
 * `invalid_argument` on failure), runs matching service middleware around the
 * handler, and writes the response (`Header<>` fields as headers, cookies as
 * `Set-Cookie`, and the remaining fields as JSON). A request for a stream
 * endpoint is its handshake: once it is decoded, and middleware has run, the
 * WebSocket is accepted and the handler is called with the stream. On shutdown,
 * the server stops accepting new requests, closes the open streams, and drains
 * in-flight requests before exiting.
 */
export async function serve(opts: ServeOptions): Promise<Served> {
  const {router, service, streaming} = bind(opts);
  const tracer = (tracerOverride ?? tracerProvider()).getTracer(SDK_SCOPE);
  let closing: Promise<void> | undefined;
  const streams: Streams = {
    closing: false,
    open: new Set(),
    running: new Set(),
  };
  const onRequest = (req: IncomingMessage, res: ServerResponse) => {
    // A keep-alive connection left open after an in-flight request finishes
    // during shutdown would hold the server open until it times out.
    res.once('finish', () => {
      if (closing) setImmediate(() => closeIdle(server));
    });
    void handle(service, router, tracer, req, res);
  };
  // Only a WebSocket for a stream is an upgrade: any other request that asks
  // for one (`Upgrade: h2c`, a raw endpoint's) is a request like any.
  const options = {
    shouldUpgradeCallback: (req: IncomingMessage) => forStream(router, req),
  };
  const server = createServer(
    streaming ? (options as ServerOptions) : {},
    onRequest,
  );
  if (streaming) {
    server.on('upgrade', (req: IncomingMessage, socket, head) => {
      const res = new ServerResponse(req);
      respondOn(res, socket);
      // Node before 22.21 and 24.9, which cannot be told which to upgrade.
      if (!forStream(router, req)) {
        // Its body, which the HTTP parser has let go of, cannot be read.
        if (hasBody(req)) {
          refuseUpgrade(res);
        } else {
          res.once('finish', () => void res.emit('close'));
          onRequest(req, res);
        }
        return;
      }
      const run = handle(service, router, tracer, req, res, {
        socket,
        head,
        streams,
      });
      streams.running.add(run);
      void run.finally(() => streams.running.delete(run));
    });
  }

  const {host, port} = listenAddr();
  await new Promise<void>((resolve, reject) => {
    const onError = (err: Error) => reject(err);
    server.once('error', onError);
    server.listen(port, host, () => {
      server.off('error', onError);
      resolve();
    });
  });

  const close = () =>
    (closing ??= (async () => {
      const closed = new Promise<void>(resolve =>
        server.close(() => resolve()),
      );
      closeIdle(server);
      streams.closing = true;
      for (const conn of streams.open) conn.shutdown();
      await Promise.all([closed, ...streams.running]);
    })());
  onShutdownInternal(close);
  watchShutdownSignals();
  await start();

  return {port: (server.address() as AddressInfo).port, close};
}

/** Whether `req` is a WebSocket's for a stream endpoint. */
function forStream(router: Router<Bound>, req: IncomingMessage): boolean {
  if (!wantsWebSocket(req)) return false;
  const url = req.url ?? '/';
  const q = url.indexOf('?');
  const match = router.match(
    req.method ?? 'GET',
    q < 0 ? url : url.slice(0, q),
  );
  return match?.route?.entry.stream !== undefined;
}

/** Whether `req` has a body. */
function hasBody(req: IncomingMessage): boolean {
  return (
    req.headers['transfer-encoding'] !== undefined ||
    Number(req.headers['content-length'] ?? 0) > 0
  );
}

/** Has `res` answer on `socket`, a connection the HTTP server has let go of,
 * and close it once it has. */
function respondOn(res: ServerResponse, socket: Duplex): void {
  // The client going away while it is answered is no failure.
  socket.on('error', () => {});
  res.shouldKeepAlive = false;
  res.assignSocket(socket as Socket);
  res.once('finish', () => {
    res.detachSocket(socket as Socket);
    socket.end();
  });
}

/** Answers a request that asks to upgrade a connection that cannot be. */
function refuseUpgrade(res: ServerResponse): void {
  res.statusCode = 400;
  res.setHeader('Content-Type', 'application/json');
  res.end(
    JSON.stringify({
      code: ErrCode.InvalidArgument,
      message: 'a request with a body cannot upgrade its connection',
      details: null,
    }),
  );
}

/** Closes idle keep-alive connections so they do not delay server shutdown. */
function closeIdle(server: Server): void {
  const s = server as Server & {closeIdleConnections?: () => void};
  s.closeIdleConnections?.();
}

/** Resolves the host and port the service should listen on. */
function listenAddr(): {host?: string; port: number} {
  const addr = process.env.ENCORE_LISTEN_ADDR;
  if (addr) {
    const i = addr.lastIndexOf(':');
    const port = Number(addr.slice(i + 1));
    if (i < 0 || !Number.isInteger(port) || port < 0 || port > 65535) {
      throw new Error(
        `@encore.dev/framework: ENCORE_LISTEN_ADDR (${JSON.stringify(addr)}) is not a valid host:port`,
      );
    }
    let host = addr.slice(0, i);
    if (host.startsWith('[') && host.endsWith(']')) host = host.slice(1, -1);
    return {host: host || undefined, port};
  }
  const env = process.env.PORT;
  if (env) {
    const port = Number(env);
    if (!Number.isInteger(port) || port < 0 || port > 65535) {
      throw new Error(
        `@encore.dev/framework: PORT (${JSON.stringify(env)}) is not a valid port number`,
      );
    }
    return {port};
  }
  return {port: 8080};
}

/** Validates and binds every endpoint descriptor, throwing on the first error. */
function bind(opts: ServeOptions): {
  router: Router<Bound>;
  service: string;
  /** Whether any of the endpoints streams. */
  streaming: boolean;
} {
  if (opts === null || typeof opts !== 'object') {
    throw new TypeError(
      '@encore.dev/framework: serve() options must be an object',
    );
  }
  const service = opts.service;
  if (typeof service !== 'string' || service === '') {
    throw new TypeError(
      '@encore.dev/framework: serve() requires a non-empty service name',
    );
  }
  const fail = (msg: string): never => {
    throw new Error(`@encore.dev/framework: service ${service}: ${msg}`);
  };

  let middleware: Middleware[] = [];
  if (opts.definition !== undefined) {
    if (!isService(opts.definition)) {
      fail(
        'index.ts default-exports something other than a Service; export `new Service({ … })` from "@encore.dev/framework"',
      );
    }
    const def = opts.definition as {
      name?: string;
      cfg: {middlewares?: Middleware[]};
    };
    if (def.name !== undefined && def.name !== service) {
      fail(
        `index.ts defines a Service named ${JSON.stringify(def.name)}, which must match the service name ${JSON.stringify(service)}`,
      );
    }
    middleware = def.cfg.middlewares ?? [];
  }

  if (!Array.isArray(opts.endpoints)) fail('endpoints must be an array');
  const router = new Router<Bound>();
  const names = new Set<string>();
  let streaming = false;
  for (const entry of opts.endpoints) {
    const name = entry?.name;
    if (typeof name !== 'string' || name === '')
      fail('endpoint must have a non-empty name');
    const where = `endpoint ${service}.${name}`;
    const failEp = (msg: string): never => fail(`${where}: ${msg}`);
    if (names.has(name)) failEp('is declared more than once');
    names.add(name);

    const info = endpointInfo(entry.value);
    if (!info) {
      failEp(
        `export is not a value created by api(), api.raw(), or an api.stream…() function (got ${describe(entry.value)}); the program may have been built from different code than Encore parsed`,
      );
    }
    const kind = functionOf(entry.raw ? 'raw' : entry.stream?.direction);
    const made = functionOf(info!.kind === 'raw' ? 'raw' : info!.direction);
    if (kind !== made) {
      failEp(`described as an ${kind} endpoint, but created with ${made}`);
    }
    if (
      !Array.isArray(entry.methods) ||
      entry.methods.length === 0 ||
      !entry.methods.every(m => typeof m === 'string' && /^[A-Z]+$/.test(m))
    ) {
      failEp(
        `methods ${JSON.stringify(entry.methods)} must be a non-empty list of uppercase HTTP methods`,
      );
    }
    let segments;
    try {
      segments = parsePath(entry.path);
    } catch (e) {
      failEp((e as Error).message);
    }
    const pathParams = new Set(
      segments!.flatMap(s =>
        'param' in s ? [s.param] : 'wildcard' in s ? [s.wildcard] : [],
      ),
    );
    const limit = entry.bodyLimit;
    if (
      limit !== undefined &&
      limit !== null &&
      !(Number.isSafeInteger(limit) && limit >= 0)
    ) {
      failEp(
        `bodyLimit ${JSON.stringify(limit)} must be a non-negative integer number of bytes`,
      );
    }

    const decoders = new Map<string, RequestDecoder | null>();
    if (!entry.raw) {
      for (const enc of entry.request ?? []) {
        const decoder = compile(enc, pathParams, failEp);
        for (const m of enc.methods ?? []) {
          if (!entry.methods.includes(m)) {
            failEp(
              `request encoding includes method ${m}, which the endpoint does not handle`,
            );
          }
          if (decoders.has(m)) {
            failEp(`has multiple request encodings for method ${m}`);
          }
          decoders.set(m, decoder);
        }
      }
    }
    const response: ResponseEncoding = entry.response ?? {headers: []};
    if (!Array.isArray(response.headers)) {
      failEp('response encoding must include a headers array');
    }
    if (response.cookies !== undefined && !Array.isArray(response.cookies)) {
      failEp('response encoding cookies must be an array');
    }
    if (response.status !== undefined && typeof response.status !== 'string') {
      failEp('response encoding status field must be a string');
    }
    // Headers prefixed with X-Encore- are reserved for Encore.
    const headerNames = [
      ...response.headers.map(h => h.name),
      ...(entry.request ?? []).flatMap(enc =>
        (enc.params ?? [])
          .filter(p => p.location === 'header')
          .map(p => p.name),
      ),
    ];
    for (const name of headerNames) {
      if (name.toLowerCase().startsWith('x-encore-')) {
        failEp(
          `header ${JSON.stringify(name)} is reserved; headers starting with "X-Encore-" are reserved for Encore`,
        );
      }
    }

    let messages: NativeMessageDecoder | undefined;
    if (entry.stream) {
      streaming = true;
      if (entry.stream.direction !== 'out') {
        try {
          messages = new (native().MessageDecoder)(
            JSON.stringify(entry.stream.incoming ?? {}),
          );
        } catch (e) {
          failEp((e as Error).message);
        }
      }
    }

    const bound: Bound = {
      entry,
      info: info!,
      decoders,
      response,
      middleware: middleware.filter(mw =>
        targets(mw, {
          expose: !!entry.expose,
          raw: !!entry.raw,
          stream: entry.stream !== undefined,
          tags: entry.tags ?? {},
        }),
      ),
      messages,
    };
    try {
      router.add(entry.methods, entry.path, bound);
    } catch (e) {
      failEp(`invalid route: ${(e as Error).message}`);
    }
  }
  return {router, service, streaming};
}

/** The function creating endpoints of a kind. */
function functionOf(kind: 'raw' | StreamDirection | undefined): string {
  switch (kind) {
    case undefined:
      return 'api()';
    case 'raw':
      return 'api.raw()';
    case 'in':
      return 'api.streamIn()';
    case 'out':
      return 'api.streamOut()';
    case 'inout':
      return 'api.streamInOut()';
  }
}

/** Compiles a decoder for `enc`, or returns null when the request has no fields. */
function compile(
  enc: RequestEncoding,
  pathParams: Set<string>,
  fail: (msg: string) => never,
): RequestDecoder | null {
  if (!Array.isArray(enc?.methods) || !Array.isArray(enc.params)) {
    fail('request encoding must include methods and params arrays');
  }
  for (const p of enc.params) {
    if (p.location === 'path' && !pathParams.has(p.name)) {
      fail(
        `field "${p.field}" references path parameter {${p.name}}, which is not in the route path`,
      );
    }
  }
  if (enc.params.length === 0 && enc.schema === undefined) return null;
  try {
    return {
      native: new (native().Decoder)(JSON.stringify(enc)),
      readsHeaders: enc.params.some(
        p => p.location === 'header' || p.location === 'cookie',
      ),
    };
  } catch (e) {
    return fail((e as Error).message);
  }
}

function describe(v: unknown): string {
  if (v === undefined) return 'undefined';
  if (v === null) return 'null';
  if (typeof v === 'function') return 'a function';
  return `a ${typeof v}`;
}

const headerGetter: TextMapGetter<IncomingMessage['headers']> = {
  get: (carrier, key) => carrier[key.toLowerCase()],
  keys: carrier => Object.keys(carrier),
};
const propagator = new W3CPropagator();

const KNOWN_METHODS = new Set([
  'CONNECT',
  'DELETE',
  'GET',
  'HEAD',
  'OPTIONS',
  'PATCH',
  'POST',
  'PUT',
  'TRACE',
  'QUERY',
]);

/** State recorded on a request's span while the request is served. */
interface SpanState {
  /** The error that caused a 5xx response, if any. */
  error?: unknown;
  /** The status, when it is not the response's: an accepted stream's 101. */
  status?: number;
  /** Whether a stream ended by an error that would have been a 5xx response,
   * had it not been accepted by then. */
  failed?: boolean;
}

/** Serves a single HTTP request within its trace context and server span. For
 * a stream endpoint, resolves once the stream is closed. */
async function handle(
  service: string,
  router: Router<Bound>,
  tracer: Tracer,
  req: IncomingMessage,
  res: ServerResponse,
  upgrade?: Upgrade & {streams: Streams},
): Promise<void> {
  const method = req.method ?? 'GET';
  const url = req.url ?? '/';
  const q = url.indexOf('?');
  const path = q < 0 ? url : url.slice(0, q);
  const query = q < 0 ? '' : url.slice(q + 1);
  const match = router.match(method, path);
  const bound = match?.route;

  // Extract trace context and Request Context fields. Encore's entry points
  // strip client-supplied context headers, so these headers are trusted.
  // Spans started inside this context carry fields declared with `trace`.
  // The fields are exactly the request's: the active context is the one the
  // server was started in, and a field set there is no request's.
  const parent = reqfields.withFields(
    reqfields.fromHeaders(req.headers),
    propagator.extract(activeContext(), req.headers, headerGetter),
  );
  const remote = trace.getSpanContext(parent);
  const spanName =
    (KNOWN_METHODS.has(method) ? method : 'HTTP') +
    (bound ? ` ${bound.entry.path}` : '');
  const span = tracer.startSpan(spanName, {kind: SpanKind.SERVER}, parent);
  // These HTTP attributes don't affect Encore's sampling decision. Only
  // cross into the runtime to redact the URL and user agent for recorded spans.
  if (span.isRecording()) {
    span.setAttributes(requestAttrs(req, method, bound));
  }
  const state: SpanState = {};
  // A response on a connection that is to be upgraded emits no close.
  if (!upgrade) res.once('close', () => endSpan(span, res, state));

  const ctx = trace.setSpan(parent, span);
  await withContext(ctx, async () => {
    try {
      if (!match) {
        throw new APIError(
          ErrCode.NotFound,
          `no endpoint in service ${service} handles ${method} ${path}`,
        );
      }
      if (!bound) {
        throw new APIError(
          ErrCode.NotFound,
          `no endpoint in service ${service} handles ${method} ${path} (allowed methods: ${(match as {allowed: string[]}).allowed.join(', ')})`,
        );
      }
      const meta: APICallMeta = {
        type: 'api-call',
        api: {
          service,
          endpoint: bound.entry.name,
          raw: bound.entry.raw,
          tags: bound.entry.tags ?? {},
        },
        method: method as Method,
        path,
        pathAndQuery: url,
        pathParams: (match as {params: Record<string, string>}).params,
        headers: headersOf(req),
        trace: remote
          ? {traceId: remote.traceId, spanId: remote.spanId}
          : undefined,
      };
      if (bound.entry.stream) {
        if (!upgrade) checkHandshake(req);
        await serveStream(bound, meta, ctx, query, req, res, state, upgrade);
      } else if (bound.entry.raw) {
        await serveRaw(bound, meta, ctx, req, res, err =>
          fail(bound, state, res, err),
        );
      } else {
        await serveTyped(bound, meta, ctx, query, req, res);
      }
    } catch (err) {
      fail(bound, state, res, err);
    }
  });
  if (upgrade) endSpan(span, res, state);
}

/** Serves a typed endpoint request. */
async function serveTyped(
  bound: Bound,
  meta: APICallMeta,
  ctx: Context,
  query: string,
  req: IncomingMessage,
  res: ServerResponse,
): Promise<void> {
  const args = await decodeRequest(bound, meta, query, req);
  const resp = await withContext(withCall(ctx, meta), () =>
    chain(bound, new MiddlewareRequest(meta), async () => {
      return new HandlerResponse(await bound.info.handler(...args));
    }),
  );
  writeTyped(bound, resp, res);
}

/** Serves a stream endpoint request, its handshake: runs the handler with the
 * stream, which is closed when it returns or throws. */
async function serveStream(
  bound: Bound,
  meta: APICallMeta,
  ctx: Context,
  query: string,
  req: IncomingMessage,
  res: ServerResponse,
  state: SpanState,
  upgrade: (Upgrade & {streams: Streams}) | undefined,
): Promise<void> {
  checkHandshake(req);
  // Nothing else tells of a WebSocket the HTTP server would not upgrade.
  if (!upgrade) {
    throw new APIError(
      ErrCode.Internal,
      'the connection cannot be upgraded to a WebSocket',
    );
  }
  const args = await decodeRequest(bound, meta, query, req);
  const {socket, head, streams} = upgrade;
  if (streams.closing) {
    throw new APIError(ErrCode.Unavailable, 'the service is shutting down');
  }
  const {direction, response} = bound.entry.stream!;
  const conn = new Connection(
    req,
    socket,
    head,
    direction,
    `${meta.api.service}.${meta.api.endpoint}`,
    data => bound.messages!.decode(data),
    () => res.detachSocket(socket as Socket),
  );
  streams.open.add(conn);
  try {
    const resp = await withContext(withCall(ctx, meta), () =>
      chain(
        bound,
        new MiddlewareRequest(
          meta,
          undefined,
          undefined,
          conn.stream as MiddlewareStream,
        ),
        async () => {
          await conn.accept();
          return new HandlerResponse(
            await bound.info.handler(...args, conn.stream),
          );
        },
      ),
    );
    if (!conn.accepted) {
      // Middleware short-circuited before invoking the handler.
      writeTyped(bound, resp, res);
      return;
    }
    state.status = 101;
    if (response && resp.payload !== undefined) await conn.send(resp.payload);
    conn.close(1000, '');
  } catch (err) {
    if (!conn.accepted) throw err;
    state.status = 101;
    if (err instanceof StreamClosedError) {
      // The client being gone, or the stream closed, ends it as well.
      conn.close(1000, '');
    } else {
      const apiErr = toAPIError(bound, err);
      state.error = err;
      state.failed = httpStatus(apiErr.code) >= 500;
      conn.fail(apiErr);
    }
  } finally {
    streams.open.delete(conn);
  }
  await conn.closed;
}

/** Decodes a request into the handler's arguments: none, or the request. */
async function decodeRequest(
  bound: Bound,
  meta: APICallMeta,
  query: string,
  req: IncomingMessage,
): Promise<unknown[]> {
  // HEAD requests decode using the GET decoder if no HEAD decoder exists.
  const method =
    meta.method === 'HEAD' && !bound.decoders.has('HEAD') ? 'GET' : meta.method;
  const decoder = bound.decoders.get(method);
  let args: unknown[] = [];
  if (decoder === null) {
    // Request type has no fields (e.g., `{}`): pass an empty object.
    meta.parsedPayload = {};
    args = [{}];
  } else if (decoder) {
    const body = bodyMethod(meta.method)
      ? await readBody(req, bound.entry.bodyLimit ?? null)
      : undefined;
    const out = decoder.native.decode(
      meta.method,
      meta.pathParams,
      query,
      decoder.readsHeaders ? req.rawHeaders : [],
      body,
    );
    if (out.error !== undefined) {
      throw new APIError(ErrCode.InvalidArgument, out.error);
    }
    meta.parsedPayload = out.value;
    args = [out.value];
  }
  return args;
}

/** Serves a raw endpoint request, enforcing any configured body size limit. */
async function serveRaw(
  bound: Bound,
  meta: APICallMeta,
  ctx: Context,
  req: IncomingMessage,
  res: ServerResponse,
  refuse: (err: APIError) => void,
): Promise<void> {
  const limit = bound.entry.bodyLimit ?? null;
  if (limit !== null) {
    if (Number(req.headers['content-length']) > limit) {
      // Do not wait for the rest of the body.
      dropAfterAnswer(req, res);
      throw tooLarge(limit);
    }
    limitBody(req, res, limit, refuse);
  }
  let called = false;
  const resp = await withContext(withCall(ctx, meta), () =>
    chain(bound, new MiddlewareRequest(meta, req, res), async () => {
      called = true;
      await bound.info.handler(req, res);
      return new HandlerResponse(undefined);
    }),
  );
  if (res.headersSent || res.writableEnded) return;
  if (!called) {
    // Middleware short-circuited before invoking the handler.
    writeTyped(bound, resp, res);
    return;
  }
  applyHeaders(res, resp);
}

/** Executes the endpoint's middleware chain around `handler`, outermost first. */
function chain(
  bound: Bound,
  req: MiddlewareRequest,
  handler: () => Promise<HandlerResponse>,
): Promise<HandlerResponse> {
  const mws = bound.middleware;
  const run = async (
    i: number,
    r: MiddlewareRequest,
  ): Promise<HandlerResponse> => {
    if (i >= mws.length) return handler();
    const resp = await mws[i]!(r, next => run(i + 1, next));
    if (!(resp instanceof HandlerResponse) && !isHandlerResponse(resp)) {
      throw new Error(
        `middleware for endpoint ${bound.entry.name} returned ${describe(resp)} instead of a HandlerResponse; return the result of next() or a new HandlerResponse`,
      );
    }
    return resp;
  };
  return run(0, req);
}

function isHandlerResponse(v: unknown): v is HandlerResponse {
  return (
    typeof v === 'object' &&
    v !== null &&
    'payload' in v &&
    typeof (v as HandlerResponse).header === 'object'
  );
}

/** Writes a typed endpoint response: header fields as HTTP headers, cookie
 * fields as `Set-Cookie`, status field as the HTTP status code, and remaining
 * fields as JSON (or an empty body if the handler returned `undefined`). */
function writeTyped(
  bound: Bound,
  resp: HandlerResponse,
  res: ServerResponse,
): void {
  let payload = resp.payload;
  const {headers, cookies = [], status: statusField} = bound.response;
  let status: number | undefined;
  if (
    (headers.length > 0 || cookies.length > 0 || statusField !== undefined) &&
    payload !== null &&
    typeof payload === 'object' &&
    !Array.isArray(payload)
  ) {
    const rest: Record<string, unknown> = {...payload};
    const out = new Map<string, string[]>();
    for (const {field, name} of headers) {
      const v = rest[field];
      delete rest[field];
      const values = headerValues(v);
      if (values.length > 0)
        out.set(name, [...(out.get(name) ?? []), ...values]);
    }
    for (const [name, values] of out) {
      res.setHeader(name, values.length === 1 ? values[0]! : values);
    }
    const setCookies: string[] = [];
    for (const {field, name} of cookies) {
      const v = rest[field];
      delete rest[field];
      const cookie = setCookie(name, v);
      if (cookie !== undefined) setCookies.push(cookie);
    }
    if (setCookies.length > 0) res.setHeader('Set-Cookie', setCookies);
    if (statusField !== undefined) {
      const v = rest[statusField];
      delete rest[statusField];
      if (v !== undefined && v !== null && v !== 0) {
        if (
          typeof v !== 'number' ||
          !Number.isInteger(v) ||
          v < 100 ||
          v > 599
        ) {
          throw new Error(
            `response status code ${JSON.stringify(v)} is not a valid HTTP status code (100–599)`,
          );
        }
        status = v;
      }
    }
    payload = rest;
  }
  applyHeaders(res, resp);
  // The response status code field takes precedence over middleware status, matching v1.
  res.statusCode = status ?? resp.status ?? 200;
  if (payload === undefined) {
    res.end();
    return;
  }
  const body = JSON.stringify(payload);
  res.setHeader('Content-Type', 'application/json');
  res.end(body);
}

/** Formats a `Set-Cookie` header value from a scalar or `CookieWithOptions`,
 * returning `undefined` when empty. */
function setCookie(name: string, v: unknown): string | undefined {
  if (v === undefined || v === null || v === '') return undefined;
  const opts: Record<string, unknown> =
    typeof v === 'object' && !(v instanceof Date)
      ? (v as object as Record<string, unknown>)
      : {value: v};
  const value =
    opts.value instanceof Date
      ? opts.value.toISOString()
      : String(opts.value ?? '');
  const parts = [`${name}=${cookieValue(value)}`];
  if (typeof opts.path === 'string') parts.push(`Path=${opts.path}`);
  if (typeof opts.domain === 'string') parts.push(`Domain=${opts.domain}`);
  if (opts.expires instanceof Date)
    parts.push(`Expires=${opts.expires.toUTCString()}`);
  if (typeof opts.maxAge === 'number')
    parts.push(`Max-Age=${Math.trunc(opts.maxAge)}`);
  if (opts.secure === true) parts.push('Secure');
  if (opts.httpOnly === true) parts.push('HttpOnly');
  if (typeof opts.sameSite === 'string')
    parts.push(`SameSite=${opts.sameSite}`);
  if (opts.partitioned === true) parts.push('Partitioned');
  return parts.join('; ');
}

/** Encodes `value` for a `Set-Cookie` header, percent-encoding `%` and any
 * characters outside RFC 6265's `cookie-octet` set so the native decoder can
 * round-trip them cleanly. */
function cookieValue(value: string): string {
  return value.replace(
    /[^\x21\x23\x24\x26-\x2B\x2D-\x3A\x3C-\x5B\x5D-\x7E]+/gu,
    encodeURIComponent,
  );
}

/** Converts a response header field value into header strings, omitting empty values. */
function headerValues(v: unknown): string[] {
  if (v === undefined || v === null || v === '') return [];
  if (Array.isArray(v)) return v.flatMap(headerValues);
  if (v instanceof Date) return [v.toISOString()];
  return [String(v)];
}

/** Applies any headers added by middleware to the HTTP response. */
function applyHeaders(res: ServerResponse, resp: HandlerResponse): void {
  const extra = resp.__internalHeaders();
  if (!extra) return;
  for (const [k, v] of Object.entries(extra)) res.setHeader(k, v);
}

/** Writes an error response for `err`: preserves `APIError` codes and maps
 * other errors to an internal error (logged server-side, not exposed to clients). */
function fail(
  bound: Bound | undefined,
  state: SpanState,
  res: ServerResponse,
  err: unknown,
): void {
  const apiErr = toAPIError(bound, err);
  state.error = err;
  if (res.headersSent) {
    // Raw endpoint already started writing headers; abort the response.
    res.destroy();
    return;
  }
  for (const name of res.getHeaderNames()) res.removeHeader(name);
  res.statusCode = apiErr.status;
  res.setHeader('Content-Type', 'application/json');
  res.end(
    JSON.stringify({
      code: apiErr.code,
      message: apiErr.message,
      details: apiErr.details ?? null,
    }),
  );
}

/** The error the client is told of: `err` if it is an `APIError`, and an
 * internal one, `err` logged, otherwise. */
function toAPIError(bound: Bound | undefined, err: unknown): APIError {
  if (isAPIError(err)) return err;
  log.error(err, 'api: endpoint failed', {
    endpoint: bound ? bound.entry.name : '',
  });
  return new APIError(ErrCode.Internal, 'an internal error occurred');
}

/** Returns whether `err` is an `APIError` (including instances from another copy of the package). */
function isAPIError(err: unknown): err is APIError {
  if (err instanceof APIError) return true;
  return (
    err instanceof Error &&
    err.name === 'APIError' &&
    typeof (err as APIError).code === 'string' &&
    Object.values(ErrCode).includes((err as APIError).code)
  );
}

/** Ends a request span and records the final HTTP status code. */
function endSpan(span: Span, res: ServerResponse, state: SpanState): void {
  if (!span.isRecording()) {
    span.end();
    return;
  }
  const status = state.status ?? res.statusCode;
  span.setAttribute('http.response.status_code', status);
  if (status >= 500 || state.failed) {
    span.setAttribute(
      'error.type',
      status >= 500 ? String(status) : errorType(state.error),
    );
    const err = state.error;
    if (err instanceof Error && !isAPIError(err)) span.recordException(err);
    span.setStatus({
      code: SpanStatusCode.ERROR,
      message: err instanceof Error ? err.message : undefined,
    });
  }
  span.end();
}

/** What kind of error ended a stream. */
function errorType(err: unknown): string {
  return isAPIError(err) ? err.code : ErrCode.Internal;
}

/** Builds OpenTelemetry HTTP semantic convention attributes for a request span.
 * Sensitive endpoints record only method, route, and (on completion) status. */
function requestAttrs(
  req: IncomingMessage,
  method: string,
  bound: Bound | undefined,
): Attributes {
  const attrs: Attributes = {};
  if (KNOWN_METHODS.has(method)) {
    attrs['http.request.method'] = method;
  } else {
    attrs['http.request.method'] = '_OTHER';
    attrs['http.request.method_original'] = method;
  }
  if (bound) {
    attrs['http.route'] = bound.entry.path;
    if (bound.entry.sensitive) return attrs;
  }
  recordSafeHTTPRequest(
    attrs,
    method,
    req.url ?? '/',
    req.headers['user-agent'],
  );
  attrs['url.scheme'] = (req.socket as {encrypted?: boolean}).encrypted
    ? 'https'
    : 'http';
  attrs['network.protocol.version'] = req.httpVersion;
  const host = req.headers.host;
  if (host) {
    const m = /^(\[[^\]]*\]|[^:]*)(?::(\d+))?$/.exec(host);
    if (m) {
      attrs['server.address'] = m[1]!.replace(/^\[|\]$/g, '');
      if (m[2]) attrs['server.port'] = Number(m[2]);
    }
  }
  const client = req.socket.remoteAddress;
  if (client) attrs['client.address'] = client;
  return attrs;
}

/** Returns lowercased request headers, combining repeated headers into arrays. */
function headersOf(req: IncomingMessage): Record<string, string | string[]> {
  const out: Record<string, string | string[]> = {};
  const raw = req.rawHeaders;
  for (let i = 0; i + 1 < raw.length; i += 2) {
    const k = raw[i]!.toLowerCase();
    const v = raw[i + 1]!;
    const prev = out[k];
    if (prev === undefined) out[k] = v;
    else if (Array.isArray(prev)) prev.push(v);
    else out[k] = [prev, v];
  }
  return out;
}

/** Returns whether requests with `method` carry untagged fields in the body. */
function bodyMethod(method: string): boolean {
  return method !== 'GET' && method !== 'HEAD' && method !== 'DELETE';
}

/** The error of a request whose body is over its endpoint's limit: an
 * `invalid_argument` error, answered with 413 rather than 400. */
class BodyTooLargeError extends APIError {
  override get status(): number {
    return 413;
  }
}

/** Returns the error used when a request body exceeds `limit` bytes. */
function tooLarge(limit: number): APIError {
  return new BodyTooLargeError(
    ErrCode.InvalidArgument,
    `the request body is larger than the endpoint's limit of ${limit} bytes`,
  );
}

/** Enforces a byte limit on a raw endpoint's request body as chunks arrive,
 * without consuming the stream itself. When the limit is exceeded, `refuse`
 * writes the error response, discards the rest of the body, and destroys the
 * request stream with the same error once the response finishes. */
function limitBody(
  req: IncomingMessage,
  res: ServerResponse,
  limit: number,
  refuse: (err: APIError) => void,
): void {
  const push = req.push.bind(req);
  let size = 0;
  let over = false;
  req.push = (chunk: unknown, encoding?: BufferEncoding): boolean => {
    if (over) return true;
    if (typeof chunk === 'string') size += Buffer.byteLength(chunk, encoding);
    else if (chunk instanceof Uint8Array) size += chunk.byteLength;
    if (size <= limit) return push(chunk, encoding);
    over = true;
    const err = tooLarge(limit);
    refuse(err);
    dropAfterAnswer(req, res, err);
    return true;
  };
}

/** Destroys `req` (and its connection) once `res` finishes, so any remaining
 * request body is skipped. A handler reading the body receives `err`; an error
 * listener prevents unhandled-error crashes if the handler never reads `req`. */
function dropAfterAnswer(
  req: IncomingMessage,
  res: ServerResponse,
  err?: Error,
): void {
  req.on('error', () => {});
  if (res.writableFinished) req.destroy(err);
  else res.once('finish', () => req.destroy(err));
}

/** Reads the full request body, rejecting if it exceeds `limit` bytes (`null` for no limit). */
function readBody(req: IncomingMessage, limit: number | null): Promise<Buffer> {
  return new Promise((resolve, reject) => {
    const chunks: Buffer[] = [];
    let size = 0;
    let over = false;
    req.on('data', (c: Buffer) => {
      if (over) return;
      size += c.length;
      if (limit !== null && size > limit) {
        over = true;
        chunks.length = 0;
        reject(tooLarge(limit));
        // Drain the rest of the body so the error response can be written cleanly.
        req.resume();
        return;
      }
      chunks.push(c);
    });
    req.on('end', () => {
      if (!over) resolve(Buffer.concat(chunks));
    });
    req.on('error', reject);
  });
}
