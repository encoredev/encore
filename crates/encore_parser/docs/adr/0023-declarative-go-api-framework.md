# 0023 — Declarative Go API Framework, Wire Encoding, and Key-Value Endpoint Tags

## Context

Go services can opt into Encore's typed API framework (`"type": "encore-api"`
in `encore.service.json`) to define HTTP and streaming endpoints in Go with
compile-time type safety, automatic schema extraction, generated clients
([ADR 0022](0022-clients-of-framework-endpoints.md)), and standalone
testability under plain `go run` / `go test` (`httptest.NewServer`).

Rather than comment directives (`//encore:api`), reflection-based runtime
dispatch, or generated `main` overlays, endpoints are declared in a static,
type-safe `api.Service[S]` tree, and endpoint classification tags across both
Go and TypeScript frameworks use key-value maps consistent with all other v2
resources and policies.

## Decision

### 1. Opting in and declarative `api.Service[S]` tree

A Go service opts in via `"type": "encore-api"` in `encore.service.json`
(which may sit alongside declared `api.specs`). The service declares **exactly
one** package-level `api.Service[S]` (or `api.Stateless`) variable anywhere in
its directory subtree — in `package main`, the root package, or a dedicated
subpackage (e.g. `services/users/api`). Zero or more than one `api.Service` in
the subtree is a parse error. The service always owns `main` and serves its
API explicitly with `encore.Run(API.Bind(svc))`.

```go
var API = api.Service[*Service]{
	Use: []api.Middleware{logging},
	Routes: api.Routes[*Service]{
		"GET /users/{id}":           {Expose: []string{"api"}, Tags: api.Tags{"access": "public"}, Handle: api.Handler((*Service).Get)},
		"POST /users":               {Expose: []string{"api"}, Handle: api.Handler((*Service).Create)},
		"POST /webhooks/{provider}": {Expose: []string{"api"}, Handle: api.Raw((*Service).Webhook)},
	},
	Groups: api.Groups[*Service]{
		"/admin": {
			Expose: []string{"admin"},
			Tags:   api.Tags{"access": "admin"},
			Use:    []api.Middleware{requireAdmin},
			Routes: api.Routes[*Service]{
				"DELETE /users/{id}": {Handle: api.NoResp((*Service).Delete)},
			},
			Groups: api.Groups[*Service]{
				"/audit": {
					Routes: api.Routes[*Service]{
						"/logs/{id}": {Handle: api.HandleStreamOutReq((*Service).Logs)},
					},
				},
			},
		},
	},
}
```

Both explicit composite literals and Go 1.28 elided type-inferred `{...}`
composite literals are supported by `encore_goparser` and `encore_goapi`.

### 2. Receivers, interfaces, stateless functions, and subpackages

- **Concrete or interface receiver `S`:** `S` may be a concrete type
  (`*Service`, `Service`) or a Go interface (`type Handler interface { ... }`),
  allowing the API tree to live in a subpackage without circular imports and
  simplifying unit-test mocking.
- **Stateless endpoints:** `api.Stateless` uses plain function adapters
  (`api.Func`, `api.FuncNoReq`, `api.FuncNoResp`, `api.FuncVoid`,
  `api.FuncRaw`, `api.FuncStream*`) and binds via `API.Bind()`.
- **Composable subpackages (`api.Group[S]` and `api.Sub`):** Subpackages
  declare reusable `api.Group[S]` values; different-receiver subpackages
  compose via `api.Sub((*Service).Admin, admin.Routes)`.
- **Typed handler adapters** (direct typed closures with zero
  `reflect.Value.Call` dispatch):
  - Typed: `api.Handler` (`(S, ctx, *Req) (*Resp, error)`), `api.NoReq`,
    `api.NoResp`, `api.Void`.
  - Raw: `api.Raw` (`(S, http.ResponseWriter, *http.Request)`).
  - Streams ([ADR 0021](0021-streaming-apis.md)): `api.HandleStreamIn*`,
    `api.HandleStreamOut*`, `api.HandleStreamInOut*`.
  - Stateless equivalents: `api.Func*`.

### 3. Route keys, inheritance, and options

- **Pattern key:** `"METHOD /path"`, `"M1,M2 /path"`, or `"/path"` (omitted
  method defaults to `GET` for streams, all methods for `Raw`, `POST` when
  taking `*Req`, `GET`+`POST` otherwise). `Methods` on `api.Route` is allowed
  only when the key is path-only. Paths use `{param}` (or `:param`) and an
  optional final wildcard `{*name}` / `*name`.
- **Name & Doc:** Endpoint name defaults to the Go method/function name
  (overridable with `Name`); doc comment comes from the declaration via
  `encore_gotypes` (overridable with `Doc`).
- **Body limit:** `BodyLimit int64` — `0` inherits or defaults to 2 MiB
  (`DefaultBodyLimit`), `> 0` sets an explicit byte limit (`api.KiB`,
  `api.MiB`, …), and `api.NoBodyLimit` (`-1`) disables the limit. It
  applies to `Raw` routes as to typed ones, as TypeScript's raw endpoints
  have it (v1 Go had no limit at all); streams have none. A `Content-Length`
  over the limit answers `invalid_argument` with 413 before the handler runs.
  A body without a length is limited where the server routes the request,
  before any middleware, so a read past the limit fails with
  `*http.MaxBytesError`: a typed route answers it with 413, a raw route's
  handler as it sees fit.
- **Expose:** `Expose []string` — `nil` inherits the parent group's gateways;
  a non-nil slice overrides it (`[]string{}` marks a route internal inside an
  exposed group).
- **Sensitive:** `Sensitive bool` — inherited (`parent || child`).

### 4. Wire encoding and `encoding/json/v2`

The runtime lives in its own Go module, `framework.encore.dev/v2` (`sdk/go-api`,
packages `api` and `errs`), built on `sdk.encore.dev/v2`:

- **Field locations:** Request struct fields tagged `path:"name"`,
  `header:"Name"`, `query:"name"`, or `cookie:"name"` travel in those locations
  (at most one location tag; `-` omits the field). Untagged request fields
  travel in the query string (snake_case) for `GET`/`HEAD`/`DELETE` and in the
  JSON body otherwise. Response fields tagged `header:"Name"`,
  `cookie:"name"`, or `encore:"httpstatus"` set response metadata; all other
  fields form the JSON body. `X-Encore-*` headers are reserved.
- **JSON encoding (`encoding/json/v2`):** Bodies encode/decode with Go 1.27's
  `encoding/json/v2` defaults (case-sensitive names, duplicate names and
  invalid UTF-8 refused, `[]byte`/`[N]byte` as base64, nil slice/map as
  `[]`/`{}`, `omitzero`/`omitempty` for optionality). Fields tagged
  `encore:"sensitive"` produce gateway redaction rules (telemetry ADR 0009).
  Types `encoding/json/v2` rejects (`time.Duration`, `format` tags, malformed
  tags, duplicate field names, channels/funcs/complex numbers) fail at parse
  time (`ENC0045`).
- **Errors (`framework.encore.dev/v2/errs`):** Returned errors encode via
  `errs` (recognizing `*errs.Error`, `context` errors, `sql.ErrNoRows`, and
  SQLSTATE errors); unknown errors answer `internal` and log the cause. Keeping
  `errs` in `framework.encore.dev/v2` avoids coupling the Infra SDK to the API
  framework.

### 5. Serving, standalone testability, and targeted middleware

- **Serving:** `srv := users.API.Bind(svc)` eagerly validates codecs and path
  parameters, compiles direct typed closures, and returns `*api.Server`
  (`http.Handler`), usable directly with `encore.Run(srv)` or
  `httptest.NewServer(srv)`.
- **Outside vs. under Encore:** Outside Encore (`!appconf.UnderEncore()`),
  `API.Bind(svc)` serves using the tree's declared routes without panicking.
  Under Encore, `Server` overlays effective `Service`, `Name`, `ExposedOn`
  (combining tree `Expose` and config `api.expose` rules, ADR 0020), and
  effective `Tags` from `sdkcore.APIRoutesJSON()`, and verifies on startup
  (`EncorePrepare()`) that all parsed framework endpoints were mounted.
- **Context & middleware:** `api.EndpointFromContext(r.Context())` exposes
  `api.EndpointInfo`. Middleware executes outermost-first:
  1. `srv.Use(mw...)` — global around the mux (sees 404/405).
  2. `srv.UseFor(pred, mw...)` — predicate-targeted per route at build time
     (`api.Exposed()`, `api.Gateway(...)`, `api.HasTag(...)`, `api.Tag(...)`,
     `api.IsRaw()`, `api.IsStream()`, `api.And`/`Or`/`Not`).
  3. Tree middleware: `Service.Use` → `Group.Use` → `Route.Use`.

### 6. Key-value endpoint tags across Encore v2

Endpoint tags across both Go and TypeScript API frameworks use v2's standard
key-value `Tags` (`map[string]string` / `Record<string, string>` /
`BTreeMap<String, String>`), validated by `crate::tags::check` (`ENC0059`):

- **Inheritance:** `Domain → Service → (Go Group) → Endpoint`, merging by key
  (child overrides parent).
- **Go:** `Tags: api.Tags{"access": "admin"}` on `api.Service`, `api.Group`,
  and `api.Route`.
- **TypeScript (`@encore.dev/framework`):** `APIOptions.tags?: Record<string, string>`,
  `APIDesc.tags: Readonly<Record<string, string>>`, and
  `MiddlewareOptions.target.tags?: Record<string, string | true>` (`true`
  matches key presence; a string matches exact value).
- **Protos & runtime:** `api.v1.EndpointDef.kv_tags`,
  `policy.v1.Endpoint.tags`/`effective_tags`, and `runtime.v1.Endpoint.tags`
  / `exposed_on` / `raw` / `stream`. OpenAPI `operation.tags` remains a
  separate `Vec<String>` for OpenAPI document extraction.

## Consequences

- Analysis lives in `encore_goapi` (on `encore_gotypes`), emitting
  `api.v1.EncoreApi` into app metadata and joining the uniform endpoint
  inventory for gateway routing and conflict checks.
- No generated Go `main` or `go build -overlay` is needed for framework
  services; `gopls`, refactoring, and `go test` see the real routes directly.
- Service-to-service and gateway clients are generated from the OpenAPI
  projection ([ADR 0022](0022-clients-of-framework-endpoints.md)).
