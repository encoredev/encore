import {
  createServer as createHttpServer,
  type IncomingMessage,
  type RequestListener,
  type ServerResponse,
} from 'node:http';
import {
  createServer as createHttp2Server,
  type Http2ServerRequest,
  type Http2ServerResponse,
  type ServerHttp2Session,
} from 'node:http2';
import {createServer as createNetServer, type Socket} from 'node:net';
import {Duplex, Readable, type Writable} from 'node:stream';
import {RT} from './internal/runtime/mod';
import {
  begunPromise,
  completed,
  leaveExitToApp,
  onShutdownInternal,
  ShutdownError,
  unwatchShutdownSignals,
  watchShutdownSignals,
} from './internal/runtime/shutdown';
import {listenAddr} from './listen_addr';
import {registerOTelGlobals} from './otel_globals';
import {startSubscriptions} from './pubsub/subscription';
import {instrumentHTTP as instrumentFetch} from './tracing/http';
import {instrumentHTTP as instrumentNode} from './tracing/node';

export {listenAddr};

/** Standard Web Fetch request handler (e.g. Hono, Elysia, or Web Request/Response). */
export type FetchHandler = (
  request: Request,
) => Response | PromiseLike<Response>;

/** An incoming Node HTTP/1.1 or HTTP/2 request. */
export type NodeRequest = IncomingMessage | Http2ServerRequest;

/** A Node HTTP/1.1 or HTTP/2 response. */
export type NodeResponse = ServerResponse | Http2ServerResponse;

/**
 * A Node HTTP/1.1 and HTTP/2 (h2c) request handler, such as one returned by
 * `@connectrpc/connect-node`'s `connectNodeAdapter`.
 */
export type NodeHandler = (
  request: NodeRequest,
  response: NodeResponse,
) => void;

/**
 * An HTTP/h2c application served by {@link run}: a Node `http.RequestListener`
 * (such as an Express app or a raw `node:http` handler), a dual HTTP/1.1 +
 * HTTP/2 {@link NodeHandler} (such as `@connectrpc/connect-node`'s
 * `connectNodeAdapter`), or an object whose `fetch` is a Web Fetch handler
 * (such as a Hono or Elysia app).
 *
 * A function is always served as a Node listener. Pass a Fetch handler that is
 * a function of its own as `{fetch: handler}`.
 */
export type App = RequestListener | NodeHandler | {fetch: FetchHandler};

/** Options for {@link start}. */
export interface StartOptions {
  /**
   * Whether to register Encore's tracer provider, propagator and context
   * manager as the OpenTelemetry API's globals, each where the app has
   * registered none. Defaults to `true`.
   */
  tracing?: boolean;
  /** Whether to start registered Pub/Sub subscriptions. Defaults to `true`. */
  subscriptions?: boolean;
}

/** Options for {@link run}. */
export interface RunOptions {
  /**
   * Whether to wrap the served HTTP handler with Encore's server span
   * instrumentation, and to register Encore's OpenTelemetry globals as
   * {@link start} does. Defaults to `true`.
   */
  tracing?: boolean;
  /** Whether to install SIGTERM/SIGINT (and Windows stop-request) shutdown handlers. Defaults to `true`. */
  signals?: boolean;
  /** Whether to start registered Pub/Sub subscriptions. Defaults to `true`. */
  subscriptions?: boolean;
}

/**
 * Initializes the Encore runtime, registers Encore's OpenTelemetry globals,
 * and starts registered Pub/Sub subscriptions without owning an HTTP server
 * or OS signal handlers.
 *
 * Unless `tracing: false`, Encore's tracer provider, propagator and context
 * manager become the OpenTelemetry API's globals, so instrumentation that
 * reads them records through Encore. Each is registered only where the app
 * has registered none: set up your own OpenTelemetry before this call to keep
 * it. The API accepts one registration of each, so one made after this call
 * is refused. Nothing is registered under tests.
 *
 * Idempotent per subsystem: calling `start({ subscriptions: false })` early
 * and calling `start()` again later starts subscriptions on the second call.
 */
export async function start(opts?: StartOptions): Promise<void> {
  // Ensure the native runtime is loaded.
  void RT;
  if (opts?.tracing !== false) {
    registerOTelGlobals();
  }
  if (opts?.subscriptions !== false) {
    startSubscriptions();
  }
}

/**
 * Runs the service until Encore completes graceful shutdown.
 *
 * When given an HTTP `app` (a Node `RequestListener`, a dual HTTP/1.1 + HTTP/2
 * {@link NodeHandler} such as `@connectrpc/connect-node`'s
 * `connectNodeAdapter`, or an object with a Web Fetch handler as its `fetch`),
 * listens on {@link listenAddr} over HTTP/1.1 and unencrypted HTTP/2 (h2c),
 * wraps requests with server spans and Request Context extraction and registers
 * Encore's OpenTelemetry globals as {@link start} does (unless `tracing:
 * false`), starts Pub/Sub subscriptions (unless `subscriptions: false`), and
 * drains in-flight HTTP/1.1 requests and HTTP/2 streams on shutdown before
 * Encore closes infrastructure.
 *
 * When `app` is omitted or `null`, runs as a worker-only service (starting
 * subscriptions and waiting for shutdown without opening an HTTP port).
 *
 * Installs `SIGTERM`/`SIGINT` (and Windows stop-request) handlers unless
 * `signals: false`, in which case call `begin()` from `@encore.dev/sdk/shutdown`
 * to stop the service.
 */
export async function run(app?: App | null, opts?: RunOptions): Promise<void> {
  const tracing = opts?.tracing !== false;
  const signals = opts?.signals !== false;
  const subscriptions = opts?.subscriptions !== false;

  // Ensure the native runtime is loaded.
  void RT;

  let server: DualServer | undefined;
  let unregisterDrain: Disposable | undefined;

  if (app !== undefined && app !== null) {
    const listener = toRequestListener(app, tracing);
    server = createDualServer(listener);

    const {host, port} = parseListenAddr(listenAddr());
    await server.listen(port, host);
    unregisterDrain = onShutdownInternal(({signal}) => server!.close(signal));
  }

  leaveExitToApp();
  if (tracing) {
    registerOTelGlobals();
  }
  if (signals) {
    watchShutdownSignals();
  }
  if (subscriptions) {
    startSubscriptions();
  }

  // Keep the event loop alive in worker-only mode until shutdown begins.
  const keepalive =
    server === undefined ? setInterval(() => {}, 60_000) : undefined;
  try {
    await begunPromise();
    if (keepalive !== undefined) clearInterval(keepalive);
    const result = await completed();
    if (result !== 'success') {
      throw new ShutdownError(
        'Encore shutdown did not complete within its deadline',
      );
    }
  } finally {
    if (keepalive !== undefined) clearInterval(keepalive);
    unregisterDrain?.[Symbol.dispose]();
    if (signals) unwatchShutdownSignals();
  }
}

/** HTTP/2 cleartext (h2c) prior-knowledge connection preface (RFC 9113 §3.4). */
const H2_PREFACE = Buffer.from('PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n');

/** Timeout waiting for the first bytes that identify HTTP/1.1 vs HTTP/2. */
const PREFACE_TIMEOUT_MS = 10_000;

/** Hop-by-hop headers forbidden in HTTP/2 responses (RFC 9113 §8.2.2). */
const HTTP2_FORBIDDEN_HEADERS = new Set([
  'connection',
  'keep-alive',
  'proxy-connection',
  'te',
  'transfer-encoding',
  'upgrade',
]);

interface DualServer {
  listen(port: number, host?: string): Promise<void>;
  close(signal?: AbortSignal): Promise<void>;
}

/**
 * Serves HTTP/1.1 and unencrypted HTTP/2 (h2c prior-knowledge) on a single TCP
 * port by peeking the first 24 bytes of each connection for the HTTP/2 preface.
 */
function createDualServer(listener: NodeHandler): DualServer {
  let closing = false;
  let closePromise: Promise<void> | undefined;

  const pendingSockets = new Set<Socket>();
  const h1Sockets = new Set<Socket>();
  const h1InFlight = new Map<Socket, number>();
  const h2Sessions = new Set<ServerHttp2Session>();

  const h1 = createHttpServer((req, res) => {
    const socket = req.socket;
    h1InFlight.set(socket, (h1InFlight.get(socket) ?? 0) + 1);
    let done = false;
    const onDone = () => {
      if (done) return;
      done = true;
      const remaining = (h1InFlight.get(socket) ?? 1) - 1;
      if (remaining <= 0) h1InFlight.delete(socket);
      else h1InFlight.set(socket, remaining);
      if (closing && remaining <= 0) {
        setImmediate(() => {
          if (!h1InFlight.has(socket)) socket.destroy();
        });
      }
    };
    res.once('finish', onDone);
    res.once('close', onDone);
    listener(req, res);
  });

  const h2 = createHttp2Server((req, res) => {
    listener(req, res);
  });
  h2.on('session', session => {
    h2Sessions.add(session);
    session.once('close', () => h2Sessions.delete(session));
    session.on('error', () => {});
    if (closing) session.close();
  });

  const tcp = createNetServer(socket => {
    if (closing) {
      socket.destroy();
      return;
    }
    pendingSockets.add(socket);
    let buf: Buffer = Buffer.alloc(0);
    const timer = setTimeout(() => {
      cleanup();
      socket.destroy();
    }, PREFACE_TIMEOUT_MS);
    timer.unref();

    const cleanup = () => {
      clearTimeout(timer);
      pendingSockets.delete(socket);
      socket.off('data', onData);
      socket.off('error', onError);
      socket.off('end', onEnd);
      socket.off('close', onClose);
    };

    const dispatch = (isH2: boolean) => {
      cleanup();
      if (isH2) {
        socket.pause();
        h2.emit('connection', replaySocket(socket, buf));
      } else {
        h1Sockets.add(socket);
        socket.once('close', () => {
          h1Sockets.delete(socket);
          h1InFlight.delete(socket);
        });
        if (buf.length > 0) socket.unshift(buf);
        h1.emit('connection', socket);
      }
    };

    const onData = (chunk: Buffer) => {
      buf = buf.length === 0 ? chunk : Buffer.concat([buf, chunk]);
      const n = Math.min(buf.length, H2_PREFACE.length);
      if (!buf.subarray(0, n).equals(H2_PREFACE.subarray(0, n))) {
        dispatch(false);
        return;
      }
      if (buf.length >= H2_PREFACE.length) {
        dispatch(true);
      }
    };
    const onEnd = () => {
      if (buf.length > 0) dispatch(false);
      else {
        cleanup();
        socket.destroy();
      }
    };
    const onError = () => cleanup();
    const onClose = () => cleanup();

    socket.on('data', onData);
    socket.once('end', onEnd);
    socket.once('error', onError);
    socket.once('close', onClose);
  });

  return {
    listen(port: number, host?: string): Promise<void> {
      return new Promise<void>((resolve, reject) => {
        const onError = (err: Error) => reject(err);
        tcp.once('error', onError);
        tcp.listen(port, host, () => {
          tcp.off('error', onError);
          resolve();
        });
      });
    },

    close(signal?: AbortSignal): Promise<void> {
      if (closePromise) return closePromise;
      closing = true;
      for (const sock of pendingSockets) sock.destroy();
      for (const sock of h1Sockets) {
        if (!h1InFlight.has(sock)) sock.destroy();
      }
      const force = () => {
        for (const sock of h1Sockets) sock.destroy();
        for (const session of h2Sessions) session.destroy();
      };
      if (signal?.aborted) {
        force();
      } else {
        signal?.addEventListener('abort', force, {once: true});
      }

      const sessionDrains = Array.from(
        h2Sessions,
        session =>
          new Promise<void>(resolve => {
            if (session.closed || session.destroyed) {
              resolve();
              return;
            }
            session.once('close', () => resolve());
            session.close();
          }),
      );
      const tcpClosed = new Promise<void>(resolve => {
        tcp.close(() => resolve());
      });

      closePromise = Promise.all([tcpClosed, ...sessionDrains]).then(
        () => {
          signal?.removeEventListener('abort', force);
        },
        () => {
          signal?.removeEventListener('abort', force);
        },
      );
      return closePromise;
    },
  };
}

/**
 * Wraps `socket` in a Duplex stream that replays `prefix` before streaming
 * subsequent data from `socket`. Node's `http2.Server` attaches directly to a
 * raw socket's native handle (bypassing JS `socket.unshift`), so replaying
 * through a JS Duplex lets the HTTP/2 parser observe the peeked preface bytes.
 */
function replaySocket(socket: Socket, prefix: Buffer): Duplex {
  let pending: Buffer | null = prefix;
  let reading = false;
  const wrapper = new Duplex({
    read() {
      if (pending !== null) {
        const buf = pending;
        pending = null;
        if (!this.push(buf)) return;
      }
      if (!reading) {
        reading = true;
        socket.resume();
      }
    },
    write(chunk, encoding, cb) {
      if (socket.destroyed) {
        cb(new Error('socket destroyed'));
        return;
      }
      if (socket.write(chunk, encoding)) {
        cb();
        return;
      }
      let settled = false;
      const done = (err?: Error) => {
        if (settled) return;
        settled = true;
        socket.off('drain', onDrain);
        socket.off('close', onClose);
        socket.off('error', onError);
        cb(err);
      };
      const onDrain = () => done();
      const onClose = () => done();
      const onError = (err: Error) => done(err);
      socket.once('drain', onDrain);
      socket.once('close', onClose);
      socket.once('error', onError);
    },
    final(cb) {
      socket.end(cb);
    },
    destroy(err, cb) {
      socket.destroy(err ?? undefined);
      cb(err);
    },
  });

  socket.on('data', chunk => {
    if (!wrapper.push(chunk)) {
      reading = false;
      socket.pause();
    }
  });
  socket.once('end', () => wrapper.push(null));
  socket.once('error', err => wrapper.destroy(err));
  socket.once('close', () => {
    if (!wrapper.destroyed) wrapper.destroy();
  });

  Object.defineProperties(wrapper, {
    remoteAddress: {get: () => socket.remoteAddress},
    remotePort: {get: () => socket.remotePort},
    remoteFamily: {get: () => socket.remoteFamily},
    localAddress: {get: () => socket.localAddress},
    localPort: {get: () => socket.localPort},
    encrypted: {get: () => false},
  });
  const sockLike = wrapper as Duplex & {
    setTimeout: Socket['setTimeout'];
    setNoDelay: Socket['setNoDelay'];
    setKeepAlive: Socket['setKeepAlive'];
    ref: () => Duplex;
    unref: () => Duplex;
  };
  sockLike.setTimeout = (...args: Parameters<Socket['setTimeout']>) => {
    socket.setTimeout(...args);
    return socket;
  };
  sockLike.setNoDelay = (...args: Parameters<Socket['setNoDelay']>) => {
    socket.setNoDelay(...args);
    return socket;
  };
  sockLike.setKeepAlive = (...args: Parameters<Socket['setKeepAlive']>) => {
    socket.setKeepAlive(...args);
    return socket;
  };
  sockLike.ref = () => {
    socket.ref();
    return wrapper;
  };
  sockLike.unref = () => {
    socket.unref();
    return wrapper;
  };
  return wrapper;
}

function toRequestListener(app: App, tracing: boolean): NodeHandler {
  // A function is a Node listener, however many parameters it declares: a
  // wrapper or a bound function declares fewer than the two it is called
  // with. Only an object's `fetch` is a Fetch handler.
  if (typeof app === 'function') {
    const listener = refusingResponses(app as NodeHandler);
    return tracing ? instrumentNode(listener) : listener;
  }
  const fn: FetchHandler = req => app.fetch(req);
  return fetchToNodeListener(tracing ? instrumentFetch(fn) : fn);
}

/**
 * `listener`, answering 500 and saying why when it returns a `Response`, or
 * is an async function that resolves to one: it is a Fetch handler, which as
 * a Node listener would leave every request unanswered.
 */
function refusingResponses(listener: NodeHandler): NodeHandler {
  let said = false;
  const refuse = (res: NodeResponse) => {
    if (!said) {
      said = true;
      console.error(
        'encore: the function given to run() returned a Response. ' +
          'A function is served as a Node request listener; ' +
          'pass a Fetch handler as run({fetch: handler}).',
      );
    }
    if (!res.headersSent) {
      res.statusCode = 500;
      res.end('Internal Server Error');
    } else if (!res.writableEnded) {
      res.destroy();
    }
  };
  // What an async function returns is a promise of that call's own, which
  // nothing else can hold: its rejection is as unhandled with this watching
  // it as without. A promise any other function returns may be one the app
  // handles the rejection of, and watching it would make a second promise
  // whose rejection nothing handles, so it is left alone.
  const isAsync =
    Object.prototype.toString.call(listener) === '[object AsyncFunction]';
  return function (this: unknown, req, res) {
    const out: unknown = Reflect.apply(listener, this, [req, res]);
    if (out instanceof Response) {
      refuse(res);
    } else if (isAsync) {
      void (out as Promise<unknown>).then(value => {
        if (value instanceof Response) refuse(res);
      });
    }
  };
}

function fetchToNodeListener(handler: FetchHandler): NodeHandler {
  return (req: NodeRequest, res: NodeResponse) => {
    void (async () => {
      try {
        const request = toWebRequest(req);
        const response = await handler(request);
        await writeWebResponse(response, res);
      } catch (err) {
        if (!res.headersSent) {
          // Not the headers of a response that failed before it was sent.
          for (const name of res.getHeaderNames()) res.removeHeader(name);
          res.statusCode = 500;
          res.end('Internal Server Error');
        } else if (!res.writableEnded) {
          res.destroy(err instanceof Error ? err : undefined);
        }
      }
    })();
  };
}

function toWebRequest(req: NodeRequest): Request {
  const rawHost = req.headers.host || req.headers[':authority'];
  const host = (Array.isArray(rawHost) ? rawHost[0] : rawHost) || 'localhost';
  const proto =
    'scheme' in req && req.scheme
      ? req.scheme
      : (req.socket as {encrypted?: boolean}).encrypted
        ? 'https'
        : 'http';
  const url = `${proto}://${host}${req.url || '/'}`;
  const headers = new Headers();
  for (let i = 0; i + 1 < req.rawHeaders.length; i += 2) {
    const name = req.rawHeaders[i]!;
    // HTTP/2 pseudo-headers (:method, :path, :authority, :scheme) are invalid
    // in Fetch Headers.
    if (name.startsWith(':')) continue;
    headers.append(name, req.rawHeaders[i + 1]!);
  }
  const method = req.method || 'GET';
  const hasBody = method !== 'GET' && method !== 'HEAD';
  const init: RequestInit & {duplex?: 'half'} = {method, headers};
  if (hasBody) {
    init.body = Readable.toWeb(req) as unknown as RequestInit['body'];
    init.duplex = 'half';
  }
  return new Request(url, init);
}

async function writeWebResponse(
  response: Response,
  res: NodeResponse,
): Promise<void> {
  const isHttp2 = 'stream' in res;
  res.statusCode = response.status;
  response.headers.forEach((value, key) => {
    if (isHttp2 && HTTP2_FORBIDDEN_HEADERS.has(key.toLowerCase())) return;
    const existing = res.getHeader(key);
    if (existing === undefined) {
      res.setHeader(key, value);
    } else if (Array.isArray(existing)) {
      res.setHeader(key, [...existing, value]);
    } else {
      res.setHeader(key, [String(existing), value]);
    }
  });
  if (!response.body) {
    res.end();
    return;
  }
  const reader = response.body.getReader();
  // A client that has gone reads no more of the body: stop producing it.
  const cancel = (): void => {
    reader.cancel().catch(() => {});
  };
  res.once('close', cancel);
  try {
    while (!res.destroyed) {
      const {done, value} = await reader.read();
      if (done) break;
      // Read no further until the client has taken what is written, so a
      // slow client never has the whole body buffered for it.
      if (value) {
        const ok = (res as Writable).write(value);
        if (!ok || needsSocketDrain(res)) await drained(res);
      }
    }
    // Only a body read to its end: one that fails is thrown to the caller,
    // which closes the connection instead of ending a truncated response.
    // And one whose client had gone before it could be watched for, as when
    // the handler answers after it, is cancelled here.
    if (res.destroyed) cancel();
    else res.end();
  } finally {
    res.off('close', cancel);
    reader.releaseLock();
  }
}

function needsSocketDrain(res: NodeResponse): boolean {
  // HTTP/2 applies per-stream flow control on `res` itself; for HTTP/1.1 on a
  // custom net.Socket under Bun, ServerResponse can emit 'drain' while the
  // underlying TCP socket is still backpressured.
  return !('stream' in res) && Boolean(res.socket?.writableNeedDrain);
}

/** Resolves once `res` can be written to again, or has closed. */
function drained(res: NodeResponse): Promise<void> {
  return new Promise(resolve => {
    if (res.destroyed) {
      resolve();
      return;
    }
    const target: Writable = needsSocketDrain(res)
      ? (res.socket as Writable)
      : (res as Writable);
    const done = (): void => {
      target.off('drain', done);
      target.off('close', done);
      res.off('close', done);
      resolve();
    };
    target.once('drain', done);
    target.once('close', done);
    res.once('close', done);
  });
}

function parseListenAddr(addr: string): {host?: string; port: number} {
  const i = addr.lastIndexOf(':');
  const port = Number(addr.slice(i + 1));
  if (i < 0 || !Number.isInteger(port) || port < 0 || port > 65535) {
    throw new Error(
      `encore: listen address (${JSON.stringify(addr)}) is not a valid host:port`,
    );
  }
  let host = addr.slice(0, i);
  if (host.startsWith('[') && host.endsWith(']')) host = host.slice(1, -1);
  return {host: host || undefined, port};
}
