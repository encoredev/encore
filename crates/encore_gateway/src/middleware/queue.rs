//! The queue `complete` hooks are called from, off the request path.
//!
//! A request is done when pingora logs it, and whatever a Middleware does
//! with a finished request — billing it, logging it — must not hold up the
//! next one on that connection. So a finished request's [`Completed`] events
//! are queued, and one worker task calls the hooks. The queue is bounded: a
//! Middleware that cannot keep up loses events, counted, rather than the
//! gateway its memory.
//!
//! A request's `on_finish` calls go through the queue behind its
//! `on_complete`s, so a binding drops its per-request state only after the
//! last hook that could need it. When the request's events cannot be queued,
//! they are called at once instead, from the request path: a binding must
//! never be left holding state for a request it will hear no more of.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};

use super::chain::Entry;
use super::panic_message;
use super::view::{Completed, RequestId};

/// The queue of `complete` hooks.
///
/// Clones share the queue. Several chains may share one, as the gateways of
/// one container may.
#[derive(Clone)]
pub struct CompleteQueue {
    inner: Arc<Inner>,
}

struct Inner {
    tx: mpsc::Sender<Job>,
    /// How many `Completed` events were dropped, the queue being full or
    /// shut down.
    dropped: AtomicU64,
    /// Set once shutting down has begun: what comes after is dropped, so
    /// draining ends.
    closed: AtomicBool,
}

pub(super) enum Job {
    /// A finished request's hooks.
    Request {
        id: RequestId,
        complete: Vec<(Arc<Entry>, Completed)>,
        /// Called after every `on_complete`, each with whether it was called
        /// before them.
        finish: Vec<(Arc<Entry>, bool)>,
    },
    /// Answered once every job before it is done.
    Flush(oneshot::Sender<()>),
}

impl CompleteQueue {
    /// Room for a burst of finished requests, at a few hundred bytes each.
    pub const DEFAULT_CAPACITY: usize = 4096;

    /// How many requests' events one worker takes from the queue at a time.
    const BATCH: usize = 64;

    /// Starts the queue, with its worker on `handle`, holding up to
    /// `capacity` finished requests.
    pub fn start(handle: &tokio::runtime::Handle, capacity: usize) -> Self {
        let (tx, rx) = mpsc::channel(capacity.max(1));
        handle.spawn(work(rx));
        CompleteQueue {
            inner: Arc::new(Inner {
                tx,
                dropped: AtomicU64::new(0),
                closed: AtomicBool::new(false),
            }),
        }
    }

    /// How many `Completed` events have been dropped since the queue
    /// started, for metrics and logs.
    pub fn dropped(&self) -> u64 {
        self.inner.dropped.load(Ordering::Relaxed)
    }

    /// Queues a finished request's hooks, or, when it cannot, counts its
    /// events dropped and calls now the `on_finish`es of the Middleware
    /// called before: one whose only call would have been `on_complete` is
    /// owed none.
    pub(super) fn push(
        &self,
        id: RequestId,
        complete: Vec<(Arc<Entry>, Completed)>,
        finish: Vec<(Arc<Entry>, bool)>,
    ) {
        let job = Job::Request {
            id,
            complete,
            finish,
        };
        let refused = if self.inner.closed.load(Ordering::Acquire) {
            job
        } else {
            match self.inner.tx.try_send(job) {
                Ok(()) => return,
                Err(
                    mpsc::error::TrySendError::Full(job) | mpsc::error::TrySendError::Closed(job),
                ) => job,
            }
        };
        let Job::Request {
            id,
            complete,
            finish,
        } = refused
        else {
            return;
        };
        let dropped = complete.len() as u64;
        let before = self.inner.dropped.fetch_add(dropped, Ordering::Relaxed);
        let total = before + dropped;
        // Each time the count passes a power of two, so a queue that stays
        // full is heard of without a line per request.
        if dropped > 0 && before.checked_ilog2() != total.checked_ilog2() {
            tracing::warn!(
                dropped = total,
                "middleware complete hooks are not keeping up; finished requests' events \
                 are dropped from their queue"
            );
        }
        for (entry, called) in finish {
            if called {
                entry.finish(id);
            }
        }
    }

    /// Stops taking finished requests and waits, up to `timeout`, for those
    /// queued to be handed over. Whether they all were.
    pub async fn shutdown(&self, timeout: Duration) -> bool {
        self.inner.closed.store(true, Ordering::Release);
        let (done, flushed) = oneshot::channel();
        let drained =
            async { self.inner.tx.send(Job::Flush(done)).await.is_ok() && flushed.await.is_ok() };
        tokio::time::timeout(timeout, drained)
            .await
            .unwrap_or(false)
    }
}

/// Calls the queued hooks until every sender is gone.
async fn work(mut rx: mpsc::Receiver<Job>) {
    let mut batch = Vec::with_capacity(CompleteQueue::BATCH);
    while rx.recv_many(&mut batch, CompleteQueue::BATCH).await > 0 {
        for job in batch.drain(..) {
            match job {
                Job::Request {
                    id,
                    complete,
                    finish,
                } => {
                    for (entry, done) in complete {
                        let called =
                            catch_unwind(AssertUnwindSafe(|| entry.handler.on_complete(&done)));
                        if let Err(panic) = called {
                            tracing::error!(
                                middleware = %entry.name,
                                request_id = id.0,
                                error = %panic_message(panic),
                                "middleware complete hook panicked"
                            );
                        }
                    }
                    for (entry, _) in finish {
                        entry.finish(id);
                    }
                }
                Job::Flush(done) => _ = done.send(()),
            }
        }
    }
}
