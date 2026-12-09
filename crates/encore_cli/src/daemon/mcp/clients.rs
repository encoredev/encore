//! Which MCP clients have used which checkout, and when.
//!
//! A client says what it is in every request of the current revision (in
//! `_meta`), and once, in `initialize`, in an earlier one, whose session
//! remembers it. That is all this goes by: what a client calls itself. It is
//! a record of who has been here, not of who may come. The endpoint takes no
//! credential, for the reason the API takes none (see
//! [`api::web`](crate::daemon::api::web)): anything that could present one
//! runs as the developer, and could as well use the API, or run `encore`,
//! instead.
//!
//! A client is kept by its name, per checkout it has used — named in a
//! request: a tool's `app`, a workspace read or subscribed to — with the
//! version it last gave and when it was first and last seen. Its last
//! sighting is written at most once a minute.
//!
//! The tools called about a checkout are kept too, the latest
//! [`KEPT_CALLS`] of them: which, with what arguments, how long they took and
//! whether they failed, so that the developer can see what their agent did.
//! The latest are those started last. The arguments are kept shortened —
//! long strings cut, long lists and deep values left out, at most
//! [`MAX_ARGUMENTS`] bytes in all — without `app`, which every tool takes,
//! without what a tool writes: a secret's value, an object's contents, and
//! without the values of a request's headers or a message's attributes, which
//! may be credentials.
//!
//! So are the Encore Platform tools `encore mcp` calls, which it tells the
//! daemon of: those go to the Platform, not through this endpoint. One is
//! about an app, which its `app_slug` names by the app's Encore Cloud id, not
//! about a checkout, and is kept for every checkout of the app linked to it
//! (see [`api::mcp_clients`](crate::daemon::api::mcp_clients)), marked as a
//! Platform tool's.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use encore_migrate::rusqlite;
use serde_json::{Map, Value};

use crate::daemon::store::{DaemonStore, StoreError};

/// How often a client's last sighting is written: not on every request.
const SEEN_GRANULARITY: Duration = Duration::from_secs(60);

/// The longest name or version kept: what a client says of itself is not
/// checked, and need not be kept whole.
const MAX_FIELD: usize = 200;

/// How many tool calls are kept per checkout: the latest.
pub(crate) const KEPT_CALLS: usize = 200;

/// The longest string kept of a tool call's arguments.
const MAX_ARGUMENT: usize = 200;

/// The most items of a list, or fields of an object, kept of a tool call's
/// arguments.
const MAX_ITEMS: usize = 20;

/// How deep in a tool call's arguments a list or object is left out: the
/// arguments themselves are at depth 0.
const MAX_DEPTH: usize = 4;

/// The most bytes of a tool call's arguments kept, as JSON: beyond, their
/// largest values are left out.
const MAX_ARGUMENTS: usize = 4096;

/// What stands for what is left out of a tool call's arguments.
const LEFT_OUT: &str = "…";

/// The arguments that name the app a tool is about, which are never kept: a
/// local tool's `app`, and a Platform tool's `app_slug`. What a call is about
/// is where it is kept.
const APP_ARGUMENTS: &[&str] = &["app", "app_slug"];

/// The arguments of a tool that are never kept: what it writes, which may be a
/// secret or large.
const UNKEPT_ARGUMENTS: &[(&str, &str)] = &[
    ("secrets_set", "value"),
    ("objects_write", "text"),
    ("objects_write", "base64"),
    // A bug report's text is kept where it is followed (daemon::bug_reports),
    // for the developer to see what was sent; not twice.
    ("bug_report", "title"),
    ("bug_report", "description"),
    ("bug_report", "reproducer"),
    // A Platform tool's.
    ("objects_upload", "content"),
];

/// The arguments of a tool, maps of strings, whose keys are kept but not their
/// values: these may be credentials (`Authorization`, `Cookie`).
const NAMES_ONLY_ARGUMENTS: &[(&str, &str)] = &[
    ("call", "headers"),
    ("pubsub_publish", "attributes"),
    // A Platform tool's.
    ("api_call", "headers"),
];

/// What a client says it is (MCP's `clientInfo`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClientInfo {
    pub name: String,
    pub version: String,
}

impl ClientInfo {
    /// The client a `clientInfo` object describes, if it names one.
    pub(crate) fn of(info: &Value) -> Option<Self> {
        let field = |key: &str| {
            info.get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .map(|text| text.chars().take(MAX_FIELD).collect::<String>())
        };
        let name = field("name").filter(|name| !name.is_empty())?;
        Some(Self {
            name,
            version: field("version").unwrap_or_default(),
        })
    }
}

/// A client, as it has used one checkout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Seen {
    pub name: String,
    pub version: String,
    /// The checkout: its app's storage key, and its name.
    pub app_key: String,
    pub workspace: String,
    pub first_seen_ms: u64,
    pub last_seen_ms: u64,
}

/// See the module docs.
pub(crate) struct Clients {
    store: Arc<DaemonStore>,
}

impl Clients {
    pub(crate) fn new(store: Arc<DaemonStore>) -> Self {
        Self { store }
    }

    /// Notes that `client` used the checkout `workspace` of the app
    /// `app_key`, just now.
    pub(crate) fn seen(
        &self,
        client: &ClientInfo,
        app_key: &str,
        workspace: &str,
    ) -> Result<(), StoreError> {
        let now = now_ms();
        let stale_before = now.saturating_sub(SEEN_GRANULARITY.as_millis() as u64);
        self.store.query(|conn| {
            // A sighting within the minute, of the same version, changes
            // nothing worth a write.
            conn.execute(
                "INSERT INTO mcp_client (name, app_key, workspace, version, first_seen, last_seen) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5) \
                 ON CONFLICT (name, app_key, workspace) DO UPDATE \
                 SET version = excluded.version, last_seen = excluded.last_seen \
                 WHERE last_seen < ?6 OR version != excluded.version",
                rusqlite::params![
                    client.name,
                    app_key,
                    workspace,
                    client.version,
                    now as i64,
                    stale_before as i64
                ],
            )?;
            Ok(())
        })
    }

    /// Every client of every checkout, the most recently seen first.
    pub(crate) fn list(&self) -> Result<Vec<Seen>, StoreError> {
        self.store.query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT name, version, app_key, workspace, first_seen, last_seen \
                 FROM mcp_client ORDER BY last_seen DESC, name",
            )?;
            let seen = stmt
                .query_map([], |row| {
                    Ok(Seen {
                        name: row.get(0)?,
                        version: row.get(1)?,
                        app_key: row.get(2)?,
                        workspace: row.get(3)?,
                        first_seen_ms: row.get::<_, i64>(4)? as u64,
                        last_seen_ms: row.get::<_, i64>(5)? as u64,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(seen)
        })
    }

    /// Notes that `client` called the tool `tool` about the checkout
    /// `workspace` of the app `app_key`, and forgets the checkout's calls
    /// beyond the latest [`KEPT_CALLS`].
    pub(crate) fn called(
        &self,
        client: Option<&ClientInfo>,
        app_key: &str,
        workspace: &str,
        call: &ToolCall,
    ) -> Result<(), StoreError> {
        let arguments = kept_arguments(&call.tool, &call.arguments).to_string();
        self.store.query(|conn| {
            conn.execute(
                "INSERT INTO mcp_tool_call \
                 (app_key, workspace, client, tool, arguments, started, duration_ms, failed, \
                  platform) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                rusqlite::params![
                    app_key,
                    workspace,
                    client.map(|c| c.name.as_str()).unwrap_or_default(),
                    call.tool,
                    arguments,
                    call.started_ms as i64,
                    call.duration_ms as i64,
                    call.failed,
                    call.platform,
                ],
            )?;
            conn.execute(
                "DELETE FROM mcp_tool_call WHERE app_key = ?1 AND workspace = ?2 AND id NOT IN \
                 (SELECT id FROM mcp_tool_call WHERE app_key = ?1 AND workspace = ?2 \
                  ORDER BY started DESC, id DESC LIMIT ?3)",
                rusqlite::params![app_key, workspace, KEPT_CALLS as i64],
            )?;
            Ok(())
        })
    }

    /// The latest `limit` tools called about the checkout `workspace` of the
    /// app `app_key`, the one started last first.
    pub(crate) fn calls(
        &self,
        app_key: &str,
        workspace: &str,
        limit: usize,
    ) -> Result<Vec<Called>, StoreError> {
        self.store.query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, client, tool, arguments, started, duration_ms, failed, platform \
                 FROM mcp_tool_call WHERE app_key = ?1 AND workspace = ?2 \
                 ORDER BY started DESC, id DESC LIMIT ?3",
            )?;
            let calls = stmt
                .query_map(rusqlite::params![app_key, workspace, limit as i64], |row| {
                    Ok(Called {
                        id: row.get::<_, i64>(0)? as u64,
                        client: row.get(1)?,
                        call: ToolCall {
                            tool: row.get(2)?,
                            arguments: serde_json::from_str(&row.get::<_, String>(3)?)
                                .unwrap_or(Value::Null),
                            started_ms: row.get::<_, i64>(4)? as u64,
                            duration_ms: row.get::<_, i64>(5)? as u64,
                            failed: row.get(6)?,
                            platform: row.get(7)?,
                        },
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(calls)
        })
    }
}

/// One call of a tool.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ToolCall {
    pub tool: String,
    /// What it was called with: a JSON object.
    pub arguments: Value,
    pub started_ms: u64,
    pub duration_ms: u64,
    /// Whether it answered with an error.
    pub failed: bool,
    /// Whether it is an Encore Platform tool's: see the module docs.
    pub platform: bool,
}

/// A tool call as it was kept: its arguments shortened (see the module
/// docs), with who made it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Called {
    /// Increases with each call.
    pub id: u64,
    /// What the client calls itself; empty when it didn't say.
    pub client: String,
    pub call: ToolCall,
}

/// What is kept of the arguments a tool was called with: see the module docs.
pub(crate) fn kept_arguments(tool: &str, arguments: &Value) -> Value {
    let Value::Object(arguments) = arguments else {
        return Value::Object(Default::default());
    };
    let kept = arguments
        .iter()
        .filter(|(key, _)| {
            !APP_ARGUMENTS.contains(&key.as_str())
                && !UNKEPT_ARGUMENTS.contains(&(tool, key.as_str()))
        })
        .map(|(key, value)| {
            let value = match NAMES_ONLY_ARGUMENTS.contains(&(tool, key.as_str())) {
                true => names_only(value),
                false => value.clone(),
            };
            (key.clone(), value)
        })
        .collect();
    match shortened(&Value::Object(kept), 0) {
        Value::Object(kept) => Value::Object(within_budget(kept)),
        other => other,
    }
}

/// `value`, a map, with its keys but not its values.
fn names_only(value: &Value) -> Value {
    match value {
        Value::Object(fields) => {
            Value::Object(fields.keys().map(|key| (key.clone(), left_out())).collect())
        }
        _ => left_out(),
    }
}

/// `value`, found `depth` deep in a tool call's arguments, with every string
/// in it cut to [`MAX_ARGUMENT`] characters, every list and object to
/// [`MAX_ITEMS`] items, and what is nested [`MAX_DEPTH`] deep left out.
fn shortened(value: &Value, depth: usize) -> Value {
    match value {
        Value::String(text) => Value::String(cut(text)),
        Value::Array(_) | Value::Object(_) if depth >= MAX_DEPTH => left_out(),
        Value::Array(items) => {
            let mut kept: Vec<Value> = items
                .iter()
                .take(MAX_ITEMS)
                .map(|item| shortened(item, depth + 1))
                .collect();
            if items.len() > MAX_ITEMS {
                kept.push(Value::String(format!(
                    "{LEFT_OUT} {} more",
                    items.len() - MAX_ITEMS
                )));
            }
            Value::Array(kept)
        }
        Value::Object(fields) => {
            let mut kept: Map<String, Value> = fields
                .iter()
                .take(MAX_ITEMS)
                .map(|(key, value)| (cut(key), shortened(value, depth + 1)))
                .collect();
            if fields.len() > MAX_ITEMS {
                kept.insert(
                    LEFT_OUT.to_string(),
                    Value::String(format!("{} more", fields.len() - MAX_ITEMS)),
                );
            }
            Value::Object(kept)
        }
        other => other.clone(),
    }
}

/// `text` cut to [`MAX_ARGUMENT`] characters.
fn cut(text: &str) -> String {
    if text.chars().count() <= MAX_ARGUMENT {
        return text.to_string();
    }
    let mut cut: String = text.chars().take(MAX_ARGUMENT).collect();
    cut.push_str(LEFT_OUT);
    cut
}

/// `arguments` with its largest values left out until it is at most
/// [`MAX_ARGUMENTS`] bytes as JSON, or there are none left to leave out.
fn within_budget(mut arguments: Map<String, Value>) -> Map<String, Value> {
    let json_len = |value: &Value| value.to_string().len();
    let left_out_len = json_len(&left_out());
    let mut len = serde_json::to_vec(&arguments).map_or(0, |json| json.len());
    let mut largest: Vec<(String, usize)> = arguments
        .iter()
        .map(|(key, value)| (key.clone(), json_len(value)))
        .collect();
    largest.sort_by_key(|(_, len)| std::cmp::Reverse(*len));
    for (key, value_len) in largest {
        if len <= MAX_ARGUMENTS || value_len <= left_out_len {
            break;
        }
        arguments.insert(key, left_out());
        len = len - value_len + left_out_len;
    }
    arguments
}

fn left_out() -> Value {
    Value::String(LEFT_OUT.to_string())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    async fn clients() -> Clients {
        Clients::new(Arc::new(DaemonStore::in_memory().await.unwrap()))
    }

    fn info(name: &str, version: &str) -> ClientInfo {
        ClientInfo::of(&json!({ "name": name, "version": version })).unwrap()
    }

    #[test]
    fn a_client_is_what_it_names_itself() {
        assert_eq!(info(" Claude Code ", "2.1").name, "Claude Code");
        assert_eq!(ClientInfo::of(&json!({ "name": "x" })).unwrap().version, "");
        assert_eq!(ClientInfo::of(&json!({ "version": "1" })), None);
        assert_eq!(ClientInfo::of(&json!({ "name": "  " })), None);
        let long = "a".repeat(MAX_FIELD + 50);
        assert_eq!(info(&long, "1").name.len(), MAX_FIELD);
    }

    #[tokio::test]
    async fn a_client_is_kept_once_per_checkout() {
        let clients = clients().await;
        clients
            .seen(&info("Claude Code", "2.1"), "shop", "default")
            .unwrap();
        clients
            .seen(&info("Claude Code", "2.1"), "shop", "default")
            .unwrap();
        clients
            .seen(&info("Claude Code", "2.1"), "shop", "feature")
            .unwrap();
        clients
            .seen(&info("Cursor", "1.0"), "shop", "default")
            .unwrap();

        let seen = clients.list().unwrap();
        assert_eq!(seen.len(), 3);
        let by = |name: &str, workspace: &str| {
            seen.iter()
                .find(|s| s.name == name && s.workspace == workspace)
                .unwrap()
                .clone()
        };
        let claude = by("Claude Code", "default");
        assert_eq!(
            (claude.app_key.as_str(), claude.version.as_str()),
            ("shop", "2.1")
        );
        assert!(claude.first_seen_ms <= claude.last_seen_ms);
        by("Claude Code", "feature");
        by("Cursor", "default");
    }

    #[tokio::test]
    async fn a_new_version_is_noted_at_once() {
        let clients = clients().await;
        clients
            .seen(&info("Cursor", "1.0"), "shop", "default")
            .unwrap();
        clients
            .seen(&info("Cursor", "1.1"), "shop", "default")
            .unwrap();
        let seen = clients.list().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].version, "1.1");
    }

    #[tokio::test]
    async fn a_sighting_is_written_at_most_once_a_minute() {
        let clients = clients().await;
        clients
            .seen(&info("Cursor", "1.0"), "shop", "default")
            .unwrap();
        let set_last_seen = |ms: i64| {
            clients
                .store
                .query(|conn| {
                    conn.execute("UPDATE mcp_client SET last_seen = ?1", [ms])?;
                    Ok(())
                })
                .unwrap()
        };
        // Seen just now: not written again.
        let recent = now_ms() as i64 - 1_000;
        set_last_seen(recent);
        clients
            .seen(&info("Cursor", "1.0"), "shop", "default")
            .unwrap();
        assert_eq!(clients.list().unwrap()[0].last_seen_ms, recent as u64);
        // Seen a while ago: written.
        set_last_seen(1);
        clients
            .seen(&info("Cursor", "1.0"), "shop", "default")
            .unwrap();
        let seen = &clients.list().unwrap()[0];
        assert!(seen.last_seen_ms > recent as u64);
        assert!(seen.first_seen_ms <= seen.last_seen_ms);
    }

    fn call(tool: &str, arguments: Value) -> ToolCall {
        ToolCall {
            tool: tool.to_string(),
            arguments,
            started_ms: 1_000,
            duration_ms: 12,
            failed: false,
            platform: false,
        }
    }

    #[tokio::test]
    async fn the_tools_called_are_kept_per_checkout_latest_first() {
        let clients = clients().await;
        let claude = info("Claude Code", "2.1");
        clients
            .called(
                Some(&claude),
                "shop",
                "default",
                &call("logs", json!({ "app": "/src/shop", "service": "orders" })),
            )
            .unwrap();
        clients
            .called(
                None,
                "shop",
                "default",
                &ToolCall {
                    failed: true,
                    ..call("status", json!({ "app": "/src/shop" }))
                },
            )
            .unwrap();
        clients
            .called(Some(&claude), "shop", "feature", &call("status", json!({})))
            .unwrap();

        let calls = clients.calls("shop", "default", 10).unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls[0].id > calls[1].id);
        assert_eq!(
            (calls[0].client.as_str(), calls[0].call.tool.as_str()),
            ("", "status")
        );
        assert!(calls[0].call.failed);
        assert_eq!(calls[0].call.arguments, json!({}));
        assert_eq!(calls[1].client, "Claude Code");
        assert_eq!(calls[1].call.arguments, json!({ "service": "orders" }));
        assert_eq!(
            (calls[1].call.started_ms, calls[1].call.duration_ms),
            (1_000, 12)
        );
        assert_eq!(clients.calls("shop", "default", 1).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_platform_tool_call_is_kept_marked_without_its_app_slug() {
        let clients = clients().await;
        let claude = info("Claude Code", "2.1");
        clients
            .called(
                Some(&claude),
                "shop",
                "default",
                &ToolCall {
                    failed: true,
                    platform: true,
                    ..call(
                        "rollout_list",
                        json!({ "app_slug": "shop-a4b2", "env_name": "staging" }),
                    )
                },
            )
            .unwrap();
        clients
            .called(Some(&claude), "shop", "default", &call("status", json!({})))
            .unwrap();
        let calls = clients.calls("shop", "default", 10).unwrap();
        assert_eq!(
            calls
                .iter()
                .map(|c| (c.call.tool.as_str(), c.call.platform, c.call.failed))
                .collect::<Vec<_>>(),
            [("status", false, false), ("rollout_list", true, true)]
        );
        assert_eq!(calls[1].call.arguments, json!({ "env_name": "staging" }));
    }

    #[tokio::test]
    async fn only_the_latest_calls_are_kept() {
        let clients = clients().await;
        for n in 0..KEPT_CALLS + 5 {
            clients
                .called(None, "shop", "default", &call("call", json!({ "n": n })))
                .unwrap();
        }
        clients
            .called(None, "shop", "feature", &call("status", json!({})))
            .unwrap();
        let calls = clients.calls("shop", "default", KEPT_CALLS * 2).unwrap();
        assert_eq!(calls.len(), KEPT_CALLS);
        assert_eq!(calls[0].call.arguments, json!({ "n": KEPT_CALLS + 4 }));
        assert_eq!(clients.calls("shop", "feature", 10).unwrap().len(), 1);
    }

    #[test]
    fn what_a_tool_writes_is_not_kept_and_long_values_are_cut() {
        let kept = kept_arguments(
            "secrets_set",
            &json!({ "app": "/src/shop", "name": "StripeKey", "value": "sk_live_123" }),
        );
        assert_eq!(kept, json!({ "name": "StripeKey" }));
        let kept = kept_arguments(
            "objects_write",
            &json!({ "bucket": "avatars", "key": "a.png", "base64": "AAAA" }),
        );
        assert_eq!(kept, json!({ "bucket": "avatars", "key": "a.png" }));
        // A bug report's text is kept with the report, not here too.
        let kept = kept_arguments(
            "bug_report",
            &json!({ "kind": "bug", "title": "t", "description": "d", "reproducer": "r" }),
        );
        assert_eq!(kept, json!({ "kind": "bug" }));

        let long = "x".repeat(MAX_ARGUMENT + 10);
        let kept = kept_arguments("postgres_query", &json!({ "sql": long, "rows": [long] }));
        let cut = format!("{}…", "x".repeat(MAX_ARGUMENT));
        assert_eq!(kept, json!({ "sql": cut, "rows": [cut] }));
        assert_eq!(kept_arguments("status", &Value::Null), json!({}));
    }

    #[test]
    fn the_values_of_headers_and_attributes_are_not_kept() {
        let kept = kept_arguments(
            "call",
            &json!({
                "path": "/orders",
                "headers": { "Authorization": "Bearer sk_live_123", "Accept": "application/json" },
                "body": { "item": 7 },
            }),
        );
        assert_eq!(
            kept,
            json!({
                "path": "/orders",
                "headers": { "Authorization": "…", "Accept": "…" },
                "body": { "item": 7 },
            })
        );
        let kept = kept_arguments(
            "pubsub_publish",
            &json!({ "topic": "orders", "message": {}, "attributes": { "token": "secret" } }),
        );
        assert_eq!(
            kept,
            json!({ "topic": "orders", "message": {}, "attributes": { "token": "…" } })
        );
        let kept = kept_arguments("call", &json!({ "path": "/", "headers": "Cookie: a=b" }));
        assert_eq!(kept, json!({ "path": "/", "headers": "…" }));
    }

    #[test]
    fn what_a_platform_tool_writes_or_authenticates_with_is_not_kept() {
        let kept = kept_arguments(
            "objects_upload",
            &json!({ "app_slug": "shop-a4b2", "bucket": "avatars", "key": "a.png", "content": "AAAA" }),
        );
        assert_eq!(kept, json!({ "bucket": "avatars", "key": "a.png" }));
        let kept = kept_arguments(
            "api_call",
            &json!({ "path": "/orders", "headers": { "Authorization": "Bearer sk_live_123" } }),
        );
        assert_eq!(
            kept,
            json!({ "path": "/orders", "headers": { "Authorization": "…" } })
        );
    }

    #[test]
    fn long_lists_deep_values_and_large_arguments_are_cut() {
        let numbers: Vec<usize> = (0..MAX_ITEMS + 5).collect();
        let kept = kept_arguments("postgres_query", &json!({ "params": numbers }));
        let mut expected: Vec<Value> = (0..MAX_ITEMS).map(|n| json!(n)).collect();
        expected.push(json!("… 5 more"));
        assert_eq!(kept, json!({ "params": expected }));

        let fields: Map<String, Value> = (0..MAX_ITEMS + 3)
            .map(|n| (format!("f{n:02}"), json!(n)))
            .collect();
        let kept = kept_arguments("config_set", &json!({ "value": fields }));
        assert_eq!(kept["value"].as_object().unwrap().len(), MAX_ITEMS + 1);
        assert_eq!(kept["value"]["…"], json!("3 more"));

        let kept = kept_arguments(
            "call",
            &json!({ "body": { "a": { "b": { "c": 1, "d": { "e": 1 } } } } }),
        );
        assert_eq!(
            kept,
            json!({ "body": { "a": { "b": { "c": 1, "d": "…" } } } })
        );

        // Within each limit, but too large in all: the largest value goes.
        let message: Vec<String> = (0..MAX_ITEMS).map(|_| "é".repeat(MAX_ARGUMENT)).collect();
        let kept = kept_arguments(
            "pubsub_publish",
            &json!({ "topic": "orders", "message": message }),
        );
        assert_eq!(kept, json!({ "topic": "orders", "message": "…" }));

        // However large and deep, what is kept is small.
        let wide: Vec<Value> = (0..1000).map(|_| json!([message.clone()])).collect();
        let huge: Map<String, Value> = (0..100)
            .map(|n| (format!("k{n}"), json!([wide.clone()])))
            .collect();
        let kept = kept_arguments("call", &Value::Object(huge));
        assert!(kept.to_string().len() <= MAX_ARGUMENTS, "{kept}");
    }

    #[tokio::test]
    async fn the_latest_calls_are_those_started_last() {
        let clients = clients().await;
        let started = |started_ms, n: usize| ToolCall {
            started_ms,
            ..call("call", json!({ "n": n }))
        };
        // A long call, started first, that finishes after a short one.
        clients
            .called(None, "shop", "default", &started(2_000, 0))
            .unwrap();
        clients
            .called(None, "shop", "default", &started(1_000, 1))
            .unwrap();
        let calls = clients.calls("shop", "default", 10).unwrap();
        let ns: Vec<&Value> = calls.iter().map(|c| &c.call.arguments["n"]).collect();
        assert_eq!(ns, [&json!(0), &json!(1)]);

        // What is forgotten is what started first, not what was noted first.
        for n in 2..KEPT_CALLS + 1 {
            clients
                .called(None, "shop", "default", &started(3_000, n))
                .unwrap();
        }
        let calls = clients.calls("shop", "default", KEPT_CALLS * 2).unwrap();
        assert_eq!(calls.len(), KEPT_CALLS);
        assert_eq!(calls.last().unwrap().call.arguments, json!({ "n": 0 }));
    }
}
