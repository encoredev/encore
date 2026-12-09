## TypeScript

Declare endpoints as exported `const` values initialized with `api(...)` (or `api.raw`, `api.streamIn`, `api.streamOut`, `api.streamInOut`) from `@encore.dev/framework`:

```ts
import { api, type Header, type Query, type Min } from "@encore.dev/framework";

interface GetParams {
  id: number; // matches :id in the path
  locale?: Header<"Accept-Language">;
  limit?: Query<number> & Min<1>;
}

/** Get returns a user. */
export const get = api(
  { method: "GET", path: "/users/:id", tags: { access: "public" } },
  async (p: GetParams): Promise<User> => {
    // ...
  },
);
```

Key rules:

- **Request and response types** must be object types, annotated on the handler or passed as type arguments `api<Request, Response>(...)`. Every `:param` or `{param}` in `path` must match a request field of the same name.
- **Path, header, query, and cookie fields** must be `string`, `number`, `boolean`, string literal unions, or `Date` (header and query fields may also be arrays of those types).
- **Response fields** may use `Cookie<T>` (or `Cookie<CookieWithOptions, "name">`) or `HttpStatus` (at most one per response).
- **Raw endpoints**: `api.raw` handlers receive Node's `(req: IncomingMessage, resp: ServerResponse)`.
- **Headers, body limits, and wildcards**: headers starting with `X-Encore-` are reserved; `bodyLimit` takes a byte count or `null` for unlimited; path wildcards (`*name` or `{*name}`) must be the final segment and bind to `string`.
