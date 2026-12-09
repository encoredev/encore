# Gateway programs never hold the signing keys

A gateway program runs user code, and the keys that sign and verify calls
between containers would let any code holding them call any service as
anyone. We decided the keys stay in the supervisor (build ADR 0007), which
lends a gateway program its signatures through a **signing service** over a
Unix socket, and that the program sends its requests to their targets itself.

## The signing service

- A gateway program sends a call's metadata headers and gets back its
  signature. A signature covers only those headers (`encore_reqauth`'s
  operation hash: correlation id, user, caller, callee, service), never the
  path or the body, so no request passes through the supervisor.
- It signs only for the services the gateway exposes, as forwarded requests.
  (It can also sign the gateway Service's own calls, naming it the caller
  `api:<service>.__encore/gateway`; but the program's code calls services
  through egress like any service's, so nothing asks it to — see
  Consequences.)
- A gateway program that owns the external port verifies calls from other
  containers through it too: the signatures are HMACs, so verifying takes the
  key as well. So it does the Encore platform's requests (cron jobs, the
  dashboard), whose MAC covers their date, method, service, path and query:
  those cross the socket for one, never its body.
- Its caller is identified by the kernel, not by what it sends: the peer
  process id of the connection (`SO_PEERCRED` on Linux, `LOCAL_PEERPID` on
  macOS) must be the gateway program the supervisor started, or a descendant
  of it. Every process in a container usually runs as one user, so the socket
  file's permissions keep no one out. Connections from a program are closed
  when it exits and its process id is taken afresh when it restarts.

The same check runs the other way on the socket a front forwards a gateway's
requests on: the program accepts a connection there only from a process it
descends from — its supervisor — and only then takes the client's address
from `x-encore-client-ip`, which the front sets after removing any copy the
client sent. Pingora cannot tell a unix connection's peer, so the program
accepts the connections itself, checks them, and hands pingora only those it
keeps.

## Targets

- A co-located service is dialled on loopback with `noop`, as the supervisor
  dials it: within a container, loopback is already the trust boundary.
- A service in another container is dialled at its base URL with a signature
  from the signing service. The other container's edge records no second edge
  span for it.

## Considered Options

- **Keys in the gateway program's slice**: rejected; user code would hold the
  power to impersonate any caller.
- **A relay on the supervisor that forwards the program's requests**: rejected
  for the two extra parses and body copies per request; it protected nothing a
  co-located service doesn't already accept from loopback.
- **A bearer token per program, sent with each request**: kept only as a
  fallback for a platform without peer credentials; it is a secret in the
  program's environment that anything able to read it can replay.

## Consequences

- A gateway program's slice carries the signing service's socket, and no
  keys. Its code is a service's: it calls every service through the
  container's egress endpoint, which signs those calls, so the signing
  service's own calls go unasked for. What its gateway forwards by — the
  services beside it, and every service's base URL — is apart from what its
  code reads (`Deployment.gateway_program`).
- The core in a gateway program makes the process undumpable as the gateway
  does today, though what it guards is the lent signatures, not the keys.
- Locally, the daemon's runtime proxy is the target of every gateway program's
  requests, as it is of the stock gateways': its calls listener, where
  service discovery points (workspace ADR 0011).
