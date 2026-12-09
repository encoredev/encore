# A Service's frontend is reached through the gateways that route its Service

A Service hosting a frontend (parser ADR 0002) is not special-cased at the
edge: it is routed through any gateway that routes its Service, like any other
Service. Routing it through gateways ensures that Middleware, auth handlers,
rate limits, CORS, CSRF checks, and edge spans apply uniformly, and lets a
frontend and its API share a host without a separate proxy in front.

## How

- **The edge picks no frontend by its host.** It picks gateways alone, by
  their origins, hosted here or elsewhere, as ADR 0004 and ADR 0005 say. A
  request reaches a Service hosting a frontend through a gateway whose routes
  reach it — an expose rule such as `{ "gateway": "web", "path": "/{*path}" }`
  (parser ADR 0020) — with that gateway's CORS, Middleware, auth and span, or
  as a call from another Service. A host no gateway's origins match goes to
  the catch-all gateway, or without one is refused (421), whoever's frontend
  lists it.
- **A frontend's origins are data.** They are its URL, what `env::frontend(..).url`
  gives in every SDK, and what the supervisor adds to the credentialed origins
  of each gateway the frontend calls (`DeclaredGatewayCors.allow_frontends`).
  They route nothing, so they may equal or overlap gateways' origins and other
  frontends': `check_origins` compares gateways' hosts with each other alone.
  `"*"` is still a gateway's alone, and the first origin still a concrete one.
- **The deployer lists a Service's frontend at its gateways' origins.** The
  Encore Cloud platform gives a frontend a Service hosts the origins of the
  gateways that route that Service, since that is where it is reached; `encore
  build infracfg` does the same for a self-hosted environment, the catch-all
  `"*"` aside, and gives one whose Service no gateway routes a placeholder of
  its own. A static frontend's origins mean what they did: where whoever
  deploys it serves its files from, a CDN or a bucket, which may be a
  gateway's host too.
- **A frontend's Service brings no public requests to its container.** The
  public reaches a container that hosts a gateway or relays to one (ADR 0007):
  under `noop`, an unsigned call to a container running only a frontend's
  Service is the app's, as to any Service there. A lone gateway program owns
  the external port with frontends in the app as without them, and the edge's
  slice of the runtime config holds no frontends.
- **`x-encore-frontend` names nothing.** No gateway sends it. A request
  carrying it is a public request as any other, picked by its host, and the
  header is stripped from every hop, since gateways before this acted on it.
  The relay signature still covers it where it is present
  (`encore_reqauth::svcauth`), which keeps the hash the same across versions.

## Local runs

`encore run` reaches a Service hosting a frontend by name on the app port,
`http://<service>.localhost:4000`, whole, and its front (workspace ADR 0008),
and a local session's runtime config lists every frontend with no Service.

## Considered Options

- **Keep serving a Service's frontend at its own hosts**, beside gateways:
  rejected by the decision above. It left the Service reachable past every
  gateway's Middleware and auth, a second public way in that each gateway
  feature would have had to be added to again.
- **Serve it at its own hosts through a gateway named for it**: rejected. A
  gateway that routes the Service already says where it is reached; a second
  mechanism naming hosts for it would duplicate expose rules.
- **Refuse a frontend whose origins are a gateway's**: rejected. A Service's
  frontend is listed at its gateways' origins by design, and a static frontend
  on a gateway's host, behind a proxy that splits paths, is a deployment's own
  business.
