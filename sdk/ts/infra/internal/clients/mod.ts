/**
 * What the service clients Encore generates call through: a service, looked
 * up on the first call that needs it, and its HTTP calls. For the generated
 * code: it may change with the generator. Code calling the clients takes
 * their errors and options from `@encore.dev/sdk/clients`.
 *
 * Nothing here loads the runtime until a call needs a service's base URL, so
 * a generated client given a `baseUrl` runs without Encore, as against a
 * mock server in a plain test.
 *
 * @hidden
 * @module
 */

import {
  CallError,
  callHeaders,
  deadline,
  errorBody,
  errorText,
  failure,
  fetchFor,
  httpStatus,
  isErrCode,
  recordResponseHeaders,
  resetResponseInfo,
  type CallOptions,
  type ClientOptions,
  type ErrCode,
  type GraphQLError,
} from './call';

import * as streams from './stream';

export {
  CallError,
  ResponseInfo,
  type CallOptions,
  type ClientOptions,
  type ErrCode,
} from './call';
export type {StreamCall, StreamIn, StreamInOut, StreamOut} from './stream';

/**
 * One HTTP call of a generated client. For the generated code: it may change
 * with the generator.
 *
 * @hidden
 */
export interface HttpCall {
  method: string;
  /** The path, already encoded, starting with `/`. */
  path: string;
  /** Query parameters; one `undefined` or `null` is left out, an array is
   * sent once per element. */
  query?: [string, unknown][];
  /** Header parameters; one `undefined` or `null` is left out. */
  headers?: [string, unknown][];
  /** A body sent as JSON. */
  json?: unknown;
  /** A body sent as it is, of `contentType`. */
  body?: Uint8Array | string;
  contentType?: string;
}

/**
 * A service the generated clients call, looked up on the first call that
 * needs its base URL. For the generated code: it may change with the
 * generator.
 *
 * @hidden
 */
export class Service {
  /** The base URL, once looked up. */
  private base: Promise<string> | undefined;

  constructor(readonly name: string) {}

  /**
   * The base URL calls made with `client` go to, without a trailing slash:
   * its `baseUrl`, else the one Encore gives the service.
   */
  async baseUrl(client: ClientOptions): Promise<string> {
    if (client.baseUrl !== undefined) return client.baseUrl.replace(/\/+$/, '');
    // A failed lookup is tried again by the next call.
    this.base ??= lookup(this.name).catch((err: unknown) => {
      this.base = undefined;
      throw err;
    });
    return this.base;
  }

  /** Sends `call`, and decodes its answer from JSON. */
  async json<T>(
    client: ClientOptions,
    options: CallOptions | undefined,
    call: HttpCall,
  ): Promise<T> {
    return this.send(client, options, call, async res => {
      const text = await res.text();
      // An empty answer is JSON's `null`.
      if (text === '') return null as T;
      try {
        return JSON.parse(text) as T;
      } catch (err) {
        throw failure(
          'internal',
          `decoding the answer: ${errorText(err)}`,
          err,
        );
      }
    });
  }

  /** Sends `call`, and reads its answer's body. */
  async bytes(
    client: ClientOptions,
    options: CallOptions | undefined,
    call: HttpCall,
  ): Promise<Uint8Array> {
    return this.send(
      client,
      options,
      call,
      async res => new Uint8Array(await res.arrayBuffer()),
    );
  }

  /** Sends `call`, and drops its answer. */
  async empty(
    client: ClientOptions,
    options: CallOptions | undefined,
    call: HttpCall,
  ): Promise<void> {
    await this.send(client, options, call, async res => {
      await res.body?.cancel();
    });
  }

  /**
   * Sends GraphQL `document` with `variables` to the service's `path`, and
   * returns the answer's `field` of its data. A variable left `undefined` is
   * left out, which a `null` is not. A `required` field missing or null fails
   * the call with `internal`.
   */
  /**
   * POSTs a GraphQL document and variables to `path` and returns the decoded
   * `data` object. Throws a CallError with `graphqlErrors` when the response
   * contains non-empty `errors`.
   */
  async graphqlData<T>(
    client: ClientOptions,
    options: CallOptions | undefined,
    path: string,
    document: string,
    variables: Record<string, unknown>,
  ): Promise<T> {
    const call: HttpCall = {
      method: 'POST',
      path,
      json: {query: document, variables},
    };
    return this.exchange(client, options, call, async res => {
      const text = await res.text();
      let envelope: {data?: unknown; errors?: unknown} | undefined;
      try {
        const parsed: unknown = JSON.parse(text);
        if (typeof parsed === 'object' && parsed !== null) {
          envelope = parsed as {data?: unknown; errors?: unknown};
        }
      } catch {
        envelope = undefined;
      }
      const errors = envelope?.errors;
      if (
        errors !== undefined &&
        errors !== null &&
        !(Array.isArray(errors) && errors.length === 0)
      ) {
        throw graphqlError(errors, res.status);
      }
      if (!res.ok) throw errorBody(res, text);
      const data = envelope?.data;
      if (data === undefined || data === null) {
        throw failure(
          'unknown',
          'graphql: the answer has neither data nor errors',
        );
      }
      return data as T;
    });
  }

  /**
   * POSTs a GraphQL document and variables to `path` and returns `data[field]`.
   */
  async graphql<T>(
    client: ClientOptions,
    options: CallOptions | undefined,
    path: string,
    document: string,
    variables: Record<string, unknown>,
    field: string,
    required = false,
  ): Promise<T> {
    const data = await this.graphqlData<Record<string, unknown>>(
      client,
      options,
      path,
      document,
      variables,
    );
    const value = data[field] ?? null;
    if (value === null && required) {
      throw failure(
        'internal',
        `graphql: the answer's ${field} is missing or null`,
      );
    }
    return value as T;
  }

  /**
   * Executes a GraphQL subscription over `graphql-transport-ws` at `path`,
   * returning a {@link streams.StreamIn} yielding each `next` payload's `data`.
   */
  async graphqlSubscribe<T>(
    client: ClientOptions,
    options: CallOptions | undefined,
    path: string,
    document: string,
    variables: Record<string, unknown>,
  ): Promise<streams.StreamIn<T>> {
    resetResponseInfo(options);
    const url = (await this.baseUrl(client)) + path;
    const shown = `GET ${shownUrl(url)}`;
    return streams.graphqlSubscribe<T>(
      client,
      options,
      url,
      shown,
      document,
      variables,
      graphqlError,
    );
  }

  /** Connects to an `api.streamInOut` endpoint. */
  async streamInOut<Req, Res>(
    client: ClientOptions,
    options: CallOptions | undefined,
    call: streams.StreamCall,
  ): Promise<streams.StreamInOut<Req, Res>> {
    return streams.inOut(await this.connect(client, options, call));
  }

  /** Connects to an `api.streamOut` endpoint. */
  async streamIn<Msg>(
    client: ClientOptions,
    options: CallOptions | undefined,
    call: streams.StreamCall,
  ): Promise<streams.StreamIn<Msg>> {
    return streams.receiver(await this.connect(client, options, call));
  }

  /** Connects to an `api.streamIn` endpoint. */
  async streamOut<Req, Res>(
    client: ClientOptions,
    options: CallOptions | undefined,
    call: streams.StreamCall,
  ): Promise<streams.StreamOut<Req, Res>> {
    const conn = await this.connect(client, options, call);
    return streams.sender(conn, call.response === true);
  }

  private async connect(
    client: ClientOptions,
    options: CallOptions | undefined,
    call: streams.StreamCall,
  ): Promise<streams.Connection> {
    resetResponseInfo(options);
    const url = (await this.baseUrl(client)) + address(call);
    const shown = `GET ${shownUrl(url)}`;
    return streams.connect(client, options, url, shown, headerParams(call));
  }

  /** Sends `call`, failing on an error answer, and reads the answer with
   * `read`. */
  private async send<T>(
    client: ClientOptions,
    options: CallOptions | undefined,
    call: HttpCall,
    read: (res: Response) => Promise<T>,
  ): Promise<T> {
    return this.exchange(client, options, call, async res => {
      if (!res.ok) throw errorBody(res, await res.text());
      return read(res);
    });
  }

  /** Sends `call` and reads its answer with `read`, under the call's
   * timeout and signal, which cover the answer's body too. */
  private async exchange<T>(
    client: ClientOptions,
    options: CallOptions | undefined,
    call: HttpCall,
    read: (res: Response) => Promise<T>,
  ): Promise<T> {
    resetResponseInfo(options);
    const limit = deadline(client, options);
    try {
      const url = (await this.baseUrl(client)) + address(call);
      const headers = callHeaders(client, options, headerParams(call));
      let body: RequestInit['body'];
      if (call.json !== undefined) {
        headers.set('Content-Type', 'application/json');
        try {
          body = JSON.stringify(call.json);
        } catch (err) {
          // A cycle, or a BigInt, which JSON has no form for.
          throw failure(
            'invalid_argument',
            `encoding the body: ${errorText(err)}`,
            err,
          );
        }
      } else if (call.body !== undefined) {
        if (call.contentType !== undefined) {
          headers.set('Content-Type', call.contentType);
        }
        // TS ≥5.7's Uint8Array<ArrayBufferLike> is no BodyInit, though fetch
        // takes one.
        body = call.body as RequestInit['body'];
      }
      let res: Response;
      try {
        res = await fetchFor(client)(url, {
          method: call.method,
          headers,
          body,
          signal: limit.signal,
        });
      } catch (err) {
        throw limit.error(
          err,
          `${call.method} ${shownUrl(url)}`,
          'unavailable',
        );
      }
      recordResponseHeaders(options, res.status, res.headers);
      try {
        return await read(res);
      } catch (err) {
        if (err instanceof CallError) throw err;
        throw limit.error(err, 'reading the answer', 'unavailable');
      }
    } finally {
      limit.done();
    }
  }
}

/**
 * The service named `name`, looked up on the first call that needs it. For
 * the generated code: it may change with the generator.
 *
 * @hidden
 */
export function service(name: string): Service {
  return new Service(name);
}

/** The base URL Encore gives `name`: the env module, and with it the
 * runtime, is loaded only now, so a client given a `baseUrl` runs without
 * Encore. Encore gives a service every service it has clients of, so a
 * service it does not know throws, as `env.service` does, rather than
 * failing the call. */
async function lookup(name: string): Promise<string> {
  const env = await import('../../env/mod');
  return env.service(name).url;
}

/** `url` as an error shows it: without its query, fragment or credentials,
 * which may hold secrets, as an error that escapes a handler is logged. */
function shownUrl(url: string): string {
  return url
    .replace(/[?#].*$/s, '')
    .replace(/^([a-z][a-z0-9+.-]*:\/\/)[^/@]*@/i, '$1');
}

/** A call's path and query. */
function address(call: Pick<HttpCall, 'path' | 'query'>): string {
  const query = new URLSearchParams();
  for (const [name, value] of call.query ?? []) {
    for (const v of Array.isArray(value) ? value : [value]) {
      if (v !== undefined && v !== null) query.append(name, paramText(v));
    }
  }
  const qs = query.toString();
  return qs === '' ? call.path : `${call.path}?${qs}`;
}

/** A call's header parameters that are set. */
function headerParams(call: Pick<HttpCall, 'headers'>): [string, string][] {
  const params: [string, string][] = [];
  for (const [name, value] of call.headers ?? []) {
    if (value !== undefined && value !== null) {
      params.push([name, paramText(value)]);
    }
  }
  return params;
}

/** A parameter's text: a structured one as JSON. */
function paramText(value: unknown): string {
  return typeof value === 'object' ? JSON.stringify(value) : String(value);
}

/** The error a GraphQL answer with `errors` in it is. */
function graphqlError(errors: unknown, status: number): CallError {
  const list: GraphQLError[] = (Array.isArray(errors) ? errors : [errors]).map(
    e =>
      typeof e === 'object' && e !== null && !Array.isArray(e)
        ? (e as GraphQLError)
        : {message: JSON.stringify(e)},
  );
  const first = list[0]?.extensions?.['code'];
  const lower = typeof first === 'string' ? first.toLowerCase() : undefined;
  const code: ErrCode = isErrCode(lower) ? lower : 'unknown';
  const message = list
    .map(e => (typeof e.message === 'string' ? e.message : ''))
    .join('; ');
  return new CallError(code, message, {
    status: status >= 400 ? status : httpStatus(code),
    graphqlErrors: list,
  });
}
