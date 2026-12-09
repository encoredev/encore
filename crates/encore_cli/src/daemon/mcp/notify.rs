//! Each workspace — a checkout of an app — as a resource a client can read and
//! hear of: `encore://apps/<app-id>/workspaces/<workspace>`.
//!
//! What it reads is the workspace's state as the API reports it
//! (`Workspaces.GetState`), as JSON, less what changes without anything
//! happening: the cursor, the figures (request counts and latencies, an infra
//! resource's live counts), the requests in flight, and the clients attached.
//! What is left changes when something happens: a
//! session opens or closes; a service starts, stops, restarts or fails; a
//! problem appears or goes; a service falls behind or catches up; a test run
//! starts or ends. Each time it does, a client listening is told, with
//! `notifications/resources/updated`, and reads it again to learn what. Changes
//! close together are told as one.
//!
//! A client of the current revision (2026-07-28) asks to hear of some with
//! `subscriptions/listen`, naming them among `resourceSubscriptions`, and is
//! answered with a stream that stays open: first an acknowledgement of the
//! ones that name a workspace, then an update each time one changes. A client
//! of an earlier revision subscribes with `resources/subscribe`, in the
//! session `initialize` began (see [`sessions`](super::sessions)), and hears on
//! the GET stream it opens in that session.

use std::collections::HashMap;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use encore_daemon_api as v3;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;

use super::KEEP_ALIVE;
use crate::daemon::api::Api;
use crate::daemon::app_registry::{Identity, WorkspaceEntry};
use crate::daemon::dash::url_segment;
use crate::daemon::pb;
use crate::daemon::workspace::Workspace;

/// What every workspace's URI starts with.
const SCHEME: &str = "encore://apps/";

/// Every workspace's URI, as `resources/templates/list` describes it.
pub(super) const TEMPLATE: &str = "encore://apps/{app}/workspaces/{workspace}";

/// What a workspace reads as.
const MIME_TYPE: &str = "application/json";

/// How often a follower looks again without being told to: for a session
/// opening, for source that changed with nobody looking (see [`content`]),
/// and for what the session does not report (test runs).
const LOOK_AGAIN: Duration = Duration::from_secs(2);

/// How long a follower waits, once something has changed, for what comes
/// with it: one change told, not each step of it.
const SETTLE: Duration = Duration::from_millis(300);

/// The URI of the workspace `workspace` of the app `app_id`.
pub(super) fn uri(app_id: &str, workspace: &str) -> String {
    format!(
        "{SCHEME}{}/workspaces/{}",
        url_segment(app_id),
        url_segment(workspace)
    )
}

/// The app id and the workspace a workspace's URI names; `None` for a URI
/// that is not one.
pub(super) fn parse(uri: &str) -> Option<(String, String)> {
    let (app, workspace) = uri.strip_prefix(SCHEME)?.split_once("/workspaces/")?;
    let segment = |text: &str| match text.is_empty() || text.contains('/') {
        true => None,
        false => unescape(text),
    };
    Some((segment(app)?, segment(workspace)?))
}

/// A segment [`url_segment`] escaped, as it was; `None` if it is not one.
fn unescape(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = segment.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// A workspace, as `resources/list` lists it.
pub(super) fn resource(checkout: &WorkspaceEntry) -> Value {
    json!({
        "uri": uri(&checkout.app_id, &checkout.name),
        "name": format!("{} · {}", checkout.app_id, checkout.name),
        "description": format!(
            "The workspace at {}: its session, what its services are doing, what is wrong and \
             what is behind. Subscribe to it to be told when that changes.",
            checkout.root
        ),
        "mimeType": MIME_TYPE,
    })
}

/// Every workspace, as `resources/templates/list` describes them.
pub(super) fn template() -> Value {
    json!({
        "uriTemplate": TEMPLATE,
        "name": "Workspace",
        "description": "JSON state of an app checkout (using `default` for the main checkout), \
            identified by app ID and workspace name. Includes session status, service states, \
            active problems, and stale units. Use `status` to find the URI for an app directory.",
        "mimeType": MIME_TYPE,
    })
}

/// The workspace at `uri`, as `resources/read` answers with it, reading
/// `content`.
pub(super) fn read(uri: &str, content: &Value) -> Value {
    json!({
        "contents": [{ "uri": uri, "mimeType": MIME_TYPE, "text": content.to_string() }]
    })
}

/// What the workspace `identity` names reads as: its state, less what changes
/// on its own. An open session is first brought up to date with the source,
/// as `Workspaces.GetState` does: a session parses what changed only when
/// someone looks, and reading or listening is looking. It is nothing to do
/// when nothing has changed.
pub(super) async fn content(api: &Api, identity: &Identity) -> Value {
    let daemon = api.daemon();
    let root = &identity.app_root;
    let mut state = match daemon.workspaces.get(root) {
        Some(workspace) => {
            workspace.sync().await;
            workspace.state()
        }
        // As `Workspaces.GetState` has it, less the cursor, which is not
        // read here: the store it is in is not opened to be left out.
        None => pb::WorkspaceState {
            app_root: root.to_string_lossy().into_owned(),
            app_id: identity.app_id().to_string(),
            namespace: identity.namespace.clone(),
            ..Default::default()
        },
    };
    state.jobs = daemon.jobs.list(root);
    let mut state = api.state_for(&state, identity);
    settle(&mut state);
    serde_json::to_value(&state).unwrap_or(Value::Null)
}

/// Leaves out of `state` what changes without anything happening.
fn settle(state: &mut v3::State) {
    state.cursor = 0;
    state.stats = Default::default();
    state.requests.clear();
    // A tool call attaches a client for as long as it takes.
    state.clients.clear();
    for unit in &mut state.units {
        unit.reqs = None;
        unit.errs = None;
        unit.p95_ms = None;
    }
    for infra in &mut state.infra {
        for child in &mut infra.children {
            child.status.clear();
            child.warn = None;
        }
    }
}

/// Sends `uri` on `tx` each time what the workspace `identity` names reads as
/// changes from what it reads as now, until the token returned is cancelled
/// or nothing receives. Through its session closing and another opening.
///
/// What it reads as now is read before this returns: a change after is told.
async fn follow(
    api: Api,
    identity: Identity,
    uri: String,
    tx: mpsc::Sender<String>,
) -> CancellationToken {
    let stop = CancellationToken::new();
    // What it is already is not news.
    let mut known = content(&api, &identity).await;
    let stopped = stop.clone();
    tokio::spawn(async move {
        let stop = stopped;
        // The session followed, and where it says it has changed.
        let mut following: Option<(Arc<Workspace>, watch::Receiver<u64>)> = None;
        loop {
            let open = api
                .daemon()
                .workspaces
                .get(&identity.app_root)
                .filter(|ws| !ws.hub().done().is_cancelled());
            let same = matches!((&following, &open), (Some((a, _)), Some(b)) if Arc::ptr_eq(a, b));
            if !same {
                following = open.map(|ws| {
                    let changes = ws.hub().changes();
                    (ws, changes)
                });
            }
            let changed = async {
                match following.as_mut() {
                    Some((workspace, changes)) => tokio::select! {
                        changed = changes.changed() => match changed {
                            Ok(()) => tokio::time::sleep(SETTLE).await,
                            // The session is going: looked for again.
                            Err(_) => std::future::pending().await,
                        },
                        _ = workspace.hub().done().cancelled() => {}
                    },
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = changed => {}
                _ = tokio::time::sleep(LOOK_AGAIN) => {}
                _ = stop.cancelled() => return,
                _ = tx.closed() => return,
            }
            let now = content(&api, &identity).await;
            if now != known {
                known = now;
                if tx.send(uri.clone()).await.is_err() {
                    return;
                }
            }
        }
    });
    stop
}

/// The answer to `subscriptions/listen` (request `id`): a stream that
/// acknowledges the workspaces it will tell of — `honoured`, each its URI and
/// who it is — and then says each time one changes.
pub(super) async fn listen(id: Value, honoured: Vec<(String, Identity)>, api: Api) -> Response {
    let subscription = json!({ "io.modelcontextprotocol/subscriptionId": id });
    let uris: Vec<&str> = honoured.iter().map(|(uri, _)| uri.as_str()).collect();
    let acknowledged = match uris.is_empty() {
        true => json!({}),
        false => json!({ "resourceSubscriptions": uris }),
    };
    let first = json!({
        "jsonrpc": "2.0",
        "method": "notifications/subscriptions/acknowledged",
        "params": { "_meta": subscription.clone(), "notifications": acknowledged },
    });
    // With nothing to tell of, the stream stays open, saying nothing, until
    // the client closes it. Each follower stops when it does.
    let updates = match honoured.is_empty() {
        true => None,
        false => {
            let (tx, rx) = mpsc::channel(16);
            for (uri, identity) in honoured {
                follow(api.clone(), identity, uri, tx.clone()).await;
            }
            Some(rx)
        }
    };
    stream(Some(first), updates, move |uri| {
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/resources/updated",
            "params": { "_meta": subscription.clone(), "uri": uri },
        })
    })
}

/// The stream a client of an earlier revision opens with a GET in its
/// session: an update each time a workspace it is subscribed to — of those
/// `subscribed` says, as it changes — changes. It ends with the session.
pub(super) async fn legacy(
    mut subscribed: watch::Receiver<HashMap<String, PathBuf>>,
    api: Api,
    identify: impl Fn(&Path) -> Identity + Send + 'static,
) -> Response {
    let (tx, rx) = mpsc::channel(16);
    let mut following: HashMap<String, CancellationToken> = HashMap::new();
    // Follows what is subscribed to and is not followed yet, and stops
    // following what is not subscribed to any more.
    let reconcile = |following: &mut HashMap<String, CancellationToken>,
                     wanted: HashMap<String, PathBuf>| {
        following.retain(|uri, stop| {
            let keep = wanted.contains_key(uri);
            if !keep {
                stop.cancel();
            }
            keep
        });
        wanted
            .into_iter()
            .filter(|(uri, _)| !following.contains_key(uri))
            .collect::<Vec<_>>()
    };
    // What it is subscribed to as the stream opens is followed from before
    // the client has the stream.
    let wanted = subscribed.borrow_and_update().clone();
    for (uri, root) in reconcile(&mut following, wanted) {
        let stop = follow(api.clone(), identify(&root), uri.clone(), tx.clone()).await;
        following.insert(uri, stop);
    }
    tokio::spawn(async move {
        loop {
            tokio::select! {
                changed = subscribed.changed() => if changed.is_err() { break },
                _ = tx.closed() => break,
            }
            let wanted = subscribed.borrow_and_update().clone();
            for (uri, root) in reconcile(&mut following, wanted) {
                let stop = follow(api.clone(), identify(&root), uri.clone(), tx.clone()).await;
                following.insert(uri, stop);
            }
        }
        for stop in following.values() {
            stop.cancel();
        }
    });
    stream(None, Some(rx), |uri| {
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/resources/updated",
            "params": { "uri": uri },
        })
    })
}

/// An event stream: `first`, if there is one, then what `say` makes of each
/// URI `updates` gives, with a comment every [`KEEP_ALIVE`] meanwhile. It ends
/// when the client goes, or when `updates` does; without `updates`, only when
/// the client goes.
fn stream(
    first: Option<Value>,
    mut updates: Option<mpsc::Receiver<String>>,
    say: impl Fn(&str) -> Value + Send + 'static,
) -> Response {
    let (tx, rx) = mpsc::channel::<Result<Bytes, Infallible>>(8);
    tokio::spawn(async move {
        if let Some(first) = first
            && tx.send(event(&first)).await.is_err()
        {
            return;
        }
        let start = tokio::time::Instant::now() + KEEP_ALIVE;
        let mut keep_alive = tokio::time::interval_at(start, KEEP_ALIVE);
        loop {
            tokio::select! {
                update = async {
                    match updates.as_mut() {
                        Some(updates) => updates.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    let Some(uri) = update else { return };
                    if tx.send(event(&say(&uri))).await.is_err() {
                        return;
                    }
                }
                _ = keep_alive.tick() => {
                    if tx.send(Ok(Bytes::from_static(b":\n\n"))).await.is_err() {
                        return;
                    }
                }
                _ = tx.closed() => return,
            }
        }
    });
    axum::response::Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("x-accel-buffering", "no")
        .body(Body::from_stream(ReceiverStream::new(rx)))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// `message`, as one event of a stream.
fn event(message: &Value) -> Result<Bytes, Infallible> {
    Ok(Bytes::from(format!("event: message\ndata: {message}\n\n")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_workspace_is_named_by_its_app_and_its_name_whatever_they_are() {
        assert_eq!(
            uri("shop-ab12", "default"),
            "encore://apps/shop-ab12/workspaces/default"
        );
        let odd = uri("my shop", "wip/1#a");
        assert_eq!(odd, "encore://apps/my%20shop/workspaces/wip%2F1%23a");
        assert_eq!(parse(&odd), Some(("my shop".into(), "wip/1#a".into())));
        assert_eq!(
            parse("encore://apps/shop/workspaces/default"),
            Some(("shop".into(), "default".into()))
        );
        for not_one in [
            "ui://encore/trace",
            "encore://apps/shop",
            "encore://apps//workspaces/default",
            "encore://apps/shop/workspaces/",
            "encore://apps/shop/workspaces/a/b",
            "encore://apps/shop/workspaces/%zz",
        ] {
            assert_eq!(parse(not_one), None, "{not_one}");
        }
    }

    #[test]
    fn what_changes_on_its_own_is_left_out_and_what_happens_is_kept() {
        let mut state = v3::State {
            cursor: 42,
            open: true,
            units: vec![v3::UnitState {
                name: "orders".into(),
                state: v3::UnitStatus::UNIT_STATUS_ACTIVE.into(),
                reqs: Some(10),
                errs: Some(1),
                p95_ms: Some(12),
                ..Default::default()
            }],
            infra: vec![v3::InfraState {
                children: vec![v3::InfraChild {
                    name: "uploads".into(),
                    status: "3 objs · 1 KB".into(),
                    warn: Some("3 backlog".into()),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            requests: vec![Default::default()],
            clients: vec![Default::default()],
            stale: vec!["orders".into()],
            ..Default::default()
        };
        settle(&mut state);
        assert_eq!(state.cursor, 0);
        assert!(state.requests.is_empty() && state.clients.is_empty());
        let unit = &state.units[0];
        assert_eq!((unit.reqs, unit.errs, unit.p95_ms), (None, None, None));
        assert_eq!(unit.name, "orders");
        let child = &state.infra[0].children[0];
        assert!(child.status.is_empty() && child.warn.is_none());
        assert_eq!(child.name, "uploads");
        assert!(state.open);
        assert_eq!(state.stale, ["orders"]);
    }
}
