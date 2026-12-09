# The daemon serves MCP over HTTP

An agent reaches an app's tools (`call`, `status`, `logs`, `wait`, `test`, and
so on) through the daemon's MCP server, which the daemon serves itself over
MCP's Streamable HTTP transport. It runs on the daemon's HTTP address, beside
the API ([0003](0003-one-api-for-every-client.md)). There is no `encore mcp`
command: until now it carried MCP between a host's stdin/stdout and the
daemon, and a host now connects to the daemon directly. The server is
`crates/encore_cli/src/daemon/mcp/`.

**Why:** the daemon is already the long-running process that holds every app,
which is the shape Streamable HTTP is for. One server serves every host
without a process per session. A host that cannot start local processes can
still reach it.

**The decisions, and what each rules out:**

- *One endpoint, for every app; a tool is told the app.* The endpoint is
  `/mcp`. Each tool about an app takes it as `app`: the absolute path of the
  app's directory, or of any directory in it, which is what an agent knows
  (its working directory), where an app's id is not. Over stdio the app was
  the directory `encore mcp` ran in; over HTTP there is no such directory.
  The spec has a client say its directories as Roots, but 2026-07-28
  deprecates Roots in favour of tool arguments. `encore status` prints the
  URL.

- *The revision is 2026-07-28, and the server keeps no state for its
  clients.* Every request stands alone, and the server answers
  `server/discover`. It checks the headers that mirror the body:
  `MCP-Protocol-Version`, `Mcp-Method` and `Mcp-Name`. A client of an earlier
  revision opens with `initialize`, and is answered as the revision it asks
  for: 2025-11-25, 2025-06-18 or 2025-03-26. Hosts are still moving to
  2026-07-28, so these are served as fully as the current one.
  - An earlier revision's client gets a session id, and its session holds
    two things: what the client said it is, and what it subscribed to. It
    needs one for that. It subscribes in one request, and hears in another
    (a GET stream) that says nothing of what for. Every request is still
    answered as one with no session would be.
  - Sessions are kept in memory. A daemon restart ends them, and a client
    sending an ended one's id is answered 404, which those revisions have it
    answer by initializing again. A DELETE ends one.

- *A tool call's answer is an event stream.* The stream sends a comment line
  every ten seconds until the result is ready. A tool can take minutes (`test`
  and `wait`), and the comments keep the call from looking dead to anything
  that times out idle connections. They are also how a client that has gone
  is found: the write fails, the stream is dropped, and so is the call. Every
  other method is answered with plain JSON.

- *A request has to be local, and needs nothing else.* The endpoints sit
  behind the API's guard: the connection must come from a loopback address,
  `Host` must be this machine, and `Origin` (if any) must be the dashboard's.
  This covers what the spec requires (validate `Origin`, stay on localhost).
  There is no authentication, for the reason
  [0003](0003-one-api-for-every-client.md) gives, so a host's configuration
  is just the URL.

  The spec's OAuth authorization is not implemented. On localhost it adds
  friction without real security: any program running as the developer can
  already reach the local daemon API directly without a token, and can submit
  a localhost approval flow without `Origin`. Keeping authentication out lets
  every host configure the server with just its URL.

- *Clients are recorded, not authenticated.* A client names itself
  (`clientInfo`) in every request of the current revision, and once, in
  `initialize`, in an earlier one, whose session remembers it. The daemon
  keeps each name per checkout in its management database, with its version
  and when it was first and last seen (to the minute): a client is seen by a
  checkout when a request is about it — a tool given it as `app`, or its
  workspace read or subscribed to. `McpClients.List` and `encore mcp clients`
  show them. Nothing is checked, so a client can be listed under any name,
  and there is nothing to revoke.

- *A tool for one kind of resource is named for it.* `postgres_query`,
  `objects_read`, `redis_get`, `pubsub_publish`, `cron_trigger`, `secrets_set`,
  `sessions_stop`, and so on: the area first, then what is done. A tool about
  the whole app keeps a bare name (`call`, `status`, `logs`, `trace`).

- *A tool that changes or deletes data says so, and the host asks.* Those
  tools carry `destructiveHint`, and the server asks for no confirmation of
  its own. A tool never shows a secret's value, only where it comes from.

- *Some tools reach further than the API.* The Postgres and object storage
  tools call the same code as the API's `PostgresDatabases` and `Objects`
  services. The Redis, Pub/Sub, cron and secret tools reach the session's
  local Redis server, NSQ broker, services and `secrets.user.toml` directly:
  the API has no services for those yet. Until it does, the dashboard
  cannot do what these tools do.

- *Some tools have a view (MCP Apps).* `trace` and `secrets_list` name a
  `ui://encore/…` view in `tools/list` (the `io.modelcontextprotocol/ui`
  extension), which a host that supports apps renders in place of the
  tool's text. A view is one HTML page, bundled into the binary
  (`mcp/apps/`), with nothing to fetch. It gets the tool's result from the
  host, and calls tools through it; it cannot reach the daemon itself.
  - The text stays what the model reads. Each result also carries the same
    answer as `structuredContent`, for the view, whether or not the client
    said it supports apps: a client of an earlier revision says so only in
    `initialize`, and the server keeps no session to remember it by.
  - There are no app-only tools. A host that does not support apps would
    list them to its model.
  - A secret's value typed into the secrets view goes to `secrets_set`
    through the host, not through the conversation. The model is told it
    was set, not to what.

**What follows:**

- *Services an agent starts run in the daemon's environment.* `encore mcp`
  sent its own environment, so a service an agent's call was the first to
  start had the agent's `PATH`. An HTTP client is not a process the daemon can
  ask. A service that is already running keeps the environment it was started
  in, as before.
- On a machine shared between user accounts, another account can reach the
  endpoints, and through them the developer's local apps and databases.
- *Each workspace is a resource, and what changes in it is notified.* A
  checkout is `encore://apps/<app-id>/workspaces/<workspace>`, listed by
  `resources/list`. It reads as its state as `Workspaces.GetState` has it, as
  JSON — the API's model, not one of MCP's own — less what changes without
  anything happening: the cursor, the request counts and latencies, an infra
  resource's live counts, the requests in flight, and the clients attached
  (a tool call is one, for as long as it takes).
  - A client subscribed to it is told each time what it reads as changes:
    a session opening or closing, a service starting, restarting or failing
    to, a problem, a service falling behind or catching up (see the
    workspace glossary's **Stale**), a test run. Changes close together are
    told as one.
  - The update says only which workspace. The client reads it to learn
    what changed, and so learns only how things stand: a service that failed
    and then started fine between two reads reads as started.
  - A client of the current revision listens with `subscriptions/listen`,
    one of an earlier revision with `resources/subscribe` and a GET stream in
    its session. Only the resource update is emitted; MCP logging is
    deprecated in 2026-07-28.
  - A host decides whether to subscribe, not its model. `wait` is still the
    way an agent follows the app, whatever its host does.
