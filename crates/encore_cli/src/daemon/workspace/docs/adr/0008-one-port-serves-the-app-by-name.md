# One port serves the app by name, with on-demand frontend fronts

The session's **app port** (4000 by default, owned by the session per ADR 0009)
reaches every Service, Gateway, and Frontend by its name:

- **`http://<name>.localhost:<port>/…`** reaches the component whole, with its
  path as sent. This is each component's primary URL (shown by the CLI, dev
  dashboard, and SDK `url` helpers).
- **`http://localhost:<port>/<name>/…`** reaches a Service or Gateway with the
  first segment stripped (and restored on redirect `Location` headers). It
  works where `*.localhost` does not resolve and from other machines. Services
  call each other on a separate calls listener (ADR 0011).
- **Frontends keep a session-owned fallback front.** A frontend cannot live
  under a path prefix because its pages fetch assets and hot-reload sockets at
  absolute paths without `/<name>`. Every Frontend (and every Service hosting a
  frontend) therefore also gets a stable **front** port bound by the session
  above the app port as its `localhost`-only fallback.

## Why hostnames, and why a fallback

Naming components in the host keeps every path the component's own, isolates
browser cookies per component (browsers share cookies across ports of the same
host), and mirrors deployed host-based routing (`encore_gateway` ADR 0005).
Because `*.localhost` resolves through the system resolver on macOS only from
macOS 26 onward (breaking Safari before 26 and server-side system lookups),
each component also retains a plain `localhost` fallback URL.

## On-demand frontend fronts

Both `<name>.localhost:<app-port>` and a frontend's fallback front port are
held by the session for its lifetime while the frontend's dev server runs on an
ephemeral port of its own:

- **Lazy start and idle stop.** The first connection starts the dev server and
  waits until it listens; a frontend with no open connections stops after being
  idle, just like a service. An open hot-reload socket counts as activity.
- **TCP forwarding on the fallback front.** Forwarding at TCP lets WebSockets,
  HMR, and HTTP/2 pass through untouched while preserving the browser's `Host`
  header (and `<name>.localhost:<app-port>` likewise forwards the browser's
  `Host`, telling dev servers that check `Host` to allow `.localhost`).
- **Keep-up is a client's choice.** `encore check` keeps frontends up; `encore
  run` shows their URLs and starts each when opened.
- **Zero-downtime restarts.** Frontend units are non-exclusive (`encore_procmgr`
  ADR 0001): a restart brings up a new dev server on a fresh port beside the
  running one, switches over once listening, and stops the old one.
- **502 on startup failure.** A dev server that fails to start answers HTTP 502
  with the error rather than resetting the browser's TCP connection.

## The rest of the app port

- `/` on the bare host serves an index of the app (components, URLs, running
  state; JSON when requested).
- An unknown name (by host or path) returns 404 listing known names and the
  nearest match. Hosts with extra labels before `localhost` also 404, keeping
  `<name>.<checkout>.localhost` free for future use.

This applies only to local sessions; deployments have no index and route
unmatched hosts to the catch-all gateway (`encore_gateway` ADR 0005).

## Considered Options

- **A separate port per gateway and frontend (derived or remembered)**:
  derived ports shift as names are added/removed, remembered ports are
  machine-local, and neither exposes component names in URLs.
- **One listener for the whole daemon (`<name>.<app>.localhost`)**: deferred —
  requires the daemon to pick which checkout/namespace serves an app on a
  fixed global port.
- **Mounting frontends under a path prefix**: rejected — forces every frontend
  to be configured for a base path it is never deployed under.

## Consequences

- Gateway-specific port flags/settings (`[run.gateways.<name>]`,
  `--listen <gateway>=`, `--port <gateway>=`) are errors pointing to the
  component URLs.
- Fronts bind the same interface as the app port (`127.0.0.1` and `::1` by
  default; `0.0.0.0` when `--listen 0.0.0.0` is set).
- A dev server that constructs absolute URLs from its own ephemeral `PORT`
  rather than from the incoming `Host` header points browsers at the internal
  port instead of the front.
- Server-side code calling a gateway at its `<name>.localhost` URL fails to
  resolve on macOS before 26; `localhost:<port>/<gateway>` is the fallback.
