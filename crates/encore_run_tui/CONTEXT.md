# Run TUI

The interactive full-screen terminal UI that `encore run` boots into. It shows the
**feed** — what the run is doing, a row per **request** with what it caused
hanging under it, opening with where to reach the run — over a one-line
**status bar** of the services that are running.

## Language

**Run TUI**:
The full-screen terminal application `encore run` launches on a TTY. The default
and primary local-development surface. Not a web dashboard (there is none).
_Avoid_: dashboard, console.

**Status bar**:
The services and frontends that are running — every one that isn't **cold** —
as `<glyph> <name>` on one line above the key bar, colored by state.
Infrastructure isn't listed. _Avoid_: footer, header.

**Startup summary**:
The lines the **feed** opens with: that the run is up, and where to reach it
(the service proxy, the gateways, the dev dashboard). Scrolls away with the
rest. _Avoid_: header, rail, sidebar (there was a rail; it is gone).

**Feed**:
The main pane: **entries** in the order they began, each redrawn in place as it
goes. Tail-following by default; selecting an entry or scrolling pins the view.
_Avoid_: logs pane, log feed (its unit is no longer the line).

**Entry**:
One thing that happened, and everything that came of it: a **request** with its
log lines, calls and cold starts; a service's **startup**; a **reload**; or a
stretch of lines nothing in particular caused. The unit of the feed, of the
NDJSON (`"entry":"req/4f2a91c0"`), and of `encore logs`. _Avoid_: unit (that is
procmgr's word for a process), block, group.

**Record**:
One attributed event: a line of the NDJSON stream, naming its entry, its depth in
that entry's tree, and its true timestamp. What the correlator produces and
everything else consumes. _Avoid_: event (that is the unattributed `RunEvent`),
log line.

**Request**:
A single root unit of work entering a service — an incoming HTTP call, a pubsub
subscription **delivery**, or a cron execution. Named by method and path with its
service at the end, never by endpoint: the run can't assume the API Framework.
A pubsub delivery is its own entry, NOT nested inside the request that published
it. _Avoid_: call (that is a request made *by* a request), transaction.

**Call**:
A request made by another request of the same run, shown under it. Known from
the `traceparent` the caller sent; a caller that sends none is not a call, just
another request.

**Startup**:
A service or frontend going from started to ready, as one entry: its build step
(if it has one), then its process coming up. Its output is inside it: folded
away until the entry is unfolded, unless there is a warning or an error in it.
Under a request (a cold start), its routine output is counted and shown with
`z`.

**Cold**:
Not running because nothing has needed it yet: a service left out of the service
set, a database nobody has queried. Starts on first use, and the request that
caused the start shows it (`START svc billing …`) and how long it was **held**.
_Avoid_: stopped, inactive (that is the state's name, not what it means).

**Held**:
The part of a request's latency spent at the proxy waiting for its service to
start. Drawn apart from the handler's time in the latency bar.

**Cause**:
Why a unit started: the request held for it, `service set`, `warm`, `reload`,
`delivery on <topic>`. Recorded by procmgr with the start.

**Previous build**:
What a service serves while (or after) a rebuild of it fails: the build from
before the change. A rebuild builds and starts the new build beside the running
one and switches only when it is ready, so a broken build never takes the
service down. _Avoid_: stale — that is a running service nobody has asked to
have rebuilt yet, which is not a failure.

**Problem**:
Something wrong with the run that stays wrong until fixed: a build that fails, a
unit that won't start or that crashed, an app that doesn't parse. Has an id, is
updated in place, and is resolved by the daemon. Narrated once in the feed;
explained in the **Errors view**. _Avoid_: diagnostic (a parse/compile message,
which a problem may carry as evidence), error (a log level).

**Errors view**:
The view behind `e`: the open problems, and the selected one with its evidence —
the command, the exit code, the tail of what it wrote.

**Policy finding**:
What the app's policies found, as the latest parse judged it: a policy that
can't be read, or something in the app that breaks one. A warning, never a
**Problem**: policies don't fail the run. One that would stop a deploy (an
unreadable policy, a broken `deny` one) is *blocking*. Shown in the
**Policies view**, behind `p`.

**Trace inspector**:
The view behind `⏎` on a request: its trace as a span waterfall, and the selected
span's details. Fetched on demand from the trace store. _Avoid_: detail drawer,
waterfall (that is one part of it).

**Narration**:
The run's own voice, marked `▸`: startups, reloads, notices. Where to reach the
run is the **startup summary** the feed opens with, not narration.
Most of what the daemon says about itself repeats the structured events and is
left out; a line it marks as a **notice**, and anything on stderr, is shown.

**Spine**:
The tracing-independent observer that guarantees a request reaches the feed even
when tracing is off: the reverse proxy for HTTP requests.

**Run event stream**:
The structured, typed `RunMessage` stream the daemon exposes. The client may send
commands back up it (rebuild, retry, warm, fetch a trace). Consumed by every
renderer. The run it reports is the daemon's, not the client's: a client
attaches to it, is first told how things stand, and detaches by leaving (see
the [Local Sessions](../encore_cli/src/daemon/workspace/CONTEXT.md) context).
_Avoid_: log stream.

**Renderer**:
A consumer of the run event stream. The **full-screen renderer** is this crate.
The **plain renderer** prints entries as text, one after another, each whole; it
is the default off a terminal and `--ui=plain`, and `--json` prints the records
it formats. Same stream, same correlator, no second daemon path.

**Run log**:
What a run did, as `encore logs` reads it back: the run's events from the app's
telemetry store, put through the same correlator and formatter as a live run.
Kept by the daemon for every run, whichever renderer was attached. Not a file:
the NDJSON is produced on reading, not stored.

**Explorer**:
Historical: a ratatui component for introspecting one resource kind. Removed; see
ADR 0001. _Avoid_ describing any part of the Run TUI as an explorer.
