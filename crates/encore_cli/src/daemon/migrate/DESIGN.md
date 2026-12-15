# `encore migrate` — moving an existing backend onto the Encore Cloud SDK

The daemon side is built (this module; *What is built* at the end says what
is not yet). How coding agents, run by the daemon over ACP, move an
existing backend's services onto Encore a phase at a time, the services of a
phase side by side in git worktrees of their own, with the developer
deciding what moves and when, in the dev dashboard (`encore migrate` opens it),
and how the work is kept so it can stop and pick up again. The screens are in
the Paper file "Dev Dashboard IA wireframe", page "Migration assistant" (the
"v2" row; the terminal screens there are no longer the plan).

## Goals

- The developer decides: which services move, in what order, and every swap
  whose Encore version would change what the code does.
- A phase at a time: the services in it move side by side, each in its own
  git worktree, one resource at a time, each step checked before the next
  starts; then they are merged into the checkout and checked together, and
  the migration stops until the developer starts the next phase.
- Start, watch, answer and pause from the dashboard (and answer, pause and
  check from the terminal, for scripts); close it and the work goes on to the
  next question.
- Stop anywhere (paused, daemon restarted, next week) and continue where it
  was, with the same answers and notes.
- Any ACP agent the developer already uses, found without configuration.

Not goals: Encore writing the code itself (the agents do); moving production
data; deploying; agents the runner did not start (an editor's own agent can use
the daemon's MCP tools, but not the migration's).

## Who does what

| | What it is | Lives |
|---|---|---|
| **Runner** | The daemon's part: keeps the migration record, starts and drives the agents over ACP, serves them the migration's MCP server, runs the checks, tells clients what happens. One per workspace. | In the daemon |
| **Client** | `encore migrate`, the dashboard's Migration page, `encore migrate answer`. Attaches, shows, starts, answers, pauses. Owns nothing. | While open |
| **Agent** | A coding agent, a child process of the daemon, in one of the migration's **agent sessions**. Reads and changes the code, reports and asks through the migration's MCP server. | While a turn runs |

This is ADR 0001's model applied to a migration. The daemon owns the run so
that no client has to stay open; it owns the migration for the same reason.
Every client is a view of one thing: an answer, a pause or a "start with
payments" from the dashboard, the terminal's subcommands or an MCP client
reaches the same agent, and any can be closed while the agent works.

**Agents never write the record themselves.** They report through the
migration's MCP server, and the runner checks each report against the record's
rules (below) before keeping it.

## How a migration runs

```
discover ─► plan ─► for each phase, in order, when the developer starts it:
                       each service in it, side by side, in its own worktree:
                         run ─► swap (one resource at a time) ─► verify
                       ─► merge into the checkout ─► verify the phase ─► stop
```

A migration starts only in an Encore app, a checkout with `encore.app.json`
at its root (`encore app init` writes one): the daemon keeps the record under
that app and the dashboard shows it there. The file changes nothing until a
service declares itself.

1. **Discover.** The **lead** session (below) reads the repository and reports
   each service it finds: root, language, framework, how it starts and on what
   port, and each piece of infrastructure it uses, with the code that uses it,
   its Encore counterpart and its **fit** (below). Nothing in the code changes.
2. **Plan.** The lead proposes **phases** — each one or more services that
   can move side by side, those the others depend on in earlier phases — and,
   per service, the **smoke requests** its checks will send; the runner turns
   it into the first question: which services move, in which phase, which wait
   (`later`). Services that can't move (no Encore Cloud SDK for the language, a
   frontend) are listed with the reason and are not asked about. Approving the
   plan starts its first phase (see *Phases*).
3. **Run.** The service's own session adds what `encore run` needs to start it
   as it is, and asks for a **baseline check** — the service starts, its smoke
   requests answer, its own tests pass. A service whose baseline fails stays
   here: the agent says why and asks. What "as it is" takes today (parser ADR
   0003):
   - `encore.service.json` in the service's directory: `name`, `lang`, and a
     `run` of type `custom` with the command it is started with today (Go and
     Python have defaults; TypeScript has none, and without one gets the stub
     that answers 200 to everything); `test` with its test command; and an
     `http` `api` entry with the prefix its routes live under, so the gateway
     reaches them.
   - The service listening on `$PORT` (`ENCORE_LISTEN_ADDR`), which for most
     frameworks is a one-line change, and the only change to its code.

   The service's infrastructure is untouched: it still talks to the Kafka, S3
   and Redis it did before, configured as before.
4. **Swap.** One resource at a time: the agent asks if the swap needs the
   developer (see *Questions*), changes the code, records the change, and asks
   for a check. A resource is **swapped** once a check after its change matches
   the baseline.
5. **Verify.** When every resource in scope is swapped or kept, a last check
   runs; the service is **done** in its worktree.

Steps 3 to 5 happen in the service's own worktree, side by side with the
other services of its phase; the phase then ends as *Phases* says.

### Phases

A phase is one or more services that move at the same time. The lead proposes
them; the developer can add phases, delete them (their services go to
*later*), reorder them and move services between them, until a phase starts.
A started phase is not changed.

A phase goes:

- **planned** — not started.
- **running** — started by the developer (approving the plan starts the
  first; `StartPhase` the rest, each only once the one before it is done).
  The runner snapshots the checkout as it is — uncommitted and untracked files
  included, ignored ones not — and gives each service of the phase a **git
  worktree** of that snapshot (`git worktree add --detach`), in
  `~/.encore/worktrees/<app>/<checkout>/migrate-<service>`: outside the
  repository, so the developer's editor, file watchers and `encore run` don't
  see it, and a jj repository's workspace isn't taken for it. Each worktree
  is a workspace of the app of its own (`migrate-<service>`), with its own
  infra namespace, so its checks run its own build against its own databases.
  Each service's session works in its worktree (its agent's `cwd`, the `app`
  it names to the `encore` tools), and the sessions have turns at the same
  time. The checkout itself is not touched.
- **merging** — every service of the phase is done in its worktree. The
  runner merges each worktree's changes into the checkout: a three-way merge
  (`git merge-tree`) of the phase's snapshot, the checkout as it is now (the
  developer may have edited it meanwhile) and the worktree, written over the
  files it changes. The merge is a change of the lead's, with its files.
- **integrating** — a merge left conflicts (both sides changed the root
  `package.json`, say: the files are written with conflict markers), or the
  phase's checks failed. The lead fixes it in the checkout and records the
  change; the runner refuses to go on while a conflicted file still has
  markers.
- **verifying** — the runner checks, in the checkout, every service moved so
  far: this phase's and the earlier phases'. Each must do as well as its
  baseline did. A failure goes back to the lead (*integrating*).
- **done** — verified. The runner tears down each worktree's workspace and
  its namespace, removes the worktrees, and stops: the developer reviews what
  changed (and commits it, if they like) and starts the next phase.

The migration is done when every phase is, or when the developer marks it
complete (`Complete`, with no phase under way): nobody has to move every
service. What has not moved stays as it is, and the record says who marked it
and when; a pause ends with it; starting another phase opens it again. A migration needs a git
repository (a jj one with git colocated will do): worktrees are git's.

### Fit

Whether the Encore version does what the code relies on. The agent judges it
with the **playbook** (below), not from memory.

- **Compatible** — nothing the code relies on is lost: a `pg.Pool` → a
  Postgres database; S3 get/put/list/signed URLs → a bucket. Swapped without
  asking.
- **Not compatible** — something the code relies on behaves differently or is
  missing, and the agent says what: Kafka log compaction; an S3 lifecycle
  rule; Redis streams. Swapped only if the developer says how.
- **None** — no Encore version (Elasticsearch). The resource is **kept**: the
  service still moves, and keeps talking to it as before.

### Questions

A question is a decision an agent may not take on its own. It has a title, an
explanation, two to four options (one may be marked suggested), and always
takes free text instead. The record asks one itself (the plan), and the
runner its own (a stall, a session at its limit of failed checks, and in a
v1 upgrade a v1 app that doesn't start and secrets with no value, asked as
the lead's); agents ask the rest.

The developer is asked:

- the plan, and any change to its order or scope;
- a swap that is not semantically compatible;
- anything that copies or deletes data (copying the local Postgres data into
  the new database);
- a baseline that does not pass (in a v1 upgrade: a v1 app that doesn't
  start);
- in a v1 upgrade, declared secrets with no value for v2.

Nothing else: a compatible swap goes ahead, and shows up as a change and a
check, which the developer can undo.

**Asking ends the agent's turn.** The tool records the question and returns at
once, telling the agent to stop. The runner waits for an answer from any
client and sends it to the session as its next prompt ("q-12 answered: 1, Swap
it, rebuild the cache from the orders table"). Nothing waits inside a tool
call — an agent's tool call times out in minutes, and an answer may take a
day.

An answer is kept with who gave it and where (`terminal`, `dashboard`) and is
never changed: deciding differently later is a new question that **replaces**
the old one, which keeps both. The developer does that from either client
(`ChangeAnswer`): the question is asked again and answered at once, and the
session that asked is given the new answer — with the old one, and told to
redo what depended on it — as news in its next turn, even after its service
is done. Not every question can be: the plan is changed by setting it again,
a stall is over once answered, and an agent marks a question `irreversible`
when what it does with the answer can't be taken back (copying or deleting
data).

## Agent sessions

One ACP session per service, plus one for the migration as a whole:

- **lead** — discovers, proposes the plan, and answers what is about the
  whole app (which services publish to a topic, what a shared library is
  for). It runs first, and again whenever another session asks it something.
- **`<service>`** — one per candidate service, started when its phase
  starts, in the service's worktree. It does that service's run, swaps and
  verify, and nothing outside its directory but what the service shares.

The lead works in the checkout itself: it reads, and changes code only to
integrate a phase (above).

A fresh context per service keeps each one small and about one thing. What
carries across is in the record: the journal, each session's notes, and the
messages between sessions.

The sessions of a running phase have turns at the same time, each in its
worktree, and the lead has one whenever something arrives for it. A session
has one turn at a time; the others are resumed when something arrives for them
(`session/resume` where the agent has it, else a new session given the
service's notes and the record's summary).

### Messages between sessions

A session that needs another one asks it, as it would ask the developer:

- The `orders` session finds `email` consumes `order-events`, and asks the
  lead whether `email` relies on Kafka's replay too before it answers its own
  question about compaction.
- The `orders` session changes a payload that `email` reads, and leaves
  `email` a message, which `email`'s session gets in its first prompt.
- The `email` session asks the `payments` session, finished last week, why
  it renamed a column.

An **ask** to a session ends the asker's turn, like a question to the
developer. The runner gives the asked session a turn with the question; its
**reply** is sent to the asker as its next prompt. A **tell** expects no
reply and is given to its session in its next turn, or its first. A session
that does not exist yet gets its messages when it starts.

Messages are kept in the record and shown in both clients beside the
questions, so the developer sees what one agent told another and can step in.
A chain of asks is limited (three deep): beyond that, the question goes to the
developer instead.

## The runner

### States

```
            start                 question or ask
 stopped ─────────► working ─────────────────────► waiting
    ▲                │  ▲                              │
    │       pause    │  └──────── answer / reply ──────┘
    │                ▼
    └─────────── paused ◄── (from working or waiting)
```

- **working** — turns are running (one or more sessions: each an agent
  process with a prompt in flight), or the runner is merging or verifying a
  phase.
- **waiting** — on the developer. Agent processes are kept for 10 minutes
  with no client attached (the idle rule ADR 0001 gives services), then ended,
  and started again when the answer comes.
- **paused** — by a client. Running turns are cancelled (`session/cancel`),
  and nothing is sent until a client resumes.
- **stopped** — no agent process: not started yet, the daemon restarted, or
  done.

The runner keeps going when every client has gone: from **working** it runs on
until the developer is needed, which the rules make come soon enough — no swap
that changes behaviour, and nothing that copies or deletes data, happens
without an answer. A daemon restart is **stopped**, not resumed on its own: an
agent that changes code starts again only when a client says so.

### What clients see

A client **attaches** to the migration as `encore run` attaches to a session:
it is told how things stand — the record, the runner's state, the open
questions, messages and permission requests — and is then sent every event as
it happens. That includes the conversation: each session's ACP
`session/update` messages (its text, its tool calls, its plan), which the
runner writes to the telemetry store under the entry `migration`, each with
its session, as they arrive: an agent's message whole, once it has finished
writing it, though attached clients see it come in chunks. A client that attaches late, or a terminal opened again tomorrow,
scrolls back through it.

The conversation is kept on this machine only, not in the record: it is long,
and it holds whatever the agent read.

Anything a developer types that is not an answer — "do users before email",
"what else reads order-events?" — goes as a prompt to the session that last
had a turn, from either client, when the runner is waiting or paused.

### Permissions

What an agent may do without asking is the agent's own business: its
permission mode and settings, as the developer has them for their own work
(Claude Code's `defaultMode`, allow and deny rules, its "always allow"). The
mode is one of the agent's options (see below), so the developer can change it
for the migration. The daemon adds no rules of its own, but allows Encore's own
tools when the agent asks: the migration's MCP tools, and the daemon's that
only read or only reach the local app (`status`, `logs`, `call`,
`postgres_query`, …).

Anything else the agent asks about (`session/request_permission`) is a
**permission request**: shown to every attached client with the options the
agent offers, answered by the first, and holding the turn until then. With no
client attached it waits, like a question. Permission requests are not kept in
the record; the decision is in the conversation.

A service's session works in its worktree, made from a snapshot, which has
none of the files git ignores, the agent's local settings among them. So
before each of its turns, and before its worktree goes, the runner makes the
agents' settings files (`[migrate] agent_files`; by default
`.claude/settings.local.json` and `.gemini/settings.json`) the same in the
checkout and the worktree, whichever is newer, and only those git ignores.
The session then works as it would in the checkout, and what the developer
allows in one session (an agent's "always allow") reaches the others at their
next turn. The runner copies the files and never reads them, so it works for
any agent whose settings are a file in the project.

### The agent's options

An agent may offer options for its sessions (ACP's `configOptions`): its
model, its reasoning effort, a fast mode, its permission mode. The runner
keeps what the latest session reported, and clients are shown it
(`agent_options_json`, updated as the agent says). An option the developer
sets (`SetAgentOption`) is kept in the record and given to every session: the
running ones at once, the rest when they start. Choosing another agent clears
them, since its options are its own.

### Environment

The agent and what runs it (`node`, `uvx`) need the
developer's `PATH`, and some agents read keys from the environment. The
daemon's own environment is whatever it started with. So the migration keeps
an environment as the workspace does (CONTEXT.md, *Environment*): the one
the client brings. `encore migrate` hands the daemon its shell's (`Open`)
before it opens the dashboard; the dashboard brings none, and starts the
agent in the one `encore migrate` last gave this workspace, else the
daemon's. Agent detection (below) looks in the same one.

### Who may start an agent

Anyone on this machine: a local process can already run the developer's code
and change their files, and starting an agent gives it nothing more. What
must not start one is a web page, and the HTTP guard (`api/web.rs`, ADR 0003)
already keeps pages out of the whole API: a request has to come from
loopback, name this machine in `Host` (so a rebound DNS name is refused), and,
when it has an `Origin`, come from the dashboard's own origin or one in
`ENCORE_DEVDASH_ALLOWED_ORIGINS`. `Migrations` has to be added to the guard's
list of v3 services, as each one is; one left out is not routed over HTTP at
all.

Beyond that, a request names an agent by registry id only, and the command
comes from the registry and Encore's list of signs, never from the request;
binaries are checked against the registry's `sha256`; the agent's cwd is the
checkout.

## The record

### Where it is kept

```
<app root>/.encore/migration/          committed (see below)
  journal.jsonl                        every event, appended; the source of truth
  notes/lead.md                        each session's working notes
  notes/<service>.md
  README.md                            what this folder is, written once
```

and in the daemon's management database (`encore.db`), keyed by storage key
and workspace like the app registry, in a new store migration:

| Table | Holds |
|---|---|
| `migration_agent_session` | Per session (`lead`, a service): the agent, its ACP session id, and the token its MCP server is reached with. |
| `migration_tree` | Snapshots as git trees: before and after each change (`change:<id>:before`, `:after`), the tree each session's checkout was last seen as (`seen:<session>`), which drift and unrecorded edits are found against, and the snapshot each phase started from (`phase:<id>:base`). |
| `migration_environment` | The environment agents are started in. |

The conversation is in the telemetry store (above), and check output too
(below).

The repository holds what a teammate or a reviewer would want to read: what
was found, decided, asked and changed, and why. It holds no secrets (questions
about secrets name them, never their values). The database holds what only
makes sense on this machine.

`.encore/` is otherwise this machine's: the `.gitignore` Encore writes there
ignores everything in it but `migration/` (`app_registry.rs`), and one Encore
wrote before the record existed, which ignored everything, is brought up to
date. One the developer wrote is left as it is.

The record belongs to a checkout: it is in the checkout's files, so two
worktrees of an app migrate apart and meet again at a merge, like the code.

The journal is the source of truth and the current state is folded from it, as
the session's state is folded from the telemetry store: the runner reads it
when the workspace opens and keeps the fold in memory. A migration is hundreds
of events, not millions. Appending keeps a merge between two branches to the
line level, and a conflict is resolved by keeping both sides' lines; the fold
orders them by time.

Only the runner writes the journal, and it leaves the file read-only, so an
edit by hand or by an agent fails instead of slipping in, whatever the agent.
Git still changes it (a branch switched, a merge, a stash): before each write
the runner checks that the file is what it last read or wrote. If it isn't,
the runner reads it again, pauses the migration and refuses the write, which
was decided on a record that is no longer the journal's. The developer looks
it over and resumes.

### What is in it

**Migration** — started, target (`infra-sdk@<version>`), playbook version,
agent (registry id and version), paused or not.

**Candidate service** — name, root, language, framework, how it starts
(command, port), smoke requests (method, path, body, status expected), scope
(`migrate` | `later` | `cannot`, with a reason), its phase, depends on, its
**domain** (the part of the product it belongs to, as the lead groups
services; the developer picks what moves by it), its
**stage**: `found` → `running` → `swapping` → `verifying` → `done`, or
`blocked` on a question; and whether it is merged into the checkout.

**Phase** — id, its services, why the lead grouped them, and whether it has
started (by whom) and is done. The plan also lists what waits (`later`) and
the resources the developer keeps as they are (`keep`): each is kept, with
the developer's reason, as its service's phase starts, and can't be kept
once its service is moving, nor be changed by its session. Once kept it stays
kept: a later plan keeps it whether it lists it or not.

**Resource** — `<service>/<kind>/<name>`: what it is today (kind, client
library), where it is used (file:line list), its Encore counterpart (kind,
name), fit and why, and its status: `found` → `approved` → `swapped`, or
`kept` / `skipped`.

**Question** — id, the session that asked, service and resource it is about,
title, body (markdown), options (`id`, `label`, `detail`, `suggested`), asked
when, what it blocks (the service, or the whole migration), and its answer
(option or text, by whom, from where, when) or what replaced it.

**Message** — id, from and to (sessions), `ask` or `tell`, text, sent when,
delivered when, and for an ask its reply.

**Change** — service, resource, the agent's summary, and what the daemon saw:
files with lines added and removed, and the snapshot before and after.

**Check** — service, why it ran (`baseline`, or after which change), and per
part: starts (ok, time), smoke requests (passed of total), tests (command,
passed of total), compared with the baseline; the job holding the full output.

**Note** — a session's notes, in markdown, replaced whole.

**Stint** — a stretch of the runner working: when it started and ended, the
agent, and why it ended (question, paused, daemon stopped, done). What the
screens call a session; *stint* because the daemon's sessions, and now the
agent sessions, are already something else.

The events are: `migration.started`, `service.found`, `resource.found`,
`resource.assessed`, `plan.set`, `phase.started`, `service.merged`,
`phase.done`, `migration.completed`, `question.asked`, `question.answered`,
`question.replaced`, `message.sent`, `message.delivered`, `message.replied`,
`change.recorded`, `check.recorded`, `stage.changed`, `note.written`,
`drift.found`, `paused`, `resumed`, `stint.started`, `stint.ended`.

### Rules the runner keeps

The agents propose; these hold whatever they say.

- A service leaves `found` only once its phase has started.
- A session records changes, checks and stages for its own service only; the
  lead records changes only while it integrates a phase.
- A resource is `swapped` only after a change for it **and** a later check
  that matches the baseline. The runner runs the checks; an agent cannot
  report one.
- A swap that is not compatible needs an answered question approving it before
  its change is recorded.
- A service is `done` only when every resource in scope is swapped, kept or
  skipped, and a verify check has passed.
- An answer is never changed.
- A tool that changes the record answers only to a session that has a turn,
  checked again when what it reports is written: once the turn is cancelled
  or the migration paused, nothing it still reports is kept.
- Every service that can move has a place in the plan, in a phase or in
  `later`; one found after the plan was set leaves the migration unfinished
  until the plan places it.
- Names from the journal and the app (service, app key, checkout) become
  paths only as plain names, and a worktree's path stays under the
  worktrees' directory.
- A phase starts only when the one before it is done, and is not changed once
  it has.

### Checks

A service is **still on v1** in a tree when the record has it not done, or
the tree's v2 metadata doesn't have it (one ported in another worktree, say).
An unknown dependency (`ENC0016`) on one is no error of the caller's, nor an
unknown topic (`ENC0032`, `ENC0036`) its files declare.

A check is run by the daemon, as a **job** whose output goes to the telemetry
store (`job/migrate-check-7`); the journal keeps the summary and the job's
name. It has three parts, each compared with the baseline:

- **Starts.** The service answers its first request within a limit (120 s,
  its build included): started if it is cold, rebuilt if it is stale. The session itself waits for a
  service forever and never restarts one that exits, so the check keeps its
  own clock; a failure brings the session's `STARTUP` or `CRASH` problem, with
  its exit code and output tail, into the check.
- **Smoke requests.** The service's list from the plan, sent to the service
  through the service proxy (so an endpoint need not be exposed), rebuilding
  it first if it is stale. The first one is what says the service started; a
  service with none is asked for `/`, any answer will do. The lead proposes it from the service's routes and its tests; the
  developer sees it in the plan question, and the service's session may add
  to it as it learns more (an addition is a change like any other).
- **Tests.** The service's `test` command, as `encore test` runs it, as a
  test job. A check that is not a baseline needs them to pass if the
  baseline's passed; if the baseline's failed (no test runner installed, a
  suite already red), they say nothing. A baseline with no smoke requests
  has only its tests to go on: it fails when they failed, unless their
  output says none ran (no test files, or no `test` command); a failure
  with a count it can't read fails it. Telling test from test is left for
  later.

### Changes and undo

The daemon, not the agent, says what changed. Before and after each change it
records the working tree as a git tree object (`git write-tree` on a temporary
index; nothing is committed and no branch moves) and keeps the ids in
`migration_tree`. Each tree is also wrapped in a commit on
`refs/encore/migration/snapshots`, a chain no branch points at, only so that
`git gc` keeps it. That gives the files and line counts the record shows,
and an **undo** for the last change of a resource: the tree before it is
checked out over the files that change touched. The developer commits when
they want to.

A service's changes are snapshotted in its worktree, the lead's in the
checkout. A service's change can be undone until its service is merged; the
lead's until its phase is done. After that the change is in the developer's
checkout like any other, and changed there.

### Drift

A change no session recorded — the developer's own edits in a worktree while
the runner waits — is **drift**. Before each turn and each check, the runner
compares the service's worktree with the snapshot after its last recorded
change. Edits to the checkout during a phase are not drift: the merge takes
them in. Drift in a service that is past `found` is recorded (`drift.found`)
and its next step starts with a new baseline check, as in the third terminal
screen. Since agents may now work with no one watching, this is also what
keeps them from building on edits the developer is in the middle of.

## Agents

### Finding them

The [ACP registry](https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json)
lists the agents that speak ACP and how to start each one: an npm or PyPI
package or a per-platform binary, with arguments and environment. It does not
say which ones the developer has set up. So:

1. The daemon reads the registry, cached for a day in the cache dir, with a
   copy bundled in the CLI for when there is no network.
2. Encore keeps a short list of **signs** that a registry agent is already set
   up here — its own CLI on `PATH` or its config directory (`claude-acp`:
   `claude`, `~/.claude`; `codex-acp`: `codex`, `~/.codex`; `gemini`: `gemini`,
   `~/.gemini`; `github-copilot-cli`: `copilot`; `opencode`, `cursor`, `goose`:
   their commands), looked for in the migration's environment. Those agents
   are **found**. They are shown first, the one last used before them.
3. How an agent is started follows Zed's lead:
   - **npm packages** (most of them, Claude's and Codex's adapters among
     them) are installed once per agent into the cache dir with `npm
     install`, then run with `node`. Not `npx`: nothing is resolved again at
     each start. The version is a ceiling, not a pin (`pkg@0.0.0 - 0.94.0`):
     the registry can name a version npm does not hand out yet — it named
     `claude-agent-acp@0.94.0` while npm's newest was 0.93.0, and a
     developer's `min-release-age` holds new versions back too — so npm
     installs the newest it has at or below it. What is installed is kept
     until the registry names another version.
   - **Node.js** is the environment's `node` if it is 22 or newer and has
     `npm` beside it, else Encore's own: Node.js v24.21.0 (Zed's), downloaded
     once into the cache dir and checked against the sha256 Node.js published
     for it, built into the binary.
   - **PyPI packages** run with `uvx`, which has to be on `PATH`.
   - **Binaries** are downloaded once per version into the cache dir and
     checked against the registry's sha256, or, when it gives none, the digest
     GitHub publishes for the release asset. One that can be checked against
     neither (its maker's own download site publishes no checksum, or
     GitHub's digest can't be looked up) is not downloaded: when its command
     (the archive's, `cursor-agent` for Cursor) is on `PATH`, the
     developer's own install runs, with the registry's arguments, and the
     agent is **found**; otherwise the picker says to install it, or set it
     up as the developer's own (2026-10-23: Cursor, Devin, Antigravity and
     Cortex Code). A binary that can be checked always runs as downloaded,
     the version the registry pins. Only `PATH`'s absolute entries are
     searched.
   - **The developer's own**: `[migrate.agents.<id>]` in their settings
     (`command`, `args`, `env`, `name`), user-wide or the checkout's. One with
     a registry agent's id takes its place.
4. The client that starts the migration names the agent (`--agent <registry
   id>`, or the dashboard's picker); the choice is kept in the record and used
   for every session unless a client changes it.

When the agent needs signing in, the runner stops and says how, in every
attached client: whether the agent says so when a session is opened or, as
Claude Code does, only at the first prompt. A turn that fails that way is not
counted as one that got nowhere.

### Driving them

- **The protocol** is spoken through the official Rust SDK,
  `agent-client-protocol`, pinned exactly (`=3.4.0`, as Zed pins it). The
  daemon starts the agent's process itself — in the migration's environment,
  in a process group of its own — and gives the SDK its pipes.
- **Two MCP servers.** `session/new` gets the app root as `cwd` and two
  servers in `mcpServers`: the daemon's own (`/mcp`), for looking at and
  working with the running app, and the **migration's** (below), for
  reporting and asking. Both over `http` when the agent says
  `mcpCapabilities.http`, otherwise over stdio through a new `encore mcp
  stdio <url>`, a forwarder (every ACP agent supports stdio; ADR 0004 removed
  the old stdio server, and this brings back only a forwarder).
- **One step per prompt.** The runner sends a session a prompt for its next
  step only: the playbook's part for it, the record's summary, the session's
  notes, and whatever arrived for it — an answer, a reply, messages. The agent
  ends its turn after the step; the runner decides what comes next from the
  record, not from the conversation.

### The migration's MCP server

Served by the daemon at `/mcp/migration/<token>`, behind the same guard as
`/mcp`. The token is made for one agent session when it starts and kept in
`migration_agent_session`: it says which migration and which session is
calling, so no tool takes `app` or `service`, every report is attributed, and
a tool can refuse a session acting outside its own service. It is not a
secret against local processes — nothing on this machine is — only a name
that can't be mistaken.

Only agents the runner starts are given it. An editor's own agent, on the
daemon's `/mcp`, sees the migration only as a read-only resource
(`encore://apps/<id>/workspaces/<name>/migration`).

| Tool | Does |
|---|---|
| `status` | The record as this session needs it: the plan, its service's stage and resources, open questions, its messages. |
| `service_found` | Report a service (lead): root, language, framework, start command, port. |
| `resource_found` | Report a resource: kind, client library, locations, Encore counterpart, fit and why. |
| `propose_plan` | Propose an order, scope and smoke requests (lead); becomes the plan question. |
| `ask_developer` | Ask the developer a question; ends the turn. |
| `ask_agent` | Ask another session (`lead` or a service); ends the turn. |
| `reply` | Answer an ask from another session. |
| `tell` | Leave another session a message that needs no reply. |
| `record_change` | Record a change to a resource, with a summary. The daemon works out the files. |
| `check` | Run a check of this session's service: baseline, after a change, or verify. Returns the result when done. |
| `write_notes` | Replace this session's notes. |
| `advance` | Move this session's service to its next stage; refused when a rule says no. |
| `playbook` | The playbook's part for a step, a language, or a kind of resource. |

The server is the migration's own, so its tools are not named area first as
the daemon's are (ADR 0004): a host shows them under the server's name,
`encore-migration`.

The daemon's own tools (`services_*`, `logs`, `trace`, `postgres_*`, …) are
how an agent looks at the running service.

### The playbook

Versioned instructions shipped with the CLI and given to the agent step by
step, also through the `playbook` tool: what each step must do and report, and
per language the recipes for each swap and the **fit table** — which features
of each kind of infrastructure the Encore version has, and which it has not.
The table is what makes "compaction is not compatible" a fact the agent looks
up, not a guess, and it is where a new SDK feature turns an incompatible swap
into a compatible one. Kafka, for example, against today's SDK:

| Kafka feature | Encore | Fit |
|---|---|---|
| Topic, publish, consumer group | Topic, subscription | compatible |
| Ordering within a key | `OrderedTopic`, ordering key | compatible |
| Exactly-once | `deliveryGuarantee: exactly-once` | compatible |
| Retention | per subscription, 7 days by default | not compatible when longer |
| Replay from an offset, log compaction | none | not compatible |

The docs' AI migration skill (https://encore.dev/docs/v1/ai-migration) targets
the API framework that parser ADR 0003 removed; the playbook replaces it, and
the skill can become a thin pointer to `encore migrate`.

## Surfaces

### v3 API

A `Migrations` service, in the shape of ADR 0003:

| Call | Does |
|---|---|
| `Agents` | The registry's agents, which are found here and what any is missing. |
| `Attach` | Stream: how things stand (record, runner state, open questions, messages and permission requests, conversation from a cursor), then every event. |
| `Start` | Start or continue: agent, environment. |
| `Answer` | Answer a question. |
| `Allow` | Answer a permission request. |
| `Say` | Send a session free text. |
| `SetPlan` | The phases, what waits, and the resources the developer keeps as they are: the whole plan before it is approved (which approves it and starts the first phase), the phases not yet started after. A kept resource is kept when its service's phase starts, and its session leaves it as it is. |
| `StartPhase` | Start the next phase, once the one before it is done (and open a migration marked complete). |
| `Complete` | Mark the migration complete as it stands, between phases. |
| `Pause`, `Resume` | As above. |
| `Undo` | Undo a resource's last change. |
| `ChangeAnswer` | Give an answered question a new answer (see *Questions*). |
| `SetAgentOption` | One of the agent's own options, for every session. |

### CLI

- `encore mcp stdio <url>` (hidden) — the forwarder above. Built.
- `encore migrate` — in an Encore app (else it says to run `encore app
  init`): hands the daemon the shell's environment and notes the checkout as
  in use (`Open`), then opens the dev dashboard on the migration, where it is
  started, followed and answered. Built.
- `encore migrate status [--json]` — how it stands in plain text (services,
  open questions with their ids), for scripts and CI.
- `encore migrate answer <question> <option | text>` — answer without the
  dashboard: an option by its id, number or label, else the words.
- `encore migrate pause`, `encore migrate resume`, `encore migrate complete`.

### Dashboard

The Migration page attaches to the migration and drives it: start (the agent
picker), answer, allow, pause, resume, say, start a phase, complete, set the
agent's options. It is built in the webapp repo (`apps/devdash`,
`mod/migrate/`) as one page, the conversation first: the agents' messages,
their tool calls folded a run to a line, and what waits on the developer at
its end — the plan to approve (with the agent's permission modes), a question
(the composer answers it), a permission request, a finished phase with its
commit message. Beside it, the steps: the plan, each phase with its services
and their resources, the finish. Picking a step or a service shows its part of
the conversation; `/migration/:service` goes there. The composer says
something to a session and sets the agent's model, reasoning and permission
mode (its options). Undoing a change and changing an answer are not offered on
the page; the API has them. The nav shows *Migration* once one has started,
and whether something waits on the developer. Questions and the agent's
messages are markdown, rendered without raw HTML.

The page re-reads the record (`Get`) when a journal line arrives rather than
folding the line itself: the daemon's fold stays the one that says what the
journal means. The messages between sessions show in the conversation of the
sessions that send them.

## Decided (2026-10-20)

- The agents run in the daemon, so the dashboard can start and drive a
  migration.
- Any local process may start an agent; the HTTP guard's `Origin` check keeps
  web pages from doing it.
- The runner keeps working with no client attached.
- `.encore/migration/` is committed.
- Snapshots are git tree objects.
- The developer is asked about a swap only when it is not semantically
  compatible.
- The agent proposes the smoke requests.
- The checkout must be an Encore app (`encore.app.json`, from `encore app init`)
  before a migration starts: the dashboard shows it under that app
  (2026-10-20, replacing "written when the migration starts").
- `encore migrate` opens the dashboard on the migration rather than running
  it in the terminal (2026-10-20).
- One ACP session per service, with a migration MCP server beside the
  daemon's, for messages between sessions, questions and progress.
- The services of a phase move side by side, each in a git worktree of its
  own; the lead proposes the phases, the developer edits them, and the
  migration stops after each phase's verification (2026-10-23, replacing one
  service at a time).

The lead session, the ask/tell/reply shape of messages, the three-deep limit
on chains of asks, and the token in the migration server's URL are this
proposal's reading of the last point but one, not decided. So are, of the
last: where the worktrees are, merging at the end of a phase rather than as
each service is done, the lead resolving conflicts, a phase's checks covering
every service moved so far, and at most `migrate.max_sessions` service
sessions (8 by default) having a turn at once, a free slot going to the one
whose latest turn started longest ago (one never given a turn first).

## When a session gets nowhere

A turn that ends with nothing kept — no report, no question, no change —
got nowhere. Two in a row, and the runner asks the developer itself: what
the session last said, *Try again* (with what to do differently) or *Pause
the migration*. This is what keeps an agent that misunderstands its step from
looping with no one watching.

## Upgrading an Encore v1 app

`encore migrate` in an Encore v1 app upgrades it to v2 instead of moving
infrastructure onto the SDK. The runner, worktrees, questions and record are
the same; the target, the steps, the checks and the rules the sessions work
to are the upgrade's own. The finished app on v2 is checked against the same
app on v1. Not a goal: the app running while it is ported (no v1 unit behind
the v2 gateway), or moving data.

### Target

A new migration whose checkout requires `encore.dev` (in `package.json` or
`go.mod`) gets the target `v1-upgrade`, in its language (`MigrationStarted`'s
`target` and `lang`); any other is `infra-sdk`. A started migration keeps its
target, and the target picks the playbook. An app requiring it in both is
refused, as is one Encore v1 can't read. A TypeScript app needs Bun (its
ported services run on it) before anything is written. The app needs v1's
`encore.app`, which Encore v1 reads it by; one without it is told to put it
back.

### Steps

The daemon, not an agent, reads and runs the v1 app, through the Encore v1
the CLI bundles:

1. **Read.** `encore debug meta` gives every service, its endpoints (methods,
   path, access) and the services it calls (`v1.read`); each service is
   found from it, with its smoke requests: a GET for each exposed endpoint
   that takes only GET (and HEAD) and has no path parameters. An endpoint
   that takes another method too (a Go one with no `method=`, say) is left
   out: a GET to it may change data or call other systems with the app's
   secrets.
2. **Baseline.** `encore run` on a free port, each smoke request sent and its
   status recorded, then each service's tests (`encore test`), whether they
   passed and how many ran (`v1.baseline`). An app that doesn't start is the
   developer's question, asked before the lead discovers: what Encore v1
   said (its most useful line, then all of it). *Run on Encore v1 again*,
   once what stopped it is fixed, drops the baselines
   (`v1.baseline_cleared`) for the daemon to run the app again, and asks
   again if it still doesn't start. *Continue without smoke requests* goes
   on with the tests' baselines, which run either way: each service must
   start on v2, and its tests that passed on v1 must pass (the option says
   when none did). The plan question is then only about the plan.
3. **Discover** (lead). The services are found already (`service_found` is
   refused); the lead reports their infrastructure (`resource_found`, a fit
   of `none` for what v2 lacks) and writes notes on auth, middleware and
   shared code, changing nothing; once its notes are written, its next turn
   plans.
4. **Plan** (lead). One phase with every service that can move; `later` only
   for one that can't, and every service that calls one in `later` (v1's
   `calls`) is refused unless it is in `later` too: v2 can't build an app
   whose ported service calls one still on v1. Smoke requests are the baseline's, changed only to
   drop one whose answer depends on data: a plan's (the lead's or the
   developer's) may only leave some out, each kept as v1 answered it, and
   `set_smoke` is refused. Approved by the developer, as today.

   Before the setup, the daemon looks for values of the secrets v1's
   metadata declares, as a v2 run gets shared ones (`secrets.user.toml` over
   Encore Cloud's for the linked app, or its last fetch), and records the look
   (`secrets.checked`). Those with none are the developer's question: set
   them in `secrets.user.toml` or Encore Cloud (the daemon looks again, and
   asks again about those still without one), or continue without them.
   Values are never copied from v1.
5. **Setup** (lead, in the checkout, before any service session):
   `encore.app` → `encore.app.json`; the dependencies moved to v2's packages
   (TypeScript: `encore.dev` → `@encore.dev/framework` and `@encore.dev/sdk`,
   with Bun; Go: `go get sdk.encore.dev/v2@v2.0.3
   framework.encore.dev/v2@v2.0.3`, `encore.dev` dropped by `go mod tidy`
   once every service is ported); the gateway `api`; the auth handler; the
   identity field; the tag format; imports in shared code. Without an auth
   handler the gateway has no code: `gateway/encore.gateway.json`, with v1's
   `global_cors` as its `cors`. With one it is a **gateway service**: a
   service named `api` in `gateway/encore.service.json` (Go: `api/`) with a
   `gateway` section (the `cors` there) and `"clients": ["auth"]`, whose
   middleware calls a private `authenticate` endpoint of a separate `auth`
   service (the v1 service the handler was in), sets the identity field, and
   lets requests without credentials through to each service's gate. App-wide
   choices are asked here, once. It ends with a recorded change, a passing
   setup check after the latest, and `advance` (`setup.done`); after three
   failed setup checks the lead must ask the developer before checking
   again.
6. **Port** (one session per service, in worktrees branched from the checkout
   after setup). Done when its parses check passes, after a recorded change.
   After five failed parses checks its session must ask the developer before
   checking again: the check is refused.

   A session whose turn ends at either limit without a question of its own
   open is asked about by the runner, as for a stall (the same question kind,
   options and blocking), with the last check in the body. Recording changes
   doesn't put it off, and the answer starts the count over.
7. **Merge and integrate**, as today: the lead fixes conflicts and failed
   checks in the checkout, or asks the developer (a failure the environment
   causes, such as a secret with no value, is theirs). There is no limit on
   failed rounds; a lead that gets nowhere is asked about as a stall (*Try
   again* or *Pause the migration*).
8. **Final check** of every service in the checkout, again after each
   change of the lead's; the phase is done only when every service passes.
   Nothing marks a failing service as passed.

A service's stages are `found → running` (porting) `→ done` (parses); swap
and verify are not used. At most `migrate.max_sessions` service sessions (8
by default) have a turn at once; the rest wait, and a free slot goes to the
one that waited longest.

### Checks

A service is **still on v1** in a tree when the record has it not done, or
the tree's v2 metadata doesn't have it (one ported in another worktree, say).
An unknown dependency (`ENC0016`) on one is no error of the caller's, nor an
unknown topic (`ENC0032`, `ENC0036`) its files declare.

- **Setup** (lead): parse-only. No error in a file outside every v1
  service's directory, except an unknown dependency on a service still on
  v1, and `encore.app.json` keeps the id of v1's `encore.app`.
- **Parses** (a service): parse-only, in its worktree. The service is in the
  v2 metadata with every endpoint v1 read for it (same methods and paths),
  none v1 kept private is exposed on a gateway, and no error is in its own
  files except an unknown dependency on a service still on v1. Its files are
  those whose innermost service directory is its own.
- **Final** (each service, in the checkout): the whole app runs on v2. The
  smoke requests go through the gateway `api`, as the baseline's went
  through v1's public port (an app without it fails them), after a `GET /`
  to the service that starts it; the first through the gateway has as long
  as a start, since it may start the gateway and its auth handler. The
  service starts and answers itself (a status the service proxy or the
  gateway can answer too, 400, 404, 500, 502 or 503, counts only when the
  request's trace shows it reached the service: one the gateway answers
  itself is one it has no route for), every
  smoke request v1 answered (1–499) that the plan kept gets v1's status, and
  tests that passed on v1 pass, with some run if some ran on v1. A service
  with nothing to compare (nothing answered on v1 left, no tests that passed)
  passes once it starts, and
  is recorded as having no baseline, so it shows which services were
  compared with v1 and which weren't.

### Rules

The v1→v2 rules are text, in `v1rules/{go,typescript}.rs`, for TypeScript
and Go: change as little as possible (`minimal-change`, first), the manifest,
exposure, `auth: true` and tags, the auth gate, the gateway and CORS, the auth
handler, the identity field, service clients, raw endpoints, and each kind of
infrastructure (Go adds `//encore:service` structs). Each is a title and a
short instruction, with an inline snippet where the exact v2 syntax matters.
Secrets are ported shared, as v1's are. Go also keeps v1's behaviour where
v2's defaults differ: a raw endpoint's body limit, a subscription's retries
(at most 100, noted for the developer), and JSON field matching on public
endpoints (`json-wire`). The sessions read them through `playbook`: topic
`v1` gives every rule of the app's language whole, then where to read the
exact v2 API (the installed packages' types and README), as the infra-sdk
target's `sdk` topic does. A test keeps each language's topic under 15 KB.

## What is built

The daemon side, in this module, tested with a fake agent and once end to end
with Claude Code (`claude-acp`) on a one-service Python app: discovery, the
plan question, the run step's `encore.service.json`, a real baseline and
verify check, done.

The dashboard's Migration page (see *Dashboard*), checked end to end the same
way: started, a permission allowed and the plan approved from the page.
Changing an answer, the permissions and the agent's options, checked the same
way on 2026-10-20: Claude Code's model and effort set from the API and the
page, a harmless command asked about under *supervised*, and an answer
changed twice after its service was done — each time the session took a turn
and redid what depended on it.

Phases and worktrees (2026-10-23), tested with a fake agent (the scheduling,
a phase from running to done, a real three-way merge with a conflict, the
worktrees made and removed) and twice end to end with Claude Code on a
two-service Node app: once with both services in one phase, side by side in
their worktrees, merged and checked in the checkout; once split into two
phases from the dashboard's plan editor, the second started from the page and
its checks covering the first phase's service too. Each time the worktrees,
their workspaces and their telemetry were gone after the phase.

The v1 upgrade (2026-12-10), tested with a fake agent on a two-service
TypeScript v1 app (`a_v1_typescript_app_upgrades_end_to_end`, ignored: it
needs the network, Bun and the checkout's TypeScript runtimes): read and
baselined on the bundled Encore v1, the setup check, both services' parses
checks in their worktrees (one calling the other while it is still on v1),
a real merge and the final check on v2, only the agent faked. Once by hand
with Claude Code on a two-service Go v1 app up to the first service
sessions: read, baselined, discovered, planned, set up and checked, and both
worktrees started from the setup.

Not yet:
- A v1 upgrade's final check runs tests as a job of the daemon's own
  executable, which under `cargo test` is the test binary: the end-to-end
  test's app has no tests, and comparing them with v1's is unit-tested only.
- Outside a v1 upgrade's setup, the lead records changes only while it
  integrates a phase; anything else it would change outside every service
  waits for that.
- A worktree's path is not in the record or the view, so the dashboard can't
  open it in an editor.
- Between phases the runner's state is `waiting`, as it is for a question;
  clients tell the two apart from the record.
- An agent whose modes don't include one named `default`, `manual` or `ask`
  is left in its own mode, which may not ask.
- A dashboard picker for the developer's own agents beyond what `Agents`
  returns; they are added in settings only.
- Undo is called only from the dashboard.
- A running service is not restarted before a check unless it is stale; a
  change the parser does not see as one (a file outside the service) is
  checked against the build that is running.
- The record crosses v3 as JSON (`Migration.record_json`, events as journal
  lines): the journal's format is the record's one schema.

