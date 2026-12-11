//! The hub: where a run's output goes once no client owns it.
//!
//! A run reports what it does as one stream of [`RunMessage`]s. The hub is that
//! stream's only reader. It writes each message to the app's telemetry store
//! and folds it into the app's [`StateDoc`], and that is all it does with it:
//! nothing is queued for anyone. A client that wants the stream reads the store
//! from its own cursor, as fast or as slowly as it likes, and waits on the
//! store when it has caught up.
//!
//! The few messages that only refresh figures — a resource sample, a bucket's
//! object count — are not history and are not stored. They update the state,
//! and whoever is watching at that moment is handed them through a small
//! broadcast; a watcher that falls behind simply misses some, and the next one
//! says the same thing more recently.

use std::sync::{Arc, Mutex};

use encore_run_model::Correlator;
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;
use tonic::Status;

use super::codec;
use super::state::StateDoc;
use super::usage::Usage;
use crate::daemon::pb::RunMessage;
use crate::daemon::run;
use crate::daemon::trace::TraceStore;

/// How many messages are written to the store in one transaction, at most.
/// The run's output channel holds fewer than this, so in practice a batch is
/// whatever had arrived by the time the last one was written.
const MAX_BATCH: usize = 512;

/// How many refresh messages a watcher may fall behind by before it starts
/// missing them.
const REFRESH_BUFFER: usize = 32;

/// See the module docs.
pub struct Hub {
    store: TraceStore,
    /// The checkout whose run this is: what its records are tagged with.
    workspace: String,
    state: Mutex<StateDoc>,
    /// Counts the times the state has been folded into. Something waiting for
    /// the state to change waits on this, not on the store: the store hears
    /// of a message a moment before the state has taken it in.
    folded: tokio::sync::watch::Sender<u64>,
    /// Counts the run's fences ([`run::is_fence`]) folded: each once all that
    /// came before it in the output is.
    fences: tokio::sync::watch::Sender<u64>,
    refresh: broadcast::Sender<RunMessage>,
    /// Cancelled once the run's output has ended and all of it is stored.
    done: CancellationToken,
}

impl Hub {
    /// Starts a hub reading `output`, the output of a run of the checkout
    /// `workspace`, into `store`.
    /// `usage` notes what the run tells product telemetry (see [`Usage`]):
    /// `None` for a run that tells it nothing.
    pub fn spawn(
        store: TraceStore,
        workspace: String,
        output: mpsc::Receiver<Result<RunMessage, Status>>,
        usage: Option<Usage>,
    ) -> Arc<Self> {
        let mut state = StateDoc::default();
        state.cursor = store.cursor();
        let hub = Arc::new(Self {
            store,
            workspace,
            state: Mutex::new(state),
            folded: tokio::sync::watch::Sender::new(0),
            fences: tokio::sync::watch::Sender::new(0),
            refresh: broadcast::Sender::new(REFRESH_BUFFER),
            done: CancellationToken::new(),
        });
        tokio::spawn(pump(hub.clone(), output, usage));
        hub
    }

    /// The store the run's output is written to.
    pub fn store(&self) -> &TraceStore {
        &self.store
    }

    /// The checkout whose run this is.
    pub fn workspace(&self) -> &str {
        &self.workspace
    }

    /// The app's state as of now. Its cursor is where to follow from.
    pub fn state(&self) -> StateDoc {
        self.state.lock().expect("hub state poisoned").clone()
    }

    /// Reads something off the state without copying all of it.
    pub fn with_state<T>(&self, read: impl FnOnce(&StateDoc) -> T) -> T {
        read(&self.state.lock().expect("hub state poisoned"))
    }

    /// Resolves whenever the state has changed.
    pub fn changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.folded.subscribe()
    }

    /// Returns once the state has taken in all the run reported before its
    /// fence `fence` ([`RunControl::sync`]), or once the run's output has
    /// ended. At once for 0.
    ///
    /// [`RunControl::sync`]: crate::daemon::run::RunControl::sync
    pub async fn fenced(&self, fence: u64) {
        let mut fences = self.fences.subscribe();
        tokio::select! {
            _ = async { fences.wait_for(|folded| *folded >= fence).await.map(|_| ()) } => {}
            _ = self.done.cancelled() => {}
        }
    }

    /// The messages that are not stored, as they come: resource samples and
    /// refreshed infra figures.
    pub fn refreshes(&self) -> broadcast::Receiver<RunMessage> {
        self.refresh.subscribe()
    }

    /// Cancelled once the run has ended and everything it reported is in the
    /// store.
    pub fn done(&self) -> &CancellationToken {
        &self.done
    }
}

/// Reads the run's output until it ends.
async fn pump(
    hub: Arc<Hub>,
    mut output: mpsc::Receiver<Result<RunMessage, Status>>,
    mut usage: Option<Usage>,
) {
    // Attributes each message to its entry, so that a request and everything
    // it caused can be read back with one query.
    let mut correlator = Correlator::new();
    let mut batch = Vec::with_capacity(MAX_BATCH);
    loop {
        batch.clear();
        if output.recv_many(&mut batch, MAX_BATCH).await == 0 {
            break;
        }

        let mut rows = Vec::new();
        // The batch from its first stored message on, in order, each with
        // whether it is stored. A stored message is folded in once it is
        // written, and what comes after it waits for it: a refresh folded in
        // ahead of it would be folded under it.
        let mut held: Vec<(RunMessage, bool)> = Vec::new();
        // The state as it will be with the held messages folded in: what a
        // message only refreshes or not is a question about the state as of
        // the message before it, not as of before the batch.
        let mut projected: Option<StateDoc> = None;
        // The fences in the batch: folded with what came before them.
        let mut fences = 0;
        for msg in batch.drain(..).filter_map(Result::ok) {
            if run::is_fence(&msg) {
                fences += 1;
                continue;
            }
            // Followed whether telemetry is on or not, in memory: a run that
            // starts before the daemon has read whether it is still has its
            // first service counted. Sending asks, of a snapshot, without
            // touching the file system.
            if let Some(usage) = usage.as_mut()
                && let Some(report) = usage.observe(&msg)
            {
                report.send();
            }
            let refresh = match &projected {
                Some(projected) => projected.is_refresh(&msg),
                None => hub.with_state(|state| state.is_refresh(&msg)),
            };
            if refresh && held.is_empty() {
                hub.state.lock().expect("hub state poisoned").apply(&msg);
                hub.folded.send_modify(|n| *n += 1);
                // Nobody watching is not an error.
                let _ = hub.refresh.send(msg);
                continue;
            }
            if !refresh {
                let entry = crate::run_ui::to_event(msg.clone())
                    .and_then(|event| correlator.push(&event).into_iter().next())
                    .map(|record| record.entry)
                    .unwrap_or_default();
                if let Some(row) = codec::encode(&msg, &hub.workspace, &entry) {
                    rows.push(row);
                }
            }
            projected
                .get_or_insert_with(|| hub.with_state(StateDoc::clone))
                .apply(&msg);
            held.push((msg, !refresh));
        }
        if held.is_empty() {
            fenced(&hub, fences);
            continue;
        }

        let store = hub.store.clone();
        let written = tokio::task::spawn_blocking(move || store.append_logs(&rows)).await;
        let cursor = match written {
            Ok(Ok(cursor)) => Some(cursor),
            // A history that can't be written is not worth stopping an app
            // over. The state still moves on; what was lost is the record.
            Ok(Err(err)) => {
                tracing::warn!(error = %err, "telemetry store: could not write the run's output");
                None
            }
            Err(err) => {
                tracing::warn!(error = %err, "telemetry store: write task failed");
                None
            }
        };
        {
            let mut state = hub.state.lock().expect("hub state poisoned");
            for (msg, _) in &held {
                state.apply(msg);
            }
            if let Some(cursor) = cursor {
                state.cursor = cursor;
            }
        }
        hub.folded.send_modify(|n| *n += 1);
        for (msg, stored) in held {
            if !stored {
                let _ = hub.refresh.send(msg);
            }
        }
        fenced(&hub, fences);
    }
    hub.done.cancel();
}

/// Counts `fences` more folded, once what came before them is.
fn fenced(hub: &Hub, fences: u64) {
    if fences > 0 {
        hub.fences.send_modify(|n| *n += fences);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::pb::{self, RunUnitState, run_message::Msg};
    use crate::daemon::trace::LogQuery;
    use std::time::Duration;

    /// A message timed `offset` ms from now: the store prunes what is older
    /// than it keeps.
    fn at(offset: u64, msg: Msg) -> Result<RunMessage, Status> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        Ok(RunMessage {
            ts_unix_ms: now + offset,
            msg: Some(msg),
        })
    }

    fn request_start(id: u64) -> Msg {
        Msg::RequestStarted(pb::RunRequestStarted {
            id,
            trace_id: format!("{id:08x}{:024x}", 1),
            span_id: format!("{id:016x}"),
            method: "GET".into(),
            path: "/orders".into(),
            service: "orders".into(),
            ..Default::default()
        })
    }

    fn log(span: u64, message: &str) -> Msg {
        Msg::Log(pb::RunLog {
            service: "orders".into(),
            level: pb::RunLogLevel::Info as i32,
            message: message.into(),
            span_id: format!("{span:016x}"),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn what_a_run_reports_is_stored_and_folded() {
        let store = TraceStore::in_memory().await.unwrap();
        let (tx, rx) = mpsc::channel(8);
        let hub = Hub::spawn(store.clone(), "default".into(), rx, None);

        tx.send(at(
            1,
            Msg::ServiceState(pb::RunServiceState {
                name: "orders".into(),
                state: RunUnitState::Active as i32,
                ..Default::default()
            }),
        ))
        .await
        .unwrap();
        tx.send(at(2, request_start(7))).await.unwrap();
        tx.send(at(3, log(7, "charging"))).await.unwrap();
        tx.send(at(4, Msg::Stats(pb::RunStats::default())))
            .await
            .unwrap();
        tx.send(at(5, Msg::Exit(pb::RunExit { code: 0 })))
            .await
            .unwrap();
        drop(tx);
        hub.done().cancelled().await;

        let rows = store.query_logs(&LogQuery::default()).unwrap();
        // The sample is not history.
        assert_eq!(rows.len(), 4);
        // The request and the line it logged are one entry.
        assert_eq!(rows[1].entry, "req/00000007");
        assert_eq!(rows[2].entry, "req/00000007");
        assert_eq!(rows[2].body, "charging");
        assert!(rows.iter().all(|row| row.workspace == "default"));

        let state = hub.state();
        assert_eq!(state.cursor, store.cursor());
        assert_eq!(state.exit, Some(0));
        assert!(state.service("orders").is_some());
    }

    /// A fence is passed once what the run reported before it is folded in,
    /// and is no history itself.
    #[tokio::test]
    async fn a_fence_is_passed_once_what_came_before_it_is_folded() {
        let store = TraceStore::in_memory().await.unwrap();
        let (tx, rx) = mpsc::channel(8);
        let hub = Hub::spawn(store.clone(), "default".into(), rx, None);

        // Queued with nothing in between for the hub to run in, so read as
        // one batch, which is written to the store before it is folded.
        tx.try_send(at(
            1,
            Msg::ServiceState(pb::RunServiceState {
                name: "orders".into(),
                state: RunUnitState::Active as i32,
                ..Default::default()
            }),
        ))
        .unwrap();
        tx.try_send(Ok(run::fence())).unwrap();
        hub.fenced(1).await;
        assert!(hub.with_state(|s| s.service("orders").is_some()));
        assert_eq!(store.query_logs(&LogQuery::default()).unwrap().len(), 1);

        // One not yet sent is not passed, until the output ends.
        let early = tokio::time::timeout(Duration::from_millis(50), hub.fenced(2)).await;
        assert!(early.is_err());
        drop(tx);
        hub.fenced(2).await;
    }

    fn objects(state: RunUnitState, endpoint: Option<&str>, summary: &str) -> Msg {
        Msg::InfraState(pb::RunInfraState {
            kind: pb::RunInfraKind::Objects as i32,
            state: state as i32,
            endpoint: endpoint.map(str::to_string),
            summary: summary.into(),
            ..Default::default()
        })
    }

    /// A hub whose state already has `known`, sent `batch` as one batch, run
    /// to the end. Returns the hub and how many rows it stored.
    async fn fold_one_batch(known: Msg, batch: Vec<Msg>) -> (Arc<Hub>, usize) {
        let store = TraceStore::in_memory().await.unwrap();
        let (tx, rx) = mpsc::channel(8);
        let hub = Hub::spawn(store.clone(), "default".into(), rx, None);
        hub.state.lock().unwrap().apply(&at(0, known).unwrap());
        // Queued with nothing in between for the hub to run in, so read as
        // one batch.
        for (i, msg) in batch.into_iter().enumerate() {
            tx.try_send(at(1 + i as u64, msg)).unwrap();
        }
        drop(tx);
        hub.done().cancelled().await;
        let rows = store.query_logs(&LogQuery::default()).unwrap().len();
        (hub, rows)
    }

    /// The object store, as the hub's state has it.
    fn objects_in(hub: &Hub) -> pb::RunInfraState {
        let mut state = pb::WorkspaceState::default();
        hub.state().fill(&mut state);
        state.infra[0].clone()
    }

    #[tokio::test]
    async fn a_message_in_a_batch_is_weighed_against_the_messages_before_it() {
        use RunUnitState::{Active, Failed};
        // The store fails and comes back, in one batch: coming back is
        // history, not a refresh of what was known before the batch.
        let (hub, rows) = fold_one_batch(
            objects(Active, None, ""),
            vec![objects(Failed, None, ""), objects(Active, None, "")],
        )
        .await;
        assert_eq!(rows, 2);
        assert_eq!(objects_in(&hub).state, Active as i32);
    }

    #[tokio::test]
    async fn a_refresh_is_folded_in_after_what_came_before_it() {
        use RunUnitState::Active;
        // The store moves, then reports a figure: the figure is the latest.
        let (hub, rows) = fold_one_batch(
            objects(Active, Some("127.0.0.1:1"), "1 obj"),
            vec![
                objects(Active, Some("127.0.0.1:2"), "2 objs"),
                objects(Active, None, "3 objs"),
            ],
        )
        .await;
        assert_eq!(rows, 1);
        let objects = objects_in(&hub);
        assert_eq!(objects.endpoint.as_deref(), Some("127.0.0.1:2"));
        assert_eq!(objects.summary, "3 objs");
    }

    #[tokio::test]
    async fn a_refresh_reaches_whoever_is_watching_and_nobody_else() {
        let store = TraceStore::in_memory().await.unwrap();
        let (tx, rx) = mpsc::channel(8);
        let hub = Hub::spawn(store.clone(), "default".into(), rx, None);
        let mut watching = hub.refreshes();

        let stats = pb::RunStats {
            units: vec![pb::RunUnitStats {
                name: "orders".into(),
                cpu_pct: 12.5,
                mem_bytes: 1024,
                ..Default::default()
            }],
            ..Default::default()
        };
        tx.send(at(1, Msg::Stats(stats.clone()))).await.unwrap();
        let got = watching.recv().await.unwrap();
        assert_eq!(got.msg, Some(Msg::Stats(stats)));
        assert!(store.query_logs(&LogQuery::default()).unwrap().is_empty());

        // A client that asks later still learns the latest figures.
        let mut state = pb::WorkspaceState::default();
        hub.state().fill(&mut state);
        assert_eq!(state.stats.unwrap().units[0].name, "orders");
        // And one that asks for them the last few minutes of figures, each
        // stamped.
        let history: Vec<u64> =
            hub.with_state(|doc| doc.stats_history().map(|s| s.at_unix_ms).collect());
        assert!(matches!(history[..], [at] if at > 0), "{history:?}");
    }
}
