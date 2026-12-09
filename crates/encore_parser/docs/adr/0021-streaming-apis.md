# 0021 — Streaming APIs in both API Frameworks

Extends [ADR 0023](0023-declarative-go-api-framework.md) and
[ADR 0010](0010-typescript-api-framework.md).

## Context

v1's TypeScript framework has streaming endpoints, `api.streamIn`,
`api.streamOut` and `api.streamInOut`: WebSockets carrying typed JSON
messages, opened by a typed handshake. v1's Go framework has none. The v2
frameworks take v1 TypeScript's design, protocol included, so that its
services port unchanged and the clients generated for them still connect.

## Decision

### Declaring a stream

In TypeScript as in v1, the handshake left out or not:

```ts
export const chat = api.streamInOut<Handshake, In, Out>({ path: "/chat/:room" },
  async (handshake, stream) => {
    for await (const msg of stream) await stream.send({ … });
  });
export const logs = api.streamOut<Handshake, Out>({ … }, async (handshake, stream) => { … });
export const upload = api.streamIn<Handshake, In, Response>({ … }, async (handshake, stream) => { … });
```

In Go a stream is registered in `api.Service` using the stream handler
adapters (`api.HandleStreamIn*`, `api.HandleStreamOut*`, `api.HandleStreamInOut*`,
or their `api.FuncStream*` stateless equivalents, ADR 0023), whose handler
signature carries the typed stream parameter:

```go
func (s *Service) Chat(ctx context.Context, p *ChatParams, stream *api.StreamInOut[In, Out]) error
func (s *Service) Logs(ctx context.Context, p *LogParams, stream *api.StreamOut[Out]) error
func (s *Service) Upload(ctx context.Context, p *UploadParams, stream *api.StreamIn[In]) (*Response, error)
```

The stream direction and message types come directly from the handler
signature and adapter; the parser recognizes the stream parameter by its
import (`framework.encore.dev/v2/api`).

- The **handshake** is a GET's request: a field is a path parameter, a header,
  a cookie, or else in the query string. A stream has no `method` or body
  limit to set.
- A **message** is any JSON value, all of it in the message: a field tagged to
  travel elsewhere is an error, and so in a `streamIn`'s **response**, which
  is the stream's last message.
- `streamIn<A, B>` in TypeScript is the messages and the response, or the
  handshake and the messages when the handler takes two parameters, as v1's
  parser has it. The compiler takes the latter only with those annotated.

### The protocol

v1's. A client connects with a WebSocket, offering the subprotocol `encore-ws`
or none; each message is a JSON value in a text message (a binary one is read
as well), of at most 64 MiB. A message that is not of its type is logged and
skipped. A request that is no WebSocket's, or whose handshake does not decode,
is answered `invalid_argument` before the connection is upgraded.

A page cannot set a WebSocket's headers. v1's clients pass them as another
subprotocol, `encore.dev.headers.` and the headers as JSON in base64url, which
**the gateway** turns back into headers before anything reads the request:
its Middleware authenticates a stream as it does any request, and its spans,
which redact credentials by header name, do not record them in a header that
is not known to hold any. A service does not read them: a client could then
pass it, past the gateway, headers the gateway would have refused or set. The
headers a browser does not let a page set are refused, and Encore's own.

### The end of a stream

v1 leaves it to the handler to close the stream, and to the garbage collector
where it does not, and tells the client nothing of an error. Here:

- The handler returning **closes** it (1000). A handler that keeps a stream
  for others to send to, as a chat does, returns when it is done with.
- An error closes it with what an answer would have said, as the reason,
  `<code>: <message>`: with 1008 for an error of the client's (a 4xx) and 1011
  for one of the service's.
- The client closing it ends the iteration over its messages, and the
  connection being lost does too; in Go, which can tell them apart, that
  yields an error. A Go handler's context is then done.
- A client that sends to a `streamOut` is disconnected (1008), as in v1.
- A service shutting down closes its streams (1001), for their clients to
  connect elsewhere, and waits for the handlers to return. An `http.Server`
  does neither, for a connection that has been taken over.

A client is read no faster than its messages are received, where v1 buffers
them without limit. (Bun's `ws` cannot be told to wait: there, a client with
64 MiB of them outstanding is disconnected.)

### Middleware

Go's wraps the request, and runs before the connection is upgraded. In
TypeScript it has v1's `req.stream` and `isStream` target, and the connection
is upgraded only once the handler is called, or middleware uses the stream, so
what it throws or returns before then is an HTTP response.

### The runtimes

Go's is built on `github.com/coder/websocket`, and TypeScript's on `ws`, which
Bun has an implementation of its own for. Neither has dependencies, and
neither standard library has a WebSocket server. Node is told which requests
are upgrades (`shouldUpgradeCallback`), so that others that ask for one
(`curl --http2`'s) are served as requests; Node before 22.21 and 24.9, which
cannot be told, is made to.

### The metadata

As the platform translates v1's: the encoding's request is the handshake's
parameters, and its body a `stream` of the messages the client sends; the
response's body a `stream` of those it is sent, or a `streamIn`'s response.
The dashboards read it already.

## Consequences

- A stream's server span lasts as long as it does, its status 101.
- Clients of streams are generated with those of the other framework endpoints
  ([ADR 0022](0022-clients-of-framework-endpoints.md)).
- Browsers do not apply CORS to WebSockets, so the gateway does: a page of an
  origin its policy does not allow is refused (`encore_gateway` ADR 0006).
- A Go test that calls a stream's method makes the stream, and its client's
  end, with package `api/apitest`. A TypeScript one is an object the test
  writes, as the types are interfaces.
