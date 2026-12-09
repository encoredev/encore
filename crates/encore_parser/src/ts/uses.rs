//! TypeScript resource usage (ADR 0004): a file's usage candidates, resolved
//! across files to the Binds they name.
//!
//! A candidate names a module-scope variable of its own file, or an import.
//! An import is followed through `encore_tstypes`' export maps — re-exports
//! included, since a re-exported Bind is the same Bind — to the module that
//! declares the name; it is a Bind if that module binds a resource to it.
//!
//! A reference's permission type (`bucket.ref<Uploader & Lister>()`) resolves
//! the same way: to the SDK's permission types by the specifier they are
//! imported from, through the app's own aliases and interfaces combining them.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use encore_tstypes::items::{DeclKind, ImportBinding, Reexport};
use encore_tstypes::{
    Def, ModuleOrigin, RefName, Resolution, TsModule, TsWorkspace, TypeExpr, module_exports,
    module_items, resolve_module, resolve_type_name,
};

use crate::Db;
use crate::ir::{
    CandidateShape, Operation, PermExpr, PermSet, ResolvedUse, ResourceKind, ResourceRef, SdkName,
    SymbolRef, UseShape,
};
use crate::queries::{SourceFile, Workspace, files_by_id, resolved_items};
use crate::usage::Grant::{Ops, Redis};
use crate::usage::UsageTables;

const OBJECTS: &str = "@encore.dev/sdk/storage/objects";
const PUBSUB: &str = "@encore.dev/sdk/pubsub";
const TESTING: &str = "@encore.dev/sdk/testing";

/// The module specifiers of the Infra SDK.
const SDK_PREFIX: &str = "@encore.dev/sdk";

/// Direct database operations use writer access; explicit handles select access.
const DB_ACCESS: &[Operation] = &[Operation::DatabaseRead, Operation::DatabaseWrite];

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

/// What a Redis database's handles grant, across every command family. A
/// command called on the database itself records its own family instead: see
/// [`UsageTables::families`].
const REDIS_READER: &[Operation] = &[Operation::RedisRead];
const REDIS_WRITER: &[Operation] = &[Operation::RedisRead, Operation::RedisWrite];

const METRIC_RECORD: &[Operation] = &[Operation::RecordMetric];

/// What a bucket's `ReadWriter` grants: every permission but `PublicUrler`.
const BUCKET_READ_WRITER: &[Operation] = &[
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
];

/// What the TypeScript Infra SDK's methods, properties, permission types and
/// resource-taking constructors mean.
pub(crate) static TS_TABLES: UsageTables = UsageTables {
    pass_on: "pass a reference to it instead",
    handles: "`DB.write()` or `DB.read()`",
    // The command groups of `@encore.dev/sdk/storage/redis`, as its table
    // (`storage/redis/commands.ts`) declares them. A test checks the two
    // agree, and that they are the Rust SDK's.
    commands: &[(ResourceKind::RedisDatabase, "command")],
    families: &[
        (
            ResourceKind::RedisDatabase,
            "generic",
            &[
                ("exists", Redis("EXISTS")),
                ("ttl", Redis("TTL")),
                ("pttl", Redis("PTTL")),
                ("keyType", Redis("TYPE")),
                ("expireTime", Redis("EXPIRETIME")),
                ("scan", Redis("SCAN")),
                ("del", Redis("DEL")),
                ("unlink", Redis("UNLINK")),
                ("expire", Redis("EXPIRE")),
                ("pexpire", Redis("PEXPIRE")),
                ("expireAt", Redis("EXPIREAT")),
                ("persist", Redis("PERSIST")),
                ("rename", Redis("RENAME")),
                ("renameNx", Redis("RENAMENX")),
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
                ("setEx", Redis("SETEX")),
                ("setNx", Redis("SETNX")),
                ("setOptions", Redis("SET")),
                ("mset", Redis("MSET")),
                ("msetNx", Redis("MSETNX")),
                ("getDel", Redis("GETDEL")),
                ("getEx", Redis("GETEX")),
                ("append", Redis("APPEND")),
                ("setrange", Redis("SETRANGE")),
                ("incr", Redis("INCRBY")),
                ("incrFloat", Redis("INCRBYFLOAT")),
                ("decr", Redis("DECRBY")),
            ],
        ),
        (
            ResourceKind::RedisDatabase,
            "bitmap",
            &[
                ("getbit", Redis("GETBIT")),
                ("bitcount", Redis("BITCOUNT")),
                ("bitcountRange", Redis("BITCOUNT")),
                ("bitpos", Redis("BITPOS")),
                ("setbit", Redis("SETBIT")),
                ("bitAnd", Redis("BITOP")),
                ("bitOr", Redis("BITOP")),
                ("bitXor", Redis("BITOP")),
                ("bitNot", Redis("BITOP")),
                ("bitfield", Redis("BITFIELD")),
                ("bitfieldRo", Redis("BITFIELD_RO")),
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
                ("hsetMultiple", Redis("HSET")),
                ("hsetNx", Redis("HSETNX")),
                ("hdel", Redis("HDEL")),
                ("hincr", Redis("HINCRBY")),
                ("hincrFloat", Redis("HINCRBYFLOAT")),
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
                ("lpushExists", Redis("LPUSHX")),
                ("rpushExists", Redis("RPUSHX")),
                ("lpop", Redis("LPOP")),
                ("rpop", Redis("RPOP")),
                ("lset", Redis("LSET")),
                ("ltrim", Redis("LTRIM")),
                ("linsertBefore", Redis("LINSERT")),
                ("linsertAfter", Redis("LINSERT")),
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
                ("srandmemberMultiple", Redis("SRANDMEMBER")),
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
            "sortedSet",
            &[
                ("zrange", Redis("ZRANGE")),
                ("zrangeWithscores", Redis("ZRANGE")),
                ("zrevrange", Redis("ZREVRANGE")),
                ("zrevrangeWithscores", Redis("ZREVRANGE")),
                ("zrangebyscore", Redis("ZRANGEBYSCORE")),
                ("zrangebyscoreWithscores", Redis("ZRANGEBYSCORE")),
                ("zscore", Redis("ZSCORE")),
                ("zrank", Redis("ZRANK")),
                ("zrevrank", Redis("ZREVRANK")),
                ("zcard", Redis("ZCARD")),
                ("zcount", Redis("ZCOUNT")),
                ("zrandmember", Redis("ZRANDMEMBER")),
                ("zscan", Redis("ZSCAN")),
                ("zadd", Redis("ZADD")),
                ("zaddMultiple", Redis("ZADD")),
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
                ("bzmpop", Redis("BZMPOP")),
            ],
        ),
        (
            ResourceKind::RedisDatabase,
            "geo",
            &[
                ("geoPos", Redis("GEOPOS")),
                ("geoDist", Redis("GEODIST")),
                ("geoHash", Redis("GEOHASH")),
                ("geoRadius", Redis("GEORADIUS_RO")),
                ("geoRadiusByMember", Redis("GEORADIUSBYMEMBER_RO")),
                ("geoAdd", Redis("GEOADD")),
            ],
        ),
        (
            ResourceKind::RedisDatabase,
            "stream",
            &[
                ("xrange", Redis("XRANGE")),
                ("xrangeCount", Redis("XRANGE")),
                ("xrevrange", Redis("XREVRANGE")),
                ("xrevrangeCount", Redis("XREVRANGE")),
                ("xlen", Redis("XLEN")),
                ("xread", Redis("XREAD")),
                ("xpending", Redis("XPENDING")),
                ("xinfoStream", Redis("XINFO|STREAM")),
                ("xadd", Redis("XADD")),
                ("xaddMaxlen", Redis("XADD")),
                ("xdel", Redis("XDEL")),
                ("xtrim", Redis("XTRIM")),
                ("xgroupCreate", Redis("XGROUP|CREATE")),
                ("xgroupCreateMkstream", Redis("XGROUP|CREATE")),
                ("xgroupDestroy", Redis("XGROUP|DESTROY")),
                ("xreadGroup", Redis("XREADGROUP")),
                ("xack", Redis("XACK")),
                ("xclaim", Redis("XCLAIM")),
                ("xautoclaim", Redis("XAUTOCLAIM")),
                ("xreadBlock", Redis("XREAD")),
                ("xreadGroupBlock", Redis("XREADGROUP")),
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
        (ResourceKind::Bucket, "list", &[Operation::ListObjects]),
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
            "uploadStream",
            &[Operation::WriteObject],
        ),
        (
            ResourceKind::Bucket,
            "uploadIfMatch",
            &[Operation::WriteObjectIfMatch],
        ),
        (
            ResourceKind::Bucket,
            "listVersions",
            &[Operation::ListObjects],
        ),
        (
            ResourceKind::Bucket,
            "updateAttrs",
            &[Operation::UpdateObjectMetadata],
        ),
        (
            ResourceKind::Bucket,
            "extendRetention",
            &[Operation::UpdateObjectMetadata],
        ),
        (
            ResourceKind::Bucket,
            "signedUploadUrl",
            &[Operation::SignedUploadUrl],
        ),
        (
            ResourceKind::Bucket,
            "signedDownloadUrl",
            &[Operation::SignedDownloadUrl],
        ),
        (
            ResourceKind::Bucket,
            "download",
            &[Operation::ReadObjectContents],
        ),
        (ResourceKind::Bucket, "remove", &[Operation::DeleteObject]),
        (
            ResourceKind::Bucket,
            "removeIfMatch",
            &[Operation::DeleteObjectIfMatch],
        ),
        (
            ResourceKind::Bucket,
            "publicUrl",
            &[Operation::GetPublicUrl],
        ),
        (ResourceKind::PubSubTopic, "publish", &[Operation::Publish]),
        (
            ResourceKind::PubSubTopic,
            "publishBatch",
            &[Operation::Publish],
        ),
        (
            ResourceKind::SqlDatabase,
            "read",
            &[Operation::DatabaseRead],
        ),
        (ResourceKind::SqlDatabase, "write", DB_ACCESS),
        (
            ResourceKind::SqlDatabase,
            "admin",
            &[
                Operation::DatabaseRead,
                Operation::DatabaseWrite,
                Operation::DatabaseAdmin,
            ],
        ),
        (ResourceKind::SqlDatabase, "query", DB_ACCESS),
        (ResourceKind::SqlDatabase, "queryAll", DB_ACCESS),
        (ResourceKind::SqlDatabase, "queryRow", DB_ACCESS),
        (ResourceKind::SqlDatabase, "exec", DB_ACCESS),
        (ResourceKind::SqlDatabase, "rawQuery", DB_ACCESS),
        (ResourceKind::SqlDatabase, "rawQueryAll", DB_ACCESS),
        (ResourceKind::SqlDatabase, "rawQueryRow", DB_ACCESS),
        (ResourceKind::SqlDatabase, "rawExec", DB_ACCESS),
        (ResourceKind::SqlDatabase, "acquire", DB_ACCESS),
        (ResourceKind::SqlDatabase, "begin", DB_ACCESS),
        (ResourceKind::ClickHouseDatabase, "read", CH_READER),
        (ResourceKind::ClickHouseDatabase, "write", CH_WRITER),
        (ResourceKind::ClickHouseDatabase, "admin", CH_ADMIN),
        (ResourceKind::ClickHouseDatabase, "query", CH_WRITER),
        (ResourceKind::ClickHouseDatabase, "queryAll", CH_WRITER),
        (ResourceKind::ClickHouseDatabase, "queryRow", CH_WRITER),
        (ResourceKind::ClickHouseDatabase, "rawQuery", CH_WRITER),
        (ResourceKind::ClickHouseDatabase, "rawQueryAll", CH_WRITER),
        (ResourceKind::ClickHouseDatabase, "rawQueryRow", CH_WRITER),
        (ResourceKind::ClickHouseDatabase, "exec", CH_WRITER),
        (ResourceKind::ClickHouseDatabase, "rawExec", CH_WRITER),
        (ResourceKind::ClickHouseDatabase, "insert", CH_WRITER),
        // The handles to pass to other code. What is called on one is not
        // seen here, so it is granted every family.
        (ResourceKind::RedisDatabase, "write", REDIS_WRITER),
        (ResourceKind::RedisDatabase, "read", REDIS_READER),
        (ResourceKind::RedisDatabase, "readPrimary", REDIS_READER),
        // What runs commands the call does not show: queued on the value it
        // returns, or written in a script.
        (ResourceKind::RedisDatabase, "pipeline", REDIS_WRITER),
        (ResourceKind::RedisDatabase, "transaction", REDIS_WRITER),
        (ResourceKind::RedisDatabase, "acquire", REDIS_WRITER),
        (ResourceKind::RedisDatabase, "watch", REDIS_WRITER),
        (ResourceKind::RedisDatabase, "script", REDIS_WRITER),
        // `secret("Name")` returns the secret; calling it reads the value.
        (ResourceKind::Secret, "()", &[Operation::ReadSecret]),
        // So does a config's.
        (ResourceKind::Config, "()", &[Operation::ReadConfig]),
        (ResourceKind::Config, "onChange", &[Operation::ReadConfig]),
        // Recording to a metric. Taking one of a group's, `with`, is to
        // record to it: what is called on it afterwards is not seen here.
        (ResourceKind::Metric, "increment", METRIC_RECORD),
        (ResourceKind::Metric, "decrement", METRIC_RECORD),
        (ResourceKind::Metric, "add", METRIC_RECORD),
        (ResourceKind::Metric, "set", METRIC_RECORD),
        (ResourceKind::Metric, "record", METRIC_RECORD),
        (ResourceKind::Metric, "with", METRIC_RECORD),
        // `ref()`: handing a metric to other code, which records to it unseen.
        // A `Ref` use reads the row `reference`, whatever the language's name.
        (ResourceKind::Metric, "reference", METRIC_RECORD),
    ],
    fields: &[
        (ResourceKind::SqlDatabase, "connectionString", DB_ACCESS),
        (
            ResourceKind::ClickHouseDatabase,
            "connectionString",
            CH_WRITER,
        ),
        (
            ResourceKind::RedisDatabase,
            "connectionString",
            REDIS_WRITER,
        ),
        (ResourceKind::Secret, "name", &[]),
        (ResourceKind::Config, "name", &[]),
        (ResourceKind::PubSubTopic, "name", &[]),
        (ResourceKind::PubSubSubscription, "name", &[]),
        // What a cron job was declared with: its routes are declared from
        // it, as `app.post(job.cfg.path, …)`. A field of `cfg` is a read of
        // `cfg`.
        (ResourceKind::CronJob, "name", &[]),
        (ResourceKind::CronJob, "cfg", &[]),
    ],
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
        // The SDK's `type ReadWriter = Uploader & SignedUploader & …`. Named
        // here because the SDK's own declarations are not part of the
        // workspace this layer resolves against.
        (OBJECTS, "ReadWriter", BUCKET_READ_WRITER),
        (PUBSUB, "Publisher", &[Operation::Publish]),
        (PUBSUB, "OrderedPublisher", &[Operation::Publish]),
    ],
    sdk_args: &[
        // Declaring a subscription names its topic; the subscription's own
        // usage is recorded for its declaring service.
        (PUBSUB, "Subscription", ResourceKind::PubSubTopic, &[]),
        // A test gives a secret a value of its own: nothing to grant.
        (TESTING, "setSecret", ResourceKind::Secret, &[]),
        // Or a config: nothing to grant either.
        (TESTING, "setConfig", ResourceKind::Config, &[]),
        // A test reads back what it published: nothing to grant.
        (TESTING, "published", ResourceKind::PubSubTopic, &[]),
        // A test hands it to a subscription's handler: nothing to grant.
        (TESTING, "deliver", ResourceKind::PubSubSubscription, &[]),
    ],
};

/// The Binds a TypeScript file declares: module-scope name → resource. A
/// default-exported resource is bound to `default`.
#[salsa::tracked(returns(ref))]
pub fn ts_file_binds(db: &dyn Db, file: SourceFile) -> BTreeMap<String, ResourceRef> {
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

/// Every name a usage candidate can name a Bind by, across the app's
/// TypeScript modules: a Bind's own (`default` for a default-exported one),
/// and every name an `export { … }` clause or a named re-export exports,
/// which a Bind may be imported by. Those count even when they keep the name:
/// `import { a as b }; export { b }` exports `a`'s Bind as `b`. Star
/// re-exports keep the name, so a candidate by any other name names no
/// resource.
#[salsa::tracked(returns(ref))]
pub fn ts_bind_names(db: &dyn Db, ws: Workspace) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let tsws = ws.ts(db);
    for &file in ws.files(db) {
        if file.role(db) != crate::queries::FileRole::TypeScript {
            continue;
        }
        names.extend(ts_file_binds(db, file).keys().cloned());
        let Some(module) = tsws.and_then(|tsws| crate::ts_workspace::app_module(db, tsws, file))
        else {
            continue;
        };
        let items = module_items(db, module);
        names.extend(items.export_clauses.iter().map(|c| c.exported.to_string()));
        for reexport in &items.reexports {
            if let Reexport::Named { exported, .. } = reexport {
                names.insert(exported.to_string());
            }
        }
    }
    names
}

/// A TypeScript file's usage candidates that name Binds, resolved to their
/// resources and permission types. Span-free: a whitespace edit leaves the
/// candidates, and so this, unchanged.
#[salsa::tracked(returns(ref))]
pub fn ts_resolved_uses(db: &dyn Db, ws: Workspace, file: SourceFile) -> Vec<ResolvedUse> {
    // Few candidates name a Bind, and only those are worth resolving.
    let names = ts_bind_names(db, ws);
    let candidates: Vec<_> = resolved_items(db, file)
        .usage_candidates
        .iter()
        .filter(|candidate| match &candidate.target {
            SymbolRef::Local(name) | SymbolRef::Import { name, .. } => names.contains(name),
        })
        .collect();
    if candidates.is_empty() {
        return Vec::new();
    }
    let Some(tsws) = ws.ts(db) else {
        return Vec::new();
    };
    let Some(module) = crate::ts_workspace::app_module(db, tsws, file) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for candidate in candidates {
        let Some((resource, bound_in)) = bind_of(db, ws, tsws, file, module, &candidate.target)
        else {
            continue;
        };
        let shape = match &candidate.shape {
            CandidateShape::MethodCall(method) => UseShape::MethodCall(method.clone()),
            CandidateShape::Command { method, name } => {
                TS_TABLES.command_shape(resource.kind, method, name)
            }
            // Only the Rust walk records chains.
            CandidateShape::MethodChain { first, .. } => UseShape::MethodCall(first.clone()),
            // A command of a command family, or a method of a property's value.
            CandidateShape::FieldMethodCall { field, method }
                if TS_TABLES.family(resource.kind, field).is_some() =>
            {
                UseShape::FamilyCall {
                    family: field.clone(),
                    command: Some(method.clone()),
                }
            }
            CandidateShape::FieldMethodCall { field, .. } => UseShape::FieldAccess(field.clone()),
            // A command family that is stored or passed on.
            CandidateShape::FieldAccess(field)
                if TS_TABLES.family(resource.kind, field).is_some() =>
            {
                UseShape::FamilyCall {
                    family: field.clone(),
                    command: None,
                }
            }
            CandidateShape::FieldAccess(field) => UseShape::FieldAccess(field.clone()),
            CandidateShape::Call => UseShape::Call,
            CandidateShape::SdkArg(func) => UseShape::SdkArg(func.clone()),
            CandidateShape::Other => UseShape::Other,
            CandidateShape::Ref(None) => UseShape::Ref(PermSet::Invalid(
                "a reference needs the permissions it grants as its type argument, \
                 e.g. `bucket.ref<Uploader>()`"
                    .to_string(),
            )),
            CandidateShape::Ref(Some(expr)) => UseShape::Ref(perms(db, tsws, module, expr)),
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

/// The resource a candidate's name is bound to, if it names a Bind, and the
/// file the Bind is in.
fn bind_of(
    db: &dyn Db,
    ws: Workspace,
    tsws: TsWorkspace,
    file: SourceFile,
    module: TsModule<'_>,
    target: &SymbolRef,
) -> Option<(ResourceRef, String)> {
    match target {
        SymbolRef::Local(name) => {
            let resource = ts_file_binds(db, file).get(name)?.clone();
            Some((resource, file.path(db).clone()))
        }
        SymbolRef::Import { specifier, name } => {
            let target = resolve_module(db, tsws, module, Arc::from(specifier.as_str()))?;
            let def: Def<'_> = *module_exports(db, tsws, target).names.get(name.as_str())?;
            let ModuleOrigin::App(sf) = def.module(db).origin(db) else {
                return None;
            };
            let declaring = *files_by_id(db, ws).get(&sf.file_id(db))?;
            let resource = ts_file_binds(db, declaring).get(&**def.name(db))?.clone();
            Some((resource, declaring.path(db).clone()))
        }
    }
}

const NOT_A_PERMISSION: &str = "reference type argument must be an SDK permission type (such as `Uploader` or \
    `Publisher<Msg>`), an intersection of permission types, or a type alias or interface \
    combining only permission types";

/// The permissions a reference's type argument asks for.
fn perms(db: &dyn Db, ws: TsWorkspace, module: TsModule<'_>, expr: &PermExpr) -> PermSet {
    let mut out = Vec::new();
    match expand_perm_expr(db, ws, module, expr, 0, &mut out) {
        Ok(()) if out.is_empty() => {
            PermSet::Invalid("reference does not specify any permissions".to_string())
        }
        Ok(()) => {
            out.sort();
            out.dedup();
            PermSet::Perms(out)
        }
        Err(reason) => PermSet::Invalid(reason),
    }
}

fn expand_perm_expr(
    db: &dyn Db,
    ws: TsWorkspace,
    module: TsModule<'_>,
    expr: &PermExpr,
    depth: u32,
    out: &mut Vec<SdkName>,
) -> Result<(), String> {
    match expr {
        PermExpr::Name { qualifier, name } => {
            expand_name(db, ws, module, qualifier.as_deref(), name, depth, out)
        }
        PermExpr::Intersection(parts) => parts
            .iter()
            .try_for_each(|part| expand_perm_expr(db, ws, module, part, depth, out)),
        PermExpr::Unsupported => Err(NOT_A_PERMISSION.to_string()),
    }
}

/// Expands a type name in `module`: an SDK permission type imported directly
/// or through a namespace, one an app module re-exports from the SDK, or an
/// app alias or interface combining them.
fn expand_name(
    db: &dyn Db,
    ws: TsWorkspace,
    module: TsModule<'_>,
    qualifier: Option<&str>,
    name: &str,
    depth: u32,
    out: &mut Vec<SdkName>,
) -> Result<(), String> {
    if depth > 16 {
        return Err(NOT_A_PERMISSION.to_string());
    }
    let items = module_items(db, module);
    for import in &items.imports {
        for binding in &import.bindings {
            let imported = match (qualifier, binding) {
                (None, ImportBinding::Named { local, imported }) if **local == *name => {
                    imported.to_string()
                }
                (Some(q), ImportBinding::Namespace { local }) if **local == *q => name.to_string(),
                _ => continue,
            };
            if import.specifier.starts_with(SDK_PREFIX) {
                out.push(SdkName::new(import.specifier.to_string(), imported));
                return Ok(());
            }
            // An app module re-exporting an SDK permission type: the export map
            // cannot follow it (the SDK is not in the workspace), so look at
            // the re-export itself.
            if let Some(sdk) = reexported_sdk_name(db, ws, module, &import.specifier, &imported) {
                out.push(sdk);
                return Ok(());
            }
        }
    }

    let reference = RefName {
        qualifiers: qualifier.map(Arc::from).into_iter().collect(),
        name: Arc::from(name),
    };
    let Resolution::Def(def) = resolve_type_name(db, ws, module, reference) else {
        return Err(format!(
            "`{name}` is not a permission type: {NOT_A_PERMISSION}"
        ));
    };
    let declaring = def.module(db);
    match def.decl(db).map(|d| &d.kind) {
        Some(DeclKind::TypeAlias { expr, .. }) => {
            expand_type(db, ws, declaring, expr, depth + 1, out)
        }
        Some(DeclKind::Interface { extends, shape, .. })
            if shape.fields.is_empty() && shape.index_sigs.is_empty() =>
        {
            extends
                .iter()
                .try_for_each(|parent| expand_type(db, ws, declaring, parent, depth + 1, out))
        }
        _ => Err(format!(
            "`{name}` is not a permission type: {NOT_A_PERMISSION}"
        )),
    }
}

fn expand_type(
    db: &dyn Db,
    ws: TsWorkspace,
    module: TsModule<'_>,
    expr: &TypeExpr,
    depth: u32,
    out: &mut Vec<SdkName>,
) -> Result<(), String> {
    match expr {
        TypeExpr::Ref { name, .. } => match name.qualifiers.as_slice() {
            [] => expand_name(db, ws, module, None, &name.name, depth, out),
            [q] => expand_name(db, ws, module, Some(q), &name.name, depth, out),
            _ => Err(NOT_A_PERMISSION.to_string()),
        },
        TypeExpr::Intersection(parts) => parts
            .iter()
            .try_for_each(|part| expand_type(db, ws, module, part, depth, out)),
        _ => Err(NOT_A_PERMISSION.to_string()),
    }
}

/// The SDK declaration an app module re-exports as `name`, if it does:
/// `export { Uploader } from "@encore.dev/sdk/storage/objects"`, or a star
/// re-export of an SDK module.
fn reexported_sdk_name(
    db: &dyn Db,
    ws: TsWorkspace,
    importer: TsModule<'_>,
    specifier: &str,
    name: &str,
) -> Option<SdkName> {
    let target = resolve_module(db, ws, importer, Arc::from(specifier))?;
    for reexport in &module_items(db, target).reexports {
        match reexport {
            Reexport::Named {
                specifier,
                imported,
                exported,
            } if **exported == *name && specifier.starts_with(SDK_PREFIX) => {
                return Some(SdkName::new(specifier.to_string(), imported.to_string()));
            }
            Reexport::Star { specifier } if specifier.starts_with(SDK_PREFIX) => {
                return Some(SdkName::new(specifier.to_string(), name.to_string()));
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    /// A command as `(group, command, writes)`.
    type Commands = BTreeSet<(String, String, bool)>;

    /// The commands the TypeScript SDK declares, read from its table: each
    /// `name: read(…)` or `name: write(…)` in a group's `const group = {`.
    /// How the SDK's table starts a command that only reads, and one that
    /// writes: `name: read(…`.
    const READS: [&str; 4] = ["read(", "readRun(", "readBlocking(", "readBuilder("];
    const WRITES: [&str; 3] = ["write(", "writeBlocking(", "writeBuilder("];

    fn sdk_commands() -> Commands {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../sdk/ts/infra/storage/redis/commands.ts"
        );
        let source = std::fs::read_to_string(path).expect("the TypeScript SDK's command table");
        let mut commands = BTreeSet::new();
        let mut group = String::new();
        for line in source.lines() {
            if let Some(rest) = line.strip_prefix("const ") {
                if let Some(name) = rest.strip_suffix(" = {") {
                    group = name.to_string();
                }
                continue;
            }
            // `  get: read((key: string) => …`
            let Some(rest) = line.strip_prefix("  ") else {
                continue;
            };
            let Some((name, def)) = rest.split_once(": ") else {
                continue;
            };
            if !name.chars().all(char::is_alphanumeric) {
                continue;
            }
            if READS.iter().any(|s| def.starts_with(s)) {
                commands.insert((group.clone(), name.to_string(), false));
            } else if WRITES.iter().any(|s| def.starts_with(s)) {
                commands.insert((group.clone(), name.to_string(), true));
            }
        }
        commands
    }

    /// The commands `tables` knows, in the same shape. A command writes if
    /// what it is granted is not a read.
    fn table_commands(tables: &UsageTables) -> Commands {
        let reads = |op: &Operation| {
            format!("{op:?}").ends_with("Read") || *op == Operation::RedisSubscribe
        };
        tables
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

    /// `set_ex` as TypeScript spells it: `setEx`.
    fn camel_case(name: &str) -> String {
        let mut words = name.split('_');
        let mut out = words.next().unwrap_or_default().to_string();
        for word in words {
            let mut chars = word.chars();
            if let Some(first) = chars.next() {
                out.extend(first.to_uppercase());
                out.push_str(chars.as_str());
            }
        }
        out
    }

    /// The parser grants a command what this table says, and rejects a
    /// command the table lacks — so a command added to the SDK and not here is
    /// one no app can call, and one marked as a read here that writes is
    /// under-granted.
    #[test]
    fn the_redis_command_table_matches_the_sdk() {
        let sdk = sdk_commands();
        let table = table_commands(&TS_TABLES);
        assert!(
            sdk.len() > 100,
            "the SDK's commands were not found: {sdk:?}"
        );

        let missing: Vec<_> = sdk.difference(&table).collect();
        let stale: Vec<_> = table.difference(&sdk).collect();
        assert!(
            missing.is_empty() && stale.is_empty(),
            "the TypeScript SDK and `TS_TABLES.families` differ.\n\
             In the SDK but not the table (group, command, writes): {missing:?}\n\
             In the table but not the SDK: {stale:?}"
        );
    }

    /// The Redis command each of the SDK's commands sends, read from its
    /// table: the first `cmd('…')` of each `name: read(…)` or `name: write(…)`.
    fn sdk_wires() -> BTreeMap<(String, String), String> {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../sdk/ts/infra/storage/redis/commands.ts"
        );
        let source = std::fs::read_to_string(path).expect("the TypeScript SDK's command table");
        let mut wires = BTreeMap::new();
        let mut group = String::new();
        let mut current = None;
        for line in source.lines() {
            if let Some(rest) = line.strip_prefix("const ") {
                if let Some(name) = rest.strip_suffix(" = {") {
                    group = name.to_string();
                }
                continue;
            }
            let trimmed = line.trim_start();
            if trimmed.starts_with('*') || trimmed.starts_with("/*") || trimmed.starts_with("//") {
                current = None;
                continue;
            }
            if let Some((name, def)) = line.strip_prefix("  ").and_then(|l| l.split_once(": "))
                && name.chars().all(char::is_alphanumeric)
                && READS.iter().chain(&WRITES).any(|s| def.starts_with(s))
            {
                current = Some((group.clone(), name.to_string()));
            }
            if let (Some(key), Some(at)) = (&current, line.find("cmd('"))
                && let Some((name, rest)) = line[at + 5..].split_once('\'')
            {
                let rest = rest.strip_prefix(')').unwrap_or(rest);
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
        let table = crate::usage::redis_wires(&TS_TABLES);
        let differ: Vec<_> = table
            .iter()
            .filter(|(key, wire)| sdk.get(*key).is_some_and(|sent| sent != *wire))
            .map(|(key, wire)| (key, wire, &sdk[key]))
            .collect();
        let checked = table.keys().filter(|key| sdk.contains_key(*key)).count();
        assert!(checked > 100, "the SDK's commands were not found: {sdk:?}");
        assert!(
            differ.is_empty(),
            "`TS_TABLES.families` names other Redis commands than the SDK sends \
             ((group, command), table, SDK): {differ:?}"
        );
    }

    /// The TypeScript SDK's commands are the Rust SDK's, named in
    /// TypeScript's casing — but for the float increments, which Rust picks by
    /// the amount's type, and BZMPOP.
    #[test]
    fn the_typescript_commands_are_the_rust_ones() {
        // Rust's BZMPOP is two commands, after the `redis` crate, where
        // TypeScript takes 'min' or 'max'.
        let ts_only = [
            ("string", "incrFloat"),
            ("hash", "hincrFloat"),
            ("sortedSet", "bzmpop"),
        ];
        let rust_only = [("sorted_set", "bzmpop_min"), ("sorted_set", "bzmpop_max")];
        let ts: Commands = table_commands(&TS_TABLES)
            .into_iter()
            .filter(|(group, name, _)| !ts_only.contains(&(group.as_str(), name.as_str())))
            .collect();
        let rust: Commands = table_commands(&crate::rs::uses::RS_TABLES)
            .into_iter()
            .filter(|(group, name, _)| !rust_only.contains(&(group.as_str(), name.as_str())))
            .map(|(group, name, writes)| (camel_case(&group), camel_case(&name), writes))
            .collect();

        let missing: Vec<_> = rust.difference(&ts).collect();
        let extra: Vec<_> = ts.difference(&rust).collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "the TypeScript and Rust Redis commands differ.\n\
             In Rust but not TypeScript: {missing:?}\n\
             In TypeScript but not Rust: {extra:?}"
        );
    }
}
