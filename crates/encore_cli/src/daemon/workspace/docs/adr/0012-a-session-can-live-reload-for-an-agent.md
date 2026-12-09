# A session can live-reload for an agent

A change to the source marks the running services it affects stale, and a
client asks for the rebuild (ADR 0001): `encore run` asks whenever a change
leaves something stale, and an MCP `call` asks before its request. Between
an agent's tool calls no client is attached, so a session only an agent uses
left its services on the build they had: a browser, a frontend, a worker or a
subscriber went on running the old code until the agent's next `call` or
`rebuild`, and the agent, or the developer looking at the page, saw code that
was not what was written.

We decided a session can **live-reload**: the workspace keeps a client of
its own attached, which asks for a rebuild when a change leaves something
stale.

- **It is a client, not a setting of the run.** It reads what the run reports
  and asks as a client does, so the run still rebuilds nothing unasked, and
  two clients asking about one change is still one build. Being attached is
  what has the parse take in a change as it is made, rather than when someone
  next looks.
- **It asks at an agent's pace, not `encore run`'s.** An agent makes many
  edits in a row, and a service can take long to build (Rust). `encore run`
  asks on every change, and a newer build replaces one under way. Live reload
  asks once the source has been left alone for 5 seconds, and never
  while a rebuild it asked for is under way: once that one is done, it asks
  again if anything changed meanwhile. So a build is never cut off by the next
  edit, and what serves moves on to newer source while the edits go on.
- **A rebuild that failed is told to the agent, once, if it is the latest
  change's.** A background build has nobody waiting on it, so its failure
  would show only in `status`. It is told at the end of the agent's next
  tool's answer, unless a change came after it: a failure on the way to a
  finished edit is not news.
- **It keeps nothing up and keeps the session from closing no more than an
  agent does.** It attaches with no service set and no frontends, and is not
  among the workspace's clients: the session still closes once nothing has
  needed it for a while, and its services are still stopped when idle.
- **It is on for every session the MCP tools open or use, by default.** The
  app's `run.watch` setting says, as it does for `encore run`, and it is on
  unless that says not. `sessions_open`'s `live_reload` turns it on or off
  for the session, which keeps that until it ends; the setting no longer
  changes it then. `status` says whether it is on.
- **What tests the app with a request still rebuilds first and waits.**
  `call`, `cron_trigger`, `pubsub_publish` and `pubsub_release` ask for a
  rebuild of what is stale and wait for it, replacing a build under way from
  older source, so they test the code as it is: live reload does not wait,
  and may not have asked yet.

## Considered Options

- **Off by default, an agent opting in.** Rejected: an agent seldom knows to
  ask, and the failure it guards against — a page or a background job
  running old code, unnoticed — is the one an agent is worst placed to see.
  `encore run` follows changes unless told not to; a session an agent uses
  does the same, under the same setting.
- **On only for a session `sessions_open` opened.** Rejected: an agent seldom
  opens one; its first `call` does.
- **Asking on every change, as `encore run` does.** Rejected for an agent:
  a build that takes longer than the agent takes between edits would be cut
  off by each edit and never take over, and each half-done edit that does not
  compile would be a failure to tell.
- **A rebuild on every change while any client is attached, as a setting of
  the run.** Rejected again, as in ADR 0001: it leaves no client free to want
  otherwise.
- **The MCP connection as the client.** Rejected: MCP keeps no connection
  between requests (ADR 0004), so there is nothing that lasts as long as the
  agent's work.

## Consequences

- An `encore run --watch=false` attached to a session an agent uses sees its
  services rebuilt all the same, unless the agent's `sessions_open` was given
  `live_reload: false`: live reload is the session's, and the session is
  shared.
- A service that builds slowly serves builds that trail the edits while they
  go on; an agent that wants none of them in between turns live reload off
  and calls `rebuild` at the end.
