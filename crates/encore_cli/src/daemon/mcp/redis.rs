//! The Redis tools: what the app's Redis databases hold on the session's
//! local Redis server.
//!
//! Every Redis database of the app — the cache clusters of the SDKs that
//! declare those included — is one logical database of the one local server,
//! the one it is mounted as there, with its keys under a prefix of its name
//! (see [`redis_names`](crate::daemon::run::runtime_config::redis_names)). The
//! tools take the prefix off what they show and put it on what they are
//! given: a key is as the app's code names it.

use encore_infra_emu::redis::{Handle, Value as Held};
use serde_json::{Map, Value, json};

use super::{MAX_TEXT, Tools, clip, number, text};
use crate::daemon::run::runtime_config::{redis_key_prefix, redis_names};

/// How many keys `redis_keys` shows when it is not told.
const KEYS_DEFAULT: u64 = 100;

/// One of the app's Redis databases, where the local server holds it.
struct Database {
    name: String,
    handle: Handle,
    index: usize,
    prefix: String,
}

impl Tools {
    /// The Redis database `args` names (or the app's only one), opening the
    /// app's session for its server if need be.
    async fn redis_database(&self, args: &Map<String, Value>) -> Result<Database, String> {
        let workspace = self.serving().await?;
        workspace.control().sync().await;
        let meta = workspace
            .control()
            .meta()
            .await
            .ok_or("the app's source has not been parsed: `status` says why")?;
        let names: Vec<String> = meta
            .data
            .resources
            .as_ref()
            .map(|resources| {
                redis_names(resources)
                    .into_iter()
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let name = match text(args, "database") {
            Some(name) => name,
            None => match names.as_slice() {
                [only] => only.clone(),
                [] => return Err("the app declares no Redis databases".to_string()),
                many => {
                    return Err(format!(
                        "`database` is required: the app has {}",
                        many.join(", ")
                    ));
                }
            },
        };
        if !names.contains(&name) {
            return Err(format!(
                "the app has no Redis database {name:?}; it has {}",
                names.join(", ")
            ));
        }
        let outputs = workspace
            .control()
            .outputs()
            .await
            .ok_or("the app's session has ended")?;
        let (handle, index) = {
            let outputs = outputs.lock().expect("outputs poisoned");
            let handle = outputs
                .redis
                .clone()
                .ok_or("the session's local Redis server is not running")?;
            let index = outputs
                .cache
                .as_ref()
                .and_then(|cache| cache.databases.get(&name).copied())
                .ok_or_else(|| format!("Redis database {name:?} is not mounted yet"))?;
            (handle, index as usize)
        };
        Ok(Database {
            prefix: redis_key_prefix(&name),
            name,
            handle,
            index,
        })
    }

    pub(super) async fn redis_keys(&self, args: &Map<String, Value>) -> Result<String, String> {
        let db = self.redis_database(args).await?;
        let pattern = text(args, "pattern").unwrap_or_else(|| "*".to_string());
        let limit = number(args, "limit").unwrap_or(KEYS_DEFAULT) as usize;
        let keys = db.handle.keys(db.index, &db.prefix, &pattern);
        if keys.is_empty() {
            return Ok(format!("no key in {} matches {pattern:?}\n", db.name));
        }
        let mut out = String::new();
        for key in keys.iter().take(limit) {
            out.push_str(&format!(
                "{}  {}{}\n",
                key.key,
                key.kind,
                match key.ttl {
                    Some(ttl) => format!("  expires in {}s", ttl.as_secs()),
                    None => String::new(),
                }
            ));
        }
        if keys.len() > limit {
            out.push_str(&format!("… and {} more\n", keys.len() - limit));
        }
        Ok(out)
    }

    pub(super) async fn redis_get(&self, args: &Map<String, Value>) -> Result<String, String> {
        let db = self.redis_database(args).await?;
        let key = text(args, "key").ok_or("`key` is required")?;
        let held = db
            .handle
            .value(db.index, &db.prefix, &key)
            .ok_or_else(|| format!("{} has no key {key:?}", db.name))?;
        let out = match held {
            Held::String(value) => format!("string\n{value}\n"),
            Held::List(items) => {
                let mut out = format!("list of {}\n", items.len());
                for (i, item) in items.iter().enumerate() {
                    out.push_str(&format!("{i}: {item}\n"));
                }
                out
            }
            Held::Set(members) => format!("set of {}\n{}\n", members.len(), members.join("\n")),
            Held::Hash(fields) => {
                let mut out = format!("hash of {}\n", fields.len());
                for (field, value) in fields {
                    out.push_str(&format!("{field}: {value}\n"));
                }
                out
            }
            Held::SortedSet(members) => {
                let mut out = format!("sorted set of {}\n", members.len());
                for (member, score) in members {
                    out.push_str(&format!("{score}  {member}\n"));
                }
                out
            }
            Held::Unreadable(kind) => format!("{kind}: this tool does not read those\n"),
        };
        Ok(clip(&out, MAX_TEXT))
    }

    pub(super) async fn redis_delete(&self, args: &Map<String, Value>) -> Result<String, String> {
        let db = self.redis_database(args).await?;
        let keys: Vec<String> = match (args.get("keys"), text(args, "pattern")) {
            (Some(Value::Array(keys)), None) => keys
                .iter()
                .filter_map(|key| key.as_str().map(str::to_string))
                .collect(),
            (None, Some(pattern)) => db
                .handle
                .keys(db.index, &db.prefix, &pattern)
                .into_iter()
                .map(|key| key.key)
                .collect(),
            _ => return Err("specify either `keys` or `pattern`, not both or neither".to_string()),
        };
        let deleted = db.handle.delete(db.index, &db.prefix, &keys);
        Ok(format!(
            "deleted {deleted} key{} from {}\n",
            if deleted == 1 { "" } else { "s" },
            db.name
        ))
    }
}

/// The Redis tools, as `tools/list` describes them.
pub(super) fn tools() -> Vec<Value> {
    let read_only = json!({ "readOnlyHint": true, "openWorldHint": false });
    let database = json!({ "type": "string", "description": "The Redis database's Encore name (a cache cluster's, for an SDK with those). May be left out when the app has only one." });
    vec![
        json!({
            "name": "redis_keys",
            "description": "List the keys one of the app's Redis databases holds in its local \
                server, with each key's type and when it expires. Keys are as the app's code \
                names them.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "database": database,
                    "pattern": { "type": "string", "description": "A Redis glob the keys match, e.g. \"session/*\". Defaults to \"*\"." },
                    "limit": { "type": "integer", "description": "How many keys to show. Defaults to 100." }
                }
            },
            "annotations": read_only,
        }),
        json!({
            "name": "redis_get",
            "description": "Read what one key of one of the app's Redis databases holds: a \
                string, a list, a set, a hash or a sorted set.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "database": database,
                    "key": { "type": "string", "description": "The key, as the app's code names it." }
                },
                "required": ["key"]
            },
            "annotations": read_only,
        }),
        json!({
            "name": "redis_delete",
            "description": "Delete keys from one of the app's Redis databases: by name, or every \
                key matching a pattern.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "database": database,
                    "keys": { "type": "array", "items": { "type": "string" }, "description": "The keys to delete." },
                    "pattern": { "type": "string", "description": "Delete every key matching this Redis glob." }
                }
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": true, "openWorldHint": false },
        }),
    ]
}
