# A Worker is a process of a Service that serves no requests

Backends run work beside their APIs that no request starts: Pub/Sub
consumers, Temporal workers, queue pollers, reconciliation loops. A Service
had one process, which had to listen. Background work either ran in that
process, sharing its CPU, crashes and scaling, or became a Service of its own,
with an identity, secrets, database role and permissions of its own that the
code it shares with the API then needed twice.

We decided a Service declares **Workers**: long-running processes of its own
that run its code from another entrypoint, as the Service, and serve nothing.
A Worker is not a new kind of server-side unit (ADR 0002, ADR 0008): it is one
more process of a Service, with no ownership, permission or secret rules of
its own.

```jsonc
// orders/encore.service.json
{
  "name": "orders",
  "lang": "python",
  "api": [{ "type": "http", "prefix": "/", "name": "orders", "expose": true }],
  "workers": {
    "fulfillment": { "entry": "fulfillment_worker.py" },
    "temporal":    { "entry": "temporal_worker.py", "shutdown_timeout": "10m" },
    "reconciler":  { "entry": "reconciler.py", "instances": "one" }
  }
}
```

## The declaration

`workers` is an object of Workers by name. A name is valid as a service name
is, unique within its Service, and does not join the app's component namespace:
a Worker is always `<service>.<worker>`.

- **`entry`** is read by the Service's language, which is why it is one field
  and not a strategy per Worker: a main package (Go, `./cmd/indexer`), a
  `[[bin]]` (Rust), a file or `-m module` (Python), a file (TypeScript, run
  with the runtime the Service's `build.runtime` names, and bundled as one
  more entrypoint). A Service on a `custom` or `script` strategy gives a
  Worker's `run` and `docker.entrypoint` instead, as it does its own.
- **`instances`**: `"any"` (the default) or `"one"`, for code that must not
  run twice at once. It is a property of the code, so it is declared with it.
  A deployer runs a `"one"` Worker as a single replica of its own, stopping
  the old one before starting the new one. Best effort: code whose
  correctness depends on it takes a lock.
- **`shutdown_timeout`**: how long the Worker may take to stop once told to.
  A Temporal worker finishing its activities needs minutes; an HTTP process
  needs seconds. Unset: the deployment's graceful shutdown. A deployer gives
  it to the Worker as its runtime config's graceful shutdown, capped at what
  its compute allows a container to stop in (Cloud Run kills one 10 seconds
  after stopping it); the supervisor stops the Worker within that, not within
  a value of the image's.
- **`description`**: its doc.

The entry and commands are CLI-only, as a Service's strategies are. `meta.v2`
has each Worker's name, doc, instances and shutdown timeout
(`ServiceDef.workers`).

### `"api": false`

A Service with Workers and nothing to serve has no main process: its `api` is
`false`. That is valid only when the Service has no `frontend` or
`gateway` section, no cron jobs, at least one Worker, and every subscription it
owns names a Worker. `ServiceDef.workers_only` says so.

## A Worker is its Service at runtime

Its code is in the Service's subtree, so the Service's build fingerprint covers
it, usage records already grant the Service what the Worker uses, and the
Worker is stale exactly when the Service is. Its process gets the Service's
runtime config slice — secrets, configs, SQL role, service discovery — with
`HostedService.worker` naming the Worker, `ENCORE_SERVICE` and
`ENCORE_WORKER`, and no `PORT`, `ENCORE_LISTEN_ADDR` or routes. It calls
other services as its Service does. Its telemetry is its Service's, with the
`encore.worker.name` attribute.

## Subscriptions are assigned to a process in code

A subscription names the Worker that consumes it, with a `worker` option the
parser reads (`worker="fulfillment"`, `Worker: "fulfillment"`,
`.worker("fulfillment")`). Without one, the Service's main process consumes
it, as before. The parser checks the owning Service declares that Worker
(ENC0052).

The SDK core consumes a subscription only in its assigned process: another
process of the Service that registers a handler for it does not subscribe.
Explicit, rather than "whichever process registers a handler", because:

1. A push needs exactly one destination, and a pull provider must not behave
   differently (every registering process competing) from push.
2. Where a subscription runs is then known statically without running anything.

The assignment is the code's, so an image carries it
(`ContainerSpec.worker_subscriptions`) and the supervisor writes it into every
process's runtime config, whatever a deployer's config says. Locally the
daemon writes it from the metadata.

## Cron stays on the main process

A cron job is an HTTP call to a path on its Service (build ADR 0006), and a
Worker serves no HTTP, so a cron job cannot target a Worker, and a Service
without a main process cannot declare one (ENC0053). Cron delivered through
the core's private socket, as pushes are, would lift that; it is not part of
this decision.

## Running

- **Locally**, each Worker is a unit of its own (`worker:<service>.<worker>`),
  started with the session and never stopped for being idle, since no request
  would start it again. It is exclusive: a rebuild stops the old instance
  before starting the new one, so side effects never run twice. It is ready
  once it has stayed up for 250ms; one that exits sooner failed to start. A
  crash stays down, as a Service's does. A message waiting on a subscription
  of a stopped Worker starts it. Each session is on its own: nothing stops two
  sessions from each running an `instances: "one"` Worker.
- **In images**, a Worker is packaged with its Service, in its layer, and runs
  as `ROLE_WORKER`: its Service's environment and slice, no address, no probe,
  ready once started, restarted as a Service is. The runtime config's
  `Deployment.hosted_workers` lists the Workers a container runs, without or
  with their Services. `encore infra config generate` lists every Worker
  where its Service is hosted.

## Considered options

- **Workers as Services of their own.** Every worker would be a separate
  identity, with grants and secrets duplicated for the code it shares with
  the API.
- **Background tasks in the main process.** Fine for small loops, which apps
  can already run, but no separate scaling, crash isolation or resources.
- **Workers declared in code.** A Worker's entrypoint is what is built and
  launched, which is manifest data, as `run` and `build` are; in code it would
  have to be discovered in four languages before anything could build.
- **Subscriptions assigned in the manifest** (`"subscriptions": [...]` on a
  Worker). It puts the decision away from the handler and drifts when one is
  renamed.

## Consequences

- A Worker's readiness signal from the app (sd_notify's `NOTIFY_SOCKET`,
  opted into per Worker) can come later without changing the declaration.
- Deployers decide placement: with its Service, so it scales with it (and on
  request-billed compute, needs CPU between requests), or in compute of its
  own.
