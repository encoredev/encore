# Services call each other on a listener of their own

A session's services called each other at the app port, `/<service>/…`, as
service discovery gave it (ADR 0008), and the gateways forwarded there. So
the run proxy could not tell a call between services from a request from
outside the app — a browser at a service's URL, curl, a test — and the
propagation check (`encore_gateway` ADR 0003) judged both: a page opened at
`web.localhost:4000` was reported as an `untraced` call, as though a
service had dropped its context. A container tells them apart by where they
arrive: requests from outside at its entry gateway and external listener,
calls between services at egress. We decided the session's run proxy does
the same, with a **calls listener** of its own:

- **Service discovery and the gateways point at the calls listener,** on
  loopback at a port the run picks, whatever interface the app port binds.
  It routes by `x-encore-service` or the first path segment alone, as
  egress does, and the propagation check judges every request it takes.
- **What the app port takes comes from outside the app.** It is handed to its
  service marked, as any request is, and its span decides its sampling as an
  entry gateway's does, whatever the client's `traceparent` says; it is not
  judged.

## Considered Options

- **Telling them apart by the host**: a request naming its service in its
  host (`<name>.localhost`) was from outside, one by its path a call.
  Rejected: it held only because service discovery happens to give the path
  form, and a service calling another at its URL would go unjudged unseen;
  and `localhost:4000/<service>` from curl would still be judged.
- **Telling them apart by the caller's headers**: nothing every SDK sends on
  every call names its caller, and a client can send anything.

## Consequences

- A service that calls another at its URL on the app port, rather than as
  service discovery says, is not judged, as a container's service calling a
  public gateway URL is not.
- Every run binds one more port, on loopback.
- A request from outside with a `traceparent` the client marked unsampled is
  sampled again here, at the run's rate.
