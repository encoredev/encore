/**
 * Shared runtime for generated Gateway Clients, handling request construction,
 * header and auth merging, and error handling. Generated code contains only
 * per-app types, methods, and environment resolution.
 */

import { graphqlSubscribe, websocketURL } from "./graphql-ws.js";
import type { GraphQLRequest } from "./graphql-ws.js";
import { openStream, streamProtocols } from "./stream.js";
import type { StreamIn, StreamInOut, StreamOut, WebSocketFactory } from "./stream.js";

/** The transport used for requests; defaults to the global `fetch`. */
export type Fetcher = typeof fetch;

/**
 * Returns headers to attach to each request. Called per request so refreshed
 * tokens take effect without creating a new client.
 */
export type AuthFn = () => Record<string, string> | Promise<Record<string, string>>;

/** Options accepted by every generated Gateway Client. */
export interface ClientOptions {
  /**
   * The gateway's base URL, e.g. `https://api.example.com`. A system test
   * suite's client, which takes `Partial<ClientOptions>`, defaults it to the
   * gateway's in the test session.
   */
  baseURL: string;
  /** Headers sent with every request. */
  headers?: Record<string, string>;
  /** Auth hook invoked on every request. Returned headers override `headers`. */
  auth?: AuthFn;
  /** Overrides the fetch transport (e.g. for middleware or testing). */
  fetcher?: Fetcher;
  /** Opens the WebSockets of streams. Defaults to the global `WebSocket`. */
  webSocket?: WebSocketFactory;
}

/** Error thrown when the gateway responds with a non-2xx status. */
export class APIError extends Error {
  constructor(
    public readonly status: number,
    public readonly body: string,
  ) {
    super(`api error: status ${status}: ${body}`);
    this.name = "APIError";
  }
}

/** A query parameter value; `undefined` and `null` omit the parameter. */
export type QueryValue =
  | string
  | number
  | boolean
  | undefined
  | null
  | (string | number | boolean)[];

/** Options a generated Gateway Client method takes for one call. */
export interface CallOptions {
  /**
   * Aborts the call: an in-flight request is cancelled and the call rejects
   * with the signal's reason, as `fetch` does. Pass one to stop a request a
   * page no longer needs, such as when it navigates away.
   */
  signal?: AbortSignal;
}

/** Describes an HTTP request constructed by generated client methods. */
export interface RequestSpec extends CallOptions {
  method: string;
  /** Request path relative to the base URL, with path parameters already encoded. */
  path: string;
  query?: Record<string, QueryValue>;
  /** Per-request headers (such as OpenAPI header parameters). Overrides client-level headers. */
  headers?: Record<string, string | undefined>;
  /** JSON request body. Serialized automatically with `Content-Type: application/json`. Mutually exclusive with `body`. */
  json?: unknown;
  /** Raw request body. Set its `Content-Type` via `headers` if needed. */
  body?: BodyInit;
}

/** Describes a stream opened by generated client methods. */
export interface StreamSpec extends Pick<RequestSpec, "path" | "query" | "headers"> {
  /** Whether the stream's last message is the endpoint's response. */
  response?: boolean;
}

/**
 * Shared HTTP transport used by generated Gateway Clients. A gateway's
 * per-service clients share a single instance so base URL and auth
 * configuration are resolved once.
 */
export class CallClient {
  readonly baseURL: string;
  readonly #fetcher: Fetcher;
  readonly #headers: Record<string, string>;
  readonly #auth?: AuthFn;
  readonly #webSocket: WebSocketFactory;

  /** `baseURL` must already be resolved (see `resolveBaseURL`). */
  constructor(baseURL: string, options?: Omit<ClientOptions, "baseURL">) {
    this.baseURL = baseURL.replace(/\/+$/, "");
    // A detached `fetch` reference loses its receiver binding in browsers.
    this.#fetcher = options?.fetcher ?? ((input, init) => globalThis.fetch(input, init));
    this.#headers = { ...options?.headers };
    this.#auth = options?.auth;
    this.#webSocket =
      options?.webSocket ??
      ((url, protocols) => {
        if (globalThis.WebSocket === undefined) {
          throw new Error("no WebSocket implementation available; pass webSocket in the options");
        }
        return new globalThis.WebSocket(url, protocols);
      });
  }

  /**
   * Performs the request and returns the raw `Response`. Throws `APIError`
   * on any non-2xx status.
   */
  async request(spec: RequestSpec): Promise<Response> {
    const resp = await this.requestRaw(spec);
    if (!resp.ok) {
      throw new APIError(resp.status, await resp.text());
    }
    return resp;
  }

  /**
   * Performs the request and returns the raw `Response` regardless of status
   * code. Useful for protocols like GraphQL that return structured errors in
   * response bodies.
   */
  async requestRaw(spec: RequestSpec): Promise<Response> {
    const url = this.baseURL + pathAndQuery(spec);
    const headers = await this.#requestHeaders(spec.headers);

    let body: BodyInit | undefined = spec.body;
    if (spec.json !== undefined) {
      body = JSON.stringify(spec.json);
      if (!headers.has("Content-Type")) headers.set("Content-Type", "application/json");
    }

    return await this.#fetcher(url, { method: spec.method, headers, body, signal: spec.signal });
  }

  /** The headers of a request: the client's, its auth hook's, its own. */
  async #requestHeaders(own: RequestSpec["headers"]): Promise<Headers> {
    // Header names are case-insensitive, so a later source's header
    // replaces an earlier one's whatever the case of either.
    const headers = new Headers();
    for (const [key, value] of Object.entries(this.#headers)) {
      headers.set(key, value);
    }
    if (this.#auth !== undefined) {
      for (const [key, value] of Object.entries(await this.#auth())) {
        headers.set(key, value);
      }
    }
    for (const [key, value] of Object.entries(own ?? {})) {
      if (value !== undefined) headers.set(key, value);
    }
    return headers;
  }

  /** Opens a stream of messages both to and from the service. */
  async streamInOut<Request, Response>(spec: StreamSpec): Promise<StreamInOut<Request, Response>> {
    return await this.#stream(spec);
  }

  /** Opens a stream of messages from the service. */
  async streamIn<Message>(spec: StreamSpec): Promise<StreamIn<Message>> {
    return await this.#stream(spec);
  }

  /** Opens a stream of messages to the service. */
  async streamOut<Request, Response>(spec: StreamSpec): Promise<StreamOut<Request, Response>> {
    return await this.#stream(spec);
  }

  async #stream(spec: StreamSpec) {
    const headers = await this.#requestHeaders(spec.headers);
    const url = websocketURL(this.baseURL, pathAndQuery(spec));
    const conn = await openStream(this.#webSocket(url, streamProtocols(headers)));
    conn.expectsResponse = spec.response === true;
    return conn;
  }

  /**
   * Executes a GraphQL subscription over `graphql-transport-ws`, yielding each
   * decoded `data` payload. Merges client `headers` and `auth()` into
   * `connection_init` (with `auth()` overriding `headers`, case-insensitively)
   * and opens the socket via the configured `webSocket` factory.
   */
  graphqlSubscribe<T = unknown>(
    path: string,
    request: GraphQLRequest,
  ): AsyncGenerator<T, void, undefined> {
    const hasHeaders = Object.keys(this.#headers).length > 0;
    const hasAuth = this.#auth !== undefined;
    const connectionParams =
      hasHeaders || hasAuth
        ? async () => {
            const merged = new Map<string, [string, string]>();
            for (const [key, value] of Object.entries(this.#headers)) {
              merged.set(key.toLowerCase(), [key, value]);
            }
            if (this.#auth !== undefined) {
              for (const [key, value] of Object.entries(await this.#auth())) {
                merged.set(key.toLowerCase(), [key, value]);
              }
            }
            const out: Record<string, string> = {};
            for (const [, [key, value]] of merged) {
              out[key] = value;
            }
            return out;
          }
        : undefined;
    return graphqlSubscribe<T>(
      {
        url: websocketURL(this.baseURL, path),
        connectionParams,
        webSocketFactory: this.#webSocket,
      },
      request,
    );
  }

  /** Performs the request and decodes the JSON response body. */
  async json<T>(spec: RequestSpec): Promise<T> {
    const resp = await this.request(spec);
    return (await resp.json()) as T;
  }

  /** Performs the request and returns the response body as text. */
  async text(spec: RequestSpec): Promise<string> {
    const resp = await this.request(spec);
    return await resp.text();
  }

  /** Performs the request and returns the response body as bytes. */
  async binary(spec: RequestSpec): Promise<Uint8Array> {
    const resp = await this.request(spec);
    return new Uint8Array(await resp.arrayBuffer());
  }
}

/** A request's path, with its query. */
function pathAndQuery(spec: Pick<RequestSpec, "path" | "query">): string {
  const params = new URLSearchParams();
  for (const [key, value] of Object.entries(spec.query ?? {})) {
    if (value === undefined || value === null) continue;
    for (const v of Array.isArray(value) ? value : [value]) {
      params.append(key, String(v));
    }
  }
  const qs = params.toString();
  return qs === "" ? spec.path : `${spec.path}?${qs}`;
}
