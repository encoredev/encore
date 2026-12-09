//! Rust resource usage (ADR 0004): a file's usage candidates, resolved through
//! its crate's module tree to the Binds they name.
//!
//! A candidate names an item of its own module (`UPLOADS`), or one through a
//! module path — `crate::…`, `self::…`, `super::…`, a child module, or another
//! package by crate name — which the module tree turns into a file. It is a Bind
//! if that file binds a resource to the name, or re-exports one under it
//! (`pub use storage::UPLOADS;`, which names the same static).

use std::collections::{BTreeMap, BTreeSet};

use crate::Db;
use crate::ir::{
    CandidateShape, Operation, PermExpr, PermSet, ResolvedUse, ResourceKind, ResourceRef, SdkName,
    SymbolRef, UseShape,
};
use crate::queries::{
    SourceFile, StructuralModule, Workspace, file_index, resolved_items, structure,
};
use crate::usage::Grant::{Ops, Redis};
use crate::usage::UsageTables;

use super::deps::{ModuleLoc, dependency, package_of, rs_module_tree};

/// What a database's privilege levels grant. A query method called on the
/// database itself uses it as a writer.
const DB_READER: &[Operation] = &[Operation::DatabaseRead];
const DB_WRITER: &[Operation] = &[Operation::DatabaseRead, Operation::DatabaseWrite];
const DB_ADMIN: &[Operation] = &[
    Operation::DatabaseRead,
    Operation::DatabaseWrite,
    Operation::DatabaseAdmin,
];

/// What a ClickHouse database's access levels grant. A query method called on
/// the database itself uses it as a writer.
const CH_READER: &[Operation] = &[Operation::ClickHouseRead];
const CH_WRITER: &[Operation] = &[Operation::ClickHouseRead, Operation::ClickHouseWrite];
const CH_ADMIN: &[Operation] = &[
    Operation::ClickHouseRead,
    Operation::ClickHouseWrite,
    Operation::ClickHouseAdmin,
];

/// What a Redis database's handles grant, across every command family. A
/// command called on the database itself records its own family instead: see
/// [`UsageTables::families`].
const REDIS_READER: &[Operation] = &[Operation::RedisRead];
const REDIS_WRITER: &[Operation] = &[Operation::RedisRead, Operation::RedisWrite];
const METRIC_RECORD: &[Operation] = &[Operation::RecordMetric];

/// Where the SDK declares a bucket reference's permission types.
const BUCKET_PERMS: &str = "encore::objects::perms";
/// Where the SDK declares a topic reference's permission types.
const TOPIC_PERMS: &str = "encore::pubsub::perms";

/// What the Rust Infra SDK's methods, permission types and resource-taking
/// constructors mean.
pub(crate) static RS_TABLES: UsageTables = UsageTables {
    pass_on: "use `.reference()` instead",
    handles: "`DB.write()` or `DB.read()`",
    methods: &[
        (ResourceKind::Bucket, "list", &[Operation::ListObjects]),
        (
            ResourceKind::Bucket,
            "list_versions",
            &[Operation::ListObjects],
        ),
        (
            ResourceKind::Bucket,
            "update_attrs",
            &[Operation::UpdateObjectMetadata],
        ),
        (
            ResourceKind::Bucket,
            "extend_retention",
            &[Operation::UpdateObjectMetadata],
        ),
        (
            ResourceKind::Bucket,
            "exists",
            &[Operation::GetObjectMetadata],
        ),
        (
            ResourceKind::Bucket,
            "attrs",
            &[Operation::GetObjectMetadata],
        ),
        (ResourceKind::Bucket, "upload", &[Operation::WriteObject]),
        (
            ResourceKind::Bucket,
            "upload_if_match",
            &[Operation::WriteObjectIfMatch],
        ),
        (
            ResourceKind::Bucket,
            "download",
            &[Operation::ReadObjectContents],
        ),
        (ResourceKind::Bucket, "remove", &[Operation::DeleteObject]),
        (
            ResourceKind::Bucket,
            "remove_if_match",
            &[Operation::DeleteObjectIfMatch],
        ),
        (
            ResourceKind::Bucket,
            "signed_upload_url",
            &[Operation::SignedUploadUrl],
        ),
        (
            ResourceKind::Bucket,
            "signed_download_url",
            &[Operation::SignedDownloadUrl],
        ),
        (
            ResourceKind::Bucket,
            "public_url",
            &[Operation::GetPublicUrl],
        ),
        (ResourceKind::PubSubTopic, "publish", &[Operation::Publish]),
        (
            ResourceKind::PubSubTopic,
            "publish_with",
            &[Operation::Publish],
        ),
        (
            ResourceKind::PubSubTopic,
            "publish_batch",
            &[Operation::Publish],
        ),
        (ResourceKind::PubSubTopic, "name", &[]),
        (ResourceKind::SqlDatabase, "query", DB_WRITER),
        (ResourceKind::SqlDatabase, "query_one", DB_WRITER),
        (ResourceKind::SqlDatabase, "query_opt", DB_WRITER),
        (ResourceKind::SqlDatabase, "query_raw", DB_WRITER),
        (ResourceKind::SqlDatabase, "query_typed", DB_WRITER),
        (ResourceKind::SqlDatabase, "query_typed_raw", DB_WRITER),
        (ResourceKind::SqlDatabase, "execute", DB_WRITER),
        (ResourceKind::SqlDatabase, "execute_raw", DB_WRITER),
        (ResourceKind::SqlDatabase, "simple_query", DB_WRITER),
        (ResourceKind::SqlDatabase, "batch_execute", DB_WRITER),
        (ResourceKind::SqlDatabase, "transaction", DB_WRITER),
        (ResourceKind::SqlDatabase, "build_transaction", DB_WRITER),
        (ResourceKind::SqlDatabase, "acquire", DB_WRITER),
        (ResourceKind::SqlDatabase, "connection_string", DB_WRITER),
        // The handles to pass to other code, each granting its privileges.
        (ResourceKind::SqlDatabase, "admin", DB_ADMIN),
        (ResourceKind::SqlDatabase, "write", DB_WRITER),
        (ResourceKind::SqlDatabase, "read", DB_READER),
        (ResourceKind::SqlDatabase, "read_primary", DB_READER),
        (ResourceKind::ClickHouseDatabase, "query", CH_WRITER),
        (ResourceKind::ClickHouseDatabase, "exec", CH_WRITER),
        (ResourceKind::ClickHouseDatabase, "insert", CH_WRITER),
        (
            ResourceKind::ClickHouseDatabase,
            "connection_string",
            CH_WRITER,
        ),
        // The `DatabaseRef`s to pass to other code, each granting its level.
        (ResourceKind::ClickHouseDatabase, "admin", CH_ADMIN),
        (ResourceKind::ClickHouseDatabase, "write", CH_WRITER),
        (ResourceKind::ClickHouseDatabase, "read", CH_READER),
        // The handles to pass to other code. What is called on one is not
        // seen here, so it is granted every family.
        (ResourceKind::RedisDatabase, "write", REDIS_WRITER),
        (ResourceKind::RedisDatabase, "read", REDIS_READER),
        (ResourceKind::RedisDatabase, "read_primary", REDIS_READER),
        // What runs commands the call does not show: queued on the value it
        // returns, or written in a script.
        (ResourceKind::RedisDatabase, "pipeline", REDIS_WRITER),
        (ResourceKind::RedisDatabase, "transaction", REDIS_WRITER),
        (ResourceKind::RedisDatabase, "acquire", REDIS_WRITER),
        (ResourceKind::RedisDatabase, "watch", REDIS_WRITER),
        (ResourceKind::RedisDatabase, "script", REDIS_WRITER),
        (
            ResourceKind::RedisDatabase,
            "connection_string",
            REDIS_WRITER,
        ),
        (ResourceKind::Secret, "value", &[Operation::ReadSecret]),
        (ResourceKind::Secret, "name", &[]),
        (ResourceKind::Config, "get", &[Operation::ReadConfig]),
        (ResourceKind::Config, "on_change", &[Operation::ReadConfig]),
        (ResourceKind::Config, "name", &[]),
        // Recording to a metric. Taking one of a group's — `with` — is to
        // record to it: what is called on it afterwards is not seen here.
        (ResourceKind::Metric, "increment", METRIC_RECORD),
        (ResourceKind::Metric, "decrement", METRIC_RECORD),
        (ResourceKind::Metric, "add", METRIC_RECORD),
        (ResourceKind::Metric, "set", METRIC_RECORD),
        (ResourceKind::Metric, "record", METRIC_RECORD),
        (ResourceKind::Metric, "with", METRIC_RECORD),
        // Handing a metric to other code, which records to it unseen.
        (ResourceKind::Metric, "reference", METRIC_RECORD),
    ],
    commands: &[(ResourceKind::RedisDatabase, "command")],
    families: &[
        (
            ResourceKind::RedisDatabase,
            "generic",
            &[
                ("exists", Redis("EXISTS")),
                ("ttl", Redis("TTL")),
                ("pttl", Redis("PTTL")),
                ("key_type", Redis("TYPE")),
                ("expire_time", Redis("EXPIRETIME")),
                ("scan", Redis("SCAN")),
                ("del", Redis("DEL")),
                ("unlink", Redis("UNLINK")),
                ("expire", Redis("EXPIRE")),
                ("pexpire", Redis("PEXPIRE")),
                ("expire_at", Redis("EXPIREAT")),
                ("persist", Redis("PERSIST")),
                ("rename", Redis("RENAME")),
                ("rename_nx", Redis("RENAMENX")),
                ("copy", Redis("COPY")),
                // Redis files TOUCH as a read; the SDK runs it as a write, so it is
                // not on a read handle, and grants it as one.
                ("touch", Ops(&[Operation::RedisGenericWrite])),
            ],
        ),
        (
            ResourceKind::RedisDatabase,
            "string",
            &[
                ("get", Redis("GET")),
                ("mget", Redis("MGET")),
                ("strlen", Redis("STRLEN")),
                ("getrange", Redis("GETRANGE")),
                ("set", Redis("SET")),
                ("set_ex", Redis("SETEX")),
                ("set_nx", Redis("SETNX")),
                ("set_options", Redis("SET")),
                ("mset", Redis("MSET")),
                ("mset_nx", Redis("MSETNX")),
                ("get_del", Redis("GETDEL")),
                ("get_ex", Redis("GETEX")),
                ("append", Redis("APPEND")),
                ("setrange", Redis("SETRANGE")),
                ("incr", Redis("INCRBY")),
                ("decr", Redis("DECRBY")),
            ],
        ),
        (
            ResourceKind::RedisDatabase,
            "bitmap",
            &[
                ("getbit", Redis("GETBIT")),
                ("bitcount", Redis("BITCOUNT")),
                ("bitcount_range", Redis("BITCOUNT")),
                ("bitpos", Redis("BITPOS")),
                ("setbit", Redis("SETBIT")),
                ("bit_and", Redis("BITOP")),
                ("bit_or", Redis("BITOP")),
                ("bit_xor", Redis("BITOP")),
                ("bit_not", Redis("BITOP")),
                ("bitfield", Redis("BITFIELD")),
                ("bitfield_ro", Redis("BITFIELD_RO")),
            ],
        ),
        (
            ResourceKind::RedisDatabase,
            "hash",
            &[
                ("hget", Redis("HGET")),
                ("hmget", Redis("HMGET")),
                ("hgetall", Redis("HGETALL")),
                ("hexists", Redis("HEXISTS")),
                ("hlen", Redis("HLEN")),
                ("hkeys", Redis("HKEYS")),
                ("hvals", Redis("HVALS")),
                ("hrandfield", Redis("HRANDFIELD")),
                ("hscan", Redis("HSCAN")),
                ("hset", Redis("HSET")),
                ("hset_multiple", Redis("HSET")),
                ("hset_nx", Redis("HSETNX")),
                ("hdel", Redis("HDEL")),
                ("hincr", Redis("HINCRBY")),
            ],
        ),
        (
            ResourceKind::RedisDatabase,
            "list",
            &[
                ("lrange", Redis("LRANGE")),
                ("lindex", Redis("LINDEX")),
                ("llen", Redis("LLEN")),
                ("lpos", Redis("LPOS")),
                ("lpush", Redis("LPUSH")),
                ("rpush", Redis("RPUSH")),
                ("lpush_exists", Redis("LPUSHX")),
                ("rpush_exists", Redis("RPUSHX")),
                ("lpop", Redis("LPOP")),
                ("rpop", Redis("RPOP")),
                ("lset", Redis("LSET")),
                ("ltrim", Redis("LTRIM")),
                ("linsert_before", Redis("LINSERT")),
                ("linsert_after", Redis("LINSERT")),
                ("lrem", Redis("LREM")),
                ("lmove", Redis("LMOVE")),
                ("blpop", Redis("BLPOP")),
                ("brpop", Redis("BRPOP")),
                ("blmove", Redis("BLMOVE")),
                ("blmpop", Redis("BLMPOP")),
            ],
        ),
        (
            ResourceKind::RedisDatabase,
            "set",
            &[
                ("smembers", Redis("SMEMBERS")),
                ("sismember", Redis("SISMEMBER")),
                ("smismember", Redis("SMISMEMBER")),
                ("scard", Redis("SCARD")),
                ("srandmember", Redis("SRANDMEMBER")),
                ("srandmember_multiple", Redis("SRANDMEMBER")),
                ("sdiff", Redis("SDIFF")),
                ("sinter", Redis("SINTER")),
                ("sunion", Redis("SUNION")),
                ("sscan", Redis("SSCAN")),
                ("sadd", Redis("SADD")),
                ("srem", Redis("SREM")),
                ("spop", Redis("SPOP")),
                ("smove", Redis("SMOVE")),
                ("sdiffstore", Redis("SDIFFSTORE")),
                ("sinterstore", Redis("SINTERSTORE")),
                ("sunionstore", Redis("SUNIONSTORE")),
            ],
        ),
        (
            ResourceKind::RedisDatabase,
            "sorted_set",
            &[
                ("zrange", Redis("ZRANGE")),
                ("zrange_withscores", Redis("ZRANGE")),
                ("zrevrange", Redis("ZREVRANGE")),
                ("zrevrange_withscores", Redis("ZREVRANGE")),
                ("zrangebyscore", Redis("ZRANGEBYSCORE")),
                ("zrangebyscore_withscores", Redis("ZRANGEBYSCORE")),
                ("zscore", Redis("ZSCORE")),
                ("zrank", Redis("ZRANK")),
                ("zrevrank", Redis("ZREVRANK")),
                ("zcard", Redis("ZCARD")),
                ("zcount", Redis("ZCOUNT")),
                ("zrandmember", Redis("ZRANDMEMBER")),
                ("zscan", Redis("ZSCAN")),
                ("zadd", Redis("ZADD")),
                ("zadd_multiple", Redis("ZADD")),
                ("zrem", Redis("ZREM")),
                ("zincr", Redis("ZINCRBY")),
                ("zpopmin", Redis("ZPOPMIN")),
                ("zpopmax", Redis("ZPOPMAX")),
                ("zrembyscore", Redis("ZREMRANGEBYSCORE")),
                ("zremrangebyrank", Redis("ZREMRANGEBYRANK")),
                ("zinterstore", Redis("ZINTERSTORE")),
                ("zunionstore", Redis("ZUNIONSTORE")),
                ("bzpopmin", Redis("BZPOPMIN")),
                ("bzpopmax", Redis("BZPOPMAX")),
                ("bzmpop_min", Redis("BZMPOP")),
                ("bzmpop_max", Redis("BZMPOP")),
            ],
        ),
        (
            ResourceKind::RedisDatabase,
            "geo",
            &[
                ("geo_pos", Redis("GEOPOS")),
                ("geo_dist", Redis("GEODIST")),
                ("geo_hash", Redis("GEOHASH")),
                ("geo_radius", Redis("GEORADIUS_RO")),
                ("geo_radius_by_member", Redis("GEORADIUSBYMEMBER_RO")),
                ("geo_add", Redis("GEOADD")),
            ],
        ),
        (
            ResourceKind::RedisDatabase,
            "stream",
            &[
                ("xrange", Redis("XRANGE")),
                ("xrange_count", Redis("XRANGE")),
                ("xrevrange", Redis("XREVRANGE")),
                ("xrevrange_count", Redis("XREVRANGE")),
                ("xlen", Redis("XLEN")),
                ("xread", Redis("XREAD")),
                ("xpending", Redis("XPENDING")),
                ("xinfo_stream", Redis("XINFO|STREAM")),
                ("xadd", Redis("XADD")),
                ("xadd_maxlen", Redis("XADD")),
                ("xdel", Redis("XDEL")),
                ("xtrim", Redis("XTRIM")),
                ("xgroup_create", Redis("XGROUP|CREATE")),
                ("xgroup_create_mkstream", Redis("XGROUP|CREATE")),
                ("xgroup_destroy", Redis("XGROUP|DESTROY")),
                ("xread_group", Redis("XREADGROUP")),
                ("xack", Redis("XACK")),
                ("xclaim", Redis("XCLAIM")),
                ("xautoclaim", Redis("XAUTOCLAIM")),
                ("xread_block", Redis("XREAD")),
                ("xread_group_block", Redis("XREADGROUP")),
            ],
        ),
        (
            ResourceKind::RedisDatabase,
            "hyperloglog",
            &[
                ("pfcount", Redis("PFCOUNT")),
                ("pfadd", Redis("PFADD")),
                ("pfmerge", Redis("PFMERGE")),
            ],
        ),
        (
            ResourceKind::RedisDatabase,
            "pubsub",
            &[
                ("subscribe", Ops(&[Operation::RedisSubscribe])),
                ("psubscribe", Ops(&[Operation::RedisSubscribe])),
                ("publish", Ops(&[Operation::RedisPublish])),
            ],
        ),
    ],
    fields: &[],
    perms: &[
        (BUCKET_PERMS, "Uploader", &[Operation::WriteObject]),
        (
            BUCKET_PERMS,
            "SignedUploader",
            &[Operation::SignedUploadUrl],
        ),
        (BUCKET_PERMS, "Downloader", &[Operation::ReadObjectContents]),
        (
            BUCKET_PERMS,
            "SignedDownloader",
            &[Operation::SignedDownloadUrl],
        ),
        (BUCKET_PERMS, "Attrser", &[Operation::GetObjectMetadata]),
        (BUCKET_PERMS, "Lister", &[Operation::ListObjects]),
        (BUCKET_PERMS, "Remover", &[Operation::DeleteObject]),
        (BUCKET_PERMS, "PublicUrler", &[Operation::GetPublicUrl]),
        (
            BUCKET_PERMS,
            "AttrsUpdater",
            &[Operation::UpdateObjectMetadata],
        ),
        (
            BUCKET_PERMS,
            "IfMatchUploader",
            &[Operation::WriteObjectIfMatch],
        ),
        (
            BUCKET_PERMS,
            "IfMatchRemover",
            &[Operation::DeleteObjectIfMatch],
        ),
        // Every permission but `PublicUrler`, as the SDK's flags say.
        (
            BUCKET_PERMS,
            "ReadWriter",
            &[
                Operation::WriteObject,
                Operation::SignedUploadUrl,
                Operation::ReadObjectContents,
                Operation::SignedDownloadUrl,
                Operation::GetObjectMetadata,
                Operation::ListObjects,
                Operation::DeleteObject,
                Operation::UpdateObjectMetadata,
                Operation::WriteObjectIfMatch,
                Operation::DeleteObjectIfMatch,
            ],
        ),
        (TOPIC_PERMS, "Publisher", &[Operation::Publish]),
    ],
    sdk_args: &[
        // Declaring a subscription names its topic; the subscription's own
        // usage is recorded for its declaring service.
        (
            "encore::pubsub::Subscription",
            "new",
            ResourceKind::PubSubTopic,
            &[],
        ),
        // A test gives a secret a value of its own: nothing to grant.
        ("encore::testing", "set_secret", ResourceKind::Secret, &[]),
        // Or a config: nothing to grant either.
        ("encore::testing", "set_config", ResourceKind::Config, &[]),
        // A test reads back what it published: nothing to grant.
        (
            "encore::testing",
            "published",
            ResourceKind::PubSubTopic,
            &[],
        ),
        // A test hands it to a subscription's handler: nothing to grant.
        (
            "encore::testing",
            "deliver",
            ResourceKind::PubSubSubscription,
            &[],
        ),
    ],
};

/// The Binds a Rust file declares: `static`/`const` name → resource.
#[salsa::tracked(returns(ref))]
pub fn rs_file_binds(db: &dyn Db, file: SourceFile) -> BTreeMap<String, ResourceRef> {
    let walk = resolved_items(db, file);
    let mut out = BTreeMap::new();
    for summary in &walk.summaries {
        if let Some(bind) = &summary.bind_name {
            out.insert(
                bind.clone(),
                ResourceRef {
                    kind: summary.kind,
                    name: summary.name.clone(),
                },
            );
        }
    }
    for bind in &walk.named_binds {
        out.insert(bind.bind_name.clone(), bind.resource.clone());
    }
    out
}

/// Every name a usage candidate can name a Bind by, across the app's Rust
/// files: a Bind's own (its `static`'s or `const`'s), and the local name of
/// an import that renames (`use storage::UPLOADS as FILES`), which a Bind may
/// be reached through. Globs and plain imports and re-exports keep the name,
/// so a candidate by any other name names no resource.
#[salsa::tracked(returns(ref))]
pub fn rs_bind_names(db: &dyn Db, ws: Workspace) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for &file in ws.files(db) {
        if file.role(db) != crate::queries::FileRole::Rust {
            continue;
        }
        names.extend(rs_file_binds(db, file).keys().cloned());
        if let Some(StructuralModule::Rs(module)) = structure(db, file) {
            for item in module.use_items() {
                if item.local != "*" && item.path.last() != Some(&item.local) {
                    names.insert(item.local.clone());
                }
            }
        }
    }
    names
}

/// A Rust file's usage candidates that name Binds, resolved to their
/// resources. Span-free: an edit that leaves the candidates alone leaves this
/// unchanged.
#[salsa::tracked(returns(ref))]
pub fn rs_resolved_uses(db: &dyn Db, ws: Workspace, file: SourceFile) -> Vec<ResolvedUse> {
    let candidates = &resolved_items(db, file).usage_candidates;
    if candidates.is_empty() {
        return Vec::new();
    }
    // Every path of the file is a candidate; few name a Bind, and only those
    // are worth resolving.
    let names = rs_bind_names(db, ws);
    let loc = rs_module_tree(db, ws).files.get(file.path(db)).cloned();
    let mut out = Vec::new();
    for candidate in candidates {
        let name = match &candidate.target {
            SymbolRef::Local(name) | SymbolRef::Import { name, .. } => name,
        };
        if !names.contains(name) {
            continue;
        }
        let Some((resource, bound_in)) = bind_of(db, ws, file, loc.as_ref(), &candidate.target, 0)
        else {
            continue;
        };
        let shape = match &candidate.shape {
            CandidateShape::MethodCall(method) => method_shape(resource.kind, method, None),
            CandidateShape::MethodChain { first, then } => {
                method_shape(resource.kind, first, Some(then))
            }
            CandidateShape::Command { method, name } => {
                RS_TABLES.command_shape(resource.kind, method, name)
            }
            CandidateShape::FieldAccess(field) => UseShape::FieldAccess(field.clone()),
            CandidateShape::FieldMethodCall { field, .. } => UseShape::FieldAccess(field.clone()),
            CandidateShape::Call => UseShape::Call,
            CandidateShape::SdkArg(func) => UseShape::SdkArg(func.clone()),
            CandidateShape::Other => UseShape::Other,
            CandidateShape::Ref(None) => UseShape::Ref(PermSet::Invalid(format!(
                "a reference needs the permissions it grants as its type argument, \
                 e.g. `{}`",
                ref_example(resource.kind)
            ))),
            CandidateShape::Ref(Some(expr)) => UseShape::Ref(perm_set(resource.kind, expr)),
        };
        out.push(ResolvedUse {
            resource,
            bound_in,
            shape,
            node_id: candidate.node_id,
        });
    }
    out
}

/// What calling `method` on a Bind of `kind` is: a command of a family when
/// `method` is one of the kind's families, and a method call otherwise — where
/// what is then called on its result (`DB.read().string()`) is not Encore's
/// concern, the method itself being the usage.
fn method_shape(kind: ResourceKind, method: &str, then: Option<&String>) -> UseShape {
    if RS_TABLES.family(kind, method).is_some() {
        return UseShape::FamilyCall {
            family: method.to_string(),
            command: then.cloned(),
        };
    }
    UseShape::MethodCall(method.to_string())
}

/// A reference to a resource of `kind`, as the SDK has it written.
fn ref_example(kind: ResourceKind) -> &'static str {
    match kind {
        ResourceKind::PubSubTopic => "SIGNUPS.reference::<perms::Publisher>()",
        _ => "UPLOADS.reference::<perms::Uploader>()",
    }
}

/// The permissions a reference's type argument names. The walk resolved each
/// path through its file's `use`s already.
fn perm_set(kind: ResourceKind, expr: &PermExpr) -> PermSet {
    fn flatten(expr: &PermExpr, out: &mut Vec<SdkName>) -> Result<(), ()> {
        match expr {
            PermExpr::Name {
                qualifier: Some(module),
                name,
            } => {
                out.push(SdkName::new(module.clone(), name.clone()));
                Ok(())
            }
            PermExpr::Intersection(parts) => parts.iter().try_for_each(|part| flatten(part, out)),
            PermExpr::Name {
                qualifier: None, ..
            }
            | PermExpr::Unsupported => Err(()),
        }
    }
    let mut out = Vec::new();
    match flatten(expr, &mut out) {
        Ok(()) if out.is_empty() => {
            PermSet::Invalid("reference does not specify any permissions".to_string())
        }
        Ok(()) => {
            out.sort();
            out.dedup();
            PermSet::Perms(out)
        }
        Err(()) => PermSet::Invalid(match kind {
            ResourceKind::PubSubTopic => "a topic reference's type argument must be the SDK's \
                 permission type, `perms::Publisher`, written out: Encore reads it without \
                 resolving type aliases"
                .to_string(),
            _ => "a reference's type argument must be the SDK's permission types \
                 (`perms::Uploader`, …) or a tuple of them, written out: Encore reads it \
                 without resolving type aliases"
                .to_string(),
        }),
    }
}

/// The resource a name is bound to, seen from `file` (at `loc` in its crate),
/// and the file the Bind is in.
fn bind_of(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
    loc: Option<&ModuleLoc>,
    target: &SymbolRef,
    depth: u32,
) -> Option<(ResourceRef, String)> {
    resolve(db, ws, file, loc, target, depth, &|db, file, name| {
        let resource = rs_file_binds(db, file).get(name)?.clone();
        Some((resource, file.path(db).clone()))
    })
}

/// What `find` finds for the item a name names, seen from `file` (at `loc` in
/// its crate): an item of the file, one a glob import brings in, one of another
/// module by path, or one re-exported under the name.
pub(super) fn resolve<T>(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
    loc: Option<&ModuleLoc>,
    target: &SymbolRef,
    depth: u32,
    find: &dyn Fn(&dyn Db, SourceFile, &str) -> Option<T>,
) -> Option<T> {
    if depth > 8 {
        return None;
    }
    match target {
        SymbolRef::Local(name) => {
            if let Some(found) = find(db, file, name) {
                return Some(found);
            }
            // A glob import may bring it in: `use crate::storage::*;`.
            for item in use_items(db, file).iter().filter(|u| u.local == "*") {
                let glob = SymbolRef::Import {
                    specifier: item.path.join("::"),
                    name: name.clone(),
                };
                if let Some(found) = resolve(db, ws, file, loc, &glob, depth + 1, find) {
                    return Some(found);
                }
            }
            None
        }
        // The file's own module, whether or not a crate reaches it.
        SymbolRef::Import { specifier, name } if specifier == "self" => {
            let local = SymbolRef::Local(name.clone());
            resolve(db, ws, file, loc, &local, depth + 1, find)
        }
        SymbolRef::Import { specifier, name } => {
            let segments: Vec<String> = specifier.split("::").map(str::to_string).collect();
            let (declaring, declaring_loc) = resolve_module(db, ws, file, loc?, &segments)?;
            if let Some(found) = find(db, declaring, name) {
                return Some(found);
            }
            // A re-export names the same item: follow it from its module.
            let item = use_items(db, declaring)
                .iter()
                .find(|u| u.local == *name)?
                .clone();
            let (reexported, module) = item.path.split_last()?;
            let target = if module.is_empty() {
                SymbolRef::Local(reexported.clone())
            } else {
                SymbolRef::Import {
                    specifier: module.join("::"),
                    name: reexported.clone(),
                }
            };
            resolve(
                db,
                ws,
                declaring,
                Some(&declaring_loc),
                &target,
                depth + 1,
                find,
            )
        }
    }
}

/// The `use` items of a file.
fn use_items(db: &dyn Db, file: SourceFile) -> Vec<super::usage::UseItem> {
    match structure(db, file) {
        Some(StructuralModule::Rs(module)) => module.use_items().to_vec(),
        _ => Vec::new(),
    }
}

/// The file a module path names, seen from `file` at `loc`: `crate::a::b`,
/// `self::a`, `super::a`, a child module (`a::b`), or another crate (`lib::a`).
/// Segments past the last file-backed module name inline modules, which live
/// in that file.
fn resolve_module(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
    loc: &ModuleLoc,
    segments: &[String],
) -> Option<(SourceFile, ModuleLoc)> {
    resolve_module_path(db, ws, file, loc, segments).map(|(file, loc, _)| (file, loc))
}

/// [`resolve_module`], also returning the inline modules the path names past
/// the file it resolves to, outermost first.
pub(crate) fn resolve_module_path(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
    loc: &ModuleLoc,
    segments: &[String],
) -> Option<(SourceFile, ModuleLoc, Vec<String>)> {
    let tree = rs_module_tree(db, ws);
    let (first, rest) = segments.split_first()?;
    let (root, module): (String, Vec<String>) = match first.as_str() {
        "crate" => (loc.root.clone(), rest.to_vec()),
        "self" => (
            loc.root.clone(),
            loc.module.iter().chain(rest).cloned().collect(),
        ),
        "super" => {
            let supers = segments.iter().take_while(|s| *s == "super").count();
            let keep = loc.module.len().checked_sub(supers)?;
            (
                loc.root.clone(),
                loc.module[..keep]
                    .iter()
                    .chain(&segments[supers..])
                    .cloned()
                    .collect(),
            )
        }
        child
            if tree.modules.contains_key(&(loc.root.clone(), {
                let mut m = loc.module.clone();
                m.push(child.to_string());
                m
            })) =>
        {
            (
                loc.root.clone(),
                loc.module.iter().chain(segments).cloned().collect(),
            )
        }
        krate => {
            // Another crate: a dependency by name, or the package's own
            // library from one of its binaries.
            let package = package_of(db, ws, file.path(db))?;
            let target = if package.crate_name == krate {
                package.clone()
            } else {
                dependency(db, ws, package, krate)?.clone()
            };
            (target.lib_root?, rest.to_vec())
        }
    };

    // The longest file-backed prefix of the module path.
    let index = file_index(db, ws);
    for len in (0..=module.len()).rev() {
        let prefix = module[..len].to_vec();
        if let Some(path) = tree.modules.get(&(root.clone(), prefix.clone())) {
            let file = *index.get(path)?;
            return Some((
                file,
                ModuleLoc {
                    root: root.clone(),
                    module: prefix,
                },
                module[len..].to_vec(),
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;

    /// The commands the Rust SDK declares, as `(group, command, writes)`.
    ///
    /// Read from its source: each group lists its commands as `read fn name` or
    /// `write fn name` under a `group = name;` line, and the few written out by
    /// hand are marked `// command: <read|write> <group> <name>`.
    /// A command's line without the `blocking` a command that blocks has
    /// before its mode.
    fn unblocked(line: &str) -> &str {
        line.strip_prefix("blocking ").unwrap_or(line)
    }

    fn sdk_commands() -> BTreeSet<(String, String, bool)> {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../sdk/rs/encore/src/storage/redis/commands.rs"
        );
        let source = std::fs::read_to_string(path).expect("the SDK's command list");

        let name_of = |rest: &str| -> String {
            rest.chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect()
        };
        let mut commands = BTreeSet::new();
        let mut group = String::new();
        for line in source.lines().map(str::trim) {
            if let Some(rest) = line.strip_prefix("group = ") {
                group = name_of(rest);
            } else if let Some(rest) = line.strip_prefix("// command: ") {
                let [mode, group, name] = rest.split(' ').collect::<Vec<_>>()[..] else {
                    panic!("a malformed command marker: {line}");
                };
                commands.insert((group.to_string(), name.to_string(), mode == "write"));
            } else if let Some(rest) = unblocked(line).strip_prefix("read fn ") {
                commands.insert((group.clone(), name_of(rest), false));
            } else if let Some(rest) = unblocked(line).strip_prefix("write fn ") {
                commands.insert((group.clone(), name_of(rest), true));
            }
        }
        commands
    }

    /// The commands the usage tables know, in the same shape. A command writes
    /// if what it is granted is not a read.
    fn table_commands() -> BTreeSet<(String, String, bool)> {
        let reads = |op: &Operation| {
            format!("{op:?}").ends_with("Read") || *op == Operation::RedisSubscribe
        };
        RS_TABLES
            .families
            .iter()
            .flat_map(|(_, family, commands)| {
                commands.iter().map(move |(name, grant)| {
                    let writes = !grant.operations().iter().all(reads);
                    (family.to_string(), name.to_string(), writes)
                })
            })
            .collect()
    }

    /// The Redis command each of the SDK's commands sends: the first string
    /// after each `read fn name` or `write fn name`.
    fn sdk_wires() -> BTreeMap<(String, String), String> {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../sdk/rs/encore/src/storage/redis/commands.rs"
        );
        let source = std::fs::read_to_string(path).expect("the SDK's command list");
        let name_of = |rest: &str| -> String {
            rest.chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect()
        };
        let mut wires = BTreeMap::new();
        let mut group = String::new();
        let mut current = None;
        for line in source.lines().map(str::trim) {
            if let Some(rest) = line.strip_prefix("group = ") {
                group = name_of(rest);
                continue;
            }
            if line.starts_with("//") {
                current = None;
                continue;
            }
            if let Some(rest) = unblocked(line)
                .strip_prefix("read fn ")
                .or_else(|| unblocked(line).strip_prefix("write fn "))
            {
                current = Some((group.clone(), name_of(rest)));
            }
            if let (Some(key), Some(at)) = (&current, line.find('"'))
                && let Some((name, rest)) = line[at + 1..].split_once('"')
            {
                wires.insert(key.clone(), crate::usage::sdk_wire(name, rest));
                current = None;
            }
        }
        wires
    }

    /// What the parser grants a command is what Redis says of the command the
    /// SDK sends, so the two must name the same one.
    #[test]
    fn the_redis_commands_are_those_the_sdk_sends() {
        let sdk = sdk_wires();
        let table = crate::usage::redis_wires(&RS_TABLES);
        let differ: Vec<_> = table
            .iter()
            .filter(|(key, wire)| sdk.get(*key).is_some_and(|sent| sent != *wire))
            .map(|(key, wire)| (key, wire, &sdk[key]))
            .collect();
        let checked = table.keys().filter(|key| sdk.contains_key(*key)).count();
        assert!(checked > 100, "the SDK's commands were not found: {sdk:?}");
        assert!(
            differ.is_empty(),
            "`RS_TABLES.families` names other Redis commands than the SDK sends \
             ((group, command), table, SDK): {differ:?}"
        );
    }

    /// The parser grants a command what this table says, and rejects a command
    /// the table lacks — so a command added to the SDK and not here is one no
    /// app can call, and one marked as a read here that writes is under-granted.
    #[test]
    fn the_redis_command_table_matches_the_sdk() {
        let sdk = sdk_commands();
        let table = table_commands();
        assert!(
            sdk.len() > 100,
            "the SDK's commands were not found: {sdk:?}"
        );

        let missing: Vec<_> = sdk.difference(&table).collect();
        let stale: Vec<_> = table.difference(&sdk).collect();
        assert!(
            missing.is_empty() && stale.is_empty(),
            "the SDK and `RS_TABLES.families` differ.\n\
             In the SDK but not the table (group, command, writes): {missing:?}\n\
             In the table but not the SDK: {stale:?}"
        );
    }
}
