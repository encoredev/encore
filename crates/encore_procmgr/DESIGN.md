# `encore_procmgr` — Design

A systemd-inspired, deliberately smaller process manager built on Tokio.

It runs and supervises a set of long-lived processes ("units"), ordering them
by their dependencies, applying restart policies, and reconciling live config
changes without tearing everything down. It is a **library** — there is no
daemon binary here; the manager is meant to be embedded (e.g. in the Encore
daemon's run orchestrator), driven through the [`Manager`](#the-manager-handle)
handle.

---

## 1. Goals & non-goals

### Goals

- Declarative **units** with a name, environment, working directory, commands,
  dependencies, and a restart policy.
- The systemd command lifecycle: `ExecStartPre`, `ExecStart`, `ExecStartPost`,
  `ExecStop`, `ExecReload`.
- `start`, `stop`, `restart`, `reload` (per unit) and `reload_config` (whole
  desired set).
- Dependency-ordered start/stop.
- Process supervision with automatic restart (`Never` / `OnFailure` / `Always`),
  exponential backoff, and a retry cap over an optional sliding window.
- TCP and HTTP readiness probes that gate `Active` (and so the `start` that is
  waiting, and the dependents behind it), reported as a `ready` flag and a
  `UnitReady` event.
- A dynamic, **declarative** config reload that adds/removes/updates units and
  only disturbs what actually needs disturbing.
- A simple, predictable state model with no shared mutable state.
- **Instances**: what runs is an instance of a unit — one start of it, with its
  own state, process and exit — and a unit that is not *exclusive* lets its
  instances overlap, so a new definition can come up beside a running one
  (§6a; [ADR 0001](docs/adr/0001-a-unit-runs-as-instances.md)).

### Non-goals (intentionally omitted for now)

Socket activation, timers, watchdogs, cgroups/resource limits, user/group
switching, template units, journald integration, transaction merging, and
parallel start of independent dependency branches. The model leaves room for
these but does not implement them.

The systemd `enabled` vs `available` split is also **not** modelled. Instead,
the manager treats a unit as "wanted" iff it is currently running; reload
reconciliation acts on running units, which gives the same practical outcome
without a separate enablement set.

---

## 2. Core idea: desired state vs actual state

The whole design rests on keeping two things apart:

| Desired state                          | Actual state                              |
| -------------------------------------- | ----------------------------------------- |
| A `BTreeMap<UnitName, Unit>` of config | A `BTreeMap<InstanceId, Instance>`, and what a unit's instances share |
| What *could* / *should* run            | What *is* running, and how                |
| Pure values, compared with `==`        | Holds process handles, exit info, counters|
| Replaced wholesale on reload           | Mutated incrementally by the actor         |

A config reload never mutates running tasks directly. It instead:

1. Validates and installs the new desired config.
2. Diffs old vs new to produce a **reconciliation plan**
   ([`ReloadPlan`](#9-config-reload-reconciliation)).
3. Executes the plan against the actual state.

Both maps live inside [`ManagerState`](src/state.rs), owned exclusively by the
actor task.

```rust
pub struct ManagerState {
    pub units: BTreeMap<UnitName, Unit>,             // desired
    pub runtime: BTreeMap<UnitName, UnitRuntime>,    // what a unit's instances share
    pub instances: BTreeMap<InstanceId, Instance>,   // actual
    pub generation: u64,                             // bumped per reload
}
```

---

## 3. Architecture

```text
                ┌──────────────┐
                │  Config file │  (optional, config.rs)
                └──────┬───────┘
                       │ load / parse / validate
                       ▼
              BTreeMap<UnitName, Unit>          ← desired state
                       │
   caller ── Manager::new(units, logs) ───────┐
                                              ▼
 ┌───────────┐   ManagerCommand (mpsc)  ┌─────────────────────┐
 │  Manager  │ ───────────────────────▶ │   Supervisor (actor)│
 │  (handle) │ ◀─────────────────────── │   sole owner of     │
 └───────────┘   oneshot reply          │   ManagerState      │
   clone, send,                         └─────────┬───────────┘
   await reply                                    │ spawn / signal
                                                  ▼
                                        ┌─────────────────────┐
                                        │  Process task        │  (one per
                                        │  - waits on Child    │   running
                                        │  - accepts term/kill │   process)
                                        │  - reports exit      │
                                        └─────────┬───────────┘
                                                  │ ProcessExited (mpsc)
                                                  ▼
                                        back to the Supervisor
```

There are exactly two kinds of long-lived tasks:

1. **One actor task** (the `Supervisor`) that owns *all* state and processes
   commands one at a time.
2. **One task per running process** that owns the `tokio::process::Child` and
   nothing else.

Everything else (`Manager`, restart timers) is short-lived plumbing.

### Why an actor?

Serializing every operation through a single task is the cheapest way to get
correctness: there is no shared mutable state, no locks, and no chance for
`start`, `reload`, and a process-exit notification to interleave and corrupt
each other. The manager is the **serialization boundary**. Parallelising
independent branches of the dependency graph is possible later, but starting
serial keeps the system understandable.

### Why a task per process?

Child-process ownership in Tokio is awkward to share. Giving each process its
own task means the actor never holds a raw `Child`; it holds a small
[`ProcessHandle`](#7-process-supervision) (a control channel + metadata)
instead. Crucially, **the process task owns no policy** — it does not decide
whether to restart, what order things stop in, or anything else. It only:

- waits for the child to exit,
- accepts terminate/kill requests,
- reports the exit.

All policy lives in the actor. This separation is the single most important
architectural rule in the crate.

---

## 4. Module layout

| Module          | Responsibility                                                        |
| --------------- | --------------------------------------------------------------------- |
| `unit.rs`       | Declarative `Unit` and its pieces (`UnitName`, `CommandSpec`, `Dependencies`, `RestartPolicy`). Pure values. |
| `state.rs`      | Runtime state: `UnitState`, `UnitRuntime`, `ExitInfo`/`ExitReason`, `ManagerState`, status snapshots. |
| `graph.rs`      | Dependency ordering (`resolve_start_order`, `resolve_stop_order`, `shutdown_order`) and validation (`validate_units`, `validate_no_cycles`). |
| `process.rs`    | `ProcessHandle`, `ProcessCommand`, spawning, the per-process supervision task, and one-shot command execution. |
| `reconcile.rs`  | `classify_unit_change`, `build_reload_plan`, the `ReloadPlan`/`ReloadReport` types. |
| `events.rs`     | The `SupervisorEvent` lifecycle stream: event types, `SupervisorConfig`, and the internal `EventSink`. See §16. |
| `process_logs.rs` | Process log files: `ProcessLogs`, line splitting, rotation, the file pumps. See §16. |
| `manager.rs`    | The `Supervisor` actor, the `ManagerCommand` protocol, and the `Manager` handle. |
| `config.rs`     | Parsing a declarative TOML config into validated `Unit`s.             |
| `error.rs`      | The typed `ManagerError`.                                             |

The boundaries match the data flow: `config` → `unit` (desired) → `graph` +
`reconcile` (planning) → `manager` (execution) → `process` (mechanism), with
`state`, `events`, and `error` shared throughout.

---

## 5. Data model

### `Unit` (desired config)

```rust
pub struct Unit {
    pub name: UnitName,
    pub description: Option<String>,
    pub exec_build: Option<CommandSpec>,    // run to completion before each start; the unit is Building meanwhile
    pub exec_start_pre: Vec<CommandSpec>,   // run, in order, before the main process
    pub exec_start: CommandSpec,            // the long-running main process
    pub exec_start_post: Vec<CommandSpec>,  // run, in order, after spawning
    pub exec_stop: Vec<CommandSpec>,        // run when stopping, before SIGTERM
    pub exec_reload: Vec<CommandSpec>,      // run to reload in place
    pub env: BTreeMap<String, String>,      // applied to every command + main process
    pub working_dir: Option<PathBuf>,
    pub dependencies: Dependencies,
    pub restart: RestartPolicy,
    pub restart_delay: Duration,            // wait before an automatic restart (the first one, with backoff)
    pub restart_delay_max: Option<Duration>,// double the delay per restart, up to this; None = fixed
    pub max_restarts: Option<u32>,          // cap on auto-restarts (within the window, if any)
    pub restart_window: Option<Duration>,   // only restarts this recent count; None = since explicit start
    pub readiness: Option<Readiness>,       // when set, Active means this passed; None = ready once spawned
    pub stop_timeout: Duration,             // SIGTERM → SIGKILL grace period
    pub exclusive: bool,                    // at most one instance up or stopping (default true); §6a
}
```

`Unit` derives `PartialEq`/`Eq`. The reconciler relies on this to detect config
changes, and `classify_unit_change` decides which field changes actually matter
at runtime. `Unit::new(name, exec_start)` gives a minimal unit; the rest take
sensible defaults (no build step, no hooks, no deps, `Restart=Never`, a fixed 1s
restart delay, no restart window, no readiness probe, 10s stop timeout). A
change to `exec_build` or `readiness` counts as a change that restarts a running
unit.

### `UnitName`

A newtype over `String` so identifiers aren't passed around as bare strings.
It is `Ord + Hash` (usable as a map key) and has `From<&str>`/`From<String>`
conversions, so the public API can take `impl Into<UnitName>`.

### `CommandSpec`

```rust
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,   // layered on top of the unit env
    pub working_dir: Option<PathBuf>,    // overrides the unit working dir
    pub ignore_failure: bool,            // systemd's "-" prefix (hooks only)
}
```

The same shape is used for the main process and every lifecycle hook. For hooks,
`ignore_failure` makes a non-zero exit non-fatal to the containing operation; it
has no effect on the main `ExecStart`.

### `Dependencies`

Three relationships — enough to cover most needs:

| Field      | Pulls the target in? | Orders? | On target down                       |
| ---------- | -------------------- | ------- | ------------------------------------ |
| `requires` | yes (transitively)   | yes     | starting this fails if the dep fails |
| `after`    | no                   | yes     | (ordering only)                      |
| `binds_to` | no                   | no      | this unit is stopped too             |

- **`requires`** is both a pull-in and an ordering edge: starting a unit starts
  its required units first, and if a required unit fails to start, the dependent
  fails too.
- **`after`** is *ordering only*. It never starts anything; it only constrains
  order *among units already being started in the same operation*. A missing
  `after` target is ignored.
- **`binds_to`** is a liveness edge: when the target stops (or is removed), this
  unit is stopped as well.

### Runtime state (`Instance`, `UnitRuntime`)

What runs is an **instance** of a unit: one start of it, from being started
until it is down. Every runtime field that used to be a unit's is an
instance's; the unit keeps only what its instances share, the restart counts.

```rust
pub struct Instance {
    pub id: InstanceId,                     // unique per manager, never reused
    pub unit: UnitName,
    pub definition: Unit,                   // the unit's definition when it was started
    pub state: UnitState,                   // lifecycle position
    pub generation: u64,                    // config generation it was started under
    pub process: Option<Running>,           // Some iff a process is live
    pub last_exit: Option<ExitInfo>,        // how its last process ended
    pub ready: bool,                        // passed its readiness probe; false while not running
    // + its process log file's name, its cause, and the build, probe or stop in flight
}

pub struct UnitRuntime {
    pub restarts: u32,                      // auto-restarts since last explicit start
    pub recent_restarts: VecDeque<Instant>, // when the ones inside restart_window happened
    pub restarts_since_ready: u32,          // auto-restarts since it last passed its probe
}
```

A unit's **current instance** is its newest that is up, or failing that its
newest (`ManagerState::current`). A start of the unit joins it, and the unit's
state in a status snapshot is its state. An instance is forgotten once it is
down and is neither the current one nor the newest — or, once its unit is gone
from the configuration, as soon as it is down.

`process.is_some()` is the source of truth for "is a process live" and is used
throughout to make start idempotent and to discard stale exit reports.

### `ExitInfo` / `ExitReason`

```rust
pub struct ExitInfo { pub code: Option<i32>, pub reason: ExitReason, pub at: SystemTime }

pub enum ExitReason { Exited, Signaled, StartFailed, BuildFailed, KilledByManager, NotReady }
```

`code` is `None` when the process was killed by a signal or never spawned.
`ExitInfo::is_success()` is `code == Some(0)`, unless the reason is `NotReady`:
a unit stopped for failing its probe failed, however it exited.

---

## 6. The state machine

```text
        start            build ok              spawned + ready
Inactive ─────▶ Building ─────────▶ Starting ─────────────────▶ Active
   ▲     └──── (no build step) ───────▲  │                        │  │
   │                │ build fails        │ pre-hook / spawn fails │  │ reload (ExecReload)
   │ clean exit     ▼                    │ never ready            │  ▼
   │ (Restart=Never)                     ▼                        │  Reloading ──┐
   │              Failed ◀──────────── Failed ◀───────────────────┘             │
   │                ▲                                                            ▼
   │  stop/SIGKILL  │ non-zero exit (Restart=Never)                     Active / Active(err)
   └──────── Stopping ◀─── stop / retire ──── Active
```

`UnitState`:

| State       | Meaning                                                              |
| ----------- | -------------------------------------------------------------------- |
| `Inactive`  | Not running, not scheduled to run.                                   |
| `Building`  | The unit's build step (`exec_build`) is running; nothing is spawned yet. Only units with one pass through. |
| `Starting`  | Running pre-hooks / spawning, spawned but not yet observed ready, **or** an automatic restart is pending. |
| `Active`    | Main process is running — and, for a unit with a readiness probe, has been observed ready. |
| `Reloading` | An in-place `ExecReload` is running.                                 |
| `Stopping`  | A stop is in progress, or queued behind the stop of a dependent (`ExecStop` / awaiting termination). |
| `Failed`    | The build failed, the unit never became ready, it exited unexpectedly, or it hit the restart cap. |

`UnitState::is_up()` is true for `Active | Building | Starting | Reloading`.

### Build and readiness are phases, not awaits

A build can take minutes and a readiness probe as long as the service does, and
the actor processes one command at a time — so neither is awaited inside it.
`begin_activation` spawns the build (or, after it, the probe) as a background
task and returns `Step::Waiting`; the start that asked for it is *parked* as a
`PendingStart` under the unit it is waiting on. When the task finishes it sends
`BuildFinished` / `ReadinessResult` back through the command channel, and the
actor resumes (or fails) every start parked there. Concurrent starts of one unit share
one build and one spawn; a start that pulls in dependencies is blamed on the
dependency that failed.

`Manager::start` therefore resolves when the unit is `Active` in the full sense:
built, spawned, and ready. While a unit builds, `StatusSnapshot` reports the
build step's pid as the unit's.

### Start causes and failure reports

`Manager::start_because(unit, cause)` records why a start happened. If the call
is what begins bringing the unit up, the cause rides on the unit's
`UnitStateChanged` events while it is `Building` / `Starting`; a call that joins
a start already under way leaves the first cause in place, and a dependency
pulled in along the way is reported as `needed by <unit>`. A change to `Failed`
carries the `ExitInfo` (`BuildFailed`, `StartFailed`, `NotReady`, the exit code), so a
consumer needn't query status to learn how.

### Stopping is a phase too

A process that ignores `SIGTERM` takes its whole stop timeout to go, and the
actor has other units to look after meanwhile — so a stop is not awaited inside
it either. `begin_stops` does everything that is the actor's to do at once: it
works out the units to stop (the unit, everything that requires it, and what is
bound to them, dependents first), fails the starts that were going to bring any
of them up, marks each `Stopping`, and takes its running instance from it. From
the actor's point of view the units are already on their way down. The stopping
itself — `ExecStop`, the request to terminate, the wait — is one background
task that goes through the units in order and sends `Stopped { unit,
incarnation }` as each is done, with the unit's exit already waiting on a
oneshot. The actor then records the exit and marks the unit `Inactive`.

Three things can be waiting on a stop, and none of them occupies the actor:

- **The caller.** `Manager::stop` resolves when every unit of the stop is down.
  The stop is a `PendingStop` — the units still on their way down, and what
  follows — that each `Stopped` ticks one unit off. `Manager::begin_stop`
  returns as soon as the actor has been *asked*, with a `Stopping` to await for
  a caller that cares; what is asked of the manager afterwards is carried out
  after the stop.
- **A start of an exclusive unit that is on its way down.** `begin_activation`
  returns `Step::Stopping` and the start is parked under that unit, in a map of
  its own: unlike a start parked on an instance's build, it has the unit still
  to bring up when it is resumed. The old instance and the new never run side
  by side, which is what a unit with a fixed port needs. A unit that is not
  exclusive starts a new instance at once (§6a).
- **The second half of a restart.** `restart` is a stop whose `PendingStop`
  carries the start to make when it is done.

A second stop of a unit already on its way down joins the first. It also
settles the order with any start parked in between: whoever asks last decides,
so that start is failed with `Aborted`. So is the second half of a restart
whose stop it joins, which would otherwise bring the unit back up after the
stop had been reported done. A restart that joins a restart leaves it be: both
mean the unit to come back, and each may bring back dependents the other does
not.

`shutdown` is the one operation that does wait in the actor, by design: it
returns when everything is down. It sees out the stops in flight, answers
whoever was waiting on them, and fails the starts that were parked — everything
was to stop. The other place a stop is awaited in the actor is the teardown of
a unit whose `ExecStartPost` failed, which has to be down before its start is
reported as failed.

### Retiring a unit

`Manager::retire(unit)` is for a unit that is being *removed* rather than
restarted: it drops the unit from the configuration at once, begins stopping
its instances in the background, and returns. Their `Stopping` → `Inactive`
changes are still reported, and `shutdown` waits for them. Unlike a stop,
nothing can wait on a retiring unit or start it again. A unit of the same name
configured meanwhile is another unit, and its instances are others: the old
instances' ends are theirs alone. A `reload_config` that removes a running unit
winds its instances down the same way.

Restart-with-backoff reuses `Starting`: after an unexpected exit the instance
is marked `Starting` and a timer is scheduled (see §8). The restart is a new
process of the same instance, so a start that joins the instance meanwhile
carries out the restart at once.

### 6a. Instances that overlap

A unit is **exclusive** by default: at most one of its instances is up or on
its way down. That is systemd's model, and what a unit holding a fixed port or
a data directory needs. A unit with `exclusive: false` lets its instances
overlap:

- A start does not wait for an instance on its way down: it starts a new one.
- `Manager::start_instance(unit, id, cause)` starts a new instance beside any
  that run, under an id the caller took up front with `Manager::instance_id`
  (so that it knows the id before any event about it arrives). An exclusive
  unit refuses a second instance that is up (`ManagerError::Exclusive`).
- `Manager::stop_instance(id)` stops one instance and nothing else: not the
  unit's other instances, and not its dependents, which another instance may
  serve. An id that was handed out but whose start has not arrived is stopped
  before it ran: the start is refused with `ManagerError::Aborted` when it
  comes.
- A change to its definition reaches no running instance (§9): each instance
  keeps the definition it was started from, and the caller replaces instances
  itself.
- Each instance writes a process log file of its own (§16).
- Only a unit's newest instance is restarted automatically: an older one that
  ends has been replaced already — unless every newer one is down, which
  replaced nothing.

This is what the Encore daemon's run uses to bring a service's new build up
beside the one serving, switch over, and stop the old one in its own time.

---

## 7. Process supervision

### `ProcessHandle` (what the actor holds)

```rust
pub struct ProcessHandle {
    pub pid: Option<u32>,
    pub incarnation: u64,                       // unique per spawn
    control: mpsc::Sender<ProcessCommand>,      // private
}
```

The actor stores this in `UnitRuntime::process`. Dropping it does **not** stop
the process (the task keeps running), so the manager always terminates
explicitly — this is what lets a stop be reliably awaited.

### The control protocol

```rust
pub enum ProcessCommand {
    Terminate { grace: Duration, done: oneshot::Sender<ExitInfo> },
    Kill { done: oneshot::Sender<ExitInfo> },
}
```

Each control request carries a `oneshot` the task fires once the process has
*actually* exited. `ProcessHandle::terminate(grace)` / `kill()` send the request
and return the receiver (or `None` if the task is already gone — i.e. the
process already died).

### The supervision task

```text
select! {
    child.wait()        ─▶ UNSOLICITED exit:
                            send ManagerCommand::ProcessExited { unit, incarnation, exit }

    control_rx.recv()   ─▶ SOLICITED stop:
                            Terminate → SIGTERM, wait `grace`, escalate to SIGKILL
                            Kill      → SIGKILL immediately
                            reply on `done`; do NOT send ProcessExited
}
```

The two paths are mutually exclusive (it's a one-shot `select!`, not a loop):

- **Unsolicited** (the child exits on its own) → the task reports it via
  `ProcessExited` so the actor can apply restart policy.
- **Solicited** (the manager asked it to stop) → the task signals, reaps,
  and replies on the oneshot, and *deliberately does not* send `ProcessExited`.
  The manager already knows the process is going away; suppressing the report
  is what prevents a stop from racing the actor's own bookkeeping (see §10).

Graceful termination is `SIGTERM` → wait `stop_timeout` → `SIGKILL` on Unix.
`encore_os::process::SupervisedChild` owns the Unix process group or Windows
Job Object; this crate owns the timeout, escalation, and waiting for exit.
Windows stops immediately by terminating the job, including descendants.
The child starts suspended and joins the job before being resumed. Closing
the job handle also kills remaining descendants if supervision is dropped or
the daemon dies. Waiting for the main child cleans up remaining job members
before reporting exit. Lifecycle commands use the same ownership mechanism.
Graceful Windows shutdown is not yet implemented.

Stdout/stderr are captured by one pump task per pipe, which reads until EOF and
exits on its own, writing the unit's process log file (§16).

### One-shot commands

`run_oneshot_command` runs a lifecycle hook to completion. A non-zero exit
returns `ManagerError::CommandFailed` unless the spec set `ignore_failure`.
Commands inherit the unit's env + working dir, with the spec's own env/dir
layered on top. With process log files (§16) their stdout/stderr go to the
unit's file like the main process's; otherwise they inherit the manager's.

---

## 8. Restart policy & backoff

On an unsolicited exit, `handle_process_exit`:

1. **Stale check** — ignore the report unless the instance's *current* process
   has the same `incarnation` (see §10). This is the guard against late exits
   from a superseded process.
2. Clear `process` (`= None`) and record `last_exit`.
3. Decide whether to restart:
   - `Never` → no.
   - `Always` → yes.
   - `OnFailure` → yes iff the exit was not clean (`code != 0`).
4. If **not** restarting: mark `Inactive` (clean exit) or `Failed` (non-zero),
   then cascade to `binds_to` dependents.
5. If restarting: count the restart (`count_restart`). If `max_restarts` is set
   and exceeded, mark `Failed` and stop bound dependents. Otherwise mark
   `Starting` and **schedule** a restart after `restart_delay_for(attempt)`.

Steps 3–5 are `apply_restart_policy`, which a failed readiness probe goes
through too (see *Readiness* below).

> **Never block the actor loop with a sleep.** The restart delay is honoured by
> a detached timer task that, after `restart_delay`, sends an internal
> `RestartTick` command back to the actor:
>
> ```rust
> fn schedule_restart(&self, name: UnitName, delay: Duration) {
>     let Some(tx) = self.manager_tx() else { return };
>     tokio::spawn(async move {
>         tokio::time::sleep(delay).await;
>         let _ = tx.send(ManagerCommand::RestartTick { unit: name }).await;
>     });
> }
> ```

`RestartTick` is a no-op unless the unit is still `Starting` with no process —
so if the user stopped it (or it was already brought back) in the meantime, the
stale tick does nothing.

`restarts` counts automatic restarts and is reset to 0 by an explicit
`start`/`stop`/`restart` (the user-facing commands). What `max_restarts` caps,
and what the backoff grows with, is the restart's **attempt** number:

- Without a `restart_window`, the attempt is `restarts` — every restart since
  the last explicit start.
- With one, it is the number of restarts within the window, this one included.
  `recent_restarts` holds their times; older ones are pruned on each restart.
  A unit that crashes now and then never gives up, and its backoff falls back to
  `restart_delay` once it has been up for a window.
- Either way, it is at least `restarts_since_ready`: the restarts since the unit
  last passed its probe, which turning ready resets. A unit that never turns
  ready can spend longer than the window on each attempt (its readiness
  timeout plus the backoff), which alone would never fill the window; it still
  gives up after `max_restarts`. A unit without a probe is ready whenever it
  starts, so for it only the window counts.

The delay is `restart_delay * 2^(attempt - 1)`, capped at `restart_delay_max`;
without a max it stays `restart_delay`. There is no jitter: the manager
supervises one process tree, and spreading restarts across machines is the
orchestrator's job.

**Giving up** is entering `Failed`. Every path there — a non-restarting failure,
the restart cap, a failed spawn or hook, a failed probe — leaves the unit down
until an explicit start, so a consumer that must not outlive its units (a
container's PID 1) treats a `Failed` transition as fatal. No separate signal
exists.

### Readiness

A unit with a `readiness` is probed once per start, from when it is spawned,
until it passes or `timeout` (if it has one) elapses. It is `Starting`
meanwhile, and the starts waiting on it are parked (see §6):

```rust
pub struct Readiness { pub probe: Probe, pub timeout: Option<Duration>, pub interval: Duration }
pub enum Probe { Tcp(SocketAddr), TcpAny(Vec<SocketAddr>), Http { addr: SocketAddr, path: String }, Unix(PathBuf), Alive(Duration) }
```

- `Tcp` passes on a successful connect; `Http` on a 2xx or 3xx answer to a
  plain HTTP/1.1 `GET`. Each attempt is bounded at 1s.
- `Alive(duration)` attempts nothing: it passes once the process has stayed
  up that long (`Readiness::alive`), for a process that serves nothing a
  probe could reach, such as a worker. A process that exits first fails its
  start with `ExitedBeforeReady`, as for any probe, even with code 0.
- The probe is a task of its own (`readiness::wait_until_ready`) that reports
  back once with `ReadinessResult { unit, incarnation, ready }`. Like the restart
  delay, the actor never waits on it.
- A pass makes the unit `Active`, runs `ExecStartPost`, sets `ready`, emits
  `UnitReady` and resumes the starts parked on the unit. A unit without a probe
  does all of that as soon as it has been spawned.
- A fail stops the process (no `ExecStop`: it is treated like a crash), records
  the exit as `NotReady`, and applies the restart policy. The stop runs off the
  actor, for as long as the unit's `stop_timeout` allows, and reports back with
  `Stopped { unit, incarnation }`; the unit is `Stopping` meanwhile. An
  explicit stop, start or `StopAll` in the meantime takes over from that stop
  instead — a stop joins it, a start is carried out when it is done — and the
  restart policy does not apply.
- The starts parked on the unit stay parked across its automatic restarts. They
  fail with `NotReady` (or `ExitedBeforeReady`, if the process died first) only
  when the manager gives up on the unit, and with `Aborted` if it is stopped.
- `ready` is cleared, and a probe in flight is aborted, whenever the running
  handle is taken (`UnitRuntime::take_process`). A result for an incarnation
  that is no longer running is discarded, as a stale exit report is.

Since `Active` waits for the probe, so does everything ordered after the unit:
a dependency's readiness gates its dependents' start. `ready` differs from
`Active` only in being cleared the moment the running handle is taken.

---

## 9. Config reload reconciliation

`reload_config(new_units)`:

```rust
validate_units(&new_units)?;                 // known deps + acyclic; fails ⇒ old config kept
let old = mem::replace(&mut state.units, new_units);
state.generation += 1;
let plan = build_reload_plan(&old, &state.units, &state.runtime);
execute(plan)                                // returns ReloadReport
```

Reconciliation is **conservative** and acts only on running units — and of
those only on exclusive ones: a changed unit that is not exclusive is left as
it is, its running instances keeping the definition they were started from:

| Change                                   | Action                                  |
| ---------------------------------------- | --------------------------------------- |
| Unit added                               | registered, **not** started             |
| Unit removed and running                 | stopped (using its *old* definition)    |
| Unit removed and inactive                | runtime bookkeeping dropped             |
| Unit changed but not running             | config updated, no runtime action       |
| Unit changed, running, reloadable        | `ExecReload` in place                   |
| Unit changed, running, not reloadable    | restart                                 |

`classify_unit_change(old, new)` decides what a change *means*:

```rust
NoRuntimeImpact  // identical, or only stop/reload/policy/timeout/description changed
Reload           // a restart-worthy field changed AND the unit defines ExecReload
Restart          // a restart-worthy field changed and there is no ExecReload
```

Restart-worthy fields are the ones that define *how the process runs*:
`exec_start`, `exec_start_pre`, `exec_start_post`, `env`, `working_dir`,
`dependencies`. Changes confined to `exec_stop`, `exec_reload`, the restart
policy, timeouts, or the description have no runtime impact.

A removed-but-running unit's instances are stopped with the definitions they
were started from (the new config no longer has the unit), so their `ExecStop`
and `stop_timeout` still apply.

Because validation runs on the *new* config first, a successful reload
guarantees no surviving unit `requires` a removed one — so removed units can be
stopped without worrying about surviving dependents.

`build_reload_plan` returns the actionable lists; `execute` applies them and
returns a `ReloadReport`:

```rust
pub struct ReloadReport {
    pub added: Vec<UnitName>,
    pub removed: Vec<UnitName>,
    pub changed: Vec<UnitName>,    // reloaded ∪ restarted
    pub unchanged: Vec<UnitName>,
    pub restarted: Vec<UnitName>,
    pub reloaded: Vec<UnitName>,
    pub stopped: Vec<UnitName>,
}
```

---

## 10. Correctness invariants

These are the load-bearing invariants the implementation depends on.

### Single writer

Only the actor mutates `ManagerState`, and it handles one `ManagerCommand` at a
time. There is no lock because there is no sharing. A `start` cannot interleave
with a `reload`.

### A stop off the actor is safe despite the actor carrying on

A stop runs in a task of its own while the actor goes on processing commands —
including any `ProcessExited` the dying process might enqueue, and a `start` of
the very unit being stopped. That's fine because:

- the actor takes the `ProcessHandle` out (`process = None`) **before** the stop
  begins, so a late exit report matches no running instance and is discarded;
- a solicited stop never sends `ProcessExited` anyway;
- the unit carries the stop in flight (`stopping`), which is what
  `begin_activation` checks first: a start is parked rather than run beside
  the instance that is going away; and
- the stop has an `incarnation` of its own, so a `Stopped` for a stop that
  something has already waited out (a shutdown, a retirement) is discarded.

The stop sends the unit's exit on a oneshot *before* it sends `Stopped` on the
command channel, so by the time the actor hears of it the exit is there to be
read, and anything that has to wait for the unit sooner — a shutdown — can
await the oneshot directly without depending on its own queue.

### An instance id names one start, and is never reused

Every runtime record, internal message and event is about an instance, by its
id. A unit's name can be configured again while an instance of an earlier unit
of that name is still stopping; the two are told apart by id, so the earlier
one's end cannot be taken for the later one's.

Ids also order instances: one with a higher id is newer. A caller takes the
id when it decides on an instance, and its start may then be on its way for a
while — run off its loop, beside another — so the order starts arrive in is
the order tasks happened to run in, not the order they were decided on. The
newest instance, which a start of the unit joins and which replaces the
others when one ends, is the one decided on last.

### Incarnation numbers defeat stale exits

Each spawn gets a unique, monotonically increasing `incarnation`. A
`ProcessExited` is honoured only if it matches the unit's *current* process
incarnation. This rejects a late exit from a process that has already been
stopped/restarted — even within the same config generation, which a config-only
generation counter could not distinguish.

(`ManagerState::generation`, bumped per reload, is separate and used for
reporting and for tagging which config a runtime entry was last reconciled
against.)

### Idempotent start

`start_single_unit` returns early if `process.is_some()`. Combined with serial
execution, this makes "start an already-running unit" a safe no-op and lets the
restart path reuse the `Starting` state.

### Weak self-sender ⇒ clean shutdown

The actor holds a **`WeakSender`** to its own command channel. It upgrades that
weak handle only when it needs to talk to itself (scheduling a restart) or hand
a sender to a process task. Consequences:

- The actor task ends once the last `Manager` handle is dropped **and** no
  process task still holds a sender (i.e. nothing is running) — no leaked task.
- A restart scheduled after all handles are gone simply fails to upgrade and is
  skipped, rather than resurrecting a process nobody is watching.

### Bounded recursion

`stop_single_unit` → `stop_bound_to` → `stop_single_unit` is genuinely
recursive (for `binds_to` cascades). The cycle is broken two ways: the
not-running guard makes it terminate even for mutual `binds_to`, and the
recursive call is `Box::pin`-ed to give the `async fn` a finite size.

---

## 11. The `Manager` handle

A cheap, cloneable handle wrapping an `mpsc::Sender<ManagerCommand>`. Every
method is an async request that resolves once the actor has applied it.

```rust
impl Manager {
    pub fn new(units: BTreeMap<UnitName, Unit>, process_logs: ProcessLogs) -> Manager;
    pub fn with_events(units: BTreeMap<UnitName, Unit>, config: SupervisorConfig)
        -> (Manager, mpsc::Receiver<SupervisorEvent>);   // see §16

    pub async fn start(&self,   unit: impl Into<UnitName>) -> Result<(), ManagerError>;
    pub fn instance_id(&self) -> InstanceId;
    pub async fn start_instance(&self, unit: impl Into<UnitName>, instance: InstanceId, cause: Option<String>)
        -> Result<(), ManagerError>;
    pub async fn stop(&self,    unit: impl Into<UnitName>) -> Result<(), ManagerError>;
    pub async fn begin_stop(&self, unit: impl Into<UnitName>) -> Result<Stopping, ManagerError>;
    pub async fn stop_instance(&self, instance: InstanceId) -> Result<(), ManagerError>;
    pub async fn begin_stop_instance(&self, instance: InstanceId) -> Result<Stopping, ManagerError>;
    pub async fn retire(&self,  unit: impl Into<UnitName>) -> Result<(), ManagerError>;
    pub async fn restart(&self, unit: impl Into<UnitName>) -> Result<(), ManagerError>;
    pub async fn reload(&self,  unit: impl Into<UnitName>) -> Result<(), ManagerError>;

    pub async fn reload_config(&self, units: BTreeMap<UnitName, Unit>)
        -> Result<ReloadReport, ManagerError>;

    pub async fn status(&self)   -> Result<StatusSnapshot, ManagerError>;
    pub async fn shutdown(&self) -> Result<(), ManagerError>;  // stop everything; actor stays up
}
```

Semantics:

| Method          | Meaning                                                              |
| --------------- | -------------------------------------------------------------------- |
| `start`         | Start the unit and everything it requires, dependency-first: join its current instance if up, else start one. |
| `start_instance`| Start a new instance beside any others (§6a).                       |
| `stop_instance` | Stop one instance, and nothing else (§6a).                          |
| `stop`          | Stop the unit and everything that requires it, dependents-first; resolves when they are down. |
| `begin_stop`    | The same stop, resolving as soon as it has been asked for; the `Stopping` it returns says when it is done. |
| `retire`        | Drop the unit from the config and stop it in the background; it cannot be waited for or started again. |
| `restart`       | Stop then start; dependents that were running are brought back.      |
| `reload`        | `ExecReload` one running unit in place (falls back to restart / start).|
| `reload_config` | Replace the desired config and reconcile; returns a `ReloadReport`.  |
| `status`        | Point-in-time `StatusSnapshot` of every unit.                        |
| `shutdown`      | Stop all units in global reverse-dependency order, each wave at once; actor stays alive.|

`Manager::new` is infallible and starts nothing. Bad dependency graphs surface
when you `start` (or at `reload_config`, which validates up front). Every method
maps a dead actor to `ManagerError::ManagerGone`. Process output always goes to
process log files (§16). `Manager::new` discards lifecycle events;
`Manager::with_events` hands back the event stream (§16) for the caller to
consume.

### Command protocol

```rust
pub enum ManagerCommand {
    Start        { unit, reply },
    Stop         { unit, reply },
    Restart      { unit, reply },
    Reload       { unit, reply },
    ReloadConfig { new_units, reply },
    StopAll      { reply },
    DrainLogs    { timeout, reply },
    GetStatus    { reply },

    StartInstance { unit, instance, cause, reply },
    StopInstance  { instance, reply },
    // internal:
    ProcessExited   { instance, incarnation, exit },   // from a process task
    RestartTick     { instance },                      // from the restart timer
    ReadinessResult { instance, incarnation, ready },  // from a readiness probe
    Stopped         { instance, incarnation },         // from a stop running off the actor
    BuildFinished   { instance, incarnation, outcome },// from a build step
}
```

`ProcessExited`, `RestartTick`, `ReadinessResult`, `Stopped` and
`BuildFinished` are internal — produced by process tasks, restart timers,
readiness probes, stops running off the actor and build steps
respectively, not by callers.

### Status snapshot

```rust
pub struct StatusSnapshot {
    pub generation: u64,
    pub units: Vec<UnitStatus>,
    pub dropped_events: u64,    // events shed under backpressure; see §16
    pub dropped_log_lines: u64, // process log file lines lost to write errors; see §16
}
pub struct UnitStatus {
    pub name: UnitName,
    pub description: Option<String>,
    pub state: UnitState,
    pub pid: Option<u32>,
    pub last_exit: Option<ExitInfo>,
    pub restarts: u32,
    pub ready: bool,
    pub instance: Option<InstanceId>,        // its current instance
    pub instances: Vec<InstanceStatus>,      // every instance there is, oldest first
}
```

The unit-level fields describe its current instance.

`UnitStatus` is owned and holds no process handles, so it is safe to hand out of
the actor.

### Example

```rust
use std::collections::BTreeMap;
use encore_procmgr::{Manager, ProcessLogs, Unit, UnitName, CommandSpec};

let mut units = BTreeMap::new();
let api = UnitName::new("api");
units.insert(api.clone(), Unit::new(api, CommandSpec::new("api-server", ["--listen", ":8080"])));

let manager = Manager::new(units, ProcessLogs::new("/var/log/app"));
manager.start("api").await?;
let snapshot = manager.status().await?;
manager.stop("api").await?;
```

---

## 12. Dependency-graph algorithms

All ordering lives in `graph.rs` and operates directly on the desired-config
map.

- **`resolve_start_order(units, name)`** → units to start, dependency-first,
  `name` last. The *set* is the transitive closure of `requires` from `name`
  (validated to exist); within that set, both `requires` and `after` edges
  constrain the order via a cycle-detecting DFS topological sort. `after` targets
  outside the pulled-in set are ignored.

- **`resolve_stop_order(units, name)`** → units to stop, dependents-first,
  `name` last. The set is `name` plus everything that transitively `requires` it
  (reverse-`requires` closure); the order is the start order reversed. Inactive
  units in the set are harmless (stopping them is a no-op).

- **`shutdown_order(units)`** → a global dependents-first order over *all* units.
- **`shutdown_waves(units)`** → that order in waves: every unit in a wave has
  all its dependents in earlier waves, and none depend on each other. `shutdown`
  / `StopAll` stops each wave concurrently — each unit runs its `ExecStop`, then
  they are terminated together — so independent units drain in parallel, each
  within its own `stop_timeout`, instead of one after another.

- **`validate_units(units)`** → every `requires` target exists, and the
  `requires`/`after` graph is acyclic. Run before installing any config.

`binds_to` does not participate in ordering; it is handled separately as a
cascade during stop (`stop_bound_to`).

---

## 13. Config file format

`config.rs` parses a TOML file into a validated `BTreeMap<UnitName, Unit>`. A
command is written as a bare argv array, or as a table when it needs its own
env / working dir / `ignore_failure`.

```toml
[units.database]
description = "Postgres"
exec_start  = ["postgres", "-D", "/var/lib/postgres"]
restart     = "on-failure"
env         = { PGDATA = "/var/lib/postgres" }

[units.api]
exec_build       = ["cargo", "build", "--bin", "api-server"]
exec_start_pre   = [["api-migrate"]]
exec_start       = ["api-server", "--listen", ":8080"]
ready_tcp        = "127.0.0.1:8080"
ready_timeout_ms = 30000
exec_reload      = [["api-serverctl", "reload"]]
exec_stop        = [{ program = "api-serverctl", args = ["drain"], ignore_failure = true }]
requires         = ["database"]
after            = ["database"]
restart          = "always"
restart_delay_ms = 500
max_restarts     = 3
env              = { RUST_LOG = "info" }
```

`restart` is `"never" | "on-failure" | "always"`. `ready_tcp` makes the unit
`Active` only once that address accepts a connection; without
`ready_timeout_ms` it waits for as long as the process is alive. `parse_config(text)` and
`load_config(path)` both validate the dependency graph before returning, so a
parsed config is always startable. Unknown keys are rejected
(`deny_unknown_fields`) to catch typos early.

This module is a convenience for standalone / test use; embedders are free to
construct `Unit`s programmatically and skip it entirely.

---

## 14. Error model

```rust
pub enum ManagerError {
    UnknownUnit(UnitName),
    DependencyCycle(UnitName),
    MissingDependency { unit, dependency },
    DependencyFailed  { unit, dependency, source: Box<ManagerError> },
    CommandFailed     { unit, program, code },
    Spawn             { unit, program, source: std::io::Error },
    ManagerGone,                       // actor no longer running
}
```

Typed `thiserror` enum (matching the repo's no-`anyhow` convention). Config
loading has its own `ConfigError` wrapping I/O, TOML parse errors, empty
commands, and validation failures.

---

## 15. Testing

- **Unit tests** (in-module): graph ordering / cycle detection / unknown-unit
  handling (`graph.rs`), `classify_unit_change` matrix (`reconcile.rs`), and
  TOML parsing + validation (`config.rs`), line splitting and rotation
  (`process_logs.rs`). The `encore_log_files` crate tests the CRI format,
  file names, rotation, torn lines, and reading the files back.
- **Integration tests** (`tests/manager.rs`, Unix-only): drive the real actor
  against real processes (`sleep`, `sh`, `true`, `false`) — start/stop, required
  dependency pull-in, clean-exit vs failed-exit settling, restart-until-cap,
  `ExecStartPre` failure, `binds_to` cascade, full `reload_config`
  reconciliation, `shutdown`, and actor teardown on handle drop. A polling
  helper waits for a target state with a timeout to keep them deterministic.
- **Process log file tests** (`tests/process_logs.rs`, Unix-only): CRI lines
  from both streams in order, long lines split into `P`…`F`, rotation, restarts
  appending, and an unwritable directory counting dropped lines while the child
  runs to completion.
- **Event-stream tests** (`tests/events.rs`, Unix-only): via `with_events` —
  state transitions on start, a `ProcessExited` carrying the exit status, and
  that a one-slot buffer + a stalled consumer counts drops yet still lets the
  child run to completion.

---

## 16. Output & events

The manager drains every child's stdout/stderr internally and writes each
unit's output to its process log file in CRI format (see *Process log files*
below); `SupervisorConfig::process_logs` says where. A process's output never
enters the event stream. A build step's output (`exec_build`) is not the
unit's: it is forwarded as `Output` events.

Build output, unit state changes, readiness and process exits go into **one**
stream of `SupervisorEvent`s. A consumer reads the whole graph from a single
`mpsc::Receiver`:

```text
 build A stdout ┐
 build A stderr ├──▶ EventSink (seq + policy) ──▶ mpsc ──▶ consumer
 build B stdout ┤
 build B stderr ┘    + UnitStateChanged / UnitReady / ProcessExited from the actor
```

### Event types

```rust
pub enum SupervisorEvent {
    Output(OutputEvent),
    UnitStateChanged(UnitStateChanged),
    UnitReady(UnitReadyEvent),
    ProcessExited(ProcessExitedEvent),
}

pub enum OutputStream { Stdout, Stderr }

pub struct OutputEvent        { seq, unit, instance, generation, stream: OutputStream, bytes: bytes::Bytes, timestamp }
pub struct UnitStateChanged   { seq, unit, instance, generation, old: UnitState, new: UnitState, cause, exit, timestamp }
pub struct UnitReadyEvent     { seq, unit, instance, generation, timestamp }
pub struct ProcessExitedEvent { seq, unit, instance, generation, status: Option<i32>, reason: ExitReason, timestamp }
```

Every event carries a monotonic `seq`, the `unit` and the `instance` of it, the
config `generation` in effect, and a `timestamp`. For an exclusive unit the
events read as the unit's own transitions; a consumer of a unit whose instances
overlap tells them apart by `instance`. `ProcessExitedEvent` carries `reason` as well as
`status`, because `status: None` alone is ambiguous (signal vs never-spawned).

### Consuming it

```rust
let config = SupervisorConfig::new(ProcessLogs::new(dir));
let (manager, mut events) = Manager::with_events(units, config);
manager.start("api").await?;
while let Some(event) = events.recv().await {
    match event {
        SupervisorEvent::Output(o)           => { /* show the build */ }
        SupervisorEvent::UnitStateChanged(c) => { /* update UI */ }
        SupervisorEvent::UnitReady(r)        => { /* route traffic */ }
        SupervisorEvent::ProcessExited(x)    => { /* mark complete */ }
    }
}
```

The receiver is the **single** consumer — there is no broadcast and no
double-subscribe. (Multiple consumers can be added later via a separate
broadcast API without changing this one.) `Manager::new` is `with_events` with
the receiver owned by an internal task that logs build output to `tracing`.

```rust
pub enum OutputBackpressure { DropWhenFull /*default*/, Lossless }
pub struct SupervisorConfig {
    pub process_logs: ProcessLogs,
    pub event_buffer: usize,                     // SupervisorConfig::new(logs): 1024
    pub output_backpressure: OutputBackpressure, // build output; DropWhenFull
}
```

### Invariants

- **The actor never blocks.** Lifecycle events are emitted by the actor with a
  non-blocking `try_send`, so a slow consumer can never stall supervision. They
  are thus *best-effort*; `Manager::status()` (which carries `dropped_events`)
  remains the authoritative state query.
- **Build output honours the policy.** Build pipe readers emit `Output` events
  with `send().await` under `Lossless` (back-pressuring the build) or
  `try_send` under `DropWhenFull` (counted in `dropped_events`). They hold a
  weak sink, so an orphaned build cannot keep the stream open.
- **Clean close.** Only the actor holds the strong `EventSink`, so when the
  actor task ends, the channel closes and the consumer's `recv()` returns
  `None`.
- **Exactly one exit event per process end.** `terminate_process` (solicited
  stop) and `handle_process_exit` (unsolicited exit) are mutually exclusive by
  the take-handle-first invariant (§7/§10), so neither double-emits. A
  spawn/pre-hook failure (`mark_failed`) emits `UnitStateChanged(→Failed)` but
  **no** `ProcessExited` — no process ran.
- **`seq` is monotonic; gaps mean drops.** `seq` is allocated per emit attempt,
  so a gap signals a dropped event; `StatusSnapshot::dropped_events` accounts
  for the total.
- **Ordering.** Lifecycle events arrive in the order the actor emitted them; a
  build's output chunks in read order, all before the state change that
  follows the build.

### Process log files

```rust
pub struct ProcessLogs { pub dir: PathBuf, pub max_bytes: u64, pub keep: usize }
// ProcessLogs::new(dir): 10 MiB, keep 2
```

Each exclusive unit writes `<dir>/<encore_log_files::file_name(unit)>`; both
streams share it, interleaved in read order, and restarts and later instances
append to it. An instance of a unit whose instances overlap writes a file of
its own, `instance_log_name(unit, id)` (`<unit>#<id>`), so that two running
side by side are not interleaved. Lifecycle commands
(`ExecStartPre`, `ExecStop`, …) write to it too. One line per record, the
format kubelet writes for containerd and CRI-O:

```text
2016-10-06T00:17:09.669794202Z stdout F hello
2016-10-06T00:17:09.669794202Z stderr P <first 64 KiB of a longer line>
```

The timestamp is the read time (RFC 3339, UTC, nanoseconds). `F` is a full
line, including the unterminated rest of a stream that ended (a `P` there would
be joined with the next incarnation's first line); `P` a piece of a line split
at `MAX_LINE` (64 KiB). A `\r` before the `\n` is dropped. The manager
writes nothing else to the file; a log collector follows it with
`encore_log_files::Follower`.

- **File names.** Bytes outside `[a-z0-9_.-]`, a leading `.`, and the first
  byte of a Windows device name (`con`, `nul`, `com1`, …) are escaped as `%XX`,
  and the empty name is `%.log`, so any unit name (`frontend:web`, `Api`, `../x`) is one safe, distinct file
  name; `encore_log_files::unit_name` inverts it.
- **Writing.** File I/O runs on one writer thread per manager, never on an
  async worker, through each unit's `encore_log_files::Writer`. A pipe's pump
  splits each read into lines and queues them as one batch on a bounded
  channel (`WRITE_QUEUE` batches); the writer writes a batch in a single
  `write` as soon as it takes it, so a line is visible right after its newline
  was read. Nothing is buffered across reads.
- **Rotation.** Before a line would take the file past `max_bytes`, it is
  renamed to the next rotation number (`.1`, `.2`, …, the highest the newest;
  `encore_log_files::rotated_path`), the rotated files past the newest `keep`
  are removed, and a new one is created — rename-based, so a reader following
  the file's identity sees it, and numbered, so a reader sees whether it
  missed a file. A line is never split across files.
- **Torn lines.** A write that failed midway may leave a prefix of a line;
  the next write starts on a new line, after a restart or in a later run too
  (a file opened ending mid-line is torn), so the tear damages that line only.
- **Never blocking.** A reader never back-pressures a process: it reads the
  file at its own pace. A pump never waits on the writer: when the queue is
  full it drops the batch. A dropped batch, or a failed open or write, counts
  its lines in `StatusSnapshot::dropped_log_lines` and logs the first failure
  in a row; the pipe keeps draining. A failed rotation loses nothing; the file
  grows until one succeeds.
- **Lifetime.** File pumps drain until EOF, even after the actor is gone. The
  writer thread ends once the actor and every pump are gone. `drain_logs`, on
  the way out, waits up to its timeout for the pumps to end, then for the
  writer to write what they queued; lines still unwritten count as dropped.

---

## 17. Future work

In rough priority order:

- **Liveness probes** — readiness is checked once per start; a unit that stops
  serving later is not noticed until it exits.
- **Stopping independent units at once** — a stop goes through its units one
  after the other, in dependency order. Units with no ordering between them
  could go down together, as they already do on `shutdown`.
- **Executor-reported readiness** — the probes are a TCP connect and an HTTP
  `GET`; a "ready" reported by the executor would serve units a port doesn't
  describe.
- **Dependency-aware reload propagation** — when a unit changes, optionally
  restart units that depend on it.
- **Parallel start** of independent dependency branches.
- **An `enabled`/`available` split** if "installed but not wanted" becomes a real
  need.
- The deferred systemd features from §1 (timers, watchdogs, resource limits, …).
```
