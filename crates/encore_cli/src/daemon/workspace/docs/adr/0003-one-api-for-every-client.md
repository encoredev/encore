# One API for every client

The daemon is reached through one API, `encore.daemon.v3`
(`proto/encore/daemon/v3`, generated into `crates/encore_daemon_api`). The CLI
calls it as gRPC over the daemon's local socket; the dev dashboard calls it as
Connect from a browser, on the dashboard's own port. Both reach the same
handlers (`crates/encore_cli/src/daemon/api`).

**Why:** the CLI and the dashboard had an API each, `encore.daemon.v2` keyed by
app root and `encore.devdash.v1` keyed by app id. Every feature was built
twice or for one of them only, and the dashboard's key could not tell two
checkouts of one app apart.

**The decisions, and what each rules out:**

- *Unary and server-streaming RPCs only.* A browser cannot send a request
  stream. So a client attaches with one server stream (`Workspaces.Attach`)
  and asks for things with separate calls (`Rebuild`, `Retry`, `Warm`,
  `Reset`). It stays attached for as long as it reads the stream; ending it
  detaches. An object's bytes do not go through the API either: `Objects`
  gives a URL to GET or PUT them at.

- *Every request names its checkout with a `WorkspaceRef`.* The CLI gives the
  app root it found. The dashboard gives `<app-id>#<workspace>` from its URL.
  `Apps.List` is where those references come from (see
  [0002](0002-the-daemon-says-which-app-a-checkout-is.md)).

- *Every client is sent the same events.* What one client sees its own way is
  applied by that client, such as plain text when its terminal has no color
  (a diagnostic carries both the styled and the plain text). A late client is
  sent how things stand twice, as a `State` and as the events that produce it
  (`Attached.standing`), so that a client showing a feed has events to put in
  it.

- *One server stack.* The API is served with `connectrpc`, which handles gRPC,
  gRPC-Web and Connect alike. On the local socket the older API's tonic server
  hands it every request that is not its own. On the dashboard's port it sits
  beside the dashboard's frontend.

- *Over HTTP a request has to be local.* A localhost port is reachable by
  every process on the machine and every page in the developer's browser, and
  the API can run SQL and call the app. So a request over HTTP must arrive on
  a connection from a loopback address, which keeps the network out whatever
  address the daemon listens on. It must name this machine in `Host`, which
  defeats DNS rebinding. And if it has an `Origin` (a browser always sends one
  with a POST), that must be the dashboard's. There is no token. A process
  running as the developer could read one as easily as it can use the local
  socket, so a token would only keep out other user accounts on the same
  machine. That isn't worth a secret in every MCP host's configuration and a
  handoff to the dashboard.

- *Object URLs are signed, not remembered.* A URL from `Objects.DownloadUrl`
  or `UploadUrl` says what it is for (reading or writing one object of one
  app's bucket, until a time) and carries a signature over that. The key is
  the private half of a self-signed certificate the daemon makes once and
  keeps in its cache directory (`<cache>/encore/url-signing/`). So a URL needs
  nothing held in memory and stays good across a restart, and the
  certificate lets anything else check one. What this rules out is taking a
  single URL back before it expires: only replacing the key does that, which
  takes back every one. So a URL is good for at most an hour, and moves at
  most 1 GiB.

- *SQL goes as text.* `PostgresDatabases.Execute` and `Transaction` take
  parameters and give values in Postgres's text format, with each column's
  type OID and, for a table's column, the table and column it is. That is
  what a client like Drizzle Studio needs to parse a value and to edit a row;
  it rules out binary values, which a client would otherwise decode itself.

- *Postgres is called Postgres.* An app declares Redis databases as well as
  SQL ones, so "database" alone does not say which. What is about the SQL
  databases says Postgres: the `PostgresDatabases` service, its `Postgres*`
  messages, `PostgresDatabaseState`, `INFRA_KIND_POSTGRES`,
  `PROBLEM_KIND_POSTGRES_MIGRATION` and `RESOURCE_KIND_POSTGRES_DATABASE`.
  Redis likewise: the local server is
  `INFRA_KIND_REDIS`, and a Redis database is a `RESOURCE_KIND_REDIS_DATABASE`,
  as the app metadata describes it. The older API keeps its names.

- *A problem says what it is with.* A `Problem` names the resource it
  concerns (`resource`): the service or frontend whose unit failed, or the
  Postgres database whose start or migrations failed. A dashboard shows it
  on that resource's page. A problem with the app as a whole, such as source
  that does not parse, names none.

- *Traces are OTLP.* `Telemetry.GetTrace` returns the store's spans as an
  encoded OTLP export request, avoiding a second trace model in the daemon.

- *Builds stay streams.* `Build`, `Check` and `GenClients` stream what they do,
  as before. Folding them into `Jobs` would mean reworking the build TUI.

- *The older API is the SDK core's alone.* It serves `TestOrchestration` and
  `ExecOrchestration`, which the SDK runtime inside a test or exec process
  opens, and nothing else: they are bidirectional streams, and the new API
  has none. The new API's handlers do their own work. The older package's
  other file, `internal.proto`, holds the daemon's own messages — a run's, a
  build's, a workspace's state — which the new API carries field for field,
  so converting between them is an encode and a decode; a test holds each
  pair to that. A daemon started by an older binary answers the new API with
  "unimplemented", and the CLI tells the developer to restart it. (The MCP
  server is neither API: it is served over HTTP beside the new one; see
  [0004](0004-mcp-over-http.md).)

**What follows:**

- Every CLI command now calls the new API, and so does the dev dashboard's
  frontend, which lives outside this repository: `encore.devdash.v1` is no
  longer served. A frontend developed on a server of its own is let in by
  naming its origin in `ENCORE_DEVDASH_ALLOWED_ORIGINS`.
- Because every run's listeners are now on ports the OS picks, the run binds
  each one once and gives the socket to the server. Before, it bound the port
  to learn its number, released it, and let the server bind it again, which
  left a gap for anything else to take the port. On Windows, which pingora
  cannot hand a socket to, that gap remains for the proxy and the gateways.
