//! Go resource usage (ADR 0004): every reference to a package-level Bind,
//! resolved through the semantic layer and classified by syntactic shape.
//!
//! A Bind is a package-level variable holding a resource — `var DB =
//! postgres.NewDatabase(...)`, or `var DB = postgres.Named("db")`. Its references
//! are found through `encore_gotypes`' occurrence classification, so a local
//! that shadows `DB` is not one: bare `DB` in the declaring package, `pkg.DB`
//! anywhere else. A reference's shape comes from its ancestors — `DB.Query(…)`
//! is a method call, `objects.BucketRef[P](bkt)` a reference asking for `P`,
//! `pubsub.NewSubscription(topic, …)` an SDK argument — and anything else is
//! not a usage the ADR allows.
//!
//! A reference's permission type is expanded through the SDK's own
//! declarations rather than a list of spellings: `objects.ReadWriter` is the
//! permissions its interface embeds, as is an app's own `interface {
//! objects.Uploader; objects.Lister }` or an alias of one.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use encore_goparser::flat::visit::{
    AstNodePath, Frame, NodeRef, Visit, VisitControl, inspect_with_path,
};
use encore_goparser::flat::{Ast, Expr, ExprId, Ident};
use encore_goparser::token::Pos;
use encore_gotypes::{GoFile, GoWorkspace, IdentKind, Package, PkgVariant, Ty, TyKind};

use crate::Db;
use crate::go::ids::SpanIndex;
use crate::go::parseutil::split_callee;
use crate::go::queries::{go_file_context, go_resolved_items};
use crate::ir::{Operation, PermSet, ResolvedUse, ResourceKind, ResourceRef, SdkName, UseShape};
use crate::queries::{ParsedModule, SourceFile, Workspace, files_by_id, parse};
use crate::usage::Grant::{Ops, Redis};
use crate::usage::UsageTables;

const OBJECTS: &str = "sdk.encore.dev/v2/storage/objects";
const PUBSUB: &str = "sdk.encore.dev/v2/pubsub";
const ENCORETEST: &str = "sdk.encore.dev/v2/encoretest";

const METRIC_RECORD: &[Operation] = &[Operation::RecordMetric];

/// What a database's privilege levels grant. A query called on the database
/// itself uses it as a writer.
const DB_READER: &[Operation] = &[Operation::DatabaseRead];
const DB_WRITER: &[Operation] = &[Operation::DatabaseRead, Operation::DatabaseWrite];
const DB_ADMIN: &[Operation] = &[
    Operation::DatabaseRead,
    Operation::DatabaseWrite,
    Operation::DatabaseAdmin,
];

/// What a ClickHouse database's access levels grant. A query called on the
/// database itself uses it as a writer, as a SQL database's does.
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

/// What the Go Infra SDK's methods, permission types and resource-taking
/// functions mean.
pub(crate) static GO_TABLES: UsageTables = UsageTables {
    pass_on: "pass a reference to it instead",
    handles: "`DB.Write()` or `DB.Read()`",
    // The command groups of `sdk.encore.dev/v2/storage/redis`, as its generator's
    // table (`internal/gencommands/table.go`) and `scan.go`/`pubsub.go` declare
    // them. A test checks the two agree, and that they are the Rust SDK's.
    commands: &[(ResourceKind::RedisDatabase, "Command")],
    families: &[
        (
            ResourceKind::RedisDatabase,
            "Generic",
            &[
                ("Exists", Redis("EXISTS")),
                ("Ttl", Redis("TTL")),
                ("Pttl", Redis("PTTL")),
                ("KeyType", Redis("TYPE")),
                ("ExpireTime", Redis("EXPIRETIME")),
                ("Scan", Redis("SCAN")),
                ("Del", Redis("DEL")),
                ("Unlink", Redis("UNLINK")),
                ("Expire", Redis("EXPIRE")),
                ("Pexpire", Redis("PEXPIRE")),
                ("ExpireAt", Redis("EXPIREAT")),
                ("Persist", Redis("PERSIST")),
                ("Rename", Redis("RENAME")),
                ("RenameNx", Redis("RENAMENX")),
                ("Copy", Redis("COPY")),
                // Redis files TOUCH as a read; the SDK runs it as a write, so it is
                // not on a read handle, and grants it as one.
                ("Touch", Ops(&[Operation::RedisGenericWrite])),
            ],
        ),
        (
            ResourceKind::RedisDatabase,
            "String",
            &[
                ("Get", Redis("GET")),
                ("Mget", Redis("MGET")),
                ("Strlen", Redis("STRLEN")),
                ("Getrange", Redis("GETRANGE")),
                ("Set", Redis("SET")),
                ("SetEx", Redis("SETEX")),
                ("SetNx", Redis("SETNX")),
                ("SetOptions", Redis("SET")),
                ("Mset", Redis("MSET")),
                ("MsetNx", Redis("MSETNX")),
                ("GetDel", Redis("GETDEL")),
                ("GetEx", Redis("GETEX")),
                ("Append", Redis("APPEND")),
                ("Setrange", Redis("SETRANGE")),
                ("Incr", Redis("INCRBY")),
                ("IncrFloat", Redis("INCRBYFLOAT")),
                ("Decr", Redis("DECRBY")),
            ],
        ),
        (
            ResourceKind::RedisDatabase,
            "Bitmap",
            &[
                ("Getbit", Redis("GETBIT")),
                ("Bitcount", Redis("BITCOUNT")),
                ("BitcountRange", Redis("BITCOUNT")),
                ("Bitpos", Redis("BITPOS")),
                ("Setbit", Redis("SETBIT")),
                ("BitAnd", Redis("BITOP")),
                ("BitOr", Redis("BITOP")),
                ("BitXor", Redis("BITOP")),
                ("BitNot", Redis("BITOP")),
                ("Bitfield", Redis("BITFIELD")),
                ("BitfieldRo", Redis("BITFIELD_RO")),
            ],
        ),
        (
            ResourceKind::RedisDatabase,
            "Hash",
            &[
                ("Hget", Redis("HGET")),
                ("Hmget", Redis("HMGET")),
                ("Hgetall", Redis("HGETALL")),
                ("Hexists", Redis("HEXISTS")),
                ("Hlen", Redis("HLEN")),
                ("Hkeys", Redis("HKEYS")),
                ("Hvals", Redis("HVALS")),
                ("Hrandfield", Redis("HRANDFIELD")),
                ("Hscan", Redis("HSCAN")),
                ("Hset", Redis("HSET")),
                ("HsetMultiple", Redis("HSET")),
                ("HsetNx", Redis("HSETNX")),
                ("Hdel", Redis("HDEL")),
                ("Hincr", Redis("HINCRBY")),
                ("HincrFloat", Redis("HINCRBYFLOAT")),
            ],
        ),
        (
            ResourceKind::RedisDatabase,
            "List",
            &[
                ("Lrange", Redis("LRANGE")),
                ("Lindex", Redis("LINDEX")),
                ("Llen", Redis("LLEN")),
                ("Lpos", Redis("LPOS")),
                ("Lpush", Redis("LPUSH")),
                ("Rpush", Redis("RPUSH")),
                ("LpushExists", Redis("LPUSHX")),
                ("RpushExists", Redis("RPUSHX")),
                ("Lpop", Redis("LPOP")),
                ("Rpop", Redis("RPOP")),
                ("Lset", Redis("LSET")),
                ("Ltrim", Redis("LTRIM")),
                ("LinsertBefore", Redis("LINSERT")),
                ("LinsertAfter", Redis("LINSERT")),
                ("Lrem", Redis("LREM")),
                ("Lmove", Redis("LMOVE")),
                ("Blpop", Redis("BLPOP")),
                ("Brpop", Redis("BRPOP")),
                ("Blmove", Redis("BLMOVE")),
                ("Blmpop", Redis("BLMPOP")),
            ],
        ),
        (
            ResourceKind::RedisDatabase,
            "Set",
            &[
                ("Smembers", Redis("SMEMBERS")),
                ("Sismember", Redis("SISMEMBER")),
                ("Smismember", Redis("SMISMEMBER")),
                ("Scard", Redis("SCARD")),
                ("Srandmember", Redis("SRANDMEMBER")),
                ("SrandmemberMultiple", Redis("SRANDMEMBER")),
                ("Sdiff", Redis("SDIFF")),
                ("Sinter", Redis("SINTER")),
                ("Sunion", Redis("SUNION")),
                ("Sscan", Redis("SSCAN")),
                ("Sadd", Redis("SADD")),
                ("Srem", Redis("SREM")),
                ("Spop", Redis("SPOP")),
                ("Smove", Redis("SMOVE")),
                ("Sdiffstore", Redis("SDIFFSTORE")),
                ("Sinterstore", Redis("SINTERSTORE")),
                ("Sunionstore", Redis("SUNIONSTORE")),
            ],
        ),
        (
            ResourceKind::RedisDatabase,
            "SortedSet",
            &[
                ("Zrange", Redis("ZRANGE")),
                ("ZrangeWithscores", Redis("ZRANGE")),
                ("Zrevrange", Redis("ZREVRANGE")),
                ("ZrevrangeWithscores", Redis("ZREVRANGE")),
                ("Zrangebyscore", Redis("ZRANGEBYSCORE")),
                ("ZrangebyscoreWithscores", Redis("ZRANGEBYSCORE")),
                ("Zscore", Redis("ZSCORE")),
                ("Zrank", Redis("ZRANK")),
                ("Zrevrank", Redis("ZREVRANK")),
                ("Zcard", Redis("ZCARD")),
                ("Zcount", Redis("ZCOUNT")),
                ("Zrandmember", Redis("ZRANDMEMBER")),
                ("Zscan", Redis("ZSCAN")),
                ("Zadd", Redis("ZADD")),
                ("ZaddMultiple", Redis("ZADD")),
                ("Zrem", Redis("ZREM")),
                ("Zincr", Redis("ZINCRBY")),
                ("Zpopmin", Redis("ZPOPMIN")),
                ("Zpopmax", Redis("ZPOPMAX")),
                ("Zrembyscore", Redis("ZREMRANGEBYSCORE")),
                ("Zremrangebyrank", Redis("ZREMRANGEBYRANK")),
                ("Zinterstore", Redis("ZINTERSTORE")),
                ("Zunionstore", Redis("ZUNIONSTORE")),
                ("Bzpopmin", Redis("BZPOPMIN")),
                ("Bzpopmax", Redis("BZPOPMAX")),
                ("Bzmpop", Redis("BZMPOP")),
            ],
        ),
        (
            ResourceKind::RedisDatabase,
            "Geo",
            &[
                ("GeoPos", Redis("GEOPOS")),
                ("GeoDist", Redis("GEODIST")),
                ("GeoHash", Redis("GEOHASH")),
                ("GeoRadius", Redis("GEORADIUS_RO")),
                ("GeoRadiusByMember", Redis("GEORADIUSBYMEMBER_RO")),
                ("GeoAdd", Redis("GEOADD")),
            ],
        ),
        (
            ResourceKind::RedisDatabase,
            "Stream",
            &[
                ("Xrange", Redis("XRANGE")),
                ("XrangeCount", Redis("XRANGE")),
                ("Xrevrange", Redis("XREVRANGE")),
                ("XrevrangeCount", Redis("XREVRANGE")),
                ("Xlen", Redis("XLEN")),
                ("Xread", Redis("XREAD")),
                ("Xpending", Redis("XPENDING")),
                ("XinfoStream", Redis("XINFO|STREAM")),
                ("Xadd", Redis("XADD")),
                ("XaddMaxlen", Redis("XADD")),
                ("Xdel", Redis("XDEL")),
                ("Xtrim", Redis("XTRIM")),
                ("XgroupCreate", Redis("XGROUP|CREATE")),
                ("XgroupCreateMkstream", Redis("XGROUP|CREATE")),
                ("XgroupDestroy", Redis("XGROUP|DESTROY")),
                ("XreadGroup", Redis("XREADGROUP")),
                ("Xack", Redis("XACK")),
                ("Xclaim", Redis("XCLAIM")),
                ("Xautoclaim", Redis("XAUTOCLAIM")),
                ("XreadBlock", Redis("XREAD")),
                ("XreadGroupBlock", Redis("XREADGROUP")),
            ],
        ),
        (
            ResourceKind::RedisDatabase,
            "HyperLogLog",
            &[
                ("Pfcount", Redis("PFCOUNT")),
                ("Pfadd", Redis("PFADD")),
                ("Pfmerge", Redis("PFMERGE")),
            ],
        ),
        (
            ResourceKind::RedisDatabase,
            "Pubsub",
            &[
                ("Subscribe", Ops(&[Operation::RedisSubscribe])),
                ("Psubscribe", Ops(&[Operation::RedisSubscribe])),
                ("Publish", Ops(&[Operation::RedisPublish])),
            ],
        ),
    ],
    methods: &[
        (ResourceKind::Bucket, "Upload", &[Operation::WriteObject]),
        (
            ResourceKind::Bucket,
            "UploadIfMatch",
            &[Operation::WriteObjectIfMatch],
        ),
        (
            ResourceKind::Bucket,
            "Download",
            &[Operation::ReadObjectContents],
        ),
        (ResourceKind::Bucket, "List", &[Operation::ListObjects]),
        (
            ResourceKind::Bucket,
            "ListVersions",
            &[Operation::ListObjects],
        ),
        (
            ResourceKind::Bucket,
            "UpdateAttrs",
            &[Operation::UpdateObjectMetadata],
        ),
        (
            ResourceKind::Bucket,
            "ExtendRetention",
            &[Operation::UpdateObjectMetadata],
        ),
        (ResourceKind::Bucket, "Remove", &[Operation::DeleteObject]),
        (
            ResourceKind::Bucket,
            "RemoveIfMatch",
            &[Operation::DeleteObjectIfMatch],
        ),
        (
            ResourceKind::Bucket,
            "Attrs",
            &[Operation::GetObjectMetadata],
        ),
        (
            ResourceKind::Bucket,
            "Exists",
            &[Operation::GetObjectMetadata],
        ),
        (
            ResourceKind::Bucket,
            "PublicURL",
            &[Operation::GetPublicUrl],
        ),
        (
            ResourceKind::Bucket,
            "SignedUploadURL",
            &[Operation::SignedUploadUrl],
        ),
        (
            ResourceKind::Bucket,
            "SignedDownloadURL",
            &[Operation::SignedDownloadUrl],
        ),
        (ResourceKind::PubSubTopic, "Publish", &[Operation::Publish]),
        (
            ResourceKind::PubSubTopic,
            "PublishBatch",
            &[Operation::Publish],
        ),
        (ResourceKind::PubSubTopic, "Meta", &[]),
        (ResourceKind::PubSubTopic, "Name", &[]),
        (ResourceKind::SqlDatabase, "Exec", DB_WRITER),
        (ResourceKind::SqlDatabase, "Query", DB_WRITER),
        (ResourceKind::SqlDatabase, "QueryRow", DB_WRITER),
        (ResourceKind::SqlDatabase, "Begin", DB_WRITER),
        (ResourceKind::SqlDatabase, "BeginTx", DB_WRITER),
        (ResourceKind::SqlDatabase, "ConnectionString", DB_WRITER),
        // The handles to pass to other code, each granting its privileges.
        (ResourceKind::SqlDatabase, "Admin", DB_ADMIN),
        (ResourceKind::SqlDatabase, "Write", DB_WRITER),
        (ResourceKind::SqlDatabase, "Read", DB_READER),
        (ResourceKind::SqlDatabase, "ReadPrimary", DB_READER),
        (ResourceKind::ClickHouseDatabase, "Query", CH_WRITER),
        (ResourceKind::ClickHouseDatabase, "QueryRow", CH_WRITER),
        (ResourceKind::ClickHouseDatabase, "Exec", CH_WRITER),
        (ResourceKind::ClickHouseDatabase, "Insert", CH_WRITER),
        (
            ResourceKind::ClickHouseDatabase,
            "ConnectionString",
            CH_WRITER,
        ),
        // The `DatabaseRef`s to pass to other code, each granting its level.
        (ResourceKind::ClickHouseDatabase, "Admin", CH_ADMIN),
        (ResourceKind::ClickHouseDatabase, "Write", CH_WRITER),
        (ResourceKind::ClickHouseDatabase, "Read", CH_READER),
        // The handles to pass to other code. What is called on one is not
        // seen here, so it is granted every family.
        (ResourceKind::RedisDatabase, "Write", REDIS_WRITER),
        (ResourceKind::RedisDatabase, "Read", REDIS_READER),
        (ResourceKind::RedisDatabase, "ReadPrimary", REDIS_READER),
        // What runs commands the call does not show: queued on the value it
        // returns, or written in a script.
        (ResourceKind::RedisDatabase, "Pipeline", REDIS_WRITER),
        (ResourceKind::RedisDatabase, "Transaction", REDIS_WRITER),
        (ResourceKind::RedisDatabase, "Acquire", REDIS_WRITER),
        (ResourceKind::RedisDatabase, "Watch", REDIS_WRITER),
        (ResourceKind::RedisDatabase, "Script", REDIS_WRITER),
        (
            ResourceKind::RedisDatabase,
            "ConnectionString",
            REDIS_WRITER,
        ),
        (ResourceKind::Secret, "Value", &[Operation::ReadSecret]),
        (ResourceKind::Config, "Get", &[Operation::ReadConfig]),
        (ResourceKind::Config, "OnChange", &[Operation::ReadConfig]),
        (ResourceKind::Config, "Name", &[]),
        (ResourceKind::Secret, "Name", &[]),
        // Redacted: `Secret(Name: *********)`.
        (ResourceKind::Secret, "String", &[]),
        // Recording to a metric. Taking one of a group's — `With` — is to
        // record to it: what is called on it afterwards is not seen here.
        (ResourceKind::Metric, "Increment", METRIC_RECORD),
        (ResourceKind::Metric, "Decrement", METRIC_RECORD),
        (ResourceKind::Metric, "Add", METRIC_RECORD),
        (ResourceKind::Metric, "Set", METRIC_RECORD),
        (ResourceKind::Metric, "Record", METRIC_RECORD),
        (ResourceKind::Metric, "With", METRIC_RECORD),
        // `Ref()`: handing a metric to other code, which records to it unseen.
        (ResourceKind::Metric, "Ref", METRIC_RECORD),
    ],
    // A cron `Job` is a plain struct of what it was declared with: reading
    // one, as `mux.HandleFunc("POST "+job.Path, h)` does, grants nothing.
    // The other kinds' SDK types have no exported fields, only methods.
    fields: &[
        (ResourceKind::CronJob, "ID", &[]),
        (ResourceKind::CronJob, "Title", &[]),
        (ResourceKind::CronJob, "Path", &[]),
        (ResourceKind::CronJob, "Every", &[]),
        (ResourceKind::CronJob, "Schedule", &[]),
    ],
    perms: &[
        (OBJECTS, "Uploader", &[Operation::WriteObject]),
        (OBJECTS, "SignedUploader", &[Operation::SignedUploadUrl]),
        (OBJECTS, "Downloader", &[Operation::ReadObjectContents]),
        (OBJECTS, "SignedDownloader", &[Operation::SignedDownloadUrl]),
        (OBJECTS, "Lister", &[Operation::ListObjects]),
        (OBJECTS, "Remover", &[Operation::DeleteObject]),
        (OBJECTS, "Attrser", &[Operation::GetObjectMetadata]),
        (OBJECTS, "PublicURLer", &[Operation::GetPublicUrl]),
        (OBJECTS, "AttrsUpdater", &[Operation::UpdateObjectMetadata]),
        (OBJECTS, "IfMatchUploader", &[Operation::WriteObjectIfMatch]),
        (OBJECTS, "IfMatchRemover", &[Operation::DeleteObjectIfMatch]),
        (PUBSUB, "Publisher", &[Operation::Publish]),
        (PUBSUB, "OrderedPublisher", &[Operation::Publish]),
    ],
    sdk_args: &[
        // Declaring a subscription names its topic; the subscription's own
        // usage is recorded for its declaring service.
        (PUBSUB, "NewSubscription", ResourceKind::PubSubTopic, &[]),
        // A test reads back what it published: nothing to grant.
        (ENCORETEST, "Published", ResourceKind::PubSubTopic, &[]),
        // Or hands it to a subscription's handler: nothing either.
        (ENCORETEST, "Deliver", ResourceKind::PubSubSubscription, &[]),
        // A test gives a secret or a config a value of its own: nothing to
        // grant.
        (ENCORETEST, "SetSecret", ResourceKind::Secret, &[]),
        (ENCORETEST, "SetConfig", ResourceKind::Config, &[]),
    ],
};

/// Whether a field of a Bind is written, from its ancestors (`rest`, parent
/// first): assigned (`job.Path = …`, `+=`, or a `for … = range`'s key or
/// value), incremented, or addressed, so that it can be written through.
fn written(rest: &[Frame<'_>]) -> bool {
    use encore_goparser::token::Token;

    let Some(Frame { node, edge }) = rest
        .iter()
        .find(|f| !matches!(f.node, NodeRef::ParenExpr(..)))
    else {
        return false;
    };
    match node {
        NodeRef::AssignStmt(..) => edge.field() == "lhs",
        NodeRef::IncDecStmt(..) => true,
        NodeRef::RangeStmt(..) => matches!(edge.field(), "key" | "value"),
        NodeRef::UnaryExpr(_, unary) => unary.op == Token::And,
        _ => false,
    }
}

/// A command family named on a Bind (`DB.String`, a field spanning `group`),
/// and the command called on it in the same expression (`DB.String.Get(…)`)
/// if there is one: `rest` are the field's ancestors, parent first.
fn family_call(
    ast: &Ast,
    family: String,
    group: (Pos, Pos),
    rest: &[Frame<'_>],
) -> (UseShape, (Pos, Pos)) {
    if let [
        Frame {
            node: NodeRef::SelectorExpr(_, sel),
            edge,
        },
        Frame {
            node: NodeRef::CallExpr(call, _),
            edge: call_edge,
        },
        ..,
    ] = rest
        && edge.field() == "x"
        && call_edge.field() == "fun"
    {
        let command = Some(ast.str(sel.sel.name).to_string());
        return (
            UseShape::FamilyCall { family, command },
            (ast.expr_pos(*call), ast.expr_end(*call)),
        );
    }
    (
        UseShape::FamilyCall {
            family,
            command: None,
        },
        group,
    )
}

/// The SDK functions that create a reference from a Bind, asking for the
/// permissions in their type argument.
const REF_FUNCS: &[(&str, &str)] = &[
    (OBJECTS, "BucketRef"),
    (PUBSUB, "TopicRef"),
    (PUBSUB, "OrderedTopicRef"),
];

/// The Binds a package declares: package-level variable → resource, and the
/// file declaring the variable. Built from the span-free walk of each of its
/// files, so it backdates on any edit that leaves the declarations alone.
#[salsa::tracked(returns(ref))]
pub fn go_package_binds<'db>(
    db: &'db dyn Db,
    ws: Workspace,
    pkg: Package<'db>,
) -> BTreeMap<String, (ResourceRef, String)> {
    let by_id = files_by_id(db, ws);
    let mut out = BTreeMap::new();
    for &gf in pkg.files(db) {
        let encore_gotypes::FileOrigin::App(sf) = gf.origin(db) else {
            continue;
        };
        let Some(&file) = by_id.get(&sf.file_id(db)) else {
            continue;
        };
        let walk = go_resolved_items(db, ws, file);
        for summary in &walk.summaries {
            if let Some(bind) = summary.bind_name.as_ref().filter(|b| *b != "_") {
                out.insert(
                    bind.clone(),
                    (
                        ResourceRef {
                            kind: summary.kind,
                            name: summary.name.clone(),
                        },
                        file.path(db).clone(),
                    ),
                );
            }
        }
        for bind in &walk.named_binds {
            out.insert(
                bind.bind_name.clone(),
                (bind.resource.clone(), file.path(db).clone()),
            );
        }
    }
    out
}

/// Whether an import path belongs to one of the app's modules — the only
/// packages that can declare Binds.
fn in_app(db: &dyn Db, gws: GoWorkspace, path: &str) -> bool {
    gws.modules(db).iter().any(|m| {
        path == &*m.path
            || path
                .strip_prefix(&*m.path)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// Every reference in a Go file to a Bind, resolved to its resource and
/// classified by shape. Empty for a file outside any known module, whose names
/// cannot be resolved.
///
/// Re-runs on every edit to the file (occurrence classification reads bodies)
/// and when a referenced package's Binds change, but its output is span-free:
/// an edit that leaves the file's usages alone backdates here.
#[salsa::tracked(returns(ref))]
pub fn go_resolved_uses(db: &dyn Db, ws: Workspace, file: SourceFile) -> Vec<ResolvedUse> {
    let Some(ParsedModule::Go(module)) = parse(db, file) else {
        return Vec::new();
    };
    let Some(gws) = ws.go(db) else {
        return Vec::new();
    };
    let Some((pkg, gf)) = go_file_context(db, ws).context_of(file.file_id(db)) else {
        return Vec::new();
    };

    let kinds: HashMap<u32, IdentKind> = encore_gotypes::body_names(db, gws, pkg, gf)
        .iter()
        .map(|o| (o.range.start, o.kind))
        .collect();
    let ast = &*module.file;
    let index = SpanIndex::build(ast);
    let mut walker = UseWalker {
        ast,
        db,
        ws,
        gws,
        pkg,
        gf,
        kinds,
        imports: &encore_gotypes::file_scope(db, gws, pkg, gf).imports,
        index: &index,
        out: Vec::new(),
    };
    inspect_with_path(ast, &mut walker);
    walker.out
}

struct UseWalker<'a, 'db> {
    ast: &'a Ast,
    db: &'db dyn Db,
    ws: Workspace,
    gws: GoWorkspace,
    pkg: Package<'db>,
    gf: GoFile<'db>,
    /// Identifier start offset → what it refers to.
    kinds: HashMap<u32, IdentKind>,
    /// Import name → import path.
    imports: &'db BTreeMap<Arc<str>, Arc<str>>,
    index: &'a SpanIndex<'a>,
    out: Vec<ResolvedUse>,
}

impl<'a> Visit<'a> for UseWalker<'a, '_> {
    fn visit(&mut self, node: NodeRef<'a>, path: &AstNodePath<'a>) -> VisitControl {
        let ast = self.ast;
        // A reference is a bare package-scope name (`DB`, in its own package)
        // or a qualified one (`svc.DB`, anywhere else).
        let (pkg, name, span) = match node {
            NodeRef::Ident(id) if self.kind_at(id) == Some(IdentKind::PkgScope) => {
                (self.pkg, ast.str(id.name), (id.name_pos, ast.ident_end(id)))
            }
            NodeRef::SelectorExpr(sel_id, sel) => {
                let Expr::Ident(qualifier) = ast.expr(sel.x) else {
                    return VisitControl::Continue;
                };
                let Some(pkg) = self.imported_app_package(*qualifier) else {
                    return VisitControl::Continue;
                };
                (
                    pkg,
                    ast.str(sel.sel.name),
                    (ast.expr_pos(sel_id), ast.expr_end(sel_id)),
                )
            }
            _ => return VisitControl::Continue,
        };
        let Some((resource, bound_in)) = go_package_binds(self.db, self.ws, pkg).get(name).cloned()
        else {
            return VisitControl::Continue;
        };

        let frames: Vec<Frame<'_>> = path.iter().rev().collect();
        let (shape, (lo, hi)) = self.shape(resource.kind, &frames, span);
        if let Some(node_id) = self.index.lookup(lo.0, hi.0) {
            self.out.push(ResolvedUse {
                resource,
                bound_in,
                shape,
                node_id,
            });
        }
        VisitControl::Continue
    }
}

impl<'db> UseWalker<'_, 'db> {
    fn kind_at(&self, ident: Ident) -> Option<IdentKind> {
        let start = (ident.name_pos.0 - 1).max(0) as u32;
        self.kinds.get(&start).copied()
    }

    /// The import path an identifier names, when it is an import reference.
    fn import_path(&self, ident: Ident) -> Option<&'db str> {
        if self.kind_at(ident) != Some(IdentKind::Import) {
            return None;
        }
        self.imports.get(self.ast.str(ident.name)).map(|p| &**p)
    }

    /// The app package an import reference names; `None` for a dependency,
    /// which declares no Binds.
    fn imported_app_package(&self, ident: Ident) -> Option<Package<'db>> {
        let path = self.import_path(ident)?;
        if !in_app(self.db, self.gws, path) {
            return None;
        }
        encore_gotypes::package_by_path(self.db, self.gws, Arc::from(path), PkgVariant::Normal)
    }

    /// A reference's shape, from its ancestors (`frames`, parent first), and
    /// the span of the expression its usage record points at.
    fn shape(
        &self,
        kind: ResourceKind,
        frames: &[Frame<'_>],
        span: (Pos, Pos),
    ) -> (UseShape, (Pos, Pos)) {
        let ast = self.ast;
        let span_of = |id: ExprId| (ast.expr_pos(id), ast.expr_end(id));
        let mut span = span;
        let mut i = 0;
        while let Some(Frame {
            node: NodeRef::ParenExpr(paren, _),
            ..
        }) = frames.get(i)
        {
            span = span_of(*paren);
            i += 1;
        }
        let Some(parent) = frames.get(i) else {
            return (UseShape::Other, span);
        };
        match parent.node {
            NodeRef::SelectorExpr(sel_id, sel) if parent.edge.field() == "x" => {
                let name = ast.str(sel.sel.name).to_string();
                if GO_TABLES.family(kind, &name).is_some() {
                    return family_call(ast, name, span_of(sel_id), &frames[i + 1..]);
                }
                // `DB.Commands.Hash` is `DB.Hash`: the groups are fields of the
                // struct the database embeds.
                if let (
                    true,
                    Some(Frame {
                        node: NodeRef::SelectorExpr(group_id, group),
                        edge,
                    }),
                ) = (
                    kind == ResourceKind::RedisDatabase && name == "Commands",
                    frames.get(i + 1),
                ) {
                    let family = ast.str(group.sel.name).to_string();
                    if edge.field() == "x" && GO_TABLES.family(kind, &family).is_some() {
                        return family_call(ast, family, span_of(*group_id), &frames[i + 2..]);
                    }
                }
                match frames.get(i + 1) {
                    Some(Frame {
                        node: NodeRef::CallExpr(call_id, call),
                        edge,
                    }) if edge.field() == "fun" => {
                        let literal = ast
                            .list(call.args)
                            .first()
                            .and_then(|arg| crate::go::parseutil::string_lit(ast, *arg));
                        let shape = GO_TABLES.command_shape(kind, &name, &literal);
                        (shape, span_of(*call_id))
                    }
                    _ if written(&frames[i + 1..]) => (UseShape::FieldWrite(name), span_of(sel_id)),
                    _ => (UseShape::FieldAccess(name), span_of(sel_id)),
                }
            }
            NodeRef::CallExpr(call_id, call) if parent.edge.field() == "args" => {
                let Some((alias, func, type_args)) = split_callee(ast, call.fun) else {
                    return (UseShape::Other, span);
                };
                let Some(module) = self.import_path(alias) else {
                    return (UseShape::Other, span);
                };
                let anchor = span_of(call_id);
                if REF_FUNCS.contains(&(module, func)) {
                    (UseShape::Ref(self.perms(&type_args)), anchor)
                } else {
                    (UseShape::SdkArg(SdkName::new(module, func)), anchor)
                }
            }
            NodeRef::CallExpr(call_id, _) if parent.edge.field() == "fun" => {
                (UseShape::Call, span_of(call_id))
            }
            _ => (UseShape::Other, span),
        }
    }

    /// The permissions a reference's type argument asks for.
    fn perms(&self, type_args: &[ExprId]) -> PermSet {
        let Some(&arg) = type_args.first() else {
            return PermSet::Invalid(
                "a reference needs the permissions it asks for as its type argument, \
                 e.g. `objects.BucketRef[objects.Uploader](bucket)`"
                    .to_string(),
            );
        };
        let ctx = encore_gotypes::TyCtx {
            pkg: self.pkg,
            file: self.gf,
            iota: 0,
        };
        let ty = encore_gotypes::lower_type_expr_in(
            self.db,
            ctx,
            &[],
            &encore_gotypes::lower_go_type_expr(self.ast, arg),
        );
        let mut perms = Vec::new();
        match expand_perms(self.db, ty, 0, &mut perms) {
            Ok(()) if perms.is_empty() => {
                PermSet::Invalid("reference does not specify any permissions".to_string())
            }
            Ok(()) => {
                perms.sort();
                perms.dedup();
                PermSet::Perms(perms)
            }
            Err(reason) => PermSet::Invalid(reason),
        }
    }
}

/// Expands a permission type into the SDK permission types it stands for: one
/// of them itself, or a named type or alias whose underlying type expands, or
/// an interface that only embeds types that do.
fn expand_perms<'db>(
    db: &'db dyn Db,
    ty: Ty<'db>,
    depth: u32,
    out: &mut Vec<SdkName>,
) -> Result<(), String> {
    const NOT_A_PERMISSION: &str = "a reference's type argument must be a permission type of \
        the SDK (`objects.Uploader`, `pubsub.Publisher[Msg]`, …) or an interface embedding only \
        such types";
    if depth > 16 {
        return Err(NOT_A_PERMISSION.to_string());
    }
    match ty.kind(db) {
        TyKind::Named { def, .. } => {
            let id = SdkName::new(
                def.package(db).import_path(db).to_string(),
                def.key(db).name.to_string(),
            );
            if GO_TABLES.perm_ops(&id).is_some() {
                out.push(id);
                return Ok(());
            }
            let underlying = encore_gotypes::underlying(db, ty);
            if underlying == ty {
                return Err(NOT_A_PERMISSION.to_string());
            }
            expand_perms(db, underlying, depth + 1, out)
        }
        TyKind::Interface(iface) if iface.methods.is_empty() => {
            for &embed in &iface.embeds {
                expand_perms(db, embed, depth + 1, out)?;
            }
            Ok(())
        }
        _ => Err(NOT_A_PERMISSION.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;

    /// A command as `(group, command, writes)`.
    type Commands = BTreeSet<(String, String, bool)>;

    /// The commands the Go SDK declares, read from its source: the methods of
    /// each group's `<Group>Commands`, which writes if `<Group>ReadCommands`
    /// lacks it.
    fn sdk_commands() -> Commands {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../sdk/go/storage/redis");
        let mut all = BTreeSet::new();
        let mut reads = BTreeSet::new();
        for entry in std::fs::read_dir(dir).expect("the Go SDK's redis package") {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if !name.ends_with(".go") || name.ends_with("_test.go") {
                continue;
            }
            for line in std::fs::read_to_string(&path).unwrap().lines() {
                // `func (c StringCommands) Get(ctx context.Context, …`
                let Some(rest) = line.strip_prefix("func (c ") else {
                    continue;
                };
                let Some((recv, rest)) = rest.split_once(") ") else {
                    continue;
                };
                let method: String = rest.chars().take_while(|c| c.is_alphanumeric()).collect();
                if let Some(group) = recv.strip_suffix("ReadCommands") {
                    reads.insert((group.to_string(), method));
                } else if let Some(group) = recv.strip_suffix("Commands") {
                    all.insert((group.to_string(), method));
                }
            }
        }
        all.into_iter()
            .map(|(group, method)| {
                let writes = !reads.contains(&(group.clone(), method.clone()));
                (group, method, writes)
            })
            .collect()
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

    /// `set_ex` as Go spells it: `SetEx`.
    fn go_case(name: &str) -> String {
        name.split('_')
            .map(|word| {
                let mut chars = word.chars();
                chars
                    .next()
                    .map(|first| first.to_uppercase().chain(chars).collect::<String>())
                    .unwrap_or_default()
            })
            .collect()
    }

    /// The Redis command each of the SDK's commands sends, read from its
    /// generator's table: each command's `Wire`, with the subcommand its
    /// `Build` starts with.
    fn sdk_wires() -> BTreeMap<(String, String), String> {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../sdk/go/storage/redis/internal/gencommands/table.go"
        );
        let source = std::fs::read_to_string(path).expect("the Go SDK's command table");
        let quoted = |line: &str, field: &str| -> Option<String> {
            let at = line.find(field)? + field.len();
            Some(line[at..].split('"').next()?.to_string())
        };
        let mut wires = BTreeMap::new();
        let mut group = String::new();
        for line in source.lines().map(str::trim) {
            let Some(name) = quoted(line, "Name: \"") else {
                continue;
            };
            let Some(wire) = quoted(line, "Wire: \"") else {
                group = name;
                continue;
            };
            let build = line
                .find("Build: ")
                .map(|at| &line[at + "Build: ".len() + 1..])
                .unwrap_or_default();
            wires.insert((group.clone(), name), crate::usage::sdk_wire(&wire, build));
        }
        wires
    }

    /// What the parser grants a command is what Redis says of the command the
    /// SDK sends, so the two must name the same one.
    #[test]
    fn the_redis_commands_are_those_the_sdk_sends() {
        let sdk = sdk_wires();
        let table = crate::usage::redis_wires(&GO_TABLES);
        let differ: Vec<_> = table
            .iter()
            .filter(|(key, wire)| sdk.get(*key).is_some_and(|sent| sent != *wire))
            .map(|(key, wire)| (key, wire, &sdk[key]))
            .collect();
        let checked = table.keys().filter(|key| sdk.contains_key(*key)).count();
        assert!(checked > 100, "the SDK's commands were not found: {sdk:?}");
        assert!(
            differ.is_empty(),
            "`GO_TABLES.families` names other Redis commands than the SDK sends \
             ((group, command), table, SDK): {differ:?}"
        );
    }

    /// The parser grants a command what this table says, and rejects a
    /// command the table lacks — so a command added to the SDK and not here is
    /// one no app can call, and one marked as a read here that writes is
    /// under-granted.
    #[test]
    fn the_redis_command_table_matches_the_sdk() {
        let sdk = sdk_commands();
        let table = table_commands(&GO_TABLES);
        assert!(
            sdk.len() > 100,
            "the SDK's commands were not found: {sdk:?}"
        );

        let missing: Vec<_> = sdk.difference(&table).collect();
        let stale: Vec<_> = table.difference(&sdk).collect();
        assert!(
            missing.is_empty() && stale.is_empty(),
            "the Go SDK and `GO_TABLES.families` differ.\n\
             In the SDK but not the table (group, command, writes): {missing:?}\n\
             In the table but not the SDK: {stale:?}"
        );
    }

    /// The Go SDK's commands are the Rust SDK's, named in Go's casing — but
    /// for the float increments, which Rust picks by the amount's type, and
    /// BZMPOP, which Rust has as two commands after the `redis` crate.
    #[test]
    fn the_go_commands_are_the_rust_ones() {
        let go_only = [
            ("String", "IncrFloat"),
            ("Hash", "HincrFloat"),
            ("SortedSet", "Bzmpop"),
        ];
        let rust_only = [("sorted_set", "bzmpop_min"), ("sorted_set", "bzmpop_max")];
        let go: Commands = table_commands(&GO_TABLES)
            .into_iter()
            .filter(|(group, name, _)| !go_only.contains(&(group.as_str(), name.as_str())))
            .collect();
        // Go spells the group's name as Redis does.
        let group_case = |group: &str| match group {
            "hyperloglog" => "HyperLogLog".to_string(),
            group => go_case(group),
        };
        let rust: Commands = table_commands(&crate::rs::uses::RS_TABLES)
            .into_iter()
            .filter(|(group, name, _)| !rust_only.contains(&(group.as_str(), name.as_str())))
            .map(|(group, name, writes)| (group_case(&group), go_case(&name), writes))
            .collect();

        let missing: Vec<_> = rust.difference(&go).collect();
        let extra: Vec<_> = go.difference(&rust).collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "the Go and Rust Redis commands differ.\n\
             In Rust but not Go: {missing:?}\n\
             In Go but not Rust: {extra:?}"
        );
    }
}
