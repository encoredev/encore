//! Reading an app's history out of its telemetry store: a page of it, or
//! everything after a cursor as it comes.
//!
//! Neither needs the app to be open. What an app did is in its store whether
//! or not anything of it is running now.

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tonic::Status;

use super::codec;
use crate::daemon::pb::{self, RunLogLevel};
use crate::daemon::trace::{LogQuery, LogRow, LogScan, TraceStore};

/// How many records a query returns when it does not say.
const DEFAULT_LIMIT: u32 = 1000;

/// How many records a follower reads at a time.
const PAGE: u32 = 500;

/// Lays a client's filter over `query`.
pub fn apply_filter(query: &mut LogQuery, filter: &pb::LogFilter) -> Result<(), Status> {
    if !filter.entry.is_empty() {
        query.entry = Some(filter.entry.clone());
    }
    if !filter.trace_id.is_empty() {
        let id = trace_id_bytes(&filter.trace_id).ok_or_else(|| {
            Status::invalid_argument(format!("invalid trace id {:?}", filter.trace_id))
        })?;
        query.trace_id = Some(id);
    }
    if !filter.service.is_empty() {
        query.service = Some(filter.service.clone());
    }
    match RunLogLevel::try_from(filter.min_level) {
        Ok(RunLogLevel::Unspecified) | Err(_) => {}
        Ok(level) => query.min_severity = codec::severity(level),
    }
    if !filter.text.is_empty() {
        query.text = Some(filter.text.clone());
    }
    query.lines_only = filter.lines_only;
    query.events.clone_from(&filter.events);
    query.attributes = filter
        .attributes
        .iter()
        .map(|a| (a.key.clone(), a.value.clone()))
        .collect();
    Ok(())
}

/// The bytes of a 32-digit hex trace id.
pub fn trace_id_bytes(hex: &str) -> Option<Vec<u8>> {
    if hex.len() != 32 {
        return None;
    }
    (0..16)
        .map(|i| u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok())
        .collect()
}

/// A stored record as a client is sent it. `None` for one that does not
/// decode.
pub fn entry(row: &LogRow) -> Option<pb::LogEntry> {
    Some(pb::LogEntry {
        seq: row.seq,
        message: Some(codec::decode(row)?),
        entry: row.entry.clone(),
    })
}

async fn read(store: &TraceStore, query: LogQuery) -> Result<Vec<LogRow>, Status> {
    Ok(scan(store, query).await?.rows)
}

async fn scan(store: &TraceStore, query: LogQuery) -> Result<LogScan, Status> {
    let store = store.clone();
    tokio::task::spawn_blocking(move || store.scan_logs(&query))
        .await
        .map_err(|e| Status::internal(e.to_string()))?
        .map_err(|e| Status::internal(format!("read the telemetry store: {e}")))
}

/// The records of run `run` — 0 the latest, 1 the one before — as the bounds
/// to read between: after the first, before the second. A run is the stretch
/// from one `run started` event to the next.
async fn run_bounds(
    store: &TraceStore,
    workspace: Option<&str>,
    run: u32,
) -> Result<(u64, Option<u64>), Status> {
    let starts = read(
        store,
        LogQuery {
            workspace: workspace.map(str::to_string),
            events: vec![codec::RUN_START.to_string()],
            newest_first: true,
            limit: run + 1,
            ..Default::default()
        },
    )
    .await?;
    let Some(start) = starts.get(run as usize) else {
        return Err(Status::not_found(match (starts.len(), run) {
            (0, _) => "no runs are recorded for this app; `encore run` records one each time \
                       the app starts"
                .to_string(),
            (n, run) => format!("run {run} not found: only {n} run(s) are available"),
        }));
    };
    let next = run
        .checked_sub(1)
        .and_then(|newer| starts.get(newer as usize))
        .map(|next| next.seq);
    Ok((start.seq.saturating_sub(1), next))
}

/// Answers `req` from the telemetry store of the checkout it names (or of the
/// namespace it asks for), or from that of its test session: see
/// [`crate::daemon::open_telemetry`].
pub async fn read_history(
    req: &pb::QueryLogsRequest,
    test_session: bool,
) -> Result<pb::QueryLogsResponse, Status> {
    let (store, checkout) =
        crate::daemon::open_telemetry(&req.app_root, req.namespace.as_deref(), test_session)
            .await?;
    query(&store, checkout.as_deref(), req).await
}

/// Answers a `QueryLogs` request against `store`. `workspace` narrows it to one
/// checkout's records.
pub async fn query(
    store: &TraceStore,
    workspace: Option<&str>,
    req: &pb::QueryLogsRequest,
) -> Result<pb::QueryLogsResponse, Status> {
    query_with(store, workspace, req, || {}).await
}

/// [`query`], calling `scanned` once the store is read.
async fn query_with(
    store: &TraceStore,
    workspace: Option<&str>,
    req: &pb::QueryLogsRequest,
    scanned: impl FnOnce(),
) -> Result<pb::QueryLogsResponse, Status> {
    let limit = match req.limit {
        0 => DEFAULT_LIMIT,
        n => n,
    };
    let mut query = LogQuery {
        workspace: workspace.map(str::to_string),
        after: req.after,
        before: req.before,
        since_unix_nanos: req.since_unix_ms.map(|ms| ms.saturating_mul(1_000_000)),
        limit,
        newest_first: req.newest,
        ..Default::default()
    };
    if let Some(filter) = &req.filter {
        apply_filter(&mut query, filter)?;
    }
    if let Some(run) = req.run {
        let (after, before) = run_bounds(store, workspace, run).await?;
        query.after = Some(query.after.map_or(after, |a| a.max(after)));
        query.before = match (query.before, before) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }

    // What a follower goes on from: committed before the read, so that what
    // is committed during it is after the cursor, or the newest read.
    let committed = store.cursor();
    let LogScan { mut rows, cut } = scan(store, query).await?;
    scanned();
    let truncated = rows.len() as u32 >= limit || cut.is_some();
    // Where the next page starts, when there is one: the last record read,
    // oldest first. Newest first, what is after the page was returned.
    let next = match req.newest {
        true => None,
        false => cut.or(rows.last().map(|row| row.seq)),
    };
    // Newest first, where the page before it ends: the oldest record read.
    let older = match (req.newest, truncated) {
        (true, true) => cut.or(rows.last().map(|row| row.seq)).unwrap_or_default(),
        _ => 0,
    };
    if req.newest {
        rows.reverse();
    }
    let first = {
        let store = store.clone();
        tokio::task::spawn_blocking(move || store.first_log_seq())
            .await
            .map_err(|e| Status::internal(e.to_string()))?
            .map_err(|e| Status::internal(format!("read the telemetry store: {e}")))?
            .unwrap_or_default()
    };
    Ok(pb::QueryLogsResponse {
        entries: rows.iter().filter_map(entry).collect(),
        cursor: match (truncated, next) {
            (true, Some(next)) => next,
            _ => rows.iter().map(|row| row.seq).fold(committed, u64::max),
        },
        first,
        truncated,
        older,
    })
}

/// Streams the records after `cursor` that pass `filter`: what is stored
/// already, then each as it is committed. Ends when the client stops reading,
/// or `shutdown` is cancelled.
pub fn follow(
    store: TraceStore,
    workspace: Option<String>,
    cursor: Option<u64>,
    filter: Option<pb::LogFilter>,
    shutdown: CancellationToken,
) -> Result<mpsc::Receiver<Result<pb::LogEntry, Status>>, Status> {
    let mut base = LogQuery {
        workspace,
        limit: PAGE,
        ..Default::default()
    };
    if let Some(filter) = &filter {
        apply_filter(&mut base, filter)?;
    }
    let mut cursor = cursor.unwrap_or_else(|| store.cursor());
    let (tx, rx) = mpsc::channel(64);
    tokio::spawn(async move {
        let mut committed = store.subscribe();
        loop {
            // Read up to what is committed now. The filter may pass none of
            // it, and the cursor has to move on all the same.
            loop {
                let scanned = store.cursor();
                let query = LogQuery {
                    after: Some(cursor),
                    ..base.clone()
                };
                let LogScan { rows, cut } = match scan(&store, query).await {
                    Ok(scan) => scan,
                    Err(status) => {
                        let _ = tx.send(Err(status)).await;
                        return;
                    }
                };
                let page = rows.len();
                let last = rows.last().map(|row| row.seq);
                for row in &rows {
                    if let Some(entry) = entry(row)
                        && tx.send(Ok(entry)).await.is_err()
                    {
                        return;
                    }
                }
                if page >= PAGE as usize || cut.is_some() {
                    // More may match before what was committed: keep paging.
                    cursor = cut.or(last).unwrap_or(cursor);
                    continue;
                }
                cursor = cursor.max(scanned).max(last.unwrap_or(0));
                break;
            }
            tokio::select! {
                changed = committed.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
                _ = tx.closed() => return,
                // A stream that never ends on its own would hold up the
                // daemon's shutdown.
                _ = shutdown.cancelled() => return,
            }
        }
    });
    Ok(rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::pb::run_message::Msg;

    fn msg(ts_unix_ms: u64, msg: Msg) -> pb::RunMessage {
        pb::RunMessage {
            ts_unix_ms,
            msg: Some(msg),
        }
    }

    fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }

    fn started() -> Msg {
        Msg::Started(pb::RunStarted {
            app: "shop".into(),
            ..Default::default()
        })
    }

    fn log(service: &str, level: RunLogLevel, message: &str) -> Msg {
        Msg::Log(pb::RunLog {
            service: service.into(),
            level: level as i32,
            message: message.into(),
            ..Default::default()
        })
    }

    async fn store_with(msgs: Vec<Msg>) -> TraceStore {
        let store = TraceStore::in_memory().await.unwrap();
        append(&store, msgs);
        store
    }

    fn append(store: &TraceStore, msgs: Vec<Msg>) {
        let rows: Vec<_> = msgs
            .into_iter()
            .enumerate()
            // Timed now: the store prunes what is older than it keeps.
            .filter_map(|(i, m)| codec::encode(&msg(now_ms() + i as u64, m), "default", ""))
            .collect();
        store.append_logs(&rows).unwrap();
    }

    fn messages(entries: &[pb::LogEntry]) -> Vec<String> {
        entries
            .iter()
            .filter_map(|e| match e.message.as_ref()?.msg.as_ref()? {
                Msg::Log(l) => Some(l.message.clone()),
                Msg::Started(_) => Some("<started>".to_string()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn a_query_reads_one_run_and_says_where_to_follow_from() {
        let store = store_with(vec![
            started(),
            log("a", RunLogLevel::Info, "first run"),
            started(),
            log("a", RunLogLevel::Info, "second run"),
        ])
        .await;
        let ask = |run| pb::QueryLogsRequest {
            run: Some(run),
            ..Default::default()
        };
        let latest = query(&store, Some("default"), &ask(0)).await.unwrap();
        assert_eq!(messages(&latest.entries), ["<started>", "second run"]);
        assert_eq!(latest.cursor, 4);
        assert_eq!(latest.first, 1);
        assert!(!latest.truncated);

        let before = query(&store, Some("default"), &ask(1)).await.unwrap();
        assert_eq!(messages(&before.entries), ["<started>", "first run"]);

        let err = query(&store, Some("default"), &ask(2)).await.unwrap_err();
        assert!(err.message().contains("only 2 run(s)"), "{err}");
    }

    #[tokio::test]
    async fn a_query_pages_through_a_run() {
        let store = store_with(vec![
            started(),
            log("a", RunLogLevel::Info, "one"),
            log("a", RunLogLevel::Info, "two"),
            log("a", RunLogLevel::Info, "three"),
        ])
        .await;
        let mut after = None;
        let mut read = Vec::new();
        loop {
            let page = query(
                &store,
                Some("default"),
                &pb::QueryLogsRequest {
                    run: Some(0),
                    after,
                    limit: 2,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            read.extend(messages(&page.entries));
            after = page.entries.last().map(|e| e.seq);
            if !page.truncated {
                break;
            }
        }
        assert_eq!(read, ["<started>", "one", "two", "three"]);
    }

    #[tokio::test]
    async fn a_filter_picks_by_level_and_service() {
        let store = store_with(vec![
            log("users", RunLogLevel::Info, "signed in"),
            log("orders", RunLogLevel::Error, "charge failed"),
            log("orders", RunLogLevel::Debug, "retrying"),
        ])
        .await;
        let ask = |filter| pb::QueryLogsRequest {
            filter: Some(filter),
            ..Default::default()
        };
        let errors = query(
            &store,
            None,
            &ask(pb::LogFilter {
                min_level: RunLogLevel::Warn as i32,
                ..Default::default()
            }),
        )
        .await
        .unwrap();
        assert_eq!(messages(&errors.entries), ["charge failed"]);

        let orders = query(
            &store,
            None,
            &ask(pb::LogFilter {
                service: "orders".into(),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
        assert_eq!(messages(&orders.entries), ["charge failed", "retrying"]);

        // The newest first, still returned oldest first.
        let newest = query(
            &store,
            None,
            &pb::QueryLogsRequest {
                newest: true,
                limit: 2,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(messages(&newest.entries), ["charge failed", "retrying"]);
        assert!(newest.truncated);
        // Followed from what is committed: what it returned is behind it.
        assert_eq!(newest.cursor, 3);
    }

    #[tokio::test]
    async fn a_newest_first_query_cut_short_says_where_to_page_back_from() {
        let store = store_with(vec![
            log("a", RunLogLevel::Info, "one"),
            log("a", RunLogLevel::Info, "two"),
            log("a", RunLogLevel::Info, "three"),
        ])
        .await;
        let newest = |before, limit| pb::QueryLogsRequest {
            newest: true,
            before,
            limit,
            ..Default::default()
        };
        let read = query(&store, None, &newest(None, 2)).await.unwrap();
        assert_eq!(messages(&read.entries), ["two", "three"]);
        assert_eq!(read.older, 2);
        let read = query(&store, None, &newest(Some(read.older), 2))
            .await
            .unwrap();
        assert_eq!(messages(&read.entries), ["one"]);
        assert_eq!(read.older, 0);

        // An attribute filter that stops reading, at 50 records in tests:
        // from where it stopped, the 50th newest of 63.
        let noise = (0..60)
            .map(|_| log("a", RunLogLevel::Info, "noise"))
            .collect();
        append(&store, noise);
        let mut wanted = newest(None, 0);
        wanted.filter = Some(pb::LogFilter {
            attributes: vec![pb::Attribute {
                key: "k".into(),
                value: "v".into(),
            }],
            ..Default::default()
        });
        let read = query(&store, None, &wanted).await.unwrap();
        assert!(read.truncated && read.entries.is_empty());
        assert_eq!(read.older, 14);
        // All of them: nothing to page back to.
        let read = query(&store, None, &newest(None, 0)).await.unwrap();
        assert_eq!(read.older, 0);
    }

    #[tokio::test]
    async fn a_querys_cursor_is_before_what_is_committed_while_it_reads() {
        let store = store_with(vec![log("a", RunLogLevel::Info, "one")]).await;
        let req = pb::QueryLogsRequest::default();
        let read = query_with(&store, None, &req, || {
            append(&store, vec![log("a", RunLogLevel::Info, "two")]);
        })
        .await
        .unwrap();
        assert_eq!(messages(&read.entries), ["one"]);
        let after = query(
            &store,
            None,
            &pb::QueryLogsRequest {
                after: Some(read.cursor),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(messages(&after.entries), ["two"]);
    }

    #[tokio::test]
    async fn a_follower_reads_what_is_stored_and_then_what_comes() {
        let store = store_with(vec![
            log("a", RunLogLevel::Info, "one"),
            log("a", RunLogLevel::Info, "two"),
        ])
        .await;
        let mut following = follow(
            store.clone(),
            Some("default".into()),
            Some(1),
            None,
            CancellationToken::new(),
        )
        .unwrap();
        let next = |entry: pb::LogEntry| messages(&[entry]).remove(0);
        assert_eq!(next(following.recv().await.unwrap().unwrap()), "two");

        append(&store, vec![log("a", RunLogLevel::Info, "three")]);
        let entry = following.recv().await.unwrap().unwrap();
        assert_eq!(entry.seq, 3);
        assert_eq!(next(entry), "three");
    }

    #[tokio::test]
    async fn a_follower_with_a_filter_moves_past_what_it_does_not_want() {
        let store = store_with(vec![log("a", RunLogLevel::Info, "noise")]).await;
        let filter = pb::LogFilter {
            min_level: RunLogLevel::Error as i32,
            ..Default::default()
        };
        // From the start, so the noise is there to be passed over.
        let mut following = follow(
            store.clone(),
            Some("default".into()),
            Some(0),
            Some(filter),
            CancellationToken::new(),
        )
        .unwrap();
        append(
            &store,
            vec![
                log("a", RunLogLevel::Info, "more noise"),
                log("a", RunLogLevel::Error, "it broke"),
            ],
        );
        let entry = following.recv().await.unwrap().unwrap();
        assert_eq!(messages(&[entry]), ["it broke"]);
    }

    #[test]
    fn a_trace_id_is_thirty_two_hex_digits() {
        assert_eq!(
            trace_id_bytes("4f2a91c0000000000000000000000001").map(|b| b.len()),
            Some(16)
        );
        assert!(trace_id_bytes("4f2a91c0").is_none());
        assert!(trace_id_bytes("zz2a91c0000000000000000000000001").is_none());
    }
}
