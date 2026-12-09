# 0024 — A published OpenAPI document of an app's HTTP APIs

Extends [ADR 0022](0022-clients-of-framework-endpoints.md) and
[ADR 0020](0020-exposure-is-routes-named-in-config.md).

## Context

Encore v1's `encore gen client --lang=openapi` wrote an OpenAPI document of an
app's endpoints, which people used for API docs (Swagger UI, Redoc) and to
generate clients Encore has no backend for (Dart, a Python client outside the
app). v2 had no such command. The parser already writes a document of a
service's framework endpoints (ADR 0022), but for Encore's generators only: it
leaves out what a client doesn't need, and a consumer is rebuilt when it
changes, so it must not grow.

## Decision

**`encore gen openapi [-s <services>] [-g <gateway>] [-o <file>] [--yaml]`**
writes one OpenAPI 3.1 document of the selected services' HTTP APIs: their
framework endpoints and the OpenAPI specs they declare. The daemon makes it
from the checkout's parse (`Builds.GenOpenApi`, a command stream as
`GenClients` is), and the parser merges it (`api_document`). The MCP tool
`gen_openapi` answers with the same document, or, for one too long for an
answer, says how to narrow it or have the CLI write it to a file.

- **Two views.** Without `--gateway`, the services' own APIs: every endpoint,
  at the path the service serves it on. With one, what that gateway exposes,
  at the paths it takes them at, as its Gateway Client has them (ADR 0020): the
  API as the world outside the app sees it.
- **Framework endpoints are a document of their own**
  (`apispec::framework::published`), beside ADR 0022's, which stays as it is.
  It has each method an endpoint answers as an operation, its tags and summary,
  its request's cookies, its response's headers, and its raw endpoints (marked
  `x-encore-raw`, with only their path parameters). A wildcard is a plain
  parameter (`{rest}`) marked `x-encore-wildcard`; a stream keeps
  `x-encore-stream`. A framework operation answers errors with Encore's error
  (`#/components/responses/APIError`: `code`, `message`, `details`).
- **What one service names is prefixed with it**, since another may name the
  same: its operations' ids (`users.get`) and its components
  (`users.User`, with `users.User2` where two of one service's specs both name
  `User`). Each operation is tagged with its service, before its own tags.
- **Two services' operations at one path and method are an error**, and so are
  two paths OpenAPI takes for one (`/users/{id}` and `/users/{name}`): routes
  are unique within a service, not across services. Naming a gateway, whose
  routes are unique, or fewer services avoids it.
- **A spec's document-wide `security` and a path item's `parameters`** are
  pushed down to each operation, so that path items of different services
  merge. Their `servers` are dropped: the server is the service's or the
  gateway's. A path item that is a `$ref` is left out, with a note.
- **GraphQL and gRPC APIs and HTTP passthroughs are left out**, each with a
  note on stderr: they have no OpenAPI document.
- **No security schemes for framework endpoints.** v2's authentication is
  gateway Middleware, and an endpoint has no auth flag, so the document can't
  tell which operations need credentials. A Middleware declaring its scheme
  could add it later.
- **No `servers`.** A gateway's or service's URL is the environment's, which
  the parse doesn't know.

## Considered options

- **Growing ADR 0022's document**: rejected. Every consumer of a service
  would be rebuilt when anything only people read changes, and the generators
  would have to ignore what they can't use.
- **One file per service**: rejected for the default. A single document is
  what Swagger UI and generators take, and the gateway view, the usual one for
  outside clients, never collides.
- **Merging colliding operations anyway**: rejected. Without `servers` per
  service, the document would claim that one host answers both.

## Consequences

- A spec-first service's OpenAPI 3.0 schemas are copied as they are into a
  3.1 document. Tools accept them, but 3.0-only keywords (`nullable`) are not
  rewritten.
- The document's `info.version` is `1`, as v1's was, and its title the app's
  id (or its directory's name).
