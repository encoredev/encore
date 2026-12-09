# `noop` trusts the network where no public request arrives

A deployment that accepts `noop` takes calls between containers that are not
signed. The edge handled every one as a public request: routed by its host
through the route table, without the caller it named. A container that hosts
no gateway serves no host, so every call to it was answered 421. Kubernetes
runs one process per service this way: the platform gives each pod without a
gateway `noop`, so that the cluster's network is the trust boundary, and
every request through a gateway, and every call between services, failed.

v1 split `noop` in two. Its services accept it: a call whose
`svc-auth-method` names a configured method, `noop` included, is an internal
call with its caller. Its gateway does not: it leaves `noop` out of the
methods it checks a caller with, so a request from outside never gains a
caller because `noop` is configured. We decided the edge splits it the same
way, by whether the public reaches its container.

## How

- **The public reaches a container** that hosts a gateway or relays to one
  elsewhere (ADR 0004). It is read from the config, not from what is served, so
  a gateway that cannot be served still counts: a load balancer sends its
  requests there all the same. Service-hosted frontends are reached through
  gateways (ADR 0008) and do not bring public requests directly to a container.
- **Where it does not**, an unsigned call naming a service in
  `x-encore-service` is the app's, as a verified one is: it goes to that
  service, which must run there (421 otherwise), with the caller it names, so
  private endpoints work. It names no caller when a gateway forwards a public
  request, as with a key. Only the platform's signature vouches for the
  platform as the caller, or for a cron job's run, so those are stripped.
- **Where it does**, an unsigned call is a public request, as before: the
  gateways' rule.
- **Beside a key**, as while signing is being turned on, the same holds for
  an unsigned call, and a call that names the key's method must verify. A
  caller that has not switched to signing keeps working.
- **A gateway program** owns the external port only as its container's one
  gateway, so the public always reaches it, and an unsigned call there is a
  public request.
- **Relays are unchanged.** A relay names a gateway, not a
  service: an unsigned one is served as a public request, from the peer, and
  never relayed again.

## What stops a client

Nothing in the edge, where the public does not reach: anything that can reach
the container's port can call any endpoint of its services as any caller.
That is what `noop` means, and what v1's services allowed. On Kubernetes the
Ingress routes only to the gateways' pods, which the platform gives
`encore-auth`; a pod of a service alone is reached only within the cluster.
An Ingress or load balancer someone points at such a pod exposes its private
endpoints, as it did in v1.

## Considered Options

- **Unsigned calls are always public requests**: rejected. Nothing reached a
  container without a gateway, which is every Kubernetes pod of a service.
- **Unsigned calls are always the app's**: rejected. A client sending
  `x-encore-service` to a gateway's container under `noop`, as self-hosted
  deployments may configure, would call private endpoints as any caller.
- **Refusing unsigned calls beside a key**: rejected. Turning signing on would
  break every caller until all had switched.
