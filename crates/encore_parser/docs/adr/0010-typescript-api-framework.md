# 0010 — The TypeScript API Framework: `api()`, served by a generated entry

The TypeScript counterpart of [ADR 0023](0023-declarative-go-api-framework.md).
Streaming is [ADR 0021](0021-streaming-apis.md).

## Context

TypeScript services can opt into Encore's typed API framework: endpoints are
exported `api()` values anywhere in the service, middleware is listed on the
service's definition, and Encore wires them together. Services are still
declared by `encore.service.json`, and nothing is generated into app source
files.

## Decision

### Opting in, and the service's definition

A TypeScript service opts in with `"type": "encore-api"`:

```jsonc
{ "name": "users", "lang": "typescript", "type": "encore-api" }
```

Its `index.ts`, if present, default-exports the service definition (such as
middleware):

```ts
import { Service, middleware } from "@encore.dev/framework";

const log = middleware({ target: { expose: true } }, async (req, next) => {
  const resp = await next(req);
  resp.header.set("X-Served-By", "users");
  return resp;
});

export default new Service({ middlewares: [log] });
```

`new Service("users", { … })` is also accepted provided the name matches the
service. Top-level code in `index.ts` runs before the service serves.

### Declaring endpoints

An endpoint is an exported constant initialized with `api()` from
`@encore.dev/framework` in any module under the service root. Its name is the
export's name:

```ts
interface GetParams {
  id: number;                         // the path's :id, by field name
  locale?: Header<"Accept-Language">;
  fields?: Query<string[]>;
}

/** Get returns a user. */
export const get = api(
  { method: "GET", path: "/users/:id", tags: { access: "public" } },
  async (p: GetParams): Promise<User> => { … },
);

export const hook = api.raw(
  { method: "POST", path: "/hook" },
  async (req: IncomingMessage, resp: ServerResponse) => { … },
);
```

- **Options**, read statically: `method` (a method, list, or `"*"`), `path`,
  `tags` (`Record<string, string>`, key-value tags matching ADR 0023),
  `sensitive`, and `bodyLimit` (bytes, or `null` for unlimited; 2 MiB default).
  Gateway exposure is declared in config via `api.expose` rules (ADR 0020; bare
  `expose: true` on `api()` is `ENC0028`). Legacy `auth` is refused (auth lives
  in gateway Middleware). Defaults: path `/<service>.<name>`; `POST` with a
  request, `GET` and `POST` without, every method for a raw endpoint.
- **Paths** accept `:param` or `{param}`, and a final wildcard `*name` or
  `{*name}` bound to a string field.
- **Types** come from handler annotations or `api<Req, Resp>(…)` type
  arguments; the type layer infers nothing (`encore_tstypes` ADR 0001). Raw
  endpoints take Node's `IncomingMessage` and `ServerResponse`.

### Where fields travel & type rules

- A request field matching a path parameter name binds that parameter.
- `Header<"Name">` / `Header<T, "Name">`, `Query<T>` / `Query<T, "name">`, and
  `Cookie<T, "name">` from `@encore.dev/framework` (recognized by import path,
  `encore_tstypes` ADR 0002) place fields in headers, query, or cookies.
- Untagged request fields travel in the query string for `GET`, `HEAD`, and
  `DELETE`, and in the JSON body otherwise.
- Response fields typed `Header<…>`, `Cookie<…>` (with `CookieWithOptions`),
  and `HttpStatus` (200 if 0/absent; wins over middleware) set response
  metadata; remaining fields form the JSON body. `X-Encore-*` headers are
  reserved.
- Parameters accept `string`, `number`, `boolean`, string literal unions, or
  `Date` (or arrays thereof for headers/query). Named scalar/enum aliases
  resolve through their names.
- Index signatures (`[key: string]: V`, `Record<string, V>`) describe map
  bodies or additional JSON properties alongside named fields (disallowed on
  query-only requests). Tuples describe fixed-length (or optional/rest) arrays.
- Validation markers (`Min`, `Max`, `MinLen`, `MaxLen`, `IsEmail`, `IsURL`,
  `StartsWith`, `EndsWith`, `MatchesRegexp`, composable with `&` and `|`,
  including named marker aliases) are enforced per request (`invalid_argument`
  400 on failure). `|` alternatives compile to `Rule::AnyOf` (`x-encore-any-of`
  in decoder schemas) so custom format checks (`IsEmail`, `IsURL`) are evaluated
  inside each branch.
- Properties with a JSDoc `@sensitive` tag produce gateway redaction rules
  (telemetry ADR 0009).
- Generic type aliases whose structure depends on their type arguments
  (`type WithoutId<T> = Omit<T, "id">`, conditional aliases, inline mapped
  operators) are instantiated at each use site; recursive instantiations report
  an error pointing to a named alias that breaks the cycle. Undeclared names
  and non-JSON globals (`Map`, `Uint8Array`) are errors, while types imported
  from external `node_modules` packages degrade to any value.

### The generated entry & runtime

Encore writes `<node_modules>/.encore/<service>/entry.ts` in the nearest
`node_modules` directory (outside app sources, where packages resolve). It
imports the service's `index.ts` and endpoint modules and calls `serve(...)`
from `@encore.dev/framework/internal` with each endpoint's static **descriptor**
(methods, path, effective exposure from `api.expose` rules, merged key-value
tags, wire locations, and JSON Schemas). `encore run` runs it with Bun;
`encore build` bundles it with rolldown (keeping `@encore.dev/framework` and
`@encore.dev/sdk` external).

`@encore.dev/framework` (`sdk/ts-api`) pairs a TypeScript `node:http` server
with a napi-rs native decoder module (`encore-api.node`, pointed to by
`ENCORE_API_RUNTIME_LIB` locally and copied into the package dist in builds)
that compiles descriptors once and coerces/validates incoming requests via
`encore_appconfig`'s validator:

- Requests are decoded before middleware runs so middleware sees decoded
  payloads; decode failures return 400 directly. Unknown JSON request fields
  are stripped rather than rejected (preserving maps/index signatures and
  union branches). An empty request type `{}` passes `{}` rather than
  `undefined`.
- Oversized bodies answer `invalid_argument` with 413 (v1 answered 400), as
  Go's endpoints do; unsupported methods answer `not_found` (404, with `HEAD`
  falling back to `GET`).
- `APIError` answers with its status code; unexpected errors answer `internal`
  and log the cause.
- Request Context is extracted onto the request (`@encore.dev/sdk/reqctx`);
  outgoing propagation uses generated clients or `reqctx.inject`.
- Middleware targets `expose`, `raw`, `isStream`, and key-value `tags`
  (`Record<string, string | true>`).

### Metadata

Emits `api.v1.EncoreApi` from `encore_tsapi` (on `encore_tstypes`), sharing
`encore_apimodel` with `encore_goapi`. Endpoint handlers are identified as
`<relative module path>#<export>`.

## Considered options

- **User-written `main` with class-field endpoints**: rejected to keep the
  idiomatic `export const ... = api(...)` ergonomics.
- **Request decoding inside `encore_sdk_core`**: rejected — keeps framework
  concerns out of the shared Infra SDK core.
- **Descriptors in runtime config**: rejected — the generated entry already
  imports every endpoint and is produced from the same parse.
- **Generated entry outside `node_modules`**: rejected — breaks Node package
  resolution or pollutes app source directories.

## Consequences

- `@encore.dev/framework` ships a platform-specific `encore-api.node` module
  alongside the SDK runtime.
- Typed service-to-service and gateway clients are generated from the
  endpoints' OpenAPI projection ([ADR 0022](0022-clients-of-framework-endpoints.md)).
