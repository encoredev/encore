# 0022 — Clients of framework endpoints, from an OpenAPI document of them

Extends [ADR 0019](0019-clients-are-generated-by-the-daemon.md),
[ADR 0010](0010-typescript-api-framework.md),
[ADR 0021](0021-streaming-apis.md), and
[ADR 0023](0023-declarative-go-api-framework.md).

## Context

A service's clients are generated from its specs. A framework service has none:
its endpoints are read from its code, and its callers wrote requests by hand.
The parser knows all a client needs of them (each field's place, every type),
and `encore_clientgen` has a backend for OpenAPI in every language and for the
Gateway Client.

## Decision

**The parser writes a service's framework endpoints as an OpenAPI 3.1 document**
(`apispec::framework`), part of its client surface like any spec, and the
OpenAPI backends generate the client. So a framework endpoint is called as an
operation of an OpenAPI document is, in each language: path parameters and the
body as arguments, query and header parameters as options. The client is named
`api` (`users.api.get(…)` in TypeScript, Python and Rust, package `usersapi` in
Go), and generated where a service lists another in `clients`, a suite has a
client of it, or a frontend lists a gateway exposing it.

The document is made for the generators and stored nowhere else: the metadata's
`EncoreApi` stays the description of the endpoints. Where OpenAPI has no word it
is extended: a path's wildcard is `{*name}`, whose slashes a client keeps, an
unsigned 64-bit number has the format `uint64`, and a stream's messages are
`x-encore-stream`. The extensions are read only from this document
(`SpecInput::Encore`), never from an app's own.

- **The method** of an endpoint answering several is POST for one with a
  request, and GET for one without, where it answers them.
- **A generic type** is a schema per use, as JSON Schema has no parameters:
  `Page<User>` is `PageUser`.
- **What an OpenAPI client leaves out is left out**: raw endpoints, which have
  no types; cookies; and a response's headers, cookies and status code. An
  endpoint that declares any of these has a client without them, for now. A
  Gateway Client sends a browser's cookies to another origin only through a
  `fetcher` that asks for credentials, as its other calls do.

### Streams

TypeScript, Go and the Gateway Client have them; Python and Rust leave them
out, with the types only they use. A function connects, and returns once
connected:

| Endpoint | TypeScript | Go (`clients/streamclient`) | Frontend |
|---|---|---|---|
| `streamInOut` | `StreamInOut`: `send`, `recv`, iterate, `close` | `*Stream` | `StreamInOut` |
| `streamOut` | `StreamIn`: `recv`, iterate, `close` | `*Receiver` | `StreamIn` |
| `streamIn` | `StreamOut`: `send`, `response`, `close` | `*Sender`, or `*Caller` with a response | `StreamOut` |

The names are v1's generated clients', from the client's side. A frontend's
`next()` is theirs too, and its `socket`.

- **A refused handshake fails with its answer**, as a call does, and a stream
  the endpoint failed with the error its close says, as a `CallError`. A browser
  does not say why a handshake was refused, so a frontend's `StreamError` is
  then `unavailable`.
- **Only a normal close (1000) ends a stream without an error.** A service
  shutting down (1001) is no end of its messages: it is `unavailable`. v1's
  clients end their iteration whatever the reason.
- **A timeout limits connecting alone**; a Go context or an abort signal ends
  the stream.
- A frontend's headers and its auth hook's are packed in a subprotocol, as a
  page can set none (ADR 0021). A system test suite's streams carry its test's
  headers, which the WebSockets of Bun and Node take: `webSocket`, a client
  option as `fetcher` is, opens them.

Go's is built on `github.com/coder/websocket`, in a package of its own, so that
only a service with a client of streams links it. TypeScript's is built on `ws`,
an optional peer dependency loaded by the first stream: the global `WebSocket`
takes headers in Bun and Node alike, but tells neither the status nor the body
of a refused handshake.

## Considered options

- **v1's form of a call, one object of every field**
  (`users.get({id, locale})`): rejected. An app's services of either kind are
  then called alike, and a service can move between a spec and the framework
  without its callers changing more than a name.
- **The generators reading `ServiceApi` itself**: rejected. Its types would be
  lowered a second time in `encore_clientgen`, beside OpenAPI's, and the
  narrowing of a surface to what a gateway exposes written twice.

## Consequences

- A framework endpoint's name is now a member of its service's client. One that
  clashes with another spec's, or with a Gateway Client's `core`, is reported as
  any two operations are.
- An `api` entry named `api` in a framework service has the client's name, which
  is reported where a client of it is generated.
- A consumer is rebuilt when the types, paths or docs of the endpoints of a
  service it has a client of change, and not when anything else of them does.
