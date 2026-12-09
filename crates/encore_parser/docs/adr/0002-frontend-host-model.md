# Frontends are infra-free; server-side code makes you a Service

A Frontend is a web-delivered application surface (domain, load balancing,
asset serving, image optimization) whose compute profile is one of two
**hosts**: `static` (browser-only code), declared by an
`encore.frontend.json`, or `service` (an ordinary Service that additionally
hosts the frontend, declared via a `frontend` section in its
`encore.service.json`). A frontend with any server-side code — server-side
rendering, API routes, middleware — is hosted by a Service, with the Service's
runtime config, service discovery entry and resource access.

The line is drawn there so that there is one kind of server-side unit, not
two. Everything that runs on a server in the app's environment is a Service,
built, deployed, configured and observed as one; a file-declared frontend is
assets and a dev server, nothing more.

## Considered Options

- **Frontend Servers: a third, infra-free `server` host** (an
  `encore.frontend.json` with a `server` section for external frontend
  platforms such as Vercel or Netlify): rejected for now. A second kind of
  server-side unit duplicates every question a Service already answers; a
  `server` section is refused with advice to use a Service.
- **Frontend servers as full Infra SDK hosts** (inject `ENCORE_RUNTIME_CONFIG`
  into any frontend's server component): rejected. It recreates a Service
  with a different name, and forces the parser to attribute resource usage to
  non-services.
- **A single Frontend concept with graduated capabilities** (per-resource
  grants on the frontend): rejected. A capability matrix on a non-service
  blurs the trust boundary the model exists to express; the Service concept
  already is the "trusted, full-infra unit".

## Consequences

- Both hosts emit a uniform `Frontend` entry in `meta/v2 Resources`
  (`oneof host`); deploy tooling enumerates one map for every web surface and
  branches on the host. A service-hosted frontend emits both a `Service` and a
  `Frontend { host: service }` referencing it.
- Infra SDK resource declarations under an `encore.frontend.json` root are a
  validation error (in `crate::validate`), not silently inert code.
- "My frontend needs server-side code" is a deliberate declaration change
  (`encore.frontend.json` → `encore.service.json` + `frontend` section), not a
  config flag.
- Delivering them differs by host: a static frontend is built to files of its
  own, for a CDN (build ADR 0009); a Service's is served by its Service,
  reached through the gateways that route its Service like any other Service
  (`encore_gateway` ADR 0008).
