# 0001 — Shutdown coordination bindings

## Context

Because Encore v2 lets services bring their own HTTP servers and frameworks,
the host application and the Encore SDK must coordinate to guarantee a graceful
shutdown — draining in-flight requests and Pub/Sub handlers before closing
infrastructure pools and flushing buffered telemetry.

## Decision

The SDK core hosts the shutdown controller, which owns cleanup deadlines,
coordination with the host application, and phase state exposed to every
language FFI binding:

```rust
// Begins a shutdown so a host application can coordinate with the Encore SDK.
// Returns immediately; callers can await phases below.
// A non-cooperative shutdown tells the Encore runtime it is safe to clean up immediately.
pub fn begin(&self, cooperative: bool);

// Once shutdown has begun, it cycles through `ShutdownPhase`.
// If cooperative (`begin(true)`), the Encore runtime awaits `mark_application_drained`
// before entering `ShutdownPhase::Cleanup`.
pub enum ShutdownPhase {
    NotStarted,
    Started,
    Cleanup,
    Completed,
}

pub fn phase(&self) -> ShutdownPhase;
pub fn mark_application_drained(&self);

pub async fn started(&self) -> Result<ShutdownState, ShutdownError>;
pub async fn cleanup(&self) -> Result<ShutdownState, ShutdownError>;
pub async fn completed(&self) -> Result<ShutdownResult, ShutdownError>;

// Immediately transitions a started shutdown into `ShutdownPhase::Cleanup`.
pub fn force_cleanup(&self) -> Result<(), ShutdownError>;

pub struct ShutdownState {
    pub phase: ShutdownPhase,
    pub result: Option<ShutdownResult>,
}

pub enum ShutdownResult {
    Success,
    // The Encore runtime was unable to clean up its resources within the grace period.
    // Cleanup continues for as long as the Encore runtime is alive.
    Timeout,
    // The cleanup task panicked or was cancelled.
    Failed,
}

pub fn state(&self) -> ShutdownState;
```

### Shutdown sequence

The application calls `begin`, which returns immediately, and awaits
`completed()` for a finished shutdown. If coordinated (`begin(true)`), the
Encore runtime waits for `mark_application_drained()` before starting resource
cleanup. Calling `begin` starts a configurable grace deadline (default 5s). If
the deadline expires first, the result is recorded as `ShutdownResult::Timeout`,
remaining drain waiting is skipped, and resource cleanup proceeds without
forcefully cancelling application tasks or message handlers.

```text
Close & Drain Pub/Sub
    ↓
If cooperative: Await application cleanup
    ↓
Close resource clients concurrently:
    ├─ Close SQL pools/connections
    ├─ Close Redis pools/connections
    └─ Drain & close object storage clients
    ↓
Collect & export final Metrics
    ↓
Send buffered trace events and stop reporting
```

#### A server that drains first

A gateway program that owns the container's external port drains before the
rest of shutdown: from the first signal its healthz fails while it keeps
serving so load balancers stop routing to the container. It holds the shutdown
sequence (and deadline) until its drain finishes — either when the drain budget
expires or on a second signal calling `force_cleanup()` (the first call ends
the drain; a subsequent one forces cleanup). The phase stays `NotStarted`
meanwhile.

### Ownership and forced cleanup

The controller calls explicit SQL, Redis, and object manager `shutdown()`
methods concurrently, then exports metrics and flushes telemetry. Managers own
the mechanics; the controller owns phase ordering. Resource handles share an
internal lifecycle with their manager: closing it atomically rejects new
registrations, releases registered resources even when application handles
survive, and cancels and joins owned tasks. Repeating shutdown is safe.

In cooperative shutdown, application work (including streams and transactions)
finishes before cleanup. At the deadline or after `force_cleanup()`, resource
I/O is cancelled even if application handlers have not returned, without
terminating the host's own tasks. A recorded timeout remains a timeout, and
`completed()` still waits for manager cleanup and telemetry.

- **SQL** drops pools and cancels/joins connection drivers, the proxy listener,
  and accepted proxy connections. Checked-out connections lose their database
  session; new queries and transactions report a closed connection. Low-level
  `Pool::acquire()` retains its `tokio_postgres::Error` return type and reports
  a timeout on a closed pool.
- **Redis** releases pooled connections (including checked-out handles),
  cancels dedicated blocking calls, and drops subscription streams. Retained
  clients reject operations; the in-process miniredis server and its
  maintenance task also stop.
- **Object storage** cancels owned provider operations and initialization,
  drops response bodies even if streams are retained without polling, and
  releases provider clients. Interrupted downloads/lists emit a shutdown error
  (buffered downloads never report a partial body as success). Redis
  subscription streams end normally on shutdown.

Provider limits: `bb8` has no close API so internal retry/reaper timers may
linger until expiry or drop (they cannot open new connections and expected
shutdown errors are not logged); dropping the final `redis-rs` multiplexed
client aborts its driver without a join API; HTTP provider pools release on
drop; best-effort S3 multipart-abort requests may outlive `completed()`;
cancelling local I/O cannot undo a request already accepted remotely; and
clients constructed manually from a raw connection URL are outside manager
ownership.

Example in standalone Python:

```python
from encore import shutdown

async def main():
    shutdown.begin(cooperative=True)
    await application_cleanup()
    shutdown.mark_application_drained()
    result = await shutdown.completed()
    return result.code()
```

### Signals

The app owns its server, but without a signal handler `SIGTERM` kills the
process before buffered telemetry is flushed. Outside tests, each SDK therefore
wires `SIGTERM` and `SIGINT` to run shutdown:

- **Rust** installs the handler when the runtime initializes, starting shutdown
  and exiting once complete. A server calls `encore::shutdown::signal()` (making
  shutdown cooperative) and `encore::shutdown::drained()` once stopped.
- **Go** installs the handler on runtime initialization. Apps register server
  drains via `shutdown.OnShutdown` (`sdk.encore.dev/v2/shutdown`): resources
  close once every drain returns or the deadline cancels the drain context.
  Without a drain, in-flight requests keep infrastructure open until the
  deadline.
- **TypeScript** installs `process` listeners on runtime initialization (exiting
  with `process.exitCode` if timely, else `1`). Because Node processes compose
  many independent parts, apps take *holds* (`hold()` returning a `Disposable`,
  `waitUntil(promise)`, `onShutdown(callback)`) from `@encore.dev/sdk/shutdown`,
  marking the app drained once all holds release. Shutdown always begins
  cooperatively (with no holds, drained immediately). A second `SIGINT` more
  than a second after the first forces cleanup. Apps with their own signal
  listeners and no holds (such as NestJS `enableShutdownHooks()`) are held for
  until they re-raise, call `process.exit` (finishing synchronously in
  `process.on('exit')`), or empty their event loop. The API framework handles
  signals natively while still waiting on SDK holds.
- **Python** leaves signals to the host server, runs a non-cooperative shutdown
  at interpreter exit, and installs a `SIGTERM` handler when none is set so
  exit hooks run (exiting `0` on success, `1` on timeout/failure).
