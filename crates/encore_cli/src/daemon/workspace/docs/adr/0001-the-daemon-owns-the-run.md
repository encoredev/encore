# The daemon owns the session; clients attach to it

A local run belongs to the daemon as a **session** (see
[CONTEXT.md](../../CONTEXT.md)), one per **workspace** (a checkout of an app),
rather than belonging to a single `encore run` invocation. The daemon opens a
session when a client needs the app served (ADR 0010) and keeps it open;
`encore run`, MCP tool calls, `encore logs`, and `encore status` are all
clients of it. Services and infrastructure start on first use and stop when
idle, so from any client's perspective the app is always ready without
consuming resources for unused components.

**Why:** an agent or secondary client working on an app needs the same
capabilities a developer has in `encore run` — call a service, read logs, see
build errors, query a database — without owning a terminal session or fighting
over ports.

## Decisions

- **History lives in the telemetry store, not in memory.** Everything the app
  does is written as it happens to the app's SQLite telemetry store in the OTLP
  data model: spans, service logs, and daemon observations. Every record takes
  the next sequence number, giving a single **cursor** across all history. The
  daemon keeps only current **state** in memory; a late client receives current
  state plus its cursor and can read backwards or follow forward from the
  store. Nothing is queued per client.
- **Changes mark services and frontends stale; clients decide when to rebuild.**
  After a file change, the checkout's shared parse (ADR 0010) works out which
  running services are behind the source (including when a used secret's value
  changes in `secrets.user.toml` or Encore Cloud). A **stale** service keeps
  answering requests — the proxy never blocks a request on a rebuild — and a
  service started from cold always builds current source. `encore run` requests
  a rebuild whenever something becomes stale; MCP `call` rebuilds first by
  default; agent sessions can keep a live-reload client attached (ADR 0012).
  - A file-declared frontend's dev server tracks its own source but reads its
    launch config and environment once at startup, so changes to `dev` (its
    command or `before`/`after` hooks), its root, its `gateways` (parser ADR
    0018), or app `.env` files mark it stale; a rebuild brings up the new dev
    server beside the old one until it listens.
  - Stock gateways are updated in place on each parse and are never stale.
  - A service is only given the origins of frontends/gateways its code names
    (and any it hosts, `encore_gateway` ADR 0005), so unrelated changes leave
    it current.
- **Parse errors leave the session open.** A parse error before or after first
  serve is reported as a problem while the session stays open; operations that
  require a served app (calls, databases, rebuilds) fail with those errors, and
  fixing the source serves the app automatically. (`encore check` still fails
  immediately.)
- **Each session owns its app port.** Chosen when the session opens and kept
  until it closes (ADR 0008, ADR 0009).
- **One environment per session.** The first client that attaches while nothing
  is running supplies the environment for processes started in that session. A
  client attaching later is informed of differing variables without restarting
  anything; `encore run new` replaces the session with a fresh environment.
- **Detaching releases only that client's keep-ups.** A client declares what it
  wants kept up (services, frontends), released when it detaches. Everything
  started on demand stops after being idle (10 minutes for services, 30 minutes
  for Postgres).

## Consequences

- An interactive `encore run` tells the daemon how it is leaving. Ctrl+C
  stops a session this terminal opened if no other client is attached and
  no agent has used the session. This releases its port and leaves test
  sessions alone. The daemon checks the session and client together so an
  old terminal can never stop a replacement session.
- `q` on a fresh run and `encore run -d` hand the client's selection and
  watch setting to the daemon until `encore run stop` or daemon exit. A
  second `-d` replaces the background client. Both keys on a joined run
  simply leave. A dropped stream, a pipe, or `--json` still releases only
  that client's services and leaves the session available until idle.
- Live output reaches clients after it is committed to the telemetry store in a
  transaction.
- Stored events keep their `RunMessage` form so `encore logs` replays history
  identically to live streams, making `RunMessage` both a wire and storage
  format.
- The entry each record belongs to is computed once and indexed in the store,
  allowing `Call` and `encore logs` to retrieve one request's full story
  directly.
- The telemetry store is keyed by `(app, infra namespace)`, with records and
  traces tagged per checkout so checkouts sharing a namespace list and clear
  only their own history.
- `encore check` runs in a throwaway run with its own ports; `encore exec`
  brings its own in-memory emulators.
- Database commands (`encore db shell`, `query`, `migrate` up to latest, MCP
  SQL tools) start databases through the checkout's open session when targeting
  its infra namespace so Postgres stops cleanly when idle.
- Unit resource-usage samples (CPU/memory every 2s) are kept only in a 5-minute
  in-memory ring buffer rather than bloating the telemetry store.

## Considered alternatives

- **In-memory ring buffer for recent events**: rejected — creates a second,
  lossy history copy with gap handling.
- **Holding requests for stale services until rebuilt**: rejected — a developer
  mid-edit should still reach the running build while an agent may want the
  rebuilt one; each client decides.
- **Always rebuilding on every change as a session setting**: rejected — leaves
  no client free to opt out while sharing a session.
