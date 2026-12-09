# Edge

How requests from outside an application reach its services: the gateways a
container serves, the code an application runs in them, and how calls between
containers are vouched for. A Gateway itself is declared in app metadata (see
the App Metadata context); this context is about serving it.

## Language

**Gateway Core**:
Encore's gateway as a library: routing, CORS, edge spans, and the host for
Middleware. The stock gateway is the Gateway Core with no Middleware.
_Avoid_: gateway runtime, proxy

**Gateway Program**:
The process of a service-hosted Gateway: its Service's code, serving that one
Gateway on the Gateway Core with its Middleware.
_Avoid_: gateway service (it is a Service, but the process is what this names)

**Front**:
The Supervisor's role in front of a container's Gateways when more than one
shares the external port: it picks the Gateway by host and passes each
service-hosted Gateway's requests to its Gateway Program.
_Avoid_: edge proxy, ingress

**Middleware**:
Application code a Gateway runs on the public requests it serves, before they
reach a service and after they return: to authenticate, authorize, limit,
log, or meter them.
_Avoid_: filter, interceptor, plugin

**Interest**:
What a Middleware declares it wants: the hooks it is called at, the requests
it matches, and the parts of a request it reads. A request outside a
Middleware's Interest never reaches it.
_Avoid_: subscription, filter

**Declared Reads**:
The headers, query parameters and cookies a Middleware is shown; nothing else
of the request is.
_Avoid_: params, inputs

**Origins**:
Where a Gateway or Frontend is reached in an environment: origins
(`https://web.example.com`), the first its URL, the rest possibly patterns of
one. The edge routes by a Gateway's hosts and CORS matches them whole (ADR
0005); a Frontend's route nothing, and a Service's Frontend is listed at the
origins of the Gateways that route its Service (ADR 0008).
_Avoid_: hostnames, base URL, domain (an `encore.domain.json` grouping)

**Catch-all**:
The gateway whose origins include `*`: it serves the public requests no
gateway's origins match. An app has at most one.
_Avoid_: default gateway (the one `expose: true` publishes on)

**Relay**:
What the edge does with a public request for a Gateway another container
serves: sends it there as it came, signed for that Gateway, to be served
there as the client's (ADR 0004).
_Avoid_: forward (what a Gateway does to a request for a service), proxy

**Public-facing Container**:
A container the public reaches: it hosts a Gateway, or relays to one. A
service hosting a Frontend makes it none: the public reaches that service
through a Gateway (ADR 0008). Under `noop`, an unsigned call is the app's only
in a container that is not (ADR 0007).
_Avoid_: gateway pod (every container has an edge)

**Signing Service**:
The Supervisor's service that signs, and verifies, calls between containers
on a Gateway Program's behalf, so that no Gateway Program holds the signing
keys.
_Avoid_: signing oracle, key service

**Propagation Mark**:
The `tracestate` entry the edge gives every request it hands a service, which
a service that carries its request's context sends back on the calls it makes
for it.
_Avoid_: sentinel

**Propagation Check**:
Egress's verdict on a call a service makes: whether it carried its request's
trace and Request Context, judged by the Propagation Mark.
