# Infra-agnostic images: the supervisor is every container's entrypoint and edge

By default images contain no infra config. Self-hosters can opt into a
validated file with `encore build docker --config` (see the build design).
Otherwise a container receives its runtime and
infrastructure configuration at start via the `ENCORE_RUNTIME_CONFIG`
environment variable, injected by the deploy platform, keeping every image
portable across environments.

**Every** container image `encore build` produces — single-service or
multi-service — uses the lean **`encore-supervisor`** binary as its entrypoint,
with the gateway core (`encore_gateway`) linked in so the supervisor serves the
container's edge directly.

## What an image holds

```text
/encore/bin/supervisor          the entrypoint and container edge
/encore/bin/infra-proxy         in an image running a service of an app with SQL databases
/encore/licenses/infra-proxy/   its license (AGPL-3.0, from PgDog) and source notice
/encore/runtimes/{js,python}/   shared SDK native runtimes (when needed)
/encore/container.pb            the processes the image runs (a ContainerSpec)
/app/<service>/...              each service's release layout
```

- The supervisor reads `container.pb` and `ENCORE_RUNTIME_CONFIG`, gives each
  process its loopback address and its slice of the runtime config, and runs
  them under `encore_procmgr`: the infra proxy first, then services, Workers
  (`ROLE_WORKER`), and gateway programs (`ROLE_GATEWAY_PROGRAM`), restarting
  with backoff, probing readiness, and draining in reverse on SIGTERM.
- The **infra proxy** holds SQL credentials and pools each database's server
  connections (PgDog, embedded, in transaction mode). Services reach it on
  loopback with placeholder credentials. It is included whenever the app
  declares any SQL database, not only when the parser finds a service using
  one: a database declared in a shared module could otherwise be missed.
- Each service has its own root at `/app/<service>`. Strategies stage as if at
  `/app`, and packaging relocates each service to `/app/<service>`, rewriting
  `/app` references in explicit `docker.entrypoint` values.
- The supervisor and infra proxy are resolved for the image's target platform
  (`image-bin/<os>-<arch>/` beside the installation, `cargo xtask
  build-image-bins` in a checkout, or downloaded and SHA-256 verified by a
  release CLI), so a macOS CLI builds Linux images.

## Who serves what

- **Egress, always the supervisor.** Services' calls to other services —
  co-located or in other containers — go through the supervisor's egress
  listener, which signs cross-container calls. Calls between services never
  pass through user code.
- **Verifying incoming calls, Pub/Sub pushes (ADR 0006), and healthz, the
  supervisor** — except where a lone gateway program owns the external port,
  below. Healthz is up when every service accepts connections and every Worker
  has stayed up for a minimum uptime (`WORKER_MIN_UPTIME`), reported from
  procmgr's process state so a crash-looping Worker cannot pass a startup
  probe. A gateway program owning the port answers healthz without the Workers.
- **The external port (`$ENCORE_LISTEN_ADDR`, else every interface on `$PORT`,
  else `8080`).** `ENCORE_LISTEN_ADDR` supports containers sharing a network
  namespace (such as a Cloud Run worker pool, which reserves `PORT`). No child
  inherits it. Whoever owns the port depends on what the container hosts:
  - **Stock gateways only (or no gateways):** the supervisor serves each
    gateway inline (and Pub/Sub pushes).
  - **Multiple gateways, any with code (or relaying to gateways elsewhere):**
    the supervisor acts as the **front** — picking the gateway by host, serving
    stock gateways inline, and forwarding coded gateways' requests to their
    gateway programs over Unix sockets.
  - **One gateway, with code (and no remote relays):** its gateway program owns
    the port directly. It answers healthz and pushes, and verifies incoming
    service calls and platform requests through the supervisor's signing
    service (`encore_gateway` ADR 0002).
- **A gateway program's forwarded requests** go straight to their targets:
  co-located services on loopback, other containers at their base URL signed
  via the supervisor's signing service — avoiding extra HTTP parses through
  egress. A Middleware's own calls to services still go through egress.

## Why

- **Uniform container lifecycle.** Every image gets identical restarts,
  readiness checks, graceful shutdown, log collection, and config slicing.
- **Lean binary, not the CLI.** Reusing the `encore` CLI as entrypoint would
  bundle the entire daemon (gRPC, local emulators, parser) into every
  production image.
- **Signing keys stay out of user code.** Gateway programs run user Middleware;
  the supervisor already holds every process's slice and runs no user code.
- **Minimal request parsing.** A coded gateway costs an extra local hop only
  when multiple gateways share a container port; a container with a single
  coded gateway parses public requests the same number of times as a stock one.

## Considered options

- **Direct service entrypoint for single-service images**: rejected because
  every container needs an edge, egress signing, Pub/Sub push ingress, and
  (when using SQL) the infra proxy — no image runs a single process.
- **Separate `/encore/bin/gateway` process**: rejected once gateway programs
  were introduced; linking the gateway core into the supervisor removes a
  process and keeps signing keys in one place.
- **The front in every container with a coded gateway**: rejected because it
  adds an extra hop per public request in the common single-gateway case.
- **Relaying gateway program upstreams through the supervisor**: rejected
  because co-located services already trust loopback (`noop`), and
  cross-container signatures cover only metadata headers (no body).
- **Handing a client socket to the gateway program**: rejected because load
  balancers multiplex multiple hosts on one HTTP/2 connection.

## Consequences

- Every image carries `EXPOSE 8080` and the labels `dev.encore.services`,
  `dev.encore.version`, and `org.opencontainers.image.revision`.
- The stock gateway image is the supervisor with no child processes (published
  by releases, not built per app). `encore infra config generate` configures
  every container to host every gateway, so a gateway-only container is
  optional.
- A pingora fault takes the container down rather than one restartable process,
  and PID 1 parses untrusted HTTP. The edge enforces read/connection limits and
  catches per-request panics in pingora's request tasks.
- Runtime-config slicing: the supervisor keeps signing keys and routing tables;
  a gateway program gets a service-shaped slice (its resources, secrets, SQL
  via infra proxy) plus its gateway's routes/CORS, its in-socket when behind a
  front, and the signing service's socket. No slice holds both signing keys and
  SQL credentials.
- While a gateway program is down or unready, the front answers 503 for its
  hosts and keeps serving others; a program owning the port takes container
  readiness with it.
- Every image's spec names the app's gateways with code
  (`ContainerSpec.gateways_with_code`), so a container whose hosts include a
  coded gateway running elsewhere answers 503 rather than serving it without
  its Middleware.
- The supervisor's Unix sockets (signing service and `gateway-<name>.sock`)
  live in a fresh `0700` temporary directory.
- Locally, the daemon plays the supervisor: it runs gateway programs like
  services (starting them on first request) behind a runtime proxy that stands
  in for the front.
