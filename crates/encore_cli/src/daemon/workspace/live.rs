//! Live reload: a session that rebuilds what a change leaves stale with no
//! client there to ask (ADR 0012).
//!
//! The run never rebuilds on its own (ADR 0001): a client that wants the app
//! to keep up with the source asks, as `encore run` does. An agent has no
//! client attached between its tool calls, so the workspace keeps one of its
//! own for it: attached to the run, keeping nothing up, reading what the run
//! reports and asking for a rebuild when a change leaves something stale.
//! Being attached is what has the parse take in a change as it is made.
//!
//! An agent makes many edits in a row, and a build can take a while (Rust),
//! so it asks otherwise than `encore run` does ([`Pacer`]): once the source
//! has been quiet for [`QUIET`], and never while a rebuild it asked for is
//! still under way — once that is done, it asks again if anything changed
//! meanwhile. A build is so never cut off by the next edit, and what serves
//! moves on to newer source while the edits go on. A rebuild that failed is
//! kept to tell the agent ([`Workspace::take_live_reload_failures`]) only if
//! no change came after it: a failure on the way to a finished edit is not
//! news.
//!
//! It is not among the workspace's clients: it keeps the session from
//! closing no more than an agent between tool calls does.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::Workspace;
use crate::daemon::pb::run_message;
use crate::daemon::run;

/// How long the source is to be left alone before a change is rebuilt.
const QUIET: Duration = Duration::from_secs(5);

/// How long a rebuild is waited for before it is taken to have ended: a
/// safeguard, so that one that is never answered cannot stop live reload.
const REBUILD_WAIT: Duration = Duration::from_secs(15 * 60);

/// Live reload, as the workspace keeps it.
#[derive(Default)]
pub(super) struct Live {
    state: tokio::sync::Mutex<State>,
    /// The services and frontends whose rebuild of the latest change failed,
    /// not yet told.
    failed: Arc<Mutex<Vec<String>>>,
}

#[derive(Default)]
struct State {
    /// The client it keeps attached while it is on.
    client: Option<Attached>,
    /// What it was last explicitly asked to be, which the default does not
    /// override.
    chosen: Option<bool>,
}

struct Attached {
    client: u64,
    /// Ends its task.
    stop: CancellationToken,
}

impl Workspace {
    /// A background terminal keeps its pin and rebuilds on every change,
    /// just as it did in the foreground. An agent's pacing is independent.
    pub(super) fn watch_background(self: &Arc<Self>, stop: CancellationToken) {
        tokio::spawn(follow_changes(
            self.clone(),
            None,
            self.store().cursor(),
            stop,
        ));
    }

    /// Whether the session rebuilds what a change leaves stale of its own
    /// accord (see the module docs).
    pub async fn live_reload(&self) -> bool {
        self.live.state.lock().await.client.is_some()
    }

    /// Turns live reload on or off, as asked: what the default no longer
    /// changes. Returns whether it is on, which it cannot be once the
    /// session has ended.
    pub async fn set_live_reload(self: &Arc<Self>, on: bool) -> bool {
        self.clients.lock().expect("clients poisoned").agent = true;
        let mut state = self.live.state.lock().await;
        state.chosen = Some(on);
        self.apply_live_reload(&mut state, on).await
    }

    /// Turns live reload on or off unless it was explicitly asked to be one
    /// or the other ([`Self::set_live_reload`]). Returns whether it is on.
    pub async fn default_live_reload(self: &Arc<Self>, on: bool) -> bool {
        self.clients.lock().expect("clients poisoned").agent = true;
        let mut state = self.live.state.lock().await;
        match state.chosen {
            Some(_) => state.client.is_some(),
            None => self.apply_live_reload(&mut state, on).await,
        }
    }

    /// The services and frontends whose rebuild of the latest change failed
    /// since this was last asked, each once.
    pub fn take_live_reload_failures(&self) -> Vec<String> {
        std::mem::take(&mut *self.live.failed.lock().expect("live reload poisoned"))
    }

    async fn apply_live_reload(self: &Arc<Self>, state: &mut State, on: bool) -> bool {
        match (on, state.client.take()) {
            (true, Some(held)) => {
                state.client = Some(held);
                true
            }
            (false, None) => false,
            (false, Some(held)) => {
                held.stop.cancel();
                self.control.detach(held.client).await;
                self.take_live_reload_failures();
                false
            }
            (true, None) => {
                let Some(registry) = self.registry.upgrade() else {
                    return false;
                };
                let client = registry.client_id();
                // Read from the run's next report on: what is stale already
                // was left so by a change before it was on.
                let cursor = self.store().cursor();
                // The environment an agent's call brings: none of its own.
                let env = Arc::new(crate::daemon::app_environment(&self.id.app_root, &[]));
                let attached = self
                    .control
                    .attach(run::Attach {
                        client,
                        service_set: None,
                        frontends: false,
                        env: Some(env),
                        reset: false,
                        redact: None,
                    })
                    .await;
                if attached.is_none() {
                    return false;
                }
                // Ends with the session, too.
                let stop = self.done().child_token();
                tokio::spawn(follow_changes(
                    self.clone(),
                    Some(self.live.failed.clone()),
                    cursor,
                    stop.clone(),
                ));
                state.client = Some(Attached { client, stop });
                true
            }
        }
    }
}

/// When to ask for a rebuild (see the module docs).
#[derive(Debug, Default)]
struct Pacer {
    /// When the latest change that left something stale was taken in, while
    /// no rebuild of it has been asked for.
    changed_at: Option<Instant>,
    /// Whether a rebuild it asked for is under way.
    building: bool,
}

impl Pacer {
    /// A change left something stale at `now`.
    fn changed(&mut self, now: Instant) {
        self.changed_at = Some(now);
    }

    /// When to ask for a rebuild: [`QUIET`] after the latest change, once no
    /// rebuild is under way. `None` while there is nothing to ask for, or
    /// the rebuild under way is still to end.
    fn due(&self) -> Option<Instant> {
        match self.building {
            true => None,
            false => self.changed_at.map(|at| at + QUIET),
        }
    }

    /// A rebuild was asked for.
    fn started(&mut self) {
        self.changed_at = None;
        self.building = true;
    }

    /// The rebuild ended. Returns whether what came of it is the latest
    /// change's: no change came while it was under way.
    fn finished(&mut self) -> bool {
        self.building = false;
        self.changed_at.is_none()
    }
}

/// Reads what the run reports after `cursor` until `stop`, asking for a
/// rebuild when a change leaves something stale, as [`Pacer`] says, and
/// keeping in `failed` what of the latest change failed to build.
async fn follow_changes(
    workspace: Arc<Workspace>,
    failed: Option<Arc<Mutex<Vec<String>>>>,
    cursor: u64,
    stop: CancellationToken,
) {
    let following = super::query::follow(
        workspace.store().clone(),
        Some(workspace.hub().workspace().to_string()),
        Some(cursor),
        None,
        stop,
    );
    let mut following = match following {
        Ok(following) => following,
        Err(err) => {
            tracing::warn!(session = %workspace.session, error = %err.message(), "live reload: cannot follow the session");
            return;
        }
    };
    let mut changes = crate::run_ui::ChangeFollower::following();
    let mut pacer = Pacer::default();
    let mut outcome: Option<oneshot::Receiver<Vec<String>>> = None;
    loop {
        // Far off rather than never, for the branch to be built either way.
        let due = pacer
            .due()
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(24 * 60 * 60));
        let has_due = pacer.due().is_some();
        tokio::select! {
            entry = following.recv() => {
                // The session ended, or live reload was turned off.
                let Some(entry) = entry else { return };
                let Some(msg) = entry.ok().and_then(|entry| entry.message) else {
                    continue;
                };
                // Only what a reload came to: whatever the run says it was
                // started to do, this follows changes.
                if !matches!(msg.msg, Some(run_message::Msg::Reload(_))) {
                    continue;
                }
                if changes.observe(&msg).is_some() {
                    let Some(failed) = &failed else {
                        if workspace.control().rebuild(Vec::new()).await.is_none() {
                            return;
                        }
                        continue;
                    };
                    pacer.changed(Instant::now());
                    // What failed before is about source that is no more.
                    failed.lock().expect("live reload poisoned").clear();
                }
            }
            _ = tokio::time::sleep_until(due), if has_due => {
                let Some(rebuilding) = workspace.control().rebuild(Vec::new()).await else {
                    return;
                };
                pacer.started();
                outcome = Some(rebuilding.outcome);
            }
            ended = ended(&mut outcome) => {
                outcome = None;
                let latest = pacer.finished();
                if let (true, Some(names), Some(failed)) = (latest, ended, &failed) {
                    *failed.lock().expect("live reload poisoned") = names;
                }
            }
        }
    }
}

/// What the rebuild under way came to, once it has: the services and
/// frontends whose build failed, or `None` if that will not be known. Never,
/// while there is none.
async fn ended(outcome: &mut Option<oneshot::Receiver<Vec<String>>>) -> Option<Vec<String>> {
    match outcome {
        Some(rx) => tokio::time::timeout(REBUILD_WAIT, rx).await.ok()?.ok(),
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A burst of edits is one rebuild, asked for once they stop; edits
    /// made while it is under way are the next one's, asked for once it is
    /// done, whose failures are then not the latest change's.
    #[test]
    fn edits_are_rebuilt_once_quiet_and_never_over_a_rebuild_under_way() {
        let t0 = Instant::now();
        let mut pacer = Pacer::default();
        assert_eq!(pacer.due(), None, "nothing changed");

        pacer.changed(t0);
        pacer.changed(t0 + Duration::from_millis(800));
        assert_eq!(pacer.due(), Some(t0 + Duration::from_millis(800) + QUIET));

        pacer.started();
        assert_eq!(pacer.due(), None, "nothing new to ask for");
        pacer.changed(t0 + Duration::from_secs(5));
        assert_eq!(pacer.due(), None, "not over the rebuild under way");
        assert!(!pacer.finished(), "a change came after it");
        assert_eq!(pacer.due(), Some(t0 + Duration::from_secs(5) + QUIET));

        pacer.started();
        assert!(pacer.finished(), "the latest change's");
        assert_eq!(pacer.due(), None);
    }
}
