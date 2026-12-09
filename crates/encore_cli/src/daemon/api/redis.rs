//! `RedisDatabases`: what an app's Redis databases hold on the session's local
//! Redis server.
//!
//! Every Redis database of the app is one logical database of the local
//! server, mounted by name for a number the server hands out, with its keys
//! under a prefix of its name (see [`redis_key_prefix`]). The service takes the prefix off
//! the keys it shows and puts it on the ones it is given: a key is as the
//! app's code names it. The MCP server's `redis_*` tools see the same.

use std::sync::Arc;

use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};
use encore_daemon_api as v3;
use encore_infra_emu::redis::{Expiry, Handle, KeyInfo, NewValue, Value};
use v3::__buffa::oneof::get_redis_key_response::Value as Held;
use v3::__buffa::oneof::redis_expiry::When;
use v3::__buffa::oneof::set_redis_key_request::Value as Given;

use super::{Api, Target, status};
use crate::daemon::run::runtime_config::{redis_key_prefix, redis_names};
use crate::daemon::workspace::Workspace;

/// How many keys a page holds when the client does not say, and at most.
const DEFAULT_PAGE: usize = 100;
const MAX_PAGE: usize = 1000;
/// How much of a value GetKey returns: a collection's first elements, a
/// string's first bytes.
const MAX_ELEMENTS: usize = 1000;
const MAX_TEXT_BYTES: usize = 1 << 20;

#[allow(refining_impl_trait)]
impl v3::RedisDatabases for Api {
    async fn list(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ListRedisDatabasesRequest>,
    ) -> ServiceResult<v3::ListRedisDatabasesResponse> {
        Response::ok(self.redis_list(request.to_owned_message()).await?)
    }

    async fn list_keys(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ListRedisKeysRequest>,
    ) -> ServiceResult<v3::ListRedisKeysResponse> {
        let request = request.to_owned_message();
        let db = self
            .redis_database(&request.workspace, &request.database)
            .await?;
        let pattern = match request.pattern.as_str() {
            "" => "*",
            pattern => pattern,
        };
        let matching = db.handle.keys(db.index, &db.prefix, pattern);
        let total = matching.len() as u64;
        let (page, next_page_token) =
            page(matching, &request.page_token, page_size(request.page_size));
        Response::ok(v3::ListRedisKeysResponse {
            keys: page.iter().map(|info| db.key(info)).collect(),
            next_page_token,
            total,
            ..Default::default()
        })
    }

    async fn get_key(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::GetRedisKeyRequest>,
    ) -> ServiceResult<v3::GetRedisKeyResponse> {
        let request = request.to_owned_message();
        let db = self
            .redis_database(&request.workspace, &request.database)
            .await?;
        let (info, value) = db
            .lookup(&request.key)
            .ok_or_else(|| no_such_key(&request.key, &db.name))?;
        let key = sized(&info, Some(&value));
        let (value, truncated) = held(value);
        Response::ok(v3::GetRedisKeyResponse {
            key: key.into(),
            value,
            truncated,
            ..Default::default()
        })
    }

    async fn delete_keys(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::DeleteRedisKeysRequest>,
    ) -> ServiceResult<v3::DeleteRedisKeysResponse> {
        let request = request.to_owned_message();
        let db = self
            .redis_database(&request.workspace, &request.database)
            .await?;
        let keys: Vec<String> = match (request.keys.is_empty(), request.pattern.is_empty()) {
            (false, true) => request.keys,
            (true, false) => db
                .handle
                .keys(db.index, &db.prefix, &request.pattern)
                .into_iter()
                .map(|info| info.key)
                .collect(),
            _ => {
                return Err(ConnectError::invalid_argument(
                    "specify either `keys` or `pattern`, not both or neither",
                ));
            }
        };
        let deleted = db.handle.delete(db.index, &db.prefix, &keys) as u64;
        Response::ok(v3::DeleteRedisKeysResponse {
            deleted,
            ..Default::default()
        })
    }

    async fn set_key(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::SetRedisKeyRequest>,
    ) -> ServiceResult<v3::SetRedisKeyResponse> {
        let request = request.to_owned_message();
        let value = match request.value {
            Some(Given::Text(text)) => NewValue::String(text),
            Some(Given::List(list)) => NewValue::List(list.values),
            Some(Given::Set(set)) => NewValue::Set(set.values),
            None => {
                return Err(ConnectError::invalid_argument(
                    "specify a value type for the key: text, list, or set",
                ));
            }
        };
        let expiry = expiry(request.expiry.as_option())?;
        let db = self
            .redis_database(&request.workspace, &request.database)
            .await?;
        db.handle
            .write(db.index, &db.prefix, &request.key, value, expiry)
            .await
            .map_err(refused)?;
        Response::ok(v3::SetRedisKeyResponse {
            key: db.lookup_key(&request.key).into(),
            ..Default::default()
        })
    }

    async fn set_key_expiry(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::SetRedisKeyExpiryRequest>,
    ) -> ServiceResult<v3::SetRedisKeyExpiryResponse> {
        let request = request.to_owned_message();
        let ttl = match expiry(request.expiry.as_option())? {
            Expiry::Never => None,
            Expiry::In(ttl) => Some(ttl),
            Expiry::Keep => {
                return Err(ConnectError::invalid_argument(
                    "specify when the key expires: never, or a duration",
                ));
            }
        };
        let db = self
            .redis_database(&request.workspace, &request.database)
            .await?;
        let found = db
            .handle
            .expire(db.index, &db.prefix, &request.key, ttl)
            .await
            .map_err(refused)?;
        if !found {
            return Err(no_such_key(&request.key, &db.name));
        }
        Response::ok(v3::SetRedisKeyExpiryResponse {
            key: db.lookup_key(&request.key).into(),
            ..Default::default()
        })
    }

    async fn list_calls(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ListRedisCallsRequest>,
    ) -> ServiceResult<v3::ListRedisCallsResponse> {
        Response::ok(self.redis_calls(request.to_owned_message()).await?)
    }

    async fn increment_key(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::IncrementRedisKeyRequest>,
    ) -> ServiceResult<v3::IncrementRedisKeyResponse> {
        let request = request.to_owned_message();
        if !request.by.is_finite() {
            return Err(ConnectError::invalid_argument(
                "increment must be a finite number",
            ));
        }
        let db = self
            .redis_database(&request.workspace, &request.database)
            .await?;
        if let Some(info) = db.handle.info(db.index, &db.prefix, &request.key)
            && info.kind != "string"
        {
            return Err(ConnectError::failed_precondition(format!(
                "{:?} holds a {}, not a number",
                request.key, info.kind
            )));
        }
        let value = db
            .handle
            .increment(db.index, &db.prefix, &request.key, request.by)
            .await
            .map_err(refused)?;
        Response::ok(v3::IncrementRedisKeyResponse {
            value,
            key: db.lookup_key(&request.key).into(),
            ..Default::default()
        })
    }
}

/// What ListCalls lists: the calls of the checkout `target`, from its
/// telemetry store, each with the database it was made on.
impl Api {
    async fn redis_calls(
        &self,
        request: v3::ListRedisCallsRequest,
    ) -> Result<v3::ListRedisCallsResponse, ConnectError> {
        let target = self.target(&request.workspace)?;
        let cluster =
            crate::daemon::cluster_id_with_namespace(&target.app_root, target.namespace.as_deref());
        // An app that has never run has no store, and has made no calls.
        if !crate::daemon::run::resources::trace_db_path_for(&cluster).exists() {
            return Ok(v3::ListRedisCallsResponse {
                cursor: request.after.unwrap_or_default(),
                ..Default::default()
            });
        }
        let prefixes = self.redis_prefixes(&target).await?;
        let store =
            crate::daemon::open_trace_store(&target.root(), target.namespace.as_deref(), false)
                .await
                .map_err(status)?;
        // Named as its records name it (see the workspace's hub).
        let workspace = crate::daemon::workspace::WorkspaceId::resolve(&target.app_root).worktree;
        let (after, limit) = (request.after, request.limit);
        let rows = tokio::task::spawn_blocking(move || {
            store.cache_calls(&crate::daemon::trace::CacheCallQuery {
                workspace: Some(&workspace),
                after,
                limit,
            })
        })
        .await
        .map_err(|err| ConnectError::internal(err.to_string()))?
        .map_err(|err| ConnectError::internal(format!("read the telemetry store: {err}")))?;

        let cursor = rows
            .last()
            .map(|row| row.seq)
            .or(request.after)
            .unwrap_or_default();
        let calls = rows
            .into_iter()
            .map(|row| {
                let (database, key) = of_call(&prefixes, &row.database, &row.key);
                let keys = row
                    .keys
                    .iter()
                    .map(|k| of_call(&prefixes, &row.database, k).1)
                    .collect();
                v3::RedisCall {
                    started_at_unix_nanos: row.start_unix_nanos,
                    database,
                    operation: row.operation,
                    key,
                    keys,
                    result: row.result,
                    service: row.service,
                    request: row.request,
                    route: row.route,
                    trace_id: row.trace_id.to_string(),
                    span_id: row.span_id.to_string(),
                    ..Default::default()
                }
            })
            .collect();
        Ok(v3::ListRedisCallsResponse {
            calls,
            cursor,
            ..Default::default()
        })
    }

    /// The app's Redis databases, by name, and the prefix each one's keys
    /// are under.
    async fn redis_prefixes(&self, target: &Target) -> Result<Vec<(String, String)>, ConnectError> {
        let app = parse(&self.daemon.workspaces, target).await?;
        Ok(app
            .data
            .resources
            .as_ref()
            .map(|resources| {
                redis_names(resources)
                    .into_iter()
                    .map(|name| (name.to_string(), redis_key_prefix(name)))
                    .collect()
            })
            .unwrap_or_default())
    }
}

/// The database a call was made on — the one its span records, or, for a
/// call whose runtime recorded none, the one its key is of — and the key as
/// the app's code names it.
fn of_call(prefixes: &[(String, String)], database: &str, key: &str) -> (String, String) {
    if database.is_empty() {
        return of_database(prefixes, key);
    }
    let key = key
        .strip_prefix(redis_key_prefix(database).as_str())
        .unwrap_or(key);
    (database.to_string(), key.to_string())
}

/// The database a key as a client sent it is of — the one with the longest
/// prefix it begins with — and the key as the app's code names it. A key
/// under no database's prefix is no database's, and is given whole.
fn of_database(prefixes: &[(String, String)], key: &str) -> (String, String) {
    prefixes
        .iter()
        .filter(|(_, prefix)| key.starts_with(prefix.as_str()))
        .max_by_key(|(_, prefix)| prefix.len())
        .map(|(name, prefix)| (name.clone(), key[prefix.len()..].to_string()))
        .unwrap_or_else(|| (String::new(), key.to_string()))
}

/// When a key is to expire, as a request says; unset is to keep it.
fn expiry(given: Option<&v3::RedisExpiry>) -> Result<Expiry, ConnectError> {
    Ok(match given.and_then(|expiry| expiry.when.as_ref()) {
        None | Some(When::Keep(_)) => Expiry::Keep,
        Some(When::Never(_)) => Expiry::Never,
        Some(When::InMs(0)) => {
            return Err(ConnectError::invalid_argument(
                "expiration must be at least 1 ms (delete the key to remove it immediately)",
            ));
        }
        Some(When::InMs(ms)) => Expiry::In(std::time::Duration::from_millis(*ms)),
    })
}

/// A write the server refused: not a number to increment, say.
fn refused(err: encore_infra_emu::redis::Error) -> ConnectError {
    ConnectError::failed_precondition(err.to_string())
}

/// The handlers' work, for callers in the daemon that are not clients of
/// the API over the wire.
impl Api {
    pub(crate) async fn redis_list(
        &self,
        request: v3::ListRedisDatabasesRequest,
    ) -> Result<v3::ListRedisDatabasesResponse, ConnectError> {
        let target = self.target(&request.workspace)?;
        let workspace = self.daemon.workspaces.get(&target.app_root);
        let app = parse(&self.daemon.workspaces, &target).await?;
        let live = match &workspace {
            Some(workspace) => live_server(workspace).await,
            None => None,
        };

        let Some(resources) = app.data.resources.as_ref() else {
            return Ok(v3::ListRedisDatabasesResponse::default());
        };
        let databases = redis_names(resources)
            .into_iter()
            .map(|name| {
                let declared = &resources.redis_databases[name];
                let def = declared.def.as_ref();
                let prefix = redis_key_prefix(name);
                // Until the server has mounted it, it holds nothing.
                let mounted = live
                    .as_ref()
                    .and_then(|server| Some((server, server.number(name)?)));
                let (key_count, value_bytes, uri) = match mounted {
                    Some((server, index)) => {
                        let keys = server.handle.keys(index, &prefix, "*");
                        let bytes = keys
                            .iter()
                            .filter_map(|info| server.handle.value(index, &prefix, &info.key))
                            .map(|value| measure(&value).0)
                            .sum();
                        let uri = format!("redis://{}/{index}", server.host);
                        (keys.len() as u64, bytes, uri)
                    }
                    None => (0, 0, String::new()),
                };
                v3::RedisDatabaseInfo {
                    name: name.to_string(),
                    persistent: def.is_some_and(|def| def.persistent),
                    doc: def.and_then(|def| def.doc.clone()).unwrap_or_default(),
                    key_count,
                    value_bytes,
                    uri,
                    key_prefix: prefix,
                    ..Default::default()
                }
            })
            .collect();
        Ok(v3::ListRedisDatabasesResponse {
            databases,
            running: live.is_some(),
            ..Default::default()
        })
    }

    /// The Redis database `name` of the workspace's session, where its local
    /// server holds it.
    async fn redis_database(
        &self,
        workspace: &buffa::MessageField<v3::WorkspaceRef>,
        name: &str,
    ) -> Result<RedisDatabase, ConnectError> {
        let target = self.target(workspace)?;
        let workspace = self
            .daemon
            .workspaces
            .get(&target.app_root)
            .ok_or_else(not_running)?;
        let app = workspace.control().meta().await.ok_or_else(not_running)?;
        let declared = app
            .data
            .resources
            .as_ref()
            .is_some_and(|resources| resources.redis_databases.contains_key(name));
        if !declared {
            return Err(ConnectError::not_found(format!(
                "Redis database {name:?} not found"
            )));
        }
        let server = live_server(&workspace).await.ok_or_else(not_running)?;
        let index = server.number(name).ok_or_else(|| {
            ConnectError::failed_precondition(format!(
                "Redis database {name:?} is not mounted on the local server yet"
            ))
        })?;
        Ok(RedisDatabase {
            prefix: redis_key_prefix(name),
            name: name.to_string(),
            index,
            handle: server.handle,
        })
    }
}

async fn parse(
    workspaces: &Arc<crate::daemon::workspace::Registry>,
    target: &Target,
) -> Result<encore_parser::AppProto, ConnectError> {
    crate::daemon::app_meta(workspaces, &target.app_root)
        .await
        .map_err(status)
}

/// The session's local Redis server, while it runs.
struct LiveServer {
    handle: Handle,
    /// `host:port`.
    host: String,
    /// The logical database each of the app's Redis databases is mounted as,
    /// by name.
    databases: std::collections::BTreeMap<String, i32>,
}

impl LiveServer {
    /// The logical database `name` is mounted as, once it is.
    fn number(&self, name: &str) -> Option<usize> {
        self.databases.get(name).map(|&n| n as usize)
    }
}

async fn live_server(workspace: &Arc<Workspace>) -> Option<LiveServer> {
    let outputs = workspace.control().outputs().await?;
    let outputs = outputs.lock().expect("outputs poisoned");
    let cache = outputs.cache.as_ref()?;
    Some(LiveServer {
        handle: outputs.redis.clone()?,
        host: cache.host.clone(),
        databases: cache.databases.clone(),
    })
}

fn not_running() -> ConnectError {
    ConnectError::failed_precondition(
        "the local Redis server is not running; start an app session first",
    )
}

fn no_such_key(key: &str, database: &str) -> ConnectError {
    ConnectError::not_found(format!("Redis database {database:?} has no key {key:?}"))
}

/// One of the app's Redis databases, where the local server holds it.
struct RedisDatabase {
    name: String,
    index: usize,
    prefix: String,
    handle: Handle,
}

impl RedisDatabase {
    /// The key `info` names, with its size.
    fn key(&self, info: &KeyInfo) -> v3::RedisKey {
        sized(info, Some(&value_of(self, info)))
    }

    /// The key `key` as it is now, sized, if it is there.
    fn lookup_key(&self, key: &str) -> Option<v3::RedisKey> {
        let (info, value) = self.lookup(key)?;
        Some(sized(&info, Some(&value)))
    }

    /// What kind of key `key` is, and what it holds, if it is there.
    fn lookup(&self, key: &str) -> Option<(KeyInfo, Value)> {
        let info = self.handle.info(self.index, &self.prefix, key)?;
        let value = self.handle.value(self.index, &self.prefix, key)?;
        Some((info, value))
    }
}

/// What a key holds; a key gone since it was listed holds nothing.
fn value_of(db: &RedisDatabase, info: &KeyInfo) -> Value {
    db.handle
        .value(db.index, &db.prefix, &info.key)
        .unwrap_or(Value::Unreadable(info.kind))
}

fn sized(info: &KeyInfo, value: Option<&Value>) -> v3::RedisKey {
    let (size_bytes, length) = value.map(measure).unwrap_or_default();
    v3::RedisKey {
        key: info.key.clone(),
        kind: info.kind.to_string(),
        ttl_ms: info.ttl.map(|ttl| ttl.as_millis() as u64),
        size_bytes,
        length,
        ..Default::default()
    }
}

/// How many bytes a value holds, and how many elements.
fn measure(value: &Value) -> (u64, u64) {
    let sum = |items: &mut dyn Iterator<Item = usize>| -> u64 { items.map(|n| n as u64).sum() };
    match value {
        Value::String(text) => (text.len() as u64, 1),
        Value::List(items) | Value::Set(items) => {
            (sum(&mut items.iter().map(String::len)), items.len() as u64)
        }
        Value::Hash(fields) => (
            sum(&mut fields
                .iter()
                .map(|(field, value)| field.len() + value.len())),
            fields.len() as u64,
        ),
        Value::SortedSet(members) => (
            sum(&mut members.iter().map(|(member, _)| member.len())),
            members.len() as u64,
        ),
        Value::Unreadable(_) => (0, 0),
    }
}

/// A value as GetKey returns it, cut to what it returns at most, and whether
/// it was cut.
fn held(value: Value) -> (Option<Held>, bool) {
    fn first<T>(mut items: Vec<T>) -> (Vec<T>, bool) {
        let cut = items.len() > MAX_ELEMENTS;
        items.truncate(MAX_ELEMENTS);
        (items, cut)
    }
    match value {
        Value::String(mut text) => {
            let cut = text.len() > MAX_TEXT_BYTES;
            if cut {
                let mut end = MAX_TEXT_BYTES;
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                text.truncate(end);
            }
            (Some(Held::Text(text)), cut)
        }
        Value::List(items) => {
            let (values, cut) = first(items);
            let list = v3::RedisValues {
                values,
                ..Default::default()
            };
            (Some(Held::List(Box::new(list))), cut)
        }
        Value::Set(mut members) => {
            members.sort();
            let (values, cut) = first(members);
            let set = v3::RedisValues {
                values,
                ..Default::default()
            };
            (Some(Held::Set(Box::new(set))), cut)
        }
        Value::Hash(mut fields) => {
            fields.sort();
            let (fields, cut) = first(fields);
            let hash = v3::RedisHash {
                fields: fields
                    .into_iter()
                    .map(|(field, value)| v3::RedisHashField {
                        field,
                        value,
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            };
            (Some(Held::Hash(Box::new(hash))), cut)
        }
        Value::SortedSet(members) => {
            let (members, cut) = first(members);
            let set = v3::RedisSortedSet {
                members: members
                    .into_iter()
                    .map(|(member, score)| v3::RedisScoredMember {
                        member,
                        score,
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            };
            (Some(Held::SortedSet(Box::new(set))), cut)
        }
        Value::Unreadable(_) => (None, false),
    }
}

/// How many keys a page holds: what was asked, within reason.
fn page_size(asked: u32) -> usize {
    match asked {
        0 => DEFAULT_PAGE,
        asked => (asked as usize).min(MAX_PAGE),
    }
}

/// The page of `keys` (sorted) after `token` — the last key of the page
/// before — and the token for the page after it, empty on the last.
fn page(keys: Vec<KeyInfo>, token: &str, size: usize) -> (Vec<KeyInfo>, String) {
    let start = keys.partition_point(|info| !token.is_empty() && info.key.as_str() <= token);
    let mut page: Vec<KeyInfo> = keys.into_iter().skip(start).take(size + 1).collect();
    let next = if page.len() > size {
        page.truncate(size);
        page.last().map(|info| info.key.clone()).unwrap_or_default()
    } else {
        String::new()
    };
    (page, next)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(key: &str) -> KeyInfo {
        KeyInfo {
            key: key.to_string(),
            kind: "string",
            ttl: None,
        }
    }

    fn keys(names: &[&str]) -> Vec<KeyInfo> {
        names.iter().map(|name| info(name)).collect()
    }

    fn names(page: &[KeyInfo]) -> Vec<&str> {
        page.iter().map(|info| info.key.as_str()).collect()
    }

    #[test]
    fn a_called_key_is_of_the_database_whose_prefix_it_has() {
        let prefixes = vec![
            ("sessions".to_string(), "sessions/".to_string()),
            ("sessions/admin".to_string(), "sessions/admin/".to_string()),
        ];
        assert_eq!(
            of_database(&prefixes, "sessions/cart/1"),
            ("sessions".to_string(), "cart/1".to_string())
        );
        assert_eq!(
            of_database(&prefixes, "sessions/admin/x"),
            ("sessions/admin".to_string(), "x".to_string())
        );
        assert_eq!(
            of_database(&prefixes, "other/x"),
            (String::new(), "other/x".to_string())
        );
    }

    #[test]
    fn a_call_is_of_the_database_its_span_records() {
        let prefixes = vec![
            ("sessions".to_string(), "sessions/".to_string()),
            ("sessions/admin".to_string(), "sessions/admin/".to_string()),
        ];
        // A keyless call, a SCAN, or one made with key capture off.
        assert_eq!(
            of_call(&prefixes, "sessions", ""),
            ("sessions".to_string(), String::new())
        );
        // Recorded, the database is not told from the key.
        assert_eq!(
            of_call(&prefixes, "sessions", "sessions/admin/x"),
            ("sessions".to_string(), "admin/x".to_string())
        );
        // A call stored before spans recorded it is told from its key.
        assert_eq!(
            of_call(&prefixes, "", "sessions/admin/x"),
            ("sessions/admin".to_string(), "x".to_string())
        );
    }

    #[test]
    fn keys_are_read_a_page_at_a_time() {
        let all = ["a", "b", "c", "d", "e"];
        let (first, next) = page(keys(&all), "", 2);
        assert_eq!(names(&first), ["a", "b"]);
        assert_eq!(next, "b");
        let (second, next) = page(keys(&all), &next, 2);
        assert_eq!(names(&second), ["c", "d"]);
        let (last, next) = page(keys(&all), &next, 2);
        assert_eq!(names(&last), ["e"]);
        assert_eq!(next, "");
    }

    #[test]
    fn a_value_is_measured_in_bytes_and_elements() {
        assert_eq!(measure(&Value::String("hello".into())), (5, 1));
        assert_eq!(measure(&Value::List(vec!["ab".into(), "c".into()])), (3, 2));
        assert_eq!(
            measure(&Value::Hash(vec![("name".into(), "ada".into())])),
            (7, 1)
        );
        assert_eq!(
            measure(&Value::SortedSet(vec![
                ("a".into(), 1.0),
                ("bc".into(), 2.0)
            ])),
            (3, 2)
        );
        assert_eq!(measure(&Value::Unreadable("stream")), (0, 0));
    }

    #[test]
    fn a_large_value_is_cut_short_and_says_so() {
        let (value, cut) = held(Value::List((0..1500).map(|i| i.to_string()).collect()));
        assert!(cut);
        match value {
            Some(Held::List(list)) => assert_eq!(list.values.len(), MAX_ELEMENTS),
            other => panic!("a list, not {other:?}"),
        }
        let (value, cut) = held(Value::String("é".repeat(MAX_TEXT_BYTES)));
        assert!(cut);
        match value {
            Some(Held::Text(text)) => assert!(text.len() <= MAX_TEXT_BYTES),
            other => panic!("text, not {other:?}"),
        }
        let (_, cut) = held(Value::Set(vec!["b".into(), "a".into()]));
        assert!(!cut);
    }
}
