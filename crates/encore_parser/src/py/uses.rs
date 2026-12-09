//! Python resource usage (ADR 0004): a module's usage candidates, resolved
//! across modules to the Binds they name.
//!
//! A candidate names a module-scope variable of its own module, or an import.
//! An import resolves through [`super::deps::resolve_import`] to the module that
//! declares the name; it is a Bind if that module binds a resource to it — or,
//! when the module merely re-imports the name (`from .storage import uploads`
//! in a package's `__init__.py`, which is the same object), the module *it*
//! imports it from.

use std::collections::BTreeMap;

use ruff_python_ast::Stmt;

use crate::Db;
use crate::ir::{
    CandidateShape, Operation, PermExpr, PermSet, ResolvedUse, Resource, ResourceKind, ResourceRef,
    SymbolRef, UseShape,
};
use crate::queries::{
    SourceFile, StructuralModule, Workspace, module_items, resolved_items, structure,
};
use crate::usage::Grant::{Ops, Redis};
use crate::usage::UsageTables;

use super::deps::{resolve_import, split_specifier};

const PUBSUB: &str = "encore.pubsub";
const TESTING: &str = "encore.testing";
const OBJECTS: &str = "encore.storage.objects";

/// Direct database operations use writer access. Explicit references select access.
const DB_WRITER: &[Operation] = &[Operation::DatabaseRead, Operation::DatabaseWrite];

/// What a ClickHouse database's access levels grant. A query called on the
/// database itself uses it as a writer; `read()`, `write()` and `admin()`
/// select a level.
const CH_READER: &[Operation] = &[Operation::ClickHouseRead];
const CH_WRITER: &[Operation] = &[Operation::ClickHouseRead, Operation::ClickHouseWrite];
const CH_ADMIN: &[Operation] = &[
    Operation::ClickHouseRead,
    Operation::ClickHouseWrite,
    Operation::ClickHouseAdmin,
];

const METRIC_RECORD: &[Operation] = &[Operation::RecordMetric];

/// What the Python Infra SDK's methods, properties and resource-taking
/// constructors mean. Explicit handle methods record access at their call site.
pub(crate) static PY_TABLES: UsageTables = UsageTables {
    pass_on: "pass a handle or reference to it instead: `DB.read()` or `DB.write()` for a \
              database, `bucket.ref(objects.Uploader)` for a bucket, \
              `topic.ref(pubsub.Publisher)` for a topic, `metric.ref()` for a metric",
    handles: "`DB.write()` or `DB.read()`",
    commands: &[(ResourceKind::RedisDatabase, "command")],
    families: &[
        (
            ResourceKind::RedisDatabase,
            "generic",
            &[
                ("exists", Redis("EXISTS")),
                ("ttl", Redis("TTL")),
                ("pttl", Redis("PTTL")),
                ("type", Redis("TYPE")),
                ("expiretime", Redis("EXPIRETIME")),
                ("pexpiretime", Redis("PEXPIRETIME")),
                ("scan", Redis("SCAN")),
                ("delete", Redis("DEL")),
                ("unlink", Redis("UNLINK")),
                ("expire", Redis("EXPIRE")),
                ("pexpire", Redis("PEXPIRE")),
                ("expireat", Redis("EXPIREAT")),
                ("pexpireat", Redis("PEXPIREAT")),
                ("persist", Redis("PERSIST")),
                ("rename", Redis("RENAME")),
                ("renamenx", Redis("RENAMENX")),
                ("copy", Redis("COPY")),
                ("touch", Redis("TOUCH")),
                ("scan_iter", Redis("SCAN")),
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
                ("setex", Redis("SETEX")),
                ("psetex", Redis("PSETEX")),
                ("setnx", Redis("SETNX")),
                ("mset", Redis("MSET")),
                ("msetnx", Redis("MSETNX")),
                ("getdel", Redis("GETDEL")),
                ("getex", Redis("GETEX")),
                ("append", Redis("APPEND")),
                ("setrange", Redis("SETRANGE")),
                ("incr", Redis("INCR")),
                ("incrby", Redis("INCRBY")),
                ("incrbyfloat", Redis("INCRBYFLOAT")),
                ("decr", Redis("DECR")),
                ("decrby", Redis("DECRBY")),
            ],
        ),
        (
            ResourceKind::RedisDatabase,
            "bitmap",
            &[
                ("getbit", Redis("GETBIT")),
                ("bitcount", Redis("BITCOUNT")),
                ("bitpos", Redis("BITPOS")),
                ("setbit", Redis("SETBIT")),
                ("bitop", Redis("BITOP")),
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
                ("hsetnx", Redis("HSETNX")),
                ("hdel", Redis("HDEL")),
                ("hincrby", Redis("HINCRBY")),
                ("hincrbyfloat", Redis("HINCRBYFLOAT")),
                ("hscan_iter", Redis("HSCAN")),
            ],
        ),
        // RedisJSON, which Redis's command table doesn't have: its reads and
        // its writes.
        (
            ResourceKind::RedisDatabase,
            "json",
            &[
                ("get", Ops(&[Operation::RedisJsonRead])),
                ("mget", Ops(&[Operation::RedisJsonRead])),
                ("type", Ops(&[Operation::RedisJsonRead])),
                ("strlen", Ops(&[Operation::RedisJsonRead])),
                ("objkeys", Ops(&[Operation::RedisJsonRead])),
                ("objlen", Ops(&[Operation::RedisJsonRead])),
                ("arrindex", Ops(&[Operation::RedisJsonRead])),
                ("arrlen", Ops(&[Operation::RedisJsonRead])),
                ("set", Ops(&[Operation::RedisJsonWrite])),
                ("mset", Ops(&[Operation::RedisJsonWrite])),
                ("delete", Ops(&[Operation::RedisJsonWrite])),
                ("forget", Ops(&[Operation::RedisJsonWrite])),
                ("clear", Ops(&[Operation::RedisJsonWrite])),
                ("toggle", Ops(&[Operation::RedisJsonWrite])),
                ("numincrby", Ops(&[Operation::RedisJsonWrite])),
                ("nummultby", Ops(&[Operation::RedisJsonWrite])),
                ("strappend", Ops(&[Operation::RedisJsonWrite])),
                ("arrappend", Ops(&[Operation::RedisJsonWrite])),
                ("arrinsert", Ops(&[Operation::RedisJsonWrite])),
                ("arrpop", Ops(&[Operation::RedisJsonWrite])),
                ("arrtrim", Ops(&[Operation::RedisJsonWrite])),
                ("merge", Ops(&[Operation::RedisJsonWrite])),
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
                ("lpushx", Redis("LPUSHX")),
                ("rpushx", Redis("RPUSHX")),
                ("lpop", Redis("LPOP")),
                ("rpop", Redis("RPOP")),
                ("lset", Redis("LSET")),
                ("ltrim", Redis("LTRIM")),
                ("linsert", Redis("LINSERT")),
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
                ("sscan_iter", Redis("SSCAN")),
            ],
        ),
        (
            ResourceKind::RedisDatabase,
            "sorted_set",
            &[
                ("zrange", Redis("ZRANGE")),
                ("zrevrange", Redis("ZREVRANGE")),
                ("zrangebyscore", Redis("ZRANGEBYSCORE")),
                ("zscore", Redis("ZSCORE")),
                ("zrank", Redis("ZRANK")),
                ("zrevrank", Redis("ZREVRANK")),
                ("zcard", Redis("ZCARD")),
                ("zcount", Redis("ZCOUNT")),
                ("zrandmember", Redis("ZRANDMEMBER")),
                ("zscan", Redis("ZSCAN")),
                ("zadd", Redis("ZADD")),
                ("zrem", Redis("ZREM")),
                ("zincrby", Redis("ZINCRBY")),
                ("zpopmin", Redis("ZPOPMIN")),
                ("zpopmax", Redis("ZPOPMAX")),
                ("zremrangebyscore", Redis("ZREMRANGEBYSCORE")),
                ("zremrangebyrank", Redis("ZREMRANGEBYRANK")),
                ("zinterstore", Redis("ZINTERSTORE")),
                ("zunionstore", Redis("ZUNIONSTORE")),
                ("zscan_iter", Redis("ZSCAN")),
                ("bzpopmin", Redis("BZPOPMIN")),
                ("bzpopmax", Redis("BZPOPMAX")),
                ("bzmpop", Redis("BZMPOP")),
            ],
        ),
        (
            ResourceKind::RedisDatabase,
            "geo",
            &[
                ("geopos", Redis("GEOPOS")),
                ("geodist", Redis("GEODIST")),
                ("geohash", Redis("GEOHASH")),
                // These methods accept STORE options; conservatively require write access.
                ("georadius", Redis("GEORADIUS")),
                ("georadiusbymember", Redis("GEORADIUSBYMEMBER")),
                ("geosearch", Redis("GEOSEARCH")),
                ("geosearchstore", Redis("GEOSEARCHSTORE")),
                ("geoadd", Redis("GEOADD")),
            ],
        ),
        (
            ResourceKind::RedisDatabase,
            "stream",
            &[
                ("xrange", Redis("XRANGE")),
                ("xrevrange", Redis("XREVRANGE")),
                ("xlen", Redis("XLEN")),
                ("xread", Redis("XREAD")),
                ("xpending", Redis("XPENDING")),
                ("xinfo_stream", Redis("XINFO|STREAM")),
                ("xadd", Redis("XADD")),
                ("xdel", Redis("XDEL")),
                ("xtrim", Redis("XTRIM")),
                ("xgroup_create", Redis("XGROUP|CREATE")),
                ("xgroup_destroy", Redis("XGROUP|DESTROY")),
                ("xreadgroup", Redis("XREADGROUP")),
                ("xack", Redis("XACK")),
                ("xclaim", Redis("XCLAIM")),
                ("xautoclaim", Redis("XAUTOCLAIM")),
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
    methods: &[
        (ResourceKind::Bucket, "upload", &[Operation::WriteObject]),
        (
            ResourceKind::Bucket,
            "upload_stream",
            &[Operation::WriteObject],
        ),
        (
            ResourceKind::Bucket,
            "download",
            &[Operation::ReadObjectContents],
        ),
        (
            ResourceKind::Bucket,
            "attrs",
            &[Operation::GetObjectMetadata],
        ),
        (
            ResourceKind::Bucket,
            "exists",
            &[Operation::GetObjectMetadata],
        ),
        (
            ResourceKind::Bucket,
            "upload_if_match",
            &[Operation::WriteObjectIfMatch],
        ),
        (ResourceKind::Bucket, "remove", &[Operation::DeleteObject]),
        (
            ResourceKind::Bucket,
            "remove_if_match",
            &[Operation::DeleteObjectIfMatch],
        ),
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
            "publish_batch",
            &[Operation::Publish],
        ),
        (ResourceKind::SqlDatabase, "query", DB_WRITER),
        (ResourceKind::SqlDatabase, "exec", DB_WRITER),
        (ResourceKind::SqlDatabase, "begin", DB_WRITER),
        (ResourceKind::SqlDatabase, "acquire", DB_WRITER),
        (
            ResourceKind::SqlDatabase,
            "read",
            &[Operation::DatabaseRead],
        ),
        (ResourceKind::SqlDatabase, "write", DB_WRITER),
        (
            ResourceKind::SqlDatabase,
            "admin",
            &[
                Operation::DatabaseRead,
                Operation::DatabaseWrite,
                Operation::DatabaseAdmin,
            ],
        ),
        (ResourceKind::ClickHouseDatabase, "query", CH_WRITER),
        (ResourceKind::ClickHouseDatabase, "exec", CH_WRITER),
        (ResourceKind::ClickHouseDatabase, "insert", CH_WRITER),
        (ResourceKind::ClickHouseDatabase, "read", CH_READER),
        (ResourceKind::ClickHouseDatabase, "write", CH_WRITER),
        (ResourceKind::ClickHouseDatabase, "admin", CH_ADMIN),
        (
            ResourceKind::RedisDatabase,
            "write",
            &[Operation::RedisRead, Operation::RedisWrite],
        ),
        (ResourceKind::RedisDatabase, "read", &[Operation::RedisRead]),
        // What runs commands the call does not show: queued on the value it
        // returns, run on a connection, or written in a script.
        (
            ResourceKind::RedisDatabase,
            "pipeline",
            &[Operation::RedisRead, Operation::RedisWrite],
        ),
        (
            ResourceKind::RedisDatabase,
            "transaction",
            &[Operation::RedisRead, Operation::RedisWrite],
        ),
        (
            ResourceKind::RedisDatabase,
            "acquire",
            &[Operation::RedisRead, Operation::RedisWrite],
        ),
        (
            ResourceKind::RedisDatabase,
            "watch",
            &[Operation::RedisRead, Operation::RedisWrite],
        ),
        (
            ResourceKind::RedisDatabase,
            "script",
            &[Operation::RedisRead, Operation::RedisWrite],
        ),
        (ResourceKind::Config, "on_change", &[Operation::ReadConfig]),
        // Recording to a metric. Taking one of a group's, `with_labels`, is
        // to record to it: what is called on it afterwards is not seen here.
        (ResourceKind::Metric, "increment", METRIC_RECORD),
        (ResourceKind::Metric, "decrement", METRIC_RECORD),
        (ResourceKind::Metric, "add", METRIC_RECORD),
        (ResourceKind::Metric, "set", METRIC_RECORD),
        (ResourceKind::Metric, "record", METRIC_RECORD),
        (ResourceKind::Metric, "with_labels", METRIC_RECORD),
        // A reference, `ref()`: what it is handed to records to the metric.
        (ResourceKind::Metric, "reference", METRIC_RECORD),
    ],
    fields: &[
        (
            ResourceKind::RedisDatabase,
            "connection_string",
            &[Operation::RedisRead, Operation::RedisWrite],
        ),
        (ResourceKind::SqlDatabase, "connection_string", DB_WRITER),
        (ResourceKind::SqlDatabase, "name", &[]),
        (
            ResourceKind::ClickHouseDatabase,
            "connection_string",
            CH_WRITER,
        ),
        (ResourceKind::Bucket, "name", &[]),
        (ResourceKind::PubSubTopic, "name", &[]),
        (ResourceKind::PubSubSubscription, "name", &[]),
        (ResourceKind::Secret, "name", &[]),
        (ResourceKind::Secret, "value", &[Operation::ReadSecret]),
        (ResourceKind::Config, "name", &[]),
        (ResourceKind::Config, "value", &[Operation::ReadConfig]),
        // What a cron job was declared with: its route is declared from it,
        // as `@app.post(CLEANUP.path)`. The properties have no setters.
        (ResourceKind::CronJob, "name", &[]),
        (ResourceKind::CronJob, "path", &[]),
        (ResourceKind::CronJob, "title", &[]),
        (ResourceKind::CronJob, "every", &[]),
        (ResourceKind::CronJob, "schedule", &[]),
    ],
    // The permission `Protocol`s a reference asks for: `bucket.ref(P)`,
    // `topic.ref(P)`, where `P` is one of these or an app `Protocol`
    // combining them (see [`super::perms`]).
    perms: &[
        (OBJECTS, "Uploader", &[Operation::WriteObject]),
        (OBJECTS, "SignedUploader", &[Operation::SignedUploadUrl]),
        (OBJECTS, "Downloader", &[Operation::ReadObjectContents]),
        (OBJECTS, "SignedDownloader", &[Operation::SignedDownloadUrl]),
        (OBJECTS, "Attrser", &[Operation::GetObjectMetadata]),
        (OBJECTS, "Lister", &[Operation::ListObjects]),
        (OBJECTS, "Remover", &[Operation::DeleteObject]),
        (OBJECTS, "PublicUrler", &[Operation::GetPublicUrl]),
        (OBJECTS, "AttrsUpdater", &[Operation::UpdateObjectMetadata]),
        (OBJECTS, "IfMatchUploader", &[Operation::WriteObjectIfMatch]),
        (OBJECTS, "IfMatchRemover", &[Operation::DeleteObjectIfMatch]),
        // The SDK's `class ReadWriter(Uploader, …, Protocol)`. Named here
        // because the SDK's own declarations are not part of the workspace
        // this layer resolves against.
        (
            OBJECTS,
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
        (PUBSUB, "Publisher", &[Operation::Publish]),
        (PUBSUB, "OrderedPublisher", &[Operation::Publish]),
    ],
    sdk_args: &[
        // Declaring a subscription names its topic; the subscription's own
        // usage is recorded for its declaring service.
        (PUBSUB, "Subscription", ResourceKind::PubSubTopic, &[]),
        // A test gives a secret a value of its own: nothing to grant.
        (TESTING, "set_secret", ResourceKind::Secret, &[]),
        // Or a config: nothing to grant either.
        (TESTING, "set_config", ResourceKind::Config, &[]),
        // A test reads back what it published: nothing to grant.
        (TESTING, "published", ResourceKind::PubSubTopic, &[]),
        // A test hands it to a subscription's handler: nothing to grant.
        (TESTING, "deliver", ResourceKind::PubSubSubscription, &[]),
    ],
};

/// The Binds a Python module declares: module-scope name → resource.
#[salsa::tracked(returns(ref))]
pub fn py_file_binds(db: &dyn Db, file: SourceFile) -> BTreeMap<String, ResourceRef> {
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

/// Every name a usage candidate can name a Bind by, across the app's Python
/// modules: a Bind's own, and the local name of a module-level import that
/// renames (`from .storage import uploads as files`), which a Bind may be
/// reached through. Other imports keep the name, so a candidate by any other
/// name names no resource.
#[salsa::tracked(returns(ref))]
pub fn py_bind_names(db: &dyn Db, ws: Workspace) -> std::collections::BTreeSet<String> {
    let mut names = std::collections::BTreeSet::new();
    for &file in ws.files(db) {
        if file.role(db) != crate::queries::FileRole::Python {
            continue;
        }
        names.extend(py_file_binds(db, file).keys().cloned());
        let Some(StructuralModule::Py(module)) = structure(db, file) else {
            continue;
        };
        for stmt in module.body() {
            let Stmt::ImportFrom(imp) = stmt else {
                continue;
            };
            for alias in &imp.names {
                if let Some(local) = &alias.asname
                    && local.as_str() != alias.name.as_str()
                {
                    names.insert(local.to_string());
                }
            }
        }
    }
    names
}

/// A Python module's usage candidates that name Binds, resolved to their
/// resources. Span-free: an edit that leaves the candidates unchanged leaves
/// this unchanged.
#[salsa::tracked(returns(ref))]
pub fn py_resolved_uses(db: &dyn Db, ws: Workspace, file: SourceFile) -> Vec<ResolvedUse> {
    let mut out = Vec::new();
    // Few candidates name a Bind, and only those are worth resolving.
    let names = py_bind_names(db, ws);
    for candidate in &resolved_items(db, file).usage_candidates {
        let name = match &candidate.target {
            SymbolRef::Local(name) | SymbolRef::Import { name, .. } => name,
        };
        if !names.contains(name) {
            continue;
        }
        let Some((resource, bound_in)) = bind_of(db, ws, file, &candidate.target, 0) else {
            continue;
        };
        let shape = match &candidate.shape {
            CandidateShape::MethodCall(method) => method_shape(resource.kind, method, None),
            CandidateShape::MethodChain { first, then } => {
                method_shape(resource.kind, first, Some(then.as_str()))
            }
            CandidateShape::Command { method, name } => {
                PY_TABLES.command_shape(resource.kind, method, name)
            }
            CandidateShape::FieldMethodCall { field, method }
                if PY_TABLES.family(resource.kind, field).is_some() =>
            {
                method_shape(resource.kind, field, Some(method))
            }
            CandidateShape::FieldMethodCall { field, .. } => UseShape::FieldAccess(field.clone()),
            CandidateShape::FieldAccess(field)
                if PY_TABLES.family(resource.kind, field).is_some() =>
            {
                method_shape(resource.kind, field, None)
            }
            CandidateShape::FieldAccess(field) => UseShape::FieldAccess(field.clone()),
            CandidateShape::Call => UseShape::Call,
            CandidateShape::SdkArg(func) => UseShape::SdkArg(func.clone()),
            CandidateShape::Other => UseShape::Other,
            // A kind without usage records (a metric) ignores the set.
            CandidateShape::Ref(expr) => {
                UseShape::Ref(ref_perms(db, ws, file, &resource, expr.as_ref()))
            }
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

/// Permissions only one variant of a topic grants: `(module, name, ordered)`.
/// An ordered topic's `publish` takes an ordering key, so a `Publisher` cannot
/// be asked of it, nor an `OrderedPublisher` of a plain one.
const TOPIC_VARIANT_PERMS: &[(&str, &str, bool)] = &[
    (PUBSUB, "Publisher", false),
    (PUBSUB, "OrderedPublisher", true),
];

/// The permissions a reference to `resource` asks for, from its argument as
/// written (`None` when it has none).
fn ref_perms(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
    resource: &ResourceRef,
    expr: Option<&PermExpr>,
) -> PermSet {
    // A kind with no permission rows has no references to state them.
    let example = PY_TABLES
        .perms
        .iter()
        .find(|(_, _, ops)| ops.iter().all(|op| op.kind() == resource.kind));
    let Some((module, perm, _)) = example else {
        return PermSet::Invalid(
            "the Python SDK has references only to metrics, topics and buckets".to_string(),
        );
    };
    let Some(expr) = expr else {
        let module = module.rsplit('.').next().unwrap_or(module);
        let ordered = resource.kind == ResourceKind::PubSubTopic
            && py_topic_ordering(db, ws).get(&resource.name) == Some(&true);
        let perm = TOPIC_VARIANT_PERMS
            .iter()
            .find(|(_, _, variant)| ordered && *variant)
            .map_or(*perm, |(_, name, _)| *name);
        return PermSet::Invalid(format!(
            "a reference must state the permission it grants, as `ref({module}.{perm})`"
        ));
    };
    let perms = super::perms::ref_perms(db, ws, file, expr);
    if resource.kind != ResourceKind::PubSubTopic {
        return perms;
    }
    let PermSet::Perms(names) = &perms else {
        return perms;
    };
    let Some(&ordered) = py_topic_ordering(db, ws).get(&resource.name) else {
        return perms;
    };
    for name in names {
        let variant = TOPIC_VARIANT_PERMS
            .iter()
            .find(|(module, perm, _)| *module == name.module && *perm == name.name);
        match variant {
            Some((_, perm, false)) if ordered => {
                return PermSet::Invalid(format!(
                    "topic \"{}\" is ordered: a reference to it asks for \
                     `pubsub.OrderedPublisher`, not `{perm}`",
                    resource.name
                ));
            }
            Some((_, perm, true)) if !ordered => {
                return PermSet::Invalid(format!(
                    "topic \"{}\" is not ordered: a reference to it asks for \
                     `pubsub.Publisher`, not `{perm}`",
                    resource.name
                ));
            }
            _ => {}
        }
    }
    perms
}

/// Whether each topic the app declares, in any language, is ordered: what a
/// reference to it may ask for depends on it.
#[salsa::tracked(returns(ref))]
pub fn py_topic_ordering(db: &dyn Db, ws: Workspace) -> BTreeMap<String, bool> {
    let mut out = BTreeMap::new();
    for &file in ws.files(db) {
        for item in module_items(db, ws, file) {
            if let Resource::PubSubTopic(topic) = item.data(db) {
                out.insert(topic.name.clone(), topic.ordered);
            }
        }
    }
    out
}

fn method_shape(kind: ResourceKind, method: &str, then: Option<&str>) -> UseShape {
    if PY_TABLES.family(kind, method).is_some() {
        UseShape::FamilyCall {
            family: method.to_string(),
            command: then.map(str::to_string),
        }
    } else {
        UseShape::MethodCall(method.to_string())
    }
}

/// The resource a candidate's name is bound to, if it names a Bind, and the
/// file the Bind is in.
fn bind_of(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
    target: &SymbolRef,
    depth: u32,
) -> Option<(ResourceRef, String)> {
    match target {
        SymbolRef::Local(name) => {
            let resource = py_file_binds(db, file).get(name)?.clone();
            Some((resource, file.path(db).clone()))
        }
        SymbolRef::Import { specifier, name } => {
            let (level, module) = split_specifier(specifier);
            let declaring = resolve_import(db, ws, file, level, module)?.module;
            if let Some(resource) = py_file_binds(db, declaring).get(name) {
                return Some((resource.clone(), declaring.path(db).clone()));
            }
            // A re-import of the name is the same object: follow it.
            if depth >= 8 {
                return None;
            }
            let reexport = reimport_of(db, declaring, name)?;
            bind_of(db, ws, declaring, &reexport, depth + 1)
        }
    }
}

/// Where a module imports `name` from at module level (`from .storage import
/// uploads [as name]`), if it does.
pub(super) fn reimport_of(db: &dyn Db, file: SourceFile, name: &str) -> Option<SymbolRef> {
    let Some(StructuralModule::Py(module)) = structure(db, file) else {
        return None;
    };
    for stmt in module.body() {
        let Stmt::ImportFrom(imp) = stmt else {
            continue;
        };
        for alias in &imp.names {
            let local = alias.asname.as_ref().unwrap_or(&alias.name);
            if local.as_str() == name {
                let specifier = format!(
                    "{}{}",
                    ".".repeat(imp.level as usize),
                    imp.module.as_ref().map(|m| m.as_str()).unwrap_or_default()
                );
                return Some(SymbolRef::Import {
                    specifier,
                    name: alias.name.to_string(),
                });
            }
        }
    }
    None
}
