# Local Sessions

How an app runs on a developer's machine once no client owns the session: the
daemon keeps each app open between commands, starts what is needed when it is
needed, stops it again when nothing does, and tells every client — `encore run`,
an agent over MCP, `encore logs` — what the app is doing and has done. The
feed's vocabulary (entry, record, request, cold, held, problem) is in
[`encore_run_tui`'s context](../../../../encore_run_tui/CONTEXT.md) and is used
here unchanged.

## Language

**App**:
What the daemon keeps local data for: databases, telemetry, objects. A linked
app is one Encore Cloud app, whatever repositories its checkouts are in; an
unlinked app is one repository's. Two unlinked clones are two apps.

**Storage key**:
The name an app's local data is kept under. Given to the app when the daemon
first sees it — its Encore Cloud id, or its directory's name, with a number
after it if another app has that — and then never changed and never given to
another app.
_Avoid_: local id, app name (the directory's name, which is only for showing).

**App id**:
What an app is called to a developer and in an `<app-id>#<workspace>`
reference: its Encore Cloud id once it is linked, its storage key until then.
Linking changes the id and leaves the key, and so the data, alone.

**App registry**:
The daemon's record of the apps on the machine and the workspaces of each, in
the management database. What says which app a checkout is.
_Avoid_: the `app` table (the legacy Go daemon's, which this daemon leaves
alone).

**Workspace**:
One checkout of an app: an app root, a name unique within the app, and the
infra namespace its local infrastructure is isolated by. The unit the daemon
opens, keeps state for and closes. Two worktrees of one app are two workspaces.
The name is what version control calls the checkout — `default` for the main
one — or its directory's name when another checkout has that; the namespace is
the name unless `.encore/workspace` sets one.
_Avoid_: project, app (an app has as many workspaces as checkouts), worktree
(git's word, and one of several things a workspace can be), session (what a
workspace has while it is open).

**Breadcrumb**:
The untracked file `.encore/identity`, which says which app and workspace a
checkout is. How a directory that was moved or renamed is still known. One
found in a copy of a directory, whose original is still there, is not believed.

**Infra namespace**:
What an app's local data is divided by: its databases, Redis data, objects and
Pub/Sub messages. A workspace's is its name unless `.encore/workspace` sets
another; checkouts set to one namespace share its data.
_Avoid_: environment (the variables services start in), branch.

**Fork**:
An infra namespace whose data began as a copy of another's, taken at one moment
when the namespace was first used, and independent of it from then on. Pub/Sub
messages are not copied: a fork's queues start empty.
_Avoid_: branch (Postgres's and version control's word), clone, snapshot.

**Parent**:
The namespace a fork was copied from. It only says where the data came from:
what is done to the parent afterwards, deleting it included, leaves the fork
alone.

**Open**:
A workspace the daemon holds a session of: its app port and gateways
listening, its in-memory emulators up, following its checkout's parse. Says nothing
about whether any service is running. The opposite is *not open* — there is a
history and nothing else.
_Avoid_: started, running (services run; a workspace is open).

**Parse**:
A checkout's source as the daemon understands it: parsed incrementally as it
changes, with what each parse found — problems, policy findings, config
values. The daemon's, apart from any session: every run of the checkout
follows it, and reads (metadata, policies, `encore check`) read it without
opening a session (ADR 0010).
_Avoid_: parse session (the parser's type, not this), reload (what a session
does with a new parse).

**Session**:
The stretch from a workspace being opened to serve the app to its being
closed, with an id of its own (`s-4f2a9c`): a workspace opened again is a new
session. Opened only to serve — by `encore run`, a test, or a call that needs
the app running — never to read the parse (ADR 0010). The daemon decides
whether a foreground run can stop it. `encore run new` replaces it. Owns its app
port from opening to closing (ADR 0009). What `encore run list` lists, and
`encore run stop` ends — stopping everything it runs and the Postgres cluster
it would otherwise leave for the next one, and keeping what is stored. What
`encore logs --session 1` counts back in.
_Avoid_: run (what `encore run` does is attach to a session).

**Test session**:
A second session of a workspace, beside the one `encore run` attaches to: the
same checkout run in test mode, for its system tests to run against. In the
`test` environment, with data of its own that starts empty, and telemetry
stored apart. Opened by the first test process to ask, closed some minutes
after the last one left. See ADR 0007.
_Avoid_: test run (one `encore test`; a test session outlives it), test
workspace (it is the same workspace).

**Test's data**:
What a system test's work is done on, in every process of its test session:
its own instance of each of the app's databases, Redis databases and
buckets, made when the test or a service first uses it for the test and
dropped when the test ends. What is done for no test is done on the
session's own.
_Avoid_: scope (the SDKs' word for a test's place in its own process),
fixture (a saved state to start from).

**Test id**:
What says which test something was done for: 16 hex digits, given to each
system test as it begins. Carried by every call and message the test makes,
and by what those cause, as the Request Context field `encore-test`, and
recorded on every span of it as `encore.test.id`.

**Settled**:
A test with nothing of its own under way in its test session: no request in
flight, and no message waiting, being handled or to be retried on any
subscription, for a moment, among those that carry its test id. For a test
that shares the session's data, among all of them. What a system test waits
for before it reads what the app did.
_Avoid_: idle (running with nothing needing it, which is about stopping).

**Test's browser**:
A headless Chromium the test session runs for one system test, which a tool
of the test's own drives: started when the test first asks for it, ended
with the test. The tool reaches it through the session, and it reaches the
app through the session, which is how its requests are the test's and what
it does is recorded. See ADR 0013.
_Avoid_: the tool's browser (one Playwright or Puppeteer launched itself,
which is outside the test session).

**Usual address**:
Where `encore run` has a gateway, the service proxy or a frontend: what a
frontend's code names its API by, and what a browser's origin is in
development. A test's browser is told these, and its requests to them go to
where the test session listens.

**Step**:
A statement of a test that has its browser do something, as the test wrote
it and where: reported by the tool's adapter, or by the test itself.
_Avoid_: action (what the browser was had to do, read off the protocol).

**Action**:
Something a test had its browser do, as the DevTools Protocol carries it: a
click, typing, a key, a navigation, named by the element it was done to.
Known for every tool, with no adapter. What a page requests is put down to
the last action.

**Recording**:
What a test's browser showed, kept when the test ends if it failed: one
HTML file that plays the pages back beside the timeline of steps, actions,
requests and what the app did for them. Under the app's
`.encore/test-artifacts`.
_Avoid_: video (it is the pages' DOM and its changes, not pictures), trace
(the spans, which the telemetry store keeps whether or not a recording is).

**Client**:
Whatever is attached to a session: an `encore run`, a dashboard tab, an
agent's MCP call, a system test's process. It says what it wants to keep up,
and brings an environment. A client that keeps nothing up is watching.
_Avoid_: owner (no client owns the session), session (what a client attaches
to).

**Attach**:
How a client becomes one: it opens a stream, is told how things stand, and is
then sent every event as it happens. Closing the stream releases the
client unless the daemon took it over as a background run.

**Foreground run**:
An interactive `encore run`. Ctrl+C asks the daemon to stop the session if
this terminal opened it and nobody else needs it. Joining a session gives
the terminal no right to stop it on exit.

**Background run**:
The client the daemon keeps for `encore run -d` or `q` on a new run. Keeps
the selected services up and follows source changes when watching is enabled.
Another `-d` replaces its selection. `encore run stop` ends it.

**Keeps up**:
What a client holds running for as long as it stays attached: the services its
service set selects, and the frontends if it asks for them (`encore run`
doesn't). Released when it detaches — what only it kept up is stopped at once.
_Avoid_: pin, lease (the code's words for the mechanism, not for what a client
is told).

**Idle**:
Running with nothing needing it: no request in flight, none for a while, and no
client keeping it up. An idle service is stopped and is **cold** again. So is an
idle frontend — no connection open to its **front**, none for a while. An idle
Postgres cluster — no connection open to it — is stopped too, keeping its data.

**App port**:
The one port a session serves the app on, chosen when it opens and its until
it closes — the workspace's last one, else 4000 unless told otherwise, else
the next free one: every Component at `<name>.localhost` on it, and Services
and Gateways at `/<name>/` on its bare host (ADRs 0008, 0009). What it takes
comes from outside the app; services call each other on the **calls
listener** instead.
_Avoid_: proxy port, gateway port (gateways have none of their own).

**Calls listener**:
Where a session's services call each other, and its gateways forward to them:
a loopback port of the run's own, which service discovery gives the services,
apart from the app port, so that the propagation check judges the calls
alone (ADR 0011).
_Avoid_: service proxy, internal proxy.

**Front**:
A frontend's own port — or that of a service hosting one — which the session
binds while it serves the app: its fallback to `<name>.localhost` on the app
port. It forwards each connection to the process serving the frontend, on a
port of its own, starting it on the first. See ADR 0008.
_Avoid_: proxy (the app port routes requests by name).

**Stale**:
A running service or frontend that is behind on something it reads as it
starts: a service on a build older than the source, or started with config or
a secret's value that has changed since; a frontend's dev server, which follows
its own source, launched otherwise than the source now declares — its `dev`
(command or hooks), root or `gateways` — or in another environment from
the app's `.env` files. The **stale reasons** say which, and name the secrets
(never their values) and what of a frontend changed. It keeps answering with
what it has; nothing restarts it until a client asks. One that starts is never
stale: it starts from the source, config and secrets as they are. A gateway
Encore serves is never stale: each change is applied to it as it is parsed;
one a service hosts is that service's (ADR 0001).
_Avoid_: outdated, dirty. Not the same as **previous build**, which is what a
service serves when the build of the current source *failed*.

**Rebuild**:
A client's request to replace stale services with a build of the source as it
is, and stale frontends with a dev server launched as they are declared. The
new build comes up beside the running one and takes over when ready.
The daemon never rebuilds unasked; `encore run` asks whenever a change leaves
something stale, unless told not to follow changes, and so does a session
that **live-reloads**.
_Avoid_: reload (that is the daemon re-parsing after a change, which marks
services stale and restarts nothing).

**Live reload**:
A session asking for a **rebuild** of its own when a change leaves something
stale, for an agent that has no client attached between its tool calls (ADR
0012): once the source has been left alone for 5 seconds, and never over a
rebuild of its own still under way. On for every session the MCP tools open
or use, unless the app's `run.watch` setting is off or `sessions_open` was
told not to.

**Restart**:
A client's request to bring one service or frontend up again. A running
service is replaced as in a **rebuild**, by a build of the source as it is,
coming up beside it; one that failed is retried, one that is cold is started.
A running frontend's new dev server comes up beside it the same way. Either
keeps its **front**'s port: the browser holds its origin.
_Avoid_: reload (the daemon re-parsing), retry (that starts only what failed).

**Stop**:
A client's request to bring one service or frontend down now. A stopped
service is **cold**, even one a client keeps up, and starts again when
something needs it. So does a stopped frontend: on the next connection to its
**front**.
_Avoid_: kill (the daemon asks it to end first, and only then makes it).

**Starts**:
How many times a service or frontend set out to come up in the session: its
first start, a retry, a restart and a rebuild coming up beside it each count
one.

**Last exit**:
How a service's or frontend's process last ended: on its own, with its exit
code; by a signal; failing to build or to spawn; not ready in time; or
**stopped** by the daemon — asked to, for being idle, or replaced by a new
build.

**Environment**:
The environment variables the workspace's services and frontends are started
in. One per workspace: taken from the client that attaches when none of them
is running, and kept — whoever attaches later — until none is running again.
**Reset** is how a client makes it its own: everything is restarted in it.

**Telemetry store**:
The SQLite database holding what a workspace's app has done, in the OTLP data
model: spans, log records — the lines services logged and the events the
daemon observed — and the last hour of metric points. The only place history
is kept, but for messages, which the **broker** keeps, and the last few minutes
of usage samples, which the session's state keeps in memory; the daemon holds
no other in memory.
_Avoid_: run log (there are no log files), trace store (it holds more than
traces).

**Event**:
A log record with an event name: something the daemon observed rather than
something a service logged. A unit changing state, a request passing the
proxy, a reload, a problem opening.

**Cursor**:
A sequence number in the telemetry store. Every record and span gets the next
one as it is committed, so a cursor means "everything up to here": a client
reads what came after its cursor and waits on the store when it has caught up.

**State**:
What the workspace is doing right now — which units exist and what each is
doing, what is stale, the open problems, the requests in flight, who is
attached — folded from the events as they pass, and valid at a cursor. What a
client that arrives late is told before it starts following.

**Hub**:
The one reader of a session's output. It writes each message to the telemetry
store and folds it into the state. Queues nothing for anyone.

**Job**:
Work the daemon runs for a client and keeps track of after the client stops
waiting: a test run. Its output goes to the telemetry store under the job's own
entry (`job/<job-id>`).

## Pub/Sub

**Broker**:
The local Pub/Sub server of an app's infra namespace: its topics, each
subscription's queue, and the message history, kept on disk. Like the
namespace's databases it outlasts sessions; a session's services reach it while
the session is open. A subscription with a **Subscription Filter** (App
Metadata) has a delivery only of the messages it matches: the others stay in
the history without one, as the cloud never delivers them.
_Avoid_: NSQ (the protocol it speaks), emulator, topic server.

**Message**:
What was published to a topic, once: an id, attributes and a body, at most
10 MiB in all. Each subscription of the topic has its own say on where the
message stands.
_Avoid_: event (that is something the daemon observed), payload (that is the
body alone).

**Queue**:
A subscription's messages it is not done with. Each is **waiting** (to be
delivered), **retrying** (waiting out a backoff after failing), **in flight**
(with a handler now), or **dead**.
_Avoid_: channel (NSQ's word for it), backlog.

**Delivery attempt**:
One handing of a message to a subscription's handler, ending in an ack, a
failure, a timeout, or interruption when the service went away. Shown in the
feed as a request.
_Avoid_: retry (only the attempts after the first are retries), redelivery.

**Dead letter**:
A message a subscription failed to process as many times as its retry policy
allows, kept apart from the queue until it is released or discarded.
_Avoid_: dropped (nothing is dropped; that was the old behaviour), DLQ topic
(there is no topic locally).

**Release**:
Putting a dead or retrying message back as waiting, with its attempts counted
from zero.
_Avoid_: redeliver, replay, retry.

**Discard**:
Deleting a message from a subscription's queue. One in flight is discarded when
its attempt ends, however it ends.
_Avoid_: purge (that is clearing message history), delete, ack.

**Paused**:
A subscription that is delivered nothing because it, or its topic, was paused.
Messages published meanwhile still queue on it.
_Avoid_: stopped, disabled (the subscriber's service may well be running).

**Message history**:
What the broker keeps of a message once its subscriptions are done with it: its
body and every delivery attempt, for at most 7 days, the oldest going sooner
when a namespace's history passes 1 GiB. Purging it is the broker's to do;
clearing telemetry leaves it alone.
_Avoid_: log, archive.
