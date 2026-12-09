# A gateway with code is a Service

A Gateway runs Middleware — user code in the request path at the edge — and
that code needs what any backend code needs: its own secrets (a token signing
key), caches (rate-limit counters), databases (API keys, usage records), topics
and service calls. We decided a gateway with code is declared as a **Service
that hosts a gateway**, through a `gateway` section in its
`encore.service.json`, exactly as a Service hosts a frontend (ADR 0002). Its
name, root, language, strategies, infrastructure, Service-scoped secrets,
metrics, configs and usage (ADR 0004) are the Service's, with no new ownership
rules. `encore.gateway.json` stays the declaration of a **stock** gateway: no
code, served by Encore's own gateway, infra-free as before.

```json
{
  "name": "edge",
  "lang": "go",
  "gateway": {
    "default": true,
    "cors": { "allow_origins_with_credentials": ["https://app.example.com"] }
  }
}
```

The `gateway` section takes what `encore.gateway.json` takes, minus `name`: the
gateway is named after its Service.

## One namespace

Gateway names and Service names are one namespace: a declared gateway, stock or
not, may not share a name with a Service. A gateway's name is an identity
beyond routing: it scopes the gateway's secrets and metrics, and it is the
caller a service sees when gateway code calls it.

Frontends share the namespace, so that a name identifies one component of the
app wherever it appears (run status, dashboards, commands that act on a
component by name): a frontend declared by an `encore.frontend.json` may not
take a Service's name, nor a stock gateway's (`ENC0050`). A Service's own
frontend and gateway take the Service's name, which is that component's.

## What a gateway Service may not declare, for now

Anything that needs a request into the gateway's process other than the
gateway's own traffic: an `api` section and cron jobs. Its process serves the
gateway, not endpoints of its own. Each is a validation error until there is a
path for it. Subscriptions are allowed, push ones included: a push reaches the
SDK core over its private socket (build ADR 0006), never the app's HTTP.

## Considered Options

- **`lang` and strategies on `encore.gateway.json`**: rejected. It recreates the
  Service under another name: the strategies, the ownership walk, secret and
  metric scopes, usage, and the slice would each need a second owner kind, and
  it would diverge from how frontends gained code.
- **Gateways that use resources but declare none**: rejected. A gateway's
  secrets are its own, not shared ones it borrows, and splitting declaration
  from use made the gateway a half-Service.

## Consequences

- The ownership walk (`owning_service`) is unchanged: a file under a gateway
  Service's root is that Service's. The infra-free rule (ENC0027) applies only
  to stock gateway roots.
- In `meta/v2`, service-hosted gateways merge into `Resources.gateways` with a
  host naming the Service, as service-hosted frontends do; a gateway Service
  emits both a `Service` and a `Gateway`.
- How the gateway's process runs, and why it never holds the signing keys, is
  the gateway's decision (`encore_gateway` ADR 0002) and the build's (build ADR
  0007).
