# Encore's TypeScript API Framework (@encore.dev/framework)

Declare typed and raw HTTP endpoints with `api()`, served by the entry point
that Encore generates for your service. Built on `@encore.dev/sdk` — services
that define their API via a spec or use another framework do not need this
package. See the [documentation](https://encore.dev/docs/ts).

```ts
import {
  api,
  APIError,
  type Header,
  type Query,
  type Min,
} from '@encore.dev/framework';

interface GetParams {
  id: number; // the path's :id
  locale?: Header<'Accept-Language'>;
  limit?: Query<number> & Min<1>;
}

export const get = api(
  {method: 'GET', path: '/users/:id'},
  async (p: GetParams): Promise<User> => {
    const user = await find(p.id);
    if (!user) throw APIError.notFound('no such user');
    return user;
  },
);
```

To make an endpoint reachable from outside the app, add a route in the
service's `encore.service.json` under `api.expose`:

```json
{
  "name": "users",
  "lang": "typescript",
  "type": "encore-api",
  "api": {"expose": [{"gateway": "api", "path": "/users/{id}"}]}
}
```

Setting `expose: true` on `api()` is rejected (`ENC0028`) because apps have no
default gateway; exposure rules must name a gateway explicitly.

A service's `index.ts` can default-export a `Service` instance to register
middleware:

```ts
import {Service, middleware} from '@encore.dev/framework';

const served = middleware({target: {isRaw: false}}, async (req, next) => {
  const resp = await next(req);
  resp.header.set('X-Served-By', 'users');
  return resp;
});

export default new Service({middlewares: [served]});
```

## Streams

`api.streamIn()`, `api.streamOut()`, and `api.streamInOut()` declare endpoints
that exchange JSON messages with their client over a WebSocket, as in Encore v1:

```ts
interface Handshake {
  room: string; // the path's :room
  name: Query;
}

export const chat = api.streamInOut<Handshake, ClientMessage, ServerMessage>(
  {path: '/chat/:room'},
  async (handshake, stream) => {
    for await (const msg of stream) {
      await stream.send({from: handshake.name, text: msg.text});
    }
  },
);
```

- The handshake type may be left out, and is decoded like a `GET` request's.
- A message the client sends that does not match its type is logged and skipped.
- What an `api.streamIn()` handler returns is sent as the last message.
- The stream is closed when the handler returns. An error closes it with
  WebSocket status `1008` (for errors that would be a `4xx` response) or `1011`,
  and `<code>: <message>` as the reason. Iterating over a stream ends when the
  client disconnects.
- Middleware can target streams with `isStream` and use `req.stream`. Errors
  thrown before the handler is called, or the stream is used, are regular HTTP
  responses.
- Services, system test suites and frontends call streams with the clients
  Encore generates, as they call any endpoint.
- Browsers do not apply CORS to WebSockets, so the gateway does: a page of
  another origin may connect only if the gateway's CORS policy allows its
  origin, with credentials if the request carries cookies or `Authorization`.

## How a request is served

- Requests are routed by HTTP method and path. Unmatched requests return `404`
  (`not_found`). A path's final segment can be a wildcard (`{*rest}`) that
  captures the remainder of the path.
- Request bodies are capped at the endpoint's `bodyLimit` (defaults to 2 MiB;
  set `null` for no limit). Oversized requests return `413` (`invalid_argument`).
  For raw endpoints, bytes are counted as they arrive, and reading a body that
  exceeds the limit fails.
- Typed endpoint requests are decoded by the native module (`encore-api.node`
  in `sdk/ts-api`). Path, query, header, and cookie parameters are coerced to
  their declared types (empty values are omitted except for strings) and merged
  with JSON body fields (fields bound to non-body locations are ignored if sent
  in the body). The result is validated against the request schema and `Date`
  fields are converted to `Date` instances. Invalid requests return `400`
  (`invalid_argument`) identifying the offending field.
- Service middleware wraps matching handlers in the order listed (the first
  middleware is outermost), filtered by each middleware's `target`.
- Response `Header<>` fields are written as HTTP headers, `Cookie<>` fields as
  `Set-Cookie` headers (supporting `Cookie<CookieWithOptions, "name">`), and
  `HttpStatus` fields as the HTTP status code. All remaining fields are
  serialized as JSON. Returning `undefined` responds with `200` and an empty
  body. Headers prefixed with `X-Encore-` are reserved for Encore. Throwing an
  `APIError` responds with its error code and status; any other error is logged
  and returns `500` (`internal`) without exposing details.
- Each request starts a server trace span named after its route, continuing any
  incoming trace context. On `SIGTERM`, the server stops accepting new requests,
  closes open streams (status `1001`), and shuts down cleanly once in-flight
  requests finish.

## Developing

```sh
cargo xtask build-ts-runtime      # @encore.dev/sdk and its native runtime
cargo xtask build-ts-api-runtime  # this package's native module and dist/
bun test                          # in sdk/ts-api/api
cargo test -p encore-api-ts       # the decoder
```

The native module is resolved by walking up from the package directory for
`encore-api.node` or `dist/encore-api.node`, or overridden with
`ENCORE_API_RUNTIME_LIB`.
