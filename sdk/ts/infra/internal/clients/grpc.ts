/**
 * Calls of the generated gRPC clients: the gRPC protocol, over HTTP/2. For
 * the generated code: it may change with the generator.
 *
 * It needs `@bufbuild/protobuf`, `@connectrpc/connect` and
 * `@connectrpc/connect-node`, optional peer dependencies of the SDK that a
 * service with gRPC clients installs:
 *
 * ```sh
 * npm install @bufbuild/protobuf@^2.17 @connectrpc/connect@^2.2 @connectrpc/connect-node@^2.2
 * ```
 *
 * A client's messages are protobuf-es's, which `protoc-gen-es` generates
 * in the consumer's `encore_gen/protos`, a module per `.proto` file: a call
 * takes its method's descriptor of the generated `GenService`, makes its
 * request a message with protobuf-es's `create`, and gives its answers as
 * protobuf-es decodes them, keeping the fields and enum values their schema
 * lacks.
 *
 * Calls go through connect-es's gRPC transport for Node, which speaks
 * HTTP/2 with `node:http2`, under Node and Bun alike: cleartext with prior
 * knowledge (h2c) to an `http://` base URL, and TLS, offering only `h2`, to
 * an `https://` one, trusting the certificates Node's TLS trusts, as those
 * `NODE_EXTRA_CA_CERTS` adds. `fetch` can do neither, nor read trailers, so
 * no gRPC call is sent with a fetch, nor with a client's `fetch` option.
 * The calls to one base URL share one connection, which keeps no process
 * alive while none is in flight.
 *
 * A call carries the trace and Request Context of the context it is made
 * in to the app's own services, as `fetch` of `@encore.dev/sdk/clients`
 * does, and nothing of them anywhere else: a stream, of the context it is
 * called in rather than the one it is first read in. A unary call returns a
 * `Promise`; a server stream is an `AsyncIterable`. Streams are full duplex:
 * a bidirectional stream's answers come as the service sends them, while its
 * requests are still being sent. An answer compressed with gzip or brotli
 * is read; requests are sent uncompressed.
 *
 * Every failure of a call is a {@link CallError}: the status the service
 * answered with, with its details decoded (`grpcDetails`) by the generated
 * files of the client's API, and the files they import; `unavailable` when
 * no answer came, as when the connection failed or was reset;
 * `deadline_exceeded` when the call's timeout, which it sends as its
 * deadline and which runs from its start to its last answer, ran out;
 * `canceled` when its signal aborted it. A request that cannot be made a
 * message fails it with `invalid_argument`. The one failure that is no
 * CallError is the caller's own: a client or bidirectional stream whose
 * requests' iterable throws ends the call, and fails with what it threw, as
 * it was thrown.
 *
 * `@bufbuild/protobuf` is loaded on import, as the generated messages load
 * it. connect-es is loaded by the first call: a module importing the
 * generated clients loads without it, and with no top-level await, so
 * `require()` loads it too. A call made without it fails saying what to
 * install.
 *
 * @hidden
 * @module
 */

import {
  create,
  createRegistry,
  fromBinary,
  type DescFile,
  type DescMessage,
  type DescMethod,
  type DescService,
  type Message,
  type MessageInitShape,
  type MessageShape,
  type Registry,
} from '@bufbuild/protobuf';
import {AnySchema} from '@bufbuild/protobuf/wkt';
import type {ConnectError, Transport} from '@connectrpc/connect';
import {SpanStatusCode, type Context, type Span} from '@opentelemetry/api';
import {prepareClientCall} from '../fetch';
import {activeContext} from '../otel/context';
import {
  anySignal,
  CallError,
  callHeaders,
  deadline,
  errorText,
  failure,
  httpStatus,
  recordResponseHeaders,
  recordResponseTrailers,
  resetResponseInfo,
  type CallOptions,
  type ClientOptions,
  type Deadline,
  type ErrCode,
  type GrpcDetail,
} from './call';
import type {Service} from './mod';

/** The packages the gRPC clients need, each with how to install it. */
const PEERS =
  '@bufbuild/protobuf@^2.17 @connectrpc/connect@^2.2 @connectrpc/connect-node@^2.2';

/** `name`, loaded by `load`, or an error saying which packages to install. */
async function peer<T>(name: string, load: () => Promise<T>): Promise<T> {
  try {
    return await load();
  } catch (err) {
    throw new Error(
      `encore: the generated gRPC clients need ${name}, which is not installed: ` +
        `npm install ${PEERS}`,
      {cause: err},
    );
  }
}

/** The packages the calls go through, loaded by the first call: a module
 * that only imports the clients needs neither, nor waits for them. */
interface Peers {
  connect: typeof import('@connectrpc/connect');
  connectNode: typeof import('@connectrpc/connect-node');
}

/** The peers, once loaded. */
let loading: Promise<Peers> | undefined;

/** The peers, loaded on the first call that needs them: a failed load is
 * tried again by the next call. */
function peers(): Promise<Peers> {
  loading ??= (async () => {
    const [connect, connectNode] = await Promise.all([
      peer('@connectrpc/connect', () => import('@connectrpc/connect')),
      peer(
        '@connectrpc/connect-node',
        () => import('@connectrpc/connect-node'),
      ),
    ]);
    return {connect, connectNode};
  })().catch((err: unknown) => {
    loading = undefined;
    throw err;
  });
  return loading;
}

/** A method of a generated `GenService` of kind `K`, from messages of `I`
 * to messages of `O`. */
export type Method<
  K extends DescMethod['methodKind'],
  I extends DescMessage,
  O extends DescMessage,
> = Omit<DescMethod, 'methodKind' | 'input' | 'output'> & {
  readonly methodKind: K;
  readonly input: I;
  readonly output: O;
};

/** What a call's requests did: whether its caller's iterable threw, and
 * what. */
interface Sent {
  thrown?: {error: unknown};
}

/** The calls of one gRPC service of a service's, made with a client's
 * settings. */
export class ServiceClient {
  /** The registry of {@link files}, once a status's details needed it. */
  private registry: Registry | undefined;

  /**
   * `desc` is the gRPC service's generated `GenService`, and `files` the
   * generated files of its API, which a status's details are decoded with,
   * together with the files they import.
   */
  constructor(
    private readonly svc: Service,
    private readonly client: ClientOptions,
    private readonly desc: DescService,
    private readonly files: readonly DescFile[] = [desc.file],
  ) {}

  /** Calls unary `method` with `request`. */
  async unary<I extends DescMessage, O extends DescMessage>(
    method: Method<'unary', I, O>,
    request: MessageInitShape<I>,
    options?: CallOptions,
  ): Promise<MessageShape<O>> {
    // The context the call is made in, before anything is awaited.
    const ctx = activeContext();
    resetResponseInfo(options);
    // A missing peer is thrown as it is: it is no failure of the call's.
    const p = await peers();
    const m = method as DescMethod;
    const limit = deadline(this.client, options);
    let span: Span | undefined;
    try {
      const input = message(m.input, request);
      const call = await this.prepare(p, m, options, ctx);
      span = call.span;
      const res = await call.transport.unary(
        m as never,
        limit.signal,
        limit.timeout,
        call.headers,
        input,
      );
      if (span) finishRPCSpan(span, okStatus(res), false);
      recordResponseHeaders(options, 200, res.header);
      recordResponseTrailers(options, res.trailer);
      return res.message as MessageShape<O>;
    } catch (err) {
      if (span) {
        const status = limit.signal?.aborted
          ? undefined
          : wireErrorStatus(p, err);
        finishRPCSpan(span, status, true);
      }
      throw this.error(p, limit, err, m, {}, options);
    } finally {
      limit.done();
    }
  }

  /** Calls server-streaming `method` with `request`: its answers. */
  serverStream<I extends DescMessage, O extends DescMessage>(
    method: Method<'server_streaming', I, O>,
    request: MessageInitShape<I>,
    options?: CallOptions,
  ): AsyncIterable<MessageShape<O>> {
    return this.answers(method as DescMethod, options, activeContext(), m =>
      once(message(m.input, request)),
    ) as AsyncIterable<MessageShape<O>>;
  }

  /** Calls client-streaming `method` with `requests`: its one answer. */
  async clientStream<I extends DescMessage, O extends DescMessage>(
    method: Method<'client_streaming', I, O>,
    requests: AsyncIterable<MessageInitShape<I>>,
    options?: CallOptions,
  ): Promise<MessageShape<O>> {
    const m = method as DescMethod;
    let answer: unknown;
    const stream = this.answers(m, options, activeContext(), (m, sent, end) =>
      messages(m.input, requests, sent, end),
    );
    for await (const res of stream) answer = res;
    return answer as MessageShape<O>;
  }

  /** Calls bidirectional-streaming `method` with `requests`: its answers. */
  bidiStream<I extends DescMessage, O extends DescMessage>(
    method: Method<'bidi_streaming', I, O>,
    requests: AsyncIterable<MessageInitShape<I>>,
    options?: CallOptions,
  ): AsyncIterable<MessageShape<O>> {
    return this.answers(
      method as DescMethod,
      options,
      activeContext(),
      (m, sent, end) => messages(m.input, requests, sent, end),
    ) as AsyncIterable<MessageShape<O>>;
  }

  /** The answers of streaming method `m`, made in `ctx`, sent the messages
   * `requests` makes, under the call's limits; failing with a CallError
   * unless the caller's requests threw. */
  private async *answers(
    m: DescMethod,
    options: CallOptions | undefined,
    ctx: Context,
    requests: (
      m: DescMethod,
      sent: Sent,
      end: AbortController,
    ) => AsyncIterable<Message>,
  ): AsyncGenerator<unknown> {
    // A missing peer is thrown as it is: it is no failure of the call's.
    resetResponseInfo(options);
    const p = await peers();
    const limit = deadline(this.client, options);
    // Ends the call's stream however the call ends: a reader that stops
    // early, or requests that throw, end it as its last answer does.
    const end = new AbortController();
    const signal =
      limit.signal === undefined
        ? end.signal
        : anySignal(limit.signal, end.signal);
    const sent: Sent = {};
    let span: Span | undefined;
    let trailer: Headers | undefined;
    let status: number | undefined;
    let failed = true;
    // An abort can end the RPC while the reader is paused between messages.
    const finish = () => {
      if (!span) return;
      finishRPCSpan(span, status, failed);
      span = undefined;
    };
    let streamRes: {header: Headers; trailer: Headers} | undefined;
    try {
      const call = await this.prepare(p, m, options, ctx);
      span = call.span;
      if (span) {
        signal.addEventListener('abort', finish, {once: true});
        if (signal.aborted) finish();
      }
      const res = await call.transport.stream(
        m as never,
        signal,
        limit.timeout,
        call.headers,
        requests(m, sent, end),
      );
      streamRes = res;
      trailer = res.trailer;
      recordResponseHeaders(options, 200, res.header);
      let count = 0;
      for await (const answer of res.message) {
        count++;
        yield answer;
      }
      recordResponseTrailers(options, res.trailer);
      if (span) status = okStatus(res);
      if (m.methodKind === 'client_streaming' && count !== 1) {
        throw failure(
          'unimplemented',
          `${m.parent.typeName}/${m.name}: a client stream ` +
            `was answered with ${count} messages, not one`,
        );
      }
      failed = false;
    } catch (err) {
      // Connect rejects on initial error headers without exposing END_STREAM.
      if (span && !sent.thrown && trailer !== undefined) {
        status ??= wireErrorStatus(p, err, trailer);
      }
      if (streamRes !== undefined) {
        recordResponseTrailers(options, streamRes.trailer);
      }
      throw this.error(p, limit, err, m, sent, options);
    } finally {
      signal.removeEventListener('abort', finish);
      limit.done();
      end.abort();
      finish();
    }
  }

  /** The transport of a call of `m` made in `ctx`, and its headers: with
   * the context's trace and Request Context when the call is for the app's
   * services. */
  private async prepare(
    p: Peers,
    m: DescMethod,
    options: CallOptions | undefined,
    ctx: Context,
  ): Promise<{transport: Transport; headers: Headers; span?: Span}> {
    const headers = callHeaders(this.client, options);
    const base = await this.svc.baseUrl(this.client);
    const rpc = transport(p, base);
    const service = m.parent.typeName;
    const method = m.name;
    const named =
      service.length <= 128 &&
      method.length <= 128 &&
      /^[A-Za-z_]\w*(?:\.[A-Za-z_]\w*)*$/.test(service) &&
      /^[A-Za-z_]\w*$/.test(method);
    const {span} = await prepareClientCall(
      base,
      headers,
      ctx,
      named ? `${service}/${method}` : 'grpc',
      {},
    );
    return {transport: rpc, headers, span};
  }

  /** The error a call of `m` failed with `err` is: what the caller's
   * requests threw, if they did; its timeout's or signal's when either
   * ended it; the status the service answered with; `unavailable` when no
   * answer came; else connect-es's own. */
  private error(
    p: Peers,
    limit: Deadline,
    err: unknown,
    m: DescMethod,
    sent: Sent,
    options?: CallOptions,
  ): unknown {
    if (sent.thrown !== undefined) return sent.thrown.error;
    const {connect} = p;
    const what = `${m.parent.typeName}/${m.name}`;
    // A call its deadline ended failed with deadline_exceeded, whatever
    // ended it first: its timer, connect-es's own, or the service, which
    // grpc-go does by resetting the stream.
    const ended = limit.signal?.aborted === true || limit.expired();
    if (err instanceof connect.ConnectError && !ended) {
      const code = CODES[err.code] ?? 'unknown';
      if (err.isWireError) {
        if (
          options?.responseInfo !== undefined &&
          options.responseInfo.status === 0
        ) {
          recordResponseHeaders(options, 200, err.metadata);
        }
        recordResponseTrailers(options, err.metadata);
        // The status the service sent.
        return new CallError(code, err.rawMessage, {
          cause: err,
          grpcDetails: details(this.types(), err),
        });
      }
      // The connection failed, or failed the call, before an answer came:
      // connect-es gives what Node threw as the cause. Bun closes the
      // streams of a connection that was reset with CANCEL instead, which
      // connect-es reports as canceled with no cause; neither the call's
      // deadline nor its signal ended it, so the connection did.
      if (systemError(err) || err.code === connect.Code.Canceled) {
        return failure('unavailable', `${what}: ${errorText(err)}`, err);
      }
      // An answer that was no gRPC answer, as a proxy's error status, or
      // one connect-es could not read.
      if (
        options?.responseInfo !== undefined &&
        options.responseInfo.status === 0
      ) {
        const match = /^HTTP (\d{3})\b/.exec(err.rawMessage);
        const proxyStatus = match ? Number(match[1]) : httpStatus(code);
        recordResponseHeaders(options, proxyStatus, err.metadata);
      }
      return failure(code, `${what}: ${err.rawMessage}`, err);
    }
    return limit.error(err, what, 'unavailable');
  }

  /** The messages of {@link files} and of the files they import. */
  private types(): Registry {
    this.registry ??= createRegistry(...imports(this.files));
    return this.registry;
  }
}

function finishRPCSpan(
  span: Span,
  status: number | undefined,
  failed: boolean,
): void {
  if (status !== undefined)
    span.setAttribute('encore.grpc.status_code', status);
  if (failed) span.setStatus({code: SpanStatusCode.ERROR});
  span.end();
}

function okStatus(res: {header: Headers; trailer: Headers}): 0 | undefined {
  const header = res.header.get('grpc-status');
  const trailer = res.trailer.get('grpc-status');
  // Connect does not expose whether initial headers ended the stream.
  return trailer === '0' && (header === null || header === '0') ? 0 : undefined;
}

function wireErrorStatus(
  p: Peers,
  err: unknown,
  trailer?: Headers,
): number | undefined {
  // Connect also maps proxy/transport failures and malformed statuses to Codes.
  if (
    err instanceof p.connect.ConnectError &&
    err.isWireError &&
    err.code >= 1 &&
    err.code <= 16 &&
    Number.isInteger(err.code) &&
    (trailer ?? err.metadata).get('grpc-status') === String(err.code)
  )
    return err.code;
  return undefined;
}

/** `files` and every file they import, transitively. */
function imports(files: readonly DescFile[]): DescFile[] {
  const seen = new Set<DescFile>();
  const visit = (file: DescFile) => {
    if (seen.has(file)) return;
    seen.add(file);
    file.dependencies.forEach(visit);
  };
  files.forEach(visit);
  return [...seen];
}

/** One transport per base URL, which every call to it shares, with its
 * connection. */
const transports = new Map<string, Transport>();

/** The transport of base URL `base`. */
function transport(p: Peers, base: string): Transport {
  let t = transports.get(base);
  if (t === undefined) {
    // The gRPC protocol over HTTP/2, of protobuf's binary encoding, reading
    // an answer compressed with gzip or brotli and sending requests
    // uncompressed: connect-es's defaults.
    t = p.connectNode.createGrpcTransport({baseUrl: base});
    transports.set(base, t);
  }
  return t;
}

/** `init` made a message of `desc`, or an `invalid_argument` CallError. A
 * message of `desc` is itself, unknown fields and all. */
function message(desc: DescMessage, init: unknown): Message {
  try {
    return create(desc, init as never);
  } catch (err) {
    throw failure(
      'invalid_argument',
      `invalid ${desc.typeName}: ${errorText(err)}`,
      err,
    );
  }
}

async function* once<T>(value: T): AsyncGenerator<T> {
  yield value;
}

/** `requests`, each made a message of `input`. If the iterable throws, what
 * it threw is kept in `sent`, and `end` ends the call, which fails with it. */
async function* messages(
  input: DescMessage,
  requests: AsyncIterable<unknown>,
  sent: Sent,
  end: AbortController,
): AsyncGenerator<Message> {
  try {
    for await (const request of requests) yield message(input, request);
  } catch (err) {
    sent.thrown = {error: err};
    end.abort();
    throw err;
  }
}

/** Whether `err` failed a call for what Node, or Bun, threw: a connection
 * that failed, was reset or broke the protocol, each of which Node's errors
 * give a code, as `ECONNRESET` or `ERR_HTTP2_ERROR`. */
function systemError(err: ConnectError): boolean {
  const seen = new Set<unknown>();
  for (let e: unknown = err.cause; e instanceof Error && !seen.has(e);) {
    seen.add(e);
    if (typeof (e as {code?: unknown}).code === 'string') return true;
    e = e.cause;
  }
  return false;
}

/** The details of `err`'s status, each decoded by `types` where it has its
 * type, else as the Any it came in. */
function details(types: Registry, err: ConnectError): GrpcDetail[] {
  const out: GrpcDetail[] = [];
  for (const d of err.details) {
    // Those of an answer have the type's name and the encoded message.
    if (!('type' in d) || !(d.value instanceof Uint8Array)) continue;
    const desc = types.getMessage(d.type);
    if (desc !== undefined) {
      try {
        out.push(fromBinary(desc, d.value) as GrpcDetail);
        continue;
      } catch {
        // Not a message of its type: it stays the Any it came in.
      }
    }
    out.push(
      create(AnySchema, {
        // connect-es keeps only the type's name of its URL.
        typeUrl: `type.googleapis.com/${d.type}`,
        value: d.value,
      }) as unknown as GrpcDetail,
    );
  }
  return out;
}

/** The codes of connect-es's `Code`, by number: gRPC's. */
const CODES: ErrCode[] = [
  'unknown', // 0 is no error.
  'canceled',
  'unknown',
  'invalid_argument',
  'deadline_exceeded',
  'not_found',
  'already_exists',
  'permission_denied',
  'resource_exhausted',
  'failed_precondition',
  'aborted',
  'out_of_range',
  'unimplemented',
  'internal',
  'unavailable',
  'data_loss',
  'unauthenticated',
];
