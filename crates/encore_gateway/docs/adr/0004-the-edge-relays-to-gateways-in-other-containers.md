# The edge relays public requests to gateways in other containers

Some deployments send every public request to one container. Cloud Run is
the case in point: several containers can run side by side in one instance,
but only one of them, the ingress, is reachable from outside. Before this, a
gateway served only where it was hosted, so a gateway in any other container
of such an instance answered nothing, and one with code could only be hosted
where its program runs. We decided a container's edge also knows the gateways
other containers serve, and relays their public requests there.

## How

- **Where they are is service discovery.** `ServiceDiscovery.gateways` maps a
  gateway's name to the container serving it (`base_url`), how a request
  relayed there is signed (`auth_methods`), and the origins it answers for
  (`origins`, ADR 0005). The entry carries everything the relaying edge needs,
  so it needs none of the gateway's routes, CORS policy or Middleware: it
  applies none of them. A gateway hosted here ignores its entry.
- **The host picks, hosted gateways first.** A remote gateway is matched by its
  origins' hosts as a hosted one is, and at each step after the hosted ones:
  an exact host, then the most specific pattern (a remote one wins only by
  being more specific), then the catch-all, the gateway whose origins include
  `*` (ADR 0005). Service-hosted frontends are reached through their gateways
  rather than relayed directly (ADR 0008). Relay telemetry follows
  [telemetry ADR 0006](../../../encore_telemetry/src/docs/adr/0006-api-telemetry-without-dpi.md).
- **The host is the forwarded one.** A public request's host is the first
  `x-forwarded-host`, and when that picks no gateway, `Host`: a config that
  names only the container's own host keeps serving behind a proxy that
  starts naming another, so the two need not change together. A proxy in front, such as Encore Cloud's
  edge worker, has to send the request to the container's own host, and says
  where the client sent it in `x-forwarded-host`. Letting a client name the
  gateway this way grants nothing it could not get by sending the request to
  that gateway's own hostname. The edge span's `server.address` is taken the
  same way.
- **Relayed as it came, signed for the gateway.** The edge strips call
  metadata, which no client may set and its signature would otherwise vouch
  for, sets `x-forwarded-host`, the client's address in `x-encore-client-ip`,
  the gateway in `x-encore-gateway` and an ID no other relay has in
  `x-encore-relay-id`, and signs it with the gateway's method. The signature
  covers all four, so a captured request cannot be redirected to another
  gateway, served as another client's or for another host, or served twice.
  It covers the last three only on a relay, which names a gateway: any other
  call hashes as the runtimes before relaying did. The relaying edge applies
  no CORS or Middleware.
- **Served there as the client's.** The receiving edge verifies the signature,
  then serves the request as public, through the named gateway, from the
  client it names: CORS, Middleware and front apply as if the client had
  sent it there, and a gateway program behind the front is given the host
  it was first sent to as `Host`. A request with a bad signature is refused
  (401), and so is one without an ID, or with one the receiver served in the
  four minutes in which a copy of it could still verify. One for
  a gateway the receiver does not host is refused (421), and one that is not
  signed, under `noop`, is never relayed again: two containers whose service
  discovery disagrees could otherwise pass a request back and forth. A
  container that relays takes public requests, so an unsigned call is never
  the app's there (ADR 0007).
- **Only the edge knows where other containers' gateways are.** The gateway
  locations, and the keys their relays are signed with, are in the edge's
  slice alone: a service or gateway program neither relays nor is given them.
- **The edge holds the port when it relays.** A gateway program holds no keys
  to sign a relay with, so a lone gateway program owns the external port
  only when no gateway in service discovery runs elsewhere; otherwise the
  supervisor's edge does, and fronts the program.

## Considered Options

- **Every gateway in the ingress**: rejected. The ingress image must then
  bundle every gateway's program, and an instance can only serve gateways with
  code whose service runs in its ingress. Choosing the ingress by gateway also
  fixes, for good, a choice that cannot move once the instance exists.
- **Relaying unsigned**: rejected. The receiver has to trust the client's
  address the relay names; on Cloud Run a sidecar's port is unreachable from
  outside, but elsewhere it may not be.
- **Naming the gateway in a header the proxy in front sets, rather than by
  host**: rejected. It is specific to one proxy, where `x-forwarded-host` is
  what any proxy sets, and the gateways are already told apart by hostname.
