//! Sinks: where collected records go. Each runs as one task fed by a bounded
//! queue of batches; a full queue drops the batch for that sink alone, so a
//! slow sink holds up neither reading nor its siblings.

mod console;
mod otlp;

pub use console::ConsoleSink;
pub use otlp::{OtlpSink, log_record};

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::entry::Entry;
use crate::stats::{SinkCounter, add};

/// A destination of collected records, written batch by batch.
#[async_trait]
pub trait Sink: Send {
    /// Names the sink in [`Stats`](crate::Stats).
    fn name(&self) -> &str;

    /// Take `entries`, in the order read. Returns how many were dropped.
    async fn write(&mut self, entries: &[Entry]) -> u64;

    /// Push out what the sink buffers. Called every flush interval and once
    /// the last batch is written. Returns how many were dropped.
    async fn flush(&mut self) -> u64 {
        0
    }
}

/// What a sink's queue carries.
enum Msg {
    Batch(Arc<[Entry]>),
    /// Flush, then signal: everything queued before is written.
    Barrier(oneshot::Sender<()>),
}

/// The collector's end of a sink's queue.
pub(crate) struct SinkTx {
    tx: mpsc::Sender<Msg>,
    counter: Arc<SinkCounter>,
    /// The last batch was dropped.
    dropping: AtomicBool,
}

impl SinkTx {
    /// Queue `batch` without waiting; a full queue drops it.
    pub(crate) fn send(&self, batch: &Arc<[Entry]>) {
        match self.tx.try_send(Msg::Batch(batch.clone())) {
            Ok(()) => {
                if self.dropping.swap(false, Ordering::Relaxed) {
                    tracing::info!(sink = self.counter.name, "log sink keeping up again");
                }
            }
            Err(_) => {
                add(&self.counter.dropped, batch.len() as u64);
                if !self.dropping.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        sink = self.counter.name,
                        "log sink queue full; dropping records"
                    );
                }
            }
        }
    }

    /// Queue a barrier without waiting: the receiver gets a value once the
    /// sink has written and flushed what was queued before it. `None` when the
    /// queue is full.
    pub(crate) fn barrier(&self) -> Option<oneshot::Receiver<()>> {
        let (tx, rx) = oneshot::channel();
        self.tx.try_send(Msg::Barrier(tx)).ok().map(|()| rx)
    }
}

/// Run `sink` on its own task, queueing up to `queue` batches and flushing
/// it every `flush_interval`. The task ends once the [`SinkTx`] is dropped and
/// the queue written.
pub(crate) fn spawn(
    mut sink: Box<dyn Sink>,
    queue: usize,
    flush_interval: Duration,
) -> (SinkTx, Arc<SinkCounter>, JoinHandle<()>) {
    let counter = Arc::new(SinkCounter {
        name: sink.name().to_owned(),
        dropped: Default::default(),
    });
    let (tx, mut rx) = mpsc::channel::<Msg>(queue.max(1));
    let task = tokio::spawn({
        let counter = counter.clone();
        async move {
            let start = tokio::time::Instant::now() + flush_interval;
            let mut ticker = tokio::time::interval_at(start, flush_interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    msg = rx.recv() => match msg {
                        Some(Msg::Batch(batch)) => add(&counter.dropped, sink.write(&batch).await),
                        Some(Msg::Barrier(done)) => {
                            add(&counter.dropped, sink.flush().await);
                            let _ = done.send(());
                        }
                        None => break,
                    },
                    _ = ticker.tick() => add(&counter.dropped, sink.flush().await),
                }
            }
            add(&counter.dropped, sink.flush().await);
        }
    });
    let tx = SinkTx {
        tx,
        counter: counter.clone(),
        dropping: AtomicBool::new(false),
    };
    (tx, counter, task)
}
