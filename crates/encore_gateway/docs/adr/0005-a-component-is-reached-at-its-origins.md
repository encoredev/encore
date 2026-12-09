# A component is reached at its origins

Each Gateway and each Frontend has a list of **origins** in the runtime config,
and nothing else says where it is:

- An entry is an origin, `scheme://host[:port]`, or after the first a pattern
  of one, `https://*.example.com`. A host without a scheme is an error.
- **The first is its URL**: what `env::gateway(..).url`, `env::frontend(..).url`, the
  metadata and the CLI give. It may not be a pattern. A list may not be
  empty; there is no URL to give for one.
- **The edge routes by gateways' origins' hosts**: exactly, then the most
  specific pattern. Frontends are not routed directly by the edge; a Service's
  frontend is reached through the gateways that route its Service (ADR 0008),
  and a static frontend is served from its own static host (build ADR 0009).
- **CORS matches origins whole**: a gateway allows each origin of every
  frontend that lists it (parser ADR 0020).
- **`"*"`, after the first, makes a gateway the catch-all**: it serves the
  requests no origin matches. At most one gateway of an app has it; without
  one such a request is refused (421). `encore infra config generate` gives it
  to the app's only gateway.

Where the origins come from is the environment's: an infra config's
`gateways.<name>.origins` and `frontends.<name>.origins`, the platform's
runtime config, or a local session's (`http://web.localhost:4000`, workspace
ADR 0008).

## A service is given what its code names

A service's runtime config lists the frontends and gateways its code looks
up the URL of (`env::frontend("web")`, `env::gateway("api")`, in each
language), which the parser records as its usage of them (meta.v2
`ResourceUsage.frontends` and `.gateways`), and the frontend and the gateway
it hosts, whether its code names them or not. Nothing else: no default
gateway is added. Its Workers are given the same, as they run its code. The
supervisor slices them so from the container spec, each process of which
carries its service's usage, and a local run gives them so from the parse.

Each process is told of its components once, as it starts, so a change to
one it is told of leaves it stale. Were it told of every one, adding a
frontend or gateway anywhere in the app, or moving one, would leave every
service stale; and adding the default would change every service's config
with no change to its source. Given only what it names, what changes its set
is a change to its own source (or a parse error, for a name the app does not
have), which leaves it stale anyway. The edge, which routes every one, the
CORS policies, which allow frontends by name, and a gateway program, which
serves its own gateway, still see all they did.

## The runtime config is shared with v1

`encore.runtime.v1` is also what v1's runtimes read, and whoever writes the
runtime config for both writes one message. So the change is additive: a
gateway's `base_url` and `hostnames` keep their fields and `origins` is a new
one; the CORS message keeps its fields too (ADR 0006); service discovery's
`GatewayLocation` keeps `hostnames` beside its new `origins`.

A config written before origins — by a platform that writes only `base_url`
and `hostnames` — is read as it was meant: a gateway without origins has its
`base_url` as the first, each hostname as `https://<hostname>` after it, and,
with no hostnames, `*`, as a gateway with none was the catch-all. A component
with origins is read by them alone.

The app's metadata is read by the platform too, from builds old and new, so
meta.v2's `GatewayCORS` keeps its field numbers, and what it gains takes new
ones.

## Considered Options

- **A URL beside the hostnames**: two fields that can disagree.
- **Hostnames, with the URL derived** from a per-environment scheme and port:
  CORS needs origins anyway, scheme and port included.
- **No catch-all**: a self-hosted app behind a load balancer would have to
  list every host it is reached by, health checks by address included.
- **The default gateway as the catch-all, always**: an app without a default
  gateway would have none, and one with it could not turn it off.
