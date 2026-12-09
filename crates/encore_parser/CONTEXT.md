# App Metadata & Parsing

The language for how an Encore application's structure — services, resources, and
APIs — is declared, parsed, and described to the rest of the tooling.

## Language

**Service**:
A unit of an Encore application declared by an `encore.service.json` file — built,
run, and tested as one thing, owning every source file in its directory subtree.
Unqualified "service" always means this. Services never nest: exactly one claims
any directory. Its infrastructure is declared in code with the Infra SDK
(`sdk.encore.dev/v2`, `@encore.dev/sdk`, …); its API, if any, by API Specs.

**Worker**:
A long-running process of a Service that serves no requests, declared in the
`workers` section of its `encore.service.json` (ADR 0014). It runs the
Service's code from an entrypoint of its own, as the Service: its identity,
secrets, configs and infrastructure. Within the app it is
`<service>.<worker>`. It consumes the subscriptions assigned to it, and
whatever else its code runs.
_Avoid_: background service, job (a cron job is a resource), consumer

**Experimental Feature**:
A feature an app uses only by naming it in the `features` list of its
`encore.app.json` (ADR 0015): ready to use, but its declaration or behavior
may still change. There are none at the moment: Workers and ClickHouse
databases were, and need no opt-in now.
_Avoid_: beta, preview, unstable (in names)

**Main Process**:
The process a Service's own `run` and `build` strategies start, which serves
its API, frontend or gateway and takes its cron calls; what "the service's
process" means. A Service whose `run` is `"none"` has none, and runs only its
Workers.

**gRPC Service**:
A `service` definition inside a Protobuf file. Always written qualified ("gRPC
service") to avoid collision with Service. One Service may expose many gRPC
Services.

**API Spec**:
A machine-readable description of the API a service exposes, written in a standard
format (OpenAPI, GraphQL SDL, or Protobuf). Declared per-service; a service with no
API Spec exposes no declared API. Its `api` array holds one entry per declaration,
identified by position — including the two entries that describe no document:
an `http` passthrough, and an `encore` entry, whose endpoints the service's
code declares with the API Framework.
_Avoid_: API definition, schema (overloaded), contract

**API Framework**:
Encore's way of declaring endpoints in code rather than in an API Spec
document: in Go, a declarative `api.Service[S]` (or `api.Stateless`) tree
(ADR 0023); in TypeScript, `api(...)` exports (ADR 0010), in a service with
`"type": "encore-api"`. Its endpoints are typed: the parser derives where each
request and response field travels, and its schema, from the handler's
signature. In Go, the service's program owns `main` and binds its tree with
`API.Bind(svc)` from `framework.encore.dev/v2/api`, passing the resulting
`*api.Server` to `encore.Run`.
_Avoid_: Encore.go, the legacy framework (v1's, which generated `main`)

**Stream Endpoint**:
A Framework Endpoint that a client connects to with a WebSocket, to send it
messages, be sent them, or both (ADR 0021). What it connects with, a GET's
parameters, is the stream's Handshake.
_Avoid_: WebSocket endpoint, socket

**Framework Endpoint**:
An endpoint declared with the API Framework. Its Endpoint Name is its method's
name unless its directive says `name=`; the method serving it is its handler,
which the runtime binds it by.

**TypeSet**:
The lossless, per-repo store of type and API definitions in app metadata: native
type definitions, compiled Protobuf descriptors, GraphQL schemas, and OpenAPI
documents. The source of truth for client generation.

**Endpoint Name**:
The unique key of an endpoint within a Service, used by dashboards, traces, and
by-name references. Comes from the API Spec (OpenAPI operationId, gRPC method),
config (GraphQL), or a Framework Endpoint's method, never synthesized.

**Framework Document**:
The OpenAPI document the parser writes of a service's Framework Endpoints, for
its clients to be generated from (ADR 0022). Not an API Spec: it is stored
nowhere, and an app cannot give one.

**Endpoint Extraction**:
Best-effort derivation of uniform, protocol-neutral endpoint summaries from an API
Spec, for consumers that need one shape across protocols (dashboards, tracing).
Lossy by design; client generation never reads extracted endpoints, only the
TypeSet.

**Sensitive Value**:
A request or response value its API Spec marks sensitive — a body field, or a
header, query, or path parameter — or, of an endpoint written with the API
Framework, a field of its types does (`encore:"sensitive"` in Go, `@sensitive`
in TypeScript), recorded as `[REDACTED]` wherever telemetry
would otherwise carry it in deployed environments; local runs record it unless
asked to redact, the daemon handing out routes that record bodies as sent.
The rest of the payload is recorded as sent.
_Avoid_: secret (Encore's secrets are a resource), PII

**Sensitive Endpoint**:
An endpoint its API Spec, or its `api` entry, marks sensitive as a whole:
telemetry carries none of its bodies, headers, query string, or path parameter
values — only its method, route, Endpoint Name, status, and timing — in
deployed environments; local runs record them unless asked to redact. Any kind
of endpoint can be one, a passthrough included.

**Scrub Path**:
Where a Sensitive Value sits in an endpoint's request or response, derived from
its API Spec, or the types of an API Framework endpoint, in each format a body of it may be read as: by field number in
protobuf, by typed object-field, map-key, or map-value entries in JSON. Arrays
are traversed implicitly. The
location telemetry redacts, never the value's type; the body's content, not
its content type, decides the format. A spec that admits alternatives
(`oneOf`, `anyOf`) contributes every alternative's. A parameter holding a
Sensitive Value has no Scrub Path: it is redacted whole.

**Frontend**:
A web-delivered application surface. Every Frontend gets the frontend delivery
features (domain allocation, load balancing, asset serving, image optimization)
regardless of what computes it; what varies is its Frontend Host. Declared by an
`encore.frontend.json` file, or by a Service via a `frontend` section in its
`encore.service.json` (a Service that "hosts a frontend").
Its `gateways` list names the Gateways it calls: its Gateway Client is
generated for them, and a static one is given their URLs as environment
variables (ADR 0018). It grants nothing; a Gateway allows the Frontends it
names (ADR 0020).

**Frontend Host**:
The compute profile behind a Frontend. One of: **static** (no server; code runs
only in end-user browsers), declared by an `encore.frontend.json`, or
**service** (a Service hosts the frontend). Any server-side code — rendering,
API routes — makes a frontend a Service's. See ADR 0002.
_Avoid_: Frontend Server (a third, infra-free host that was dropped)

**System Test**:
A test of the whole app, run as no Service: its calls reach running Services,
and it may use any resource the app declares. What a **Suite** holds.
_Avoid_: integration test (what a Service's tests against real infrastructure
are called), e2e test (says how far, not what runs it)

**Suite**:
A directory of System Tests in one language, marked by an
`encore.systest.json` file, whose every key is optional. Not a Service: never
built for release, never deployed, granted nothing, and in no Domain. Its code
may use any resource and name any Service, and declares none. See ADR 0016.
_Avoid_: test service, test package

**Gateway**:
A named entry point through which Exposed endpoints are reachable from outside
the application. Exposure marks and frontend declarations reference gateways by
name; a bare `expose: true` targets the one marked default. An app has only the
gateways it declares. Its name is unique among Services' names.
_Avoid_: proxy (an implementation), API (overloaded)

**Request Context**:
The typed values that travel with a request through the app — from the
Middleware or service that set them to every service the request, and the
calls made for it, reach — and that no client outside the app can set. Made of
Context Fields.
_Avoid_: auth data (one use of it), baggage (OpenTelemetry's, which is
untrusted and untyped)

**Context Field**:
One declared value of Request Context: a name unique in the app and a type.
_Avoid_: context key, claim

**Component**:
A Service, Gateway or Frontend: what the app is made of, and what a person
reaches by name. Their names are one namespace of DNS labels (ADR 0017), so a
name identifies one of them wherever it appears.
_Avoid_: unit (what a session runs), resource (infrastructure), surface

**Gateway Host**:
What serves a Gateway. One of: **stock** (Encore's own gateway, no code;
declared by an `encore.gateway.json` file) or **service** (a Service hosts the
gateway and runs its Middleware; declared by a `gateway` section in its
`encore.service.json`, and named after it). Needing code at the edge is the
line that makes a gateway service-hosted.

**Exposed**:
An endpoint published on one or more named Gateways, marked per-endpoint in the
API Spec itself (GraphQL excepted: its whole schema is one endpoint, marked on
the declaration). Unmarked endpoints are not reachable through any Gateway.
_Avoid_: public (conflates with auth requirements)

**Gateway Client**:
A generated, type-safe client covering exactly one Gateway's Exposed surface,
namespaced per Service; Services with nothing Exposed on that Gateway are
absent. Built for consumers outside the backend trust boundary — Frontends
today. Generated from the TypeSet, never from Endpoint Extraction.
_Avoid_: frontend client (names the consumer, not the coverage), API client

**Bind**:
A name bound to an infrastructure resource: the variable its constructor
initializes (`const db = new Database("users")`), or one bound to an existing
resource by name (`Database.named("users")`). Every use of a resource is a
use of a Bind; re-exporting a Bind names the same Bind, while assigning it to a
new variable is aliasing, and not allowed.
_Avoid_: resource variable, handle

**Usage Record**:
One place a Service uses a resource — a source range and the operations it
performs there (`upload`, `publish`, …). The permissions a Service is granted
are exactly the union of its Usage Records.

**Resource Reference**:
A value created from a Bind that states the permissions it grants
(`bucket.ref<Uploader>()`, `objects.BucketRef[objects.Uploader](bucket)`), so
code other than the Service — a library — can use the resource. Creating it is
the Usage Record.
_Avoid_: ref (alone, in prose)

**Config**:
A typed value a Service reads, declared with the Infra SDK
(`static CHECKOUT: Config<Checkout> = Config::new("checkout")`) and scoped as
secrets are: a service's own, shared, or global. Its schema is derived from
the declared type and refused, not approximated, where the type cannot be
described exactly; a field may read a secret the type names instead of
holding a value. Values live in a file per config (`checkout.config.toml`,
with overlays per environment and a gitignored `checkout.user.config.toml`
for a developer's own), not in the parser's input.
_Avoid_: settings, options (both name the declaration's own options)

**Env Var Read**:
A place code reads an environment variable whose name it writes out
(`os.Getenv("PORT")`, `process.env.PORT`), through the language's standard
library rather than the Infra SDK. Recorded for the Service or Frontend whose
root holds it, or as unowned in shared code; best effort, and never an error,
since it grants nothing (ADR 0011). Not a Usage Record.
_Avoid_: env usage (a Usage Record grants a permission; a read does not)

**Dotenv Variable**:
A variable an `.env` or `.env.local` file sets: the app root's files for the
whole app, a Service's (beside its `encore.service.json`) for it, and files
anywhere else for nothing. `.env.local` wins over `.env`, and `$NAME` resolves
within the two files alone, so a value is the same wherever the app is built
(ADR 0012). In the metadata with the line that set it.
_Avoid_: env file config (a Config is typed, and lives in config files)

**Subscription Filter**:
A condition on a message's attributes deciding whether a Pub/Sub subscription
receives it (`attrs.region == "eu" && has(attrs.priority)`), written in a
subset of CEL, as policies are, that GCP Pub/Sub and Amazon SNS can both
express, and checked by the parser against both clouds' limits (ADR 0013). A message it does not match is never delivered to the subscription.
_Avoid_: filter policy (SNS's form of it), subscription filter expression (GCP's)

**Local Module**:
A dependency outside the app root that the app's code is compiled from — a Go
module `replace`d with a directory, an npm `file:` or workspace package, a
Python path source, a Cargo path dependency. Its sources join the parser's
workspace (once imported), so live reload follows edits to it.

**Frontend SDK**:
The hand-written runtime library (`@encore.dev/frontend`) giving Frontend code
its frontend-specific functionality: streaming primitives, and the shared
client runtime the Gateway Client builds on. It holds no gateway URLs: the app
gives a Gateway Client its URL as the `baseURL` option. Pure
TypeScript; contains none of the backend runtime.
_Avoid_: client SDK, browser SDK (it also runs in server-side code)
