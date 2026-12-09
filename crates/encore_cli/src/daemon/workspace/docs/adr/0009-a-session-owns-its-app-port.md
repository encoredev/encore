# A session owns its app port, and `encore run` attaches to it

Because the app port appears in every local URL (ADR 0008) — in runtime-config
origins, `env::frontend(..).url`, and gateway CORS policies — each session owns a
single **app port** from when it opens until it closes, and every client
reaches the app there rather than through per-client port mappings.

- **Chosen when the session opens,** by whichever client opens it — `encore
  run`, an agent's MCP call, a test: the port the workspace's last session
  had, if it is free; else `run.listen`'s (4000 by default); else the first
  free one above it. The interface is `run.listen`'s, or `--listen`'s when
  that opens the session. The workspace's port is remembered for the next
  session, as a frontend's front is (ADR 0008), and fronts are allocated
  above it.
- **`encore run` attaches,** as `tmux attach` does: to the workspace's
  session if it has one, else to one it opens. Leaving it detaches; the
  session goes on serving, and what only that client kept up is released
  (ADR 0001). `--port` and `--listen` say where a session it opens listens;
  given for one that is open elsewhere, they are an error that says where it
  is and how to replace it.
- **`encore run new` replaces the session:** it stops the workspace's
  session, if any, and opens one in this client's environment, with its
  flags. A workspace still has one session (and a test session, ADR 0007); a
  second copy of an app running at once is a second worktree, whose session
  and port are its own.
- **`encore run attach [ref]`** attaches to a session that is open — this
  workspace's, or another's by its ref (`shop#pr-123`) — and fails if there
  is none. **`encore run ls`** lists the open sessions and their app ports,
  **`encore run stop [ref]`** stops one.

## Considered Options

- **Per-client port mappings**: rejected — a client's URLs diverge from the
  origins the session's services and gateways were started with, forcing
  wildcard port matching in CORS.
- **A second session beside the first** for `encore run new`: rejected — two
  sessions of one checkout would share its infra namespace and data.

## Consequences

- A session holds its port while it is open (two hours idle at most). A
  second workspace wanting 4000 gets the next free port; `encore run ls`
  lists which has which, and `encore run stop` frees one.
- A gateway allows its frontends' origins exactly, port included (parser
  ADR 0020), and `--listen 0.0.0.0` exposes frontend fronts too.
