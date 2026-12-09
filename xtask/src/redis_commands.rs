//! Generate `crates/encore_redis_commands/src/table.rs`, the Redis command
//! table, from the command JSON of a Redis checkout (`src/commands/*.json`).
//!
//! The checkout is only read: its JSON files, nothing else. Clone it into an
//! empty directory of its own, at a release tag, and name the tag and commit:
//!
//! ```text
//! dir=$(mktemp -d)
//! git clone --depth 1 --branch 7.2.17 https://github.com/redis/redis "$dir/redis"
//! cargo xtask generate-redis-commands --redis "$dir/redis" \
//!     --tag 7.2.17 --commit "$(git -C "$dir/redis" rev-parse HEAD)"
//! ```
//!
//! Redis 7.4 and later are licensed under the RSALv2 or the SSPLv1, not
//! BSD-3-Clause; the table is generated from 7.2, the last BSD release line.
//!
//! What Redis's JSON doesn't say is Encore's, and is here: which commands the
//! raw-command escape hatch refuses, which name keys in their replies, which
//! block though Redis doesn't flag them, and how the keys of commands with
//! incomplete key specs are found.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use clap::Args;
use serde_json::Value;

use crate::BuildError;

#[derive(Args)]
pub struct GenerateRedisCommandsArgs {
    /// A checkout of github.com/redis/redis at a release tag.
    #[arg(long)]
    redis: PathBuf,
    /// The checkout's release tag, recorded in the table.
    #[arg(long)]
    tag: String,
    /// The checkout's commit, recorded in the table.
    #[arg(long)]
    commit: String,
    /// Check that the checked-in table is what the checkout generates, without
    /// writing it.
    #[arg(long)]
    check: bool,
}

const OUTPUT: &str = "crates/encore_redis_commands/src/table.rs";

/// The commands the raw-command escape hatch refuses, by refusal. A refused
/// container's subcommands are refused alike. Besides these, every command
/// Redis flags `admin` is refused as `Server`, and every one in the `pubsub`
/// group as `PubSub`.
const REFUSED: &[(&str, &[&str])] = &[
    (
        "Transaction",
        &["MULTI", "EXEC", "DISCARD", "WATCH", "UNWATCH"],
    ),
    (
        "Script",
        &[
            "EVAL",
            "EVALSHA",
            "EVAL_RO",
            "EVALSHA_RO",
            "FCALL",
            "FCALL_RO",
            "FUNCTION",
            "SCRIPT",
        ],
    ),
    ("Scan", &["KEYS", "SCAN"]),
    ("SortPattern", &["SORT", "SORT_RO"]),
    ("CopyToDatabase", &["COPY"]),
    (
        "Isolation",
        &[
            "SELECT",
            "SWAPDB",
            "MOVE",
            "MIGRATE",
            "FLUSHDB",
            "FLUSHALL",
            "RANDOMKEY",
            "DBSIZE",
            "INFO",
        ],
    ),
    (
        "Connection",
        &[
            "AUTH",
            "HELLO",
            "RESET",
            "QUIT",
            "CLIENT",
            "MONITOR",
            "READONLY",
            "READWRITE",
            "ASKING",
        ],
    ),
    (
        "Server",
        &[
            "CONFIG",
            "DEBUG",
            "ACL",
            "SHUTDOWN",
            "SAVE",
            "BGSAVE",
            "BGREWRITEAOF",
            "REPLICAOF",
            "SLAVEOF",
            "CLUSTER",
        ],
    ),
];

/// The commands whose replies name keys: the pops that say which key they
/// popped from, and the stream reads.
const REPLY_NAMES_KEYS: &[&str] = &[
    "BLPOP",
    "BRPOP",
    "BZPOPMIN",
    "BZPOPMAX",
    "LMPOP",
    "BLMPOP",
    "ZMPOP",
    "BZMPOP",
    "XREAD",
    "XREADGROUP",
];

/// Commands that hold their connection until a timeout though Redis doesn't
/// flag them `blocking`.
const ALSO_BLOCKING: &[&str] = &["WAIT", "WAITAOF"];

/// Redis's `getkeys` functions the crate writes out, for the commands whose
/// key specs are incomplete.
const KEYS_FNS: &[(&str, &str)] = &[
    ("sortGetKeys", "Sort"),
    ("sortROGetKeys", "SortRo"),
    ("xreadGetKeys", "Xread"),
    ("georadiusGetKeys", "Georadius"),
    ("migrateGetKeys", "Migrate"),
];

const FLAGS: &[&str] = &[
    "WRITE",
    "READONLY",
    "DENYOOM",
    "ADMIN",
    "PUBSUB",
    "NOSCRIPT",
    "BLOCKING",
    "LOADING",
    "STALE",
    "SKIP_MONITOR",
    "SKIP_SLOWLOG",
    "ASKING",
    "FAST",
    "NO_AUTH",
    "MAY_REPLICATE",
    "SENTINEL",
    "NO_MANDATORY_KEYS",
    "PROTECTED",
    "NO_ASYNC_LOADING",
    "NO_MULTI",
    "ALLOW_BUSY",
    "TOUCHES_ARBITRARY_KEYS",
];

const ACL: &[&str] = &[
    "KEYSPACE",
    "READ",
    "WRITE",
    "SET",
    "SORTEDSET",
    "LIST",
    "HASH",
    "STRING",
    "BITMAP",
    "HYPERLOGLOG",
    "GEO",
    "STREAM",
    "PUBSUB",
    "ADMIN",
    "FAST",
    "SLOW",
    "BLOCKING",
    "DANGEROUS",
    "CONNECTION",
    "TRANSACTION",
    "SCRIPTING",
];

const KEY_FLAGS: &[&str] = &[
    "RO",
    "RW",
    "OW",
    "RM",
    "ACCESS",
    "UPDATE",
    "INSERT",
    "DELETE",
    "NOT_KEY",
    "INCOMPLETE",
    "VARIABLE_FLAGS",
];

const GROUPS: &[(&str, &str)] = &[
    ("bitmap", "Bitmap"),
    ("cluster", "Cluster"),
    ("connection", "Connection"),
    ("generic", "Generic"),
    ("geo", "Geo"),
    ("hash", "Hash"),
    ("hyperloglog", "HyperLogLog"),
    ("list", "List"),
    ("pubsub", "PubSub"),
    ("scripting", "Scripting"),
    ("server", "Server"),
    ("set", "Set"),
    ("sorted_set", "SortedSet"),
    ("stream", "Stream"),
    ("string", "String"),
    ("transactions", "Transactions"),
];

pub fn generate(repo: &Path, args: &GenerateRedisCommandsArgs) -> Result<(), BuildError> {
    let source = generate_source(&args.redis, &args.tag, &args.commit).map_err(io::Error::other)?;
    let output = repo.join(OUTPUT);
    let existing = fs::read_to_string(&output).unwrap_or_default();
    if existing == source {
        return Ok(());
    }
    if args.check {
        return Err(io::Error::other(format!(
            "{OUTPUT} is stale; run cargo xtask generate-redis-commands"
        ))
        .into());
    }
    eprintln!("generate: {}", output.display());
    fs::write(output, source)?;
    Ok(())
}

/// A command as the JSON has it, with its subcommands.
struct Spec {
    name: String,
    container: Option<String>,
    json: Value,
    subcommands: Vec<Spec>,
}

fn generate_source(redis: &Path, tag: &str, commit: &str) -> Result<String, String> {
    let dir = redis.join("src/commands");
    let mut files: Vec<PathBuf> = fs::read_dir(&dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    files.sort();
    if files.is_empty() {
        return Err(format!("no command JSON in {}", dir.display()));
    }

    let mut top = BTreeMap::new();
    let mut subs: BTreeMap<String, Vec<Spec>> = BTreeMap::new();
    for path in &files {
        let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let doc: Value =
            serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        let Value::Object(entries) = doc else {
            return Err(format!("{}: not an object", path.display()));
        };
        for (name, json) in entries {
            if strings(&json, "command_flags").contains(&"ONLY_SENTINEL".to_string()) {
                continue;
            }
            if name != name.to_ascii_uppercase() {
                return Err(format!("{}: {name} is not upper case", path.display()));
            }
            let container = json["container"].as_str().map(str::to_string);
            let spec = Spec {
                name: name.clone(),
                container: container.clone(),
                json,
                subcommands: Vec::new(),
            };
            match container {
                Some(container) => subs.entry(container).or_default().push(spec),
                None => {
                    top.insert(name, spec);
                }
            }
        }
    }
    for (container, mut list) in subs {
        let Some(parent) = top.get_mut(&container) else {
            return Err(format!("subcommands of {container}, which isn't a command"));
        };
        list.sort_by(|a, b| a.name.cmp(&b.name));
        parent.subcommands = list;
    }

    let refused = refusals(&top)?;
    for name in REPLY_NAMES_KEYS.iter().chain(ALSO_BLOCKING) {
        if !top.contains_key(*name) {
            return Err(format!("{name} isn't a command"));
        }
    }

    let mut out = String::new();
    writeln!(
        out,
        "// @generated by `cargo xtask generate-redis-commands` from Redis {tag}\n\
         // (github.com/redis/redis, commit {commit}), src/commands/*.json. Do not edit.\n\
         //\n\
         // Redis's command JSON is distributed under this notice:\n\
         //\n\
         // Copyright (c) 2006-2020, Salvatore Sanfilippo\n\
         // All rights reserved.\n\
         //\n\
         // Redistribution and use in source and binary forms, with or without\n\
         // modification, are permitted provided that the following conditions are met:\n\
         //\n\
         //   * Redistributions of source code must retain the above copyright notice,\n\
         //     this list of conditions and the following disclaimer.\n\
         //   * Redistributions in binary form must reproduce the above copyright\n\
         //     notice, this list of conditions and the following disclaimer in the\n\
         //     documentation and/or other materials provided with the distribution.\n\
         //   * Neither the name of Redis nor the names of its contributors may be used\n\
         //     to endorse or promote products derived from this software without\n\
         //     specific prior written permission.\n\
         //\n\
         // THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS \"AS IS\"\n\
         // AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE\n\
         // IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE\n\
         // ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT OWNER OR CONTRIBUTORS BE\n\
         // LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR\n\
         // CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF\n\
         // SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS\n\
         // INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN\n\
         // CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE)\n\
         // ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE\n\
         // POSSIBILITY OF SUCH DAMAGE.\n\
         \n\
         use crate::*;\n\
         \n\
         pub(crate) const REDIS_VERSION: &str = {tag:?};\n"
    )
    .unwrap();

    writeln!(out, "pub(crate) static COMMANDS: &[Command] = &[").unwrap();
    for spec in top.values() {
        command(&mut out, spec, &refused)?;
    }
    writeln!(out, "];").unwrap();
    for spec in top.values().filter(|s| !s.subcommands.is_empty()) {
        writeln!(
            out,
            "\nstatic {}: &[Command] = &[",
            subcommands_static(&spec.name)
        )
        .unwrap();
        for sub in &spec.subcommands {
            command(&mut out, sub, &refused)?;
        }
        writeln!(out, "];").unwrap();
    }
    Ok(out)
}

/// Each refused command's refusal, keyed by its full name (`CLIENT|LIST`).
fn refusals(top: &BTreeMap<String, Spec>) -> Result<BTreeMap<String, &'static str>, String> {
    let mut refused = BTreeMap::new();
    for (refusal, names) in REFUSED {
        for name in *names {
            let Some(spec) = top.get(*name) else {
                return Err(format!("the refused {name} isn't a command"));
            };
            refused.insert(name.to_string(), *refusal);
            for sub in &spec.subcommands {
                refused.insert(full_name(sub), *refusal);
            }
        }
    }
    for spec in top.values() {
        let mut each = vec![spec];
        each.extend(&spec.subcommands);
        for spec in each {
            let name = full_name(spec);
            if refused.contains_key(&name) {
                continue;
            }
            if spec.json["group"] == "pubsub" {
                refused.insert(name, "PubSub");
            } else if strings(&spec.json, "command_flags").contains(&"ADMIN".to_string()) {
                refused.insert(name, "Server");
            }
        }
        // A container whose every subcommand is refused is refused itself.
        if !spec.subcommands.is_empty()
            && !refused.contains_key(&spec.name)
            && spec
                .subcommands
                .iter()
                .all(|sub| refused.contains_key(&full_name(sub)))
        {
            let kinds: BTreeSet<_> = spec
                .subcommands
                .iter()
                .map(|sub| refused[&full_name(sub)])
                .collect();
            let kind = if kinds.len() == 1 {
                kinds.into_iter().next().unwrap()
            } else {
                "Server"
            };
            refused.insert(spec.name.clone(), kind);
        }
    }
    Ok(refused)
}

fn full_name(spec: &Spec) -> String {
    match &spec.container {
        Some(container) => format!("{container}|{}", spec.name),
        None => spec.name.clone(),
    }
}

fn subcommands_static(name: &str) -> String {
    format!("{}_SUBCOMMANDS", name.replace(['-', '|'], "_"))
}

fn command(
    out: &mut String,
    spec: &Spec,
    refused: &BTreeMap<String, &'static str>,
) -> Result<(), String> {
    let json = &spec.json;
    let name = full_name(spec);
    let flags = strings(json, "command_flags");
    for flag in &flags {
        if !FLAGS.contains(&flag.as_str()) {
            return Err(format!("{name}: unknown flag {flag}"));
        }
    }
    let has = |flag: &str| flags.iter().any(|f| f == flag);

    // Redis adds the categories its flags imply (`setImplicitACLCategories`).
    let mut acl: BTreeSet<String> = strings(json, "acl_categories").into_iter().collect();
    if has("WRITE") {
        acl.insert("WRITE".into());
    }
    if has("READONLY") && !acl.contains("SCRIPTING") {
        acl.insert("READ".into());
    }
    if has("ADMIN") {
        acl.insert("ADMIN".into());
        acl.insert("DANGEROUS".into());
    }
    if has("PUBSUB") {
        acl.insert("PUBSUB".into());
    }
    if has("FAST") {
        acl.insert("FAST".into());
    }
    if has("BLOCKING") {
        acl.insert("BLOCKING".into());
    }
    if !acl.contains("FAST") {
        acl.insert("SLOW".into());
    }
    for category in &acl {
        if !ACL.contains(&category.as_str()) {
            return Err(format!("{name}: unknown ACL category {category}"));
        }
    }

    let group = json["group"].as_str().unwrap_or_default();
    let Some((_, group)) = GROUPS.iter().find(|(g, _)| *g == group) else {
        return Err(format!("{name}: unknown group {group:?}"));
    };
    let arity = json["arity"]
        .as_i64()
        .ok_or_else(|| format!("{name}: no arity"))?;

    let mut key_specs = Vec::new();
    let mut incomplete = false;
    for ks in json["key_specs"].as_array().into_iter().flatten() {
        let ks_flags = strings(ks, "flags");
        for flag in &ks_flags {
            if !KEY_FLAGS.contains(&flag.as_str()) {
                return Err(format!("{name}: unknown key spec flag {flag}"));
            }
        }
        incomplete |= ks_flags.iter().any(|f| f == "INCOMPLETE");
        let bs = &ks["begin_search"];
        let begin = if let Some(index) = bs.get("index") {
            format!("BeginSearch::Index({})", int(index, "pos", &name)?)
        } else if let Some(keyword) = bs.get("keyword") {
            format!(
                "BeginSearch::Keyword {{ keyword: {:?}, start_from: {} }}",
                keyword["keyword"]
                    .as_str()
                    .ok_or_else(|| format!("{name}: a keyword search without a keyword"))?,
                int(keyword, "startfrom", &name)?
            )
        } else {
            incomplete = true;
            "BeginSearch::Unknown".to_string()
        };
        let fk = &ks["find_keys"];
        let find = if let Some(range) = fk.get("range") {
            format!(
                "FindKeys::Range {{ last_key: {}, step: {}, limit: {} }}",
                int(range, "lastkey", &name)?,
                int(range, "step", &name)?,
                int(range, "limit", &name)?
            )
        } else if let Some(keynum) = fk.get("keynum") {
            format!(
                "FindKeys::KeyNum {{ key_num_index: {}, first_key: {}, step: {} }}",
                int(keynum, "keynumidx", &name)?,
                int(keynum, "firstkey", &name)?,
                int(keynum, "step", &name)?
            )
        } else {
            incomplete = true;
            "FindKeys::Unknown".to_string()
        };
        key_specs.push(format!(
            "KeySpec {{ flags: {}, begin_search: {begin}, find_keys: {find} }}",
            bits("KeyFlags", &ordered(&ks_flags, KEY_FLAGS))
        ));
    }

    let keys_fn = match json["get_keys_function"].as_str() {
        Some(function) if incomplete => match KEYS_FNS.iter().find(|(f, _)| *f == function) {
            Some((_, keys_fn)) => format!("Some(KeysFn::{keys_fn})"),
            None => {
                return Err(format!(
                    "{name}'s key specs are incomplete, and its keys are found by {function}, \
                     which the crate doesn't write out"
                ));
            }
        },
        None if incomplete => {
            return Err(format!(
                "{name}'s key specs are incomplete, and Redis names no function for its keys"
            ));
        }
        _ => "None".to_string(),
    };

    let blocking = if has("BLOCKING") {
        let block_option = json["arguments"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|arg| arg["token"] == "BLOCK");
        if block_option {
            "WithBlockOption"
        } else {
            "Always"
        }
    } else if spec.container.is_none() && ALSO_BLOCKING.contains(&spec.name.as_str()) {
        "Always"
    } else {
        "Never"
    };
    let reply_names_keys =
        spec.container.is_none() && REPLY_NAMES_KEYS.contains(&spec.name.as_str());
    let refusal = match refused.get(&name) {
        Some(refusal) => format!("Some(Refusal::{refusal})"),
        None => "None".to_string(),
    };
    let container = match &spec.container {
        Some(container) => format!("Some({container:?})"),
        None => "None".to_string(),
    };
    let subcommands = if spec.subcommands.is_empty() {
        "&[]".to_string()
    } else {
        subcommands_static(&spec.name)
    };
    let acl: Vec<String> = ACL
        .iter()
        .filter(|c| acl.contains(**c))
        .map(|c| c.to_string())
        .collect();

    writeln!(
        out,
        "    Command {{\n        \
             name: {:?}, container: {container}, arity: {arity}, group: Group::{group},\n        \
             flags: {},\n        \
             acl: {},\n        \
             key_specs: &[{}],\n        \
             keys_fn: {keys_fn}, blocking: Blocking::{blocking}, reply_names_keys: {reply_names_keys},\n        \
             refusal: {refusal}, subcommands: {subcommands},\n    \
         }},",
        spec.name,
        bits("Flags", &ordered(&flags, FLAGS)),
        bits("Acl", &acl),
        key_specs
            .iter()
            .map(|ks| format!("\n            {ks},"))
            .collect::<String>()
            + if key_specs.is_empty() { "" } else { "\n        " },
    )
    .unwrap();
    Ok(())
}

fn strings(json: &Value, field: &str) -> Vec<String> {
    json[field]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect()
}

fn int(json: &Value, field: &str, name: &str) -> Result<i64, String> {
    json[field]
        .as_i64()
        .ok_or_else(|| format!("{name}: no {field} in {json}"))
}

/// `names` in the order of `all`, which is the crate's.
fn ordered(names: &[String], all: &[&str]) -> Vec<String> {
    all.iter()
        .filter(|n| names.iter().any(|m| m == *n))
        .map(|n| n.to_string())
        .collect()
}

/// The bitset of `names`: `Flags::WRITE.union(Flags::FAST)`.
fn bits(ty: &str, names: &[String]) -> String {
    let mut names = names.iter();
    let Some(first) = names.next() else {
        return format!("{ty}::NONE");
    };
    let mut out = format!("{ty}::{first}");
    for name in names {
        write!(out, ".union({ty}::{name})").unwrap();
    }
    out
}
