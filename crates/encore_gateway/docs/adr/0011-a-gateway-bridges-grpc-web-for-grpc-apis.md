# A gateway bridges gRPC-Web for the gRPC APIs it exposes

A service's gRPC API is served by whatever gRPC server the service runs, and
the gateway passed gRPC through as it came. A browser can't speak gRPC: it
needs HTTP/2 trailers, which `fetch` doesn't expose. The TypeScript Gateway
Client called a gRPC API with Connect (`@connectrpc/connect-web`), which only a
Connect server answers (connect-go, connect-es, connect-python). Against
grpc-go, tonic, grpcio or grpc-js, every call failed.

We decided that **a gateway bridges gRPC-Web to gRPC, and
the answer back, with pingora's own bridge**, and that the Gateway Client
calls with gRPC-Web (`createGrpcWebTransport`, in its default binary format).

- **Which calls.** A request as `application/grpc-web` (or `+proto`). The
  bridge, a pingora downstream module, renames it `application/grpc` and adds
  `te: trailers` before `request_filter` runs. On the way back it renames
  the response's content type and writes the trailers as gRPC-Web's final
  frame (flag `0x80`). gRPC-Web's framing is gRPC's, so the messages pass as
  they are, an empty one too.
- **A status in trailers alone.** gRPC-Web reads it in the response's
  headers, where a Trailers-Only response already has it. It passes as it
  came.
- **Where.** At the gateway the browser reaches: the local gateway, a gateway
  program serving locally, and the container gateway, for whichever gateway
  routes the request. A container gateway bridges before it knows where the
  request goes, so a request passed on to a gateway program or to another
  container's gateway goes on as gRPC. Every gateway behind the first sees a
  gRPC call, as from a gRPC client.
- **HTTP/2 and `te`.** A browser may send the call over HTTP/1.1. A bridged
  call goes on over HTTP/2, which gRPC's trailers need, however it came.
  pingora strips `te` from a request that came over HTTP/1.1, as a hop-by-hop
  header, after the bridge set it, so the gateway sets `te: trailers` again:
  servers built on gRPC's C core (grpcio, gRPC for Ruby and C#) refuse a call
  without it.
- **Middleware.** It sees a gRPC call: the request's content type is
  `application/grpc`, its body gRPC's frames, and the response's headers the
  service's. Its edits pass both ways. It doesn't see the trailers, as for a
  gRPC client's call.
- **The gateway's own errors**, a Middleware's rejection among them, stay
  Encore's JSON errors with an HTTP status. A gRPC-Web client reads the code
  from the status (403 as `permission_denied`, 502 as `unavailable`), without
  the message.
- **CORS.** A gRPC API exposed on a gateway takes gRPC-Web's request headers
  (`x-grpc-web`, `x-user-agent`, `grpc-timeout`, `grpc-encoding`,
  `grpc-accept-encoding`) and exposes its status headers (`grpc-status`,
  `grpc-message`, `grpc-status-details-bin`), as any endpoint's headers are
  (`auto_allow_headers`, `auto_expose_headers`).

## Considered options

- **Translating Connect's protobuf**: rejected. Connect answers a
  failure with an HTTP status, and has `GET` for side-effect-free methods.
  But a unary call's message is unframed, and an empty one came with no body,
  which pingora gave a filter no chance to frame: it took a change to the
  vendored `pingora-proxy`, which a Rust gateway program, on crates.io's,
  lacks. A Trailers-Only error had no body to carry Connect's error, so the
  gateway had to answer it itself, and a unary call's trailing metadata was
  dropped. The gateway held a protocol translator of its own.
- **Translating Connect's JSON**: rejected. The gateway would need each
  method's descriptors at run time and a protobuf JSON codec.

## Consequences

- **A failure is a `200`** to anything reading HTTP statuses (the request
  log, the edge span, metrics), as a gRPC client's failed call already was.
- **Unsupported calls.** `application/grpc-web-text` (base64) isn't bridged;
  connect-web doesn't send it, but the older `grpc-web` npm client does by
  default. There is no `GET`. Client and bidirectional streams aren't
  bridged, but no browser transport can make them.
