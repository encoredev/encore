//! The supervisor-wide event stream.
//!
//! The manager forwards unit state changes, readiness and process exits, and
//! the output of units' build steps, into **one** async stream of
//! [`SupervisorEvent`]s, read from a single `tokio::sync::mpsc::Receiver` (see
//! [`crate::Manager::with_events`]). A process's own output never goes this
//! way: the manager writes it to [process log files](crate::process_logs). A
//! build step's output is not the unit's, and comes as
//! [`SupervisorEvent::Output`].
//!
//! ```text
//!  build A stdout ┐
//!  build A stderr ├──▶ EventSink (seq + policy) ──▶ mpsc ──▶ consumer
//!  build B stdout ┤
//!  build B stderr ┘    + UnitStateChanged / UnitReady / ProcessExited from the actor
//! ```
//!
//! ## Delivery semantics
//!
//! - **Lifecycle events** ([`SupervisorEvent::UnitStateChanged`],
//!   [`SupervisorEvent::UnitReady`], [`SupervisorEvent::ProcessExited`]) are
//!   emitted by the manager actor with a non-blocking `try_send`, so a slow
//!   consumer can never stall supervision.
//!   They are therefore *best-effort*: under sustained backpressure one may be
//!   dropped. [`crate::Manager::status`] is always the authoritative state query.
//! - **Output events** ([`SupervisorEvent::Output`]) are emitted by per-pipe
//!   reader tasks and honour the configured [`OutputBackpressure`]:
//!   [`Lossless`](OutputBackpressure::Lossless) awaits a free slot (which
//!   back-pressures that pipe and can ultimately block the child's writes), while
//!   [`DropWhenFull`](OutputBackpressure::DropWhenFull) drops the chunk and bumps
//!   the dropped counter.
//! - **`seq`** is a single monotonic counter across all event kinds. It is
//!   allocated per emit *attempt*, so a gap in the sequence means an event was
//!   dropped; the count is available via [`crate::StatusSnapshot::dropped_events`].
//! - **Ordering**: within one pipe, byte chunks arrive in read order. Across
//!   different pipes/units, and between output and lifecycle events, order is
//!   "as the supervisor observed it" — sort by `timestamp` if a global order is
//!   needed.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::SystemTime;

use tokio::sync::mpsc;

use crate::process_logs::ProcessLogs;
use crate::state::{ExitInfo, ExitReason, InstanceId, UnitState};
use crate::unit::UnitName;

/// A single event observed by the supervisor: a build step's output, a unit
/// state transition, a unit turning ready, or a process exit. All variants
/// carry a monotonic `seq`, the `unit` and the `instance` of it they concern,
/// the config `generation` in effect, and a `timestamp`.
#[derive(Debug, Clone)]
pub enum SupervisorEvent {
    Output(OutputEvent),
    UnitStateChanged(UnitStateChanged),
    UnitReady(UnitReadyEvent),
    ProcessExited(ProcessExitedEvent),
}

impl SupervisorEvent {
    /// The monotonic sequence number assigned when the event was emitted.
    pub fn seq(&self) -> u64 {
        match self {
            SupervisorEvent::Output(e) => e.seq,
            SupervisorEvent::UnitStateChanged(e) => e.seq,
            SupervisorEvent::UnitReady(e) => e.seq,
            SupervisorEvent::ProcessExited(e) => e.seq,
        }
    }

    /// The unit the event concerns.
    pub fn unit(&self) -> &UnitName {
        match self {
            SupervisorEvent::Output(e) => &e.unit,
            SupervisorEvent::UnitStateChanged(e) => &e.unit,
            SupervisorEvent::UnitReady(e) => &e.unit,
            SupervisorEvent::ProcessExited(e) => &e.unit,
        }
    }

    /// The instance of the unit the event concerns.
    pub fn instance(&self) -> InstanceId {
        match self {
            SupervisorEvent::Output(e) => e.instance,
            SupervisorEvent::UnitStateChanged(e) => e.instance,
            SupervisorEvent::UnitReady(e) => e.instance,
            SupervisorEvent::ProcessExited(e) => e.instance,
        }
    }
}

/// Which of a build step's two output streams a chunk came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

/// A chunk of bytes read from the stdout or stderr of a unit's build step (see
/// [`Unit::exec_build`](crate::Unit::exec_build)). Chunks are raw and not
/// line-aligned; a consumer that wants lines must reassemble them.
#[derive(Debug, Clone)]
pub struct OutputEvent {
    pub seq: u64,
    pub unit: UnitName,
    /// The instance whose build step it is.
    pub instance: InstanceId,
    /// The config generation the producing process was spawned under.
    pub generation: u64,
    pub stream: OutputStream,
    pub bytes: bytes::Bytes,
    pub timestamp: SystemTime,
}

/// An instance of a unit changed lifecycle state from `old` to `new`. For an
/// exclusive unit, whose instances never overlap, these read as the unit's own
/// transitions; a new instance begins from [`Inactive`](UnitState::Inactive).
#[derive(Debug, Clone)]
pub struct UnitStateChanged {
    pub seq: u64,
    pub unit: UnitName,
    pub instance: InstanceId,
    pub generation: u64,
    pub old: UnitState,
    pub new: UnitState,
    /// Why the unit is starting, while it is on its way up
    /// ([`Building`](UnitState::Building) or [`Starting`](UnitState::Starting))
    /// and whoever began the start said (see
    /// [`Manager::start_because`](crate::Manager::start_because)).
    pub cause: Option<Arc<str>>,
    /// How the unit came to fail, when `new` is [`Failed`](UnitState::Failed).
    pub exit: Option<ExitInfo>,
    pub timestamp: SystemTime,
}

/// A started unit passed its readiness probe, or, having none, started.
///
/// Emitted once per start. The unit stays ready until it stops, which its
/// `UnitStateChanged` and `ProcessExited` events report.
#[derive(Debug, Clone)]
pub struct UnitReadyEvent {
    pub seq: u64,
    pub unit: UnitName,
    pub instance: InstanceId,
    pub generation: u64,
    pub timestamp: SystemTime,
}

/// A unit's main process ended.
#[derive(Debug, Clone)]
pub struct ProcessExitedEvent {
    pub seq: u64,
    pub unit: UnitName,
    pub instance: InstanceId,
    pub generation: u64,
    /// The exit code, or `None` if killed by a signal. Use `reason` to
    /// disambiguate.
    pub status: Option<i32>,
    pub reason: ExitReason,
    pub timestamp: SystemTime,
}

/// What to do with a chunk of build output when the event channel is full.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputBackpressure {
    /// Drop the chunk and count it. Never stalls a supervised process. The right
    /// default for long-running services and general supervision.
    #[default]
    DropWhenFull,
    /// Block the pipe reader until the consumer catches up — output is never
    /// lost, but a stalled consumer back-pressures the pipe and can eventually
    /// block the child's writes. Good for tests and one-shot command graphs.
    Lossless,
}

/// Where process output goes, and tuning for the event stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupervisorConfig {
    /// The process log files every unit's output is written to.
    pub process_logs: ProcessLogs,
    /// Capacity of the event channel. Larger buffers tolerate burstier
    /// consumers before dropping (under `DropWhenFull`) or blocking (under
    /// `Lossless`).
    pub event_buffer: usize,
    /// Applies to build output.
    pub output_backpressure: OutputBackpressure,
}

impl SupervisorConfig {
    /// Output to `process_logs`, 1024 events buffered, and build output
    /// dropped when they are full.
    pub fn new(process_logs: ProcessLogs) -> Self {
        SupervisorConfig {
            process_logs,
            event_buffer: 1024,
            output_backpressure: OutputBackpressure::DropWhenFull,
        }
    }
}

/// The shared producer half of the event stream. Cloneable; the manager actor
/// holds the strong reference and pipe readers hold [`WeakEventSink`]s, so the
/// channel closes once the actor is gone (see the module docs).
#[derive(Clone)]
pub(crate) struct EventSink {
    inner: Arc<EventSinkInner>,
}

struct EventSinkInner {
    tx: mpsc::Sender<SupervisorEvent>,
    seq: AtomicU64,
    dropped: AtomicU64,
    backpressure: OutputBackpressure,
}

impl EventSink {
    /// Create a sink and its receiver. The receiver is the single consumer of
    /// the stream.
    pub(crate) fn new(
        buffer: usize,
        backpressure: OutputBackpressure,
    ) -> (EventSink, mpsc::Receiver<SupervisorEvent>) {
        // A zero-capacity mpsc is illegal; clamp to at least one slot.
        let (tx, rx) = mpsc::channel(buffer.max(1));
        let sink = EventSink {
            inner: Arc::new(EventSinkInner {
                tx,
                seq: AtomicU64::new(0),
                dropped: AtomicU64::new(0),
                backpressure,
            }),
        };
        (sink, rx)
    }

    /// Allocate the next monotonic sequence number.
    pub(crate) fn next_seq(&self) -> u64 {
        self.inner.seq.fetch_add(1, Ordering::Relaxed)
    }

    /// Emit a lifecycle event without ever blocking the caller. On a full or
    /// closed channel the event is dropped and counted — callers (the actor)
    /// must not stall on a slow consumer.
    pub(crate) fn emit_lifecycle(&self, event: SupervisorEvent) {
        if self.inner.tx.try_send(event).is_err() {
            self.inner.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Emit an output event according to the configured backpressure policy.
    /// Called from per-pipe reader tasks, where blocking is acceptable under
    /// [`OutputBackpressure::Lossless`].
    pub(crate) async fn emit_output(&self, event: SupervisorEvent) {
        match self.inner.backpressure {
            OutputBackpressure::Lossless => {
                // A send error means the consumer is gone; nothing to count.
                let _ = self.inner.tx.send(event).await;
            }
            OutputBackpressure::DropWhenFull => {
                if self.inner.tx.try_send(event).is_err() {
                    self.inner.dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    /// Total number of events dropped so far (lifecycle `try_send` failures plus
    /// `DropWhenFull` output drops).
    pub(crate) fn dropped(&self) -> u64 {
        self.inner.dropped.load(Ordering::Relaxed)
    }

    /// A weak handle for pipe readers, so an orphaned child can't keep the event
    /// channel (and thus the consumer) alive past the actor.
    pub(crate) fn weak(&self) -> WeakEventSink {
        WeakEventSink {
            inner: Arc::downgrade(&self.inner),
        }
    }
}

/// A weak reference to an [`EventSink`], upgraded per chunk by pipe readers.
#[derive(Clone)]
pub(crate) struct WeakEventSink {
    inner: Weak<EventSinkInner>,
}

impl WeakEventSink {
    /// Upgrade to a usable sink, or `None` if the actor (and its strong sink)
    /// has gone away.
    pub(crate) fn upgrade(&self) -> Option<EventSink> {
        self.inner.upgrade().map(|inner| EventSink { inner })
    }
}
