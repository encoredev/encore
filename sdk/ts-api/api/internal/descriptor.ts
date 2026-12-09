// Contract between the generated service entry point
// (`<node_modules>/.encore/<service>/entry.ts`) and `serve()`. The same
// static analysis produces both these descriptors and the app metadata, so
// they always agree.

import type {StreamDirection} from '../stream';

/** Options passed to `serve()` to start a service. */
export interface ServeOptions {
  /** The service name. */
  service: string;
  /** The default export of the service's `index.ts` (a `Service`), or
   * undefined if none is exported. */
  definition?: unknown;
  endpoints: EndpointEntry[];
}

/** Descriptor for a single endpoint of the service. */
export interface EndpointEntry {
  /** The exported `api()`, `api.raw()`, or `api.stream…()` value. */
  value: unknown;
  /** The endpoint name (matching its export name). */
  name: string;
  raw: boolean;
  /** Uppercase, sorted HTTP methods; never empty (`"*"` is already expanded). */
  methods: string[];
  /** Route path using `{param}` syntax (e.g., `/users/{id}`); a trailing
   * `{*rest}` captures the remainder of the path. */
  path: string;
  expose: boolean;
  tags: Record<string, string>;
  sensitive: boolean;
  /** One encoding per group of methods; empty for raw endpoints. */
  request: RequestEncoding[];
  /** Omitted for raw endpoints. */
  response?: ResponseEncoding;
  /** Maximum request body size in bytes, or null/undefined for no limit. */
  bodyLimit?: number | null;
  /** Set for stream endpoints, whose `request` is the handshake. */
  stream?: StreamEncoding;
}

/** The messages of a stream endpoint. */
export interface StreamEncoding {
  /** Which way they travel. */
  direction: StreamDirection;
  /** JSON Schema of a message the client sends (as `RequestEncoding.schema`),
   * unless the direction is `out`. */
  incoming?: object;
  /** Whether what the handler returns is sent as the last message. */
  response?: boolean;
}

/** Wire encoding for requests matching one of `methods`. */
export interface RequestEncoding {
  methods: string[];
  /** Fields carried outside the request body. `schema` is the field's JSON
   * Schema with `$ref`s resolved (a scalar, a string-literal enum, or an array
   * of one). */
  params: Param[];
  /** JSON Schema (2020-12 subset) for the full request object passed to the
   * handler (params and body fields combined), using `"$defs"` for named types
   * and `"$ref": "#/$defs/<name>"`. Omitted when the endpoint takes no request
   * parameter. */
  schema?: object;
}

/** A request field carried outside the request body. */
export interface Param {
  /** Property name in the request object. */
  field: string;
  /** Wire name of the header, query parameter, cookie, or path parameter. */
  name: string;
  location: 'path' | 'query' | 'header' | 'cookie';
  schema: object;
  optional: boolean;
}

/** Wire encoding for a typed endpoint's response. */
export interface ResponseEncoding {
  /** Response fields sent as HTTP headers instead of in the JSON body. */
  headers: {field: string; name: string}[];
  /** Response fields sent as `Set-Cookie` headers (a value or `CookieWithOptions`). */
  cookies?: {field: string; name: string}[];
  /** Response field holding the HTTP status code, if any. */
  status?: string;
}
