# A checkout's parse is shared, and a session only serves

A session's run owned the workspace's parse: the incremental parse, the file
watcher, the problems and the policy report. Anything that only needed the
parse — the metadata, a policy check, an agent's MCP reads, `encore check`
taking a parse for the run of its own — read it through the session, so it
opened one, which since ADR 0009 means a session id, a place in `encore run
ls` and the app port, for nothing it serves. We decided a checkout's
**parse** is the daemon's, apart from any session:

- **One per checkout, held by the registry:** the incremental parse, its file
  watcher, re-parsing as the source changes, and what each parse found —
  problems, the policy report, the config values. Each parse is published as a
  revision, which is read as an immutable snapshot.
- **Runs read it, none owns it.** A session's run, a test session's run (ADR
  0007) and `encore check`'s run each follow its revisions: what is stale, what
  to reload, when a broken first parse is fixed and the app can be served. Two
  runs of one checkout share one parse.
- **Reads read it, and open no session:** metadata, policies, configs, an
  agent's MCP reads, `encore check`'s parse.
- **It is kept while something uses it:** while any run follows it, and for
  fifteen minutes after it was last read.
- **A session is opened to serve:** by `encore run`, by a test, by an
  agent's `sessions_open` (its `encore run`, taking `port` and `listen`), or
  by a call that needs the app running, such as an agent calling an
  endpoint. Whoever opens it chooses its app port, as ADR 0009 says. A session closes as before
  (ADR 0001), and its parse goes on as long as something else uses it.

## Considered Options

- **Bind the app port when a session first serves, not when it opens:**
  rejected. A session that only lends a parse is still a session nobody asked
  for: listed, with an id, holding its parse's lifetime to its own.
- **Stop a session when its last client leaves:** not needed. Without
  parse-only sessions, a session that is open is one something asked to be
  served, and its idle rules stand.

## Consequences

- Parse-only sessions, and the reopening of one where a client's `--port`
  wants it, are gone.
- What a parse reports — a reload, a parse error, policy findings — reaches
  the feed of each session following it.
