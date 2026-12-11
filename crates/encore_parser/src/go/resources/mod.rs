//! Per-resource extraction from a parsed Go file, the Go counterpart of
//! [`crate::ts::resources`]. Each resource kind lives in its own submodule and
//! emits span-free [`crate::ir`] summaries; locations are carried as
//! [`NodeId`](crate::ir::NodeId)s (looked up in the [`SpanIndex`]) so the walk can
//! backdate on span churn.
//!
//! Milestone-1 scope mirrors the TypeScript side: resource *creation* only.

mod clickhouse;
mod config;
mod cron;
mod metrics;
mod named;
mod objects;
mod postgres;
mod pubsub_subscription;
mod pubsub_topic;
mod redis;
mod reqctx;
mod secret;

use encore_goparser::flat::{Ast, Expr, ExprId};

use crate::ir::{
    DiagDescriptor, ErrorCode, NamedBind, NamedMetric, Resource, ResourceKind, ResourceRef,
    ResourceSummary, Tags,
};

use super::ids::{SpanIndex, Spanned};
use super::litparse::{ConfigLit, as_string};

/// Every tracked constructor, flattened — the union of what the extractors
/// match. Used by the reference check: a constructor *referenced* without
/// being called declares nothing, and the failure is silent (the app then
/// uses infrastructure Encore never provisions), so it is an error at the
/// reference. Kept next to [`EXTRACTORS`]; a new constructor belongs in both
/// its extractor's table and here.
pub(crate) const TRACKED_CONSTRUCTORS: &[(&str, &[&str])] = &[
    (
        "sdk.encore.dev/v2/storage/postgres",
        &["NewDatabase", "Named"],
    ),
    (clickhouse::PKG, &["NewDatabase", "Named"]),
    ("sdk.encore.dev/v2/storage/objects", &["NewBucket", "Named"]),
    (
        "sdk.encore.dev/v2/pubsub",
        &[
            "NewTopic",
            "NewOrderedTopic",
            "NewSubscription",
            "Named",
            "NamedOrdered",
        ],
    ),
    ("sdk.encore.dev/v2/cron", &["NewJob"]),
    ("sdk.encore.dev/v2/secrets", &["New", "NewOptional"]),
    ("sdk.encore.dev/v2/config", config::CONSTRUCTORS),
    ("sdk.encore.dev/v2/metrics", metrics::CONSTRUCTORS),
    ("sdk.encore.dev/v2/storage/redis", &["NewDatabase", "Named"]),
    (reqctx::PKG, &["NewField", "Named"]),
];

/// Output sink shared by all extractors during a file walk. Everything it
/// produces is span-free (node ids, not ranges); the salsa layer turns those ids
/// back into ranges/docs.
pub(crate) struct Sink<'a> {
    /// The tree of the file being walked.
    pub file: &'a Ast,
    /// Resolves which import an identifier names — position-precise when the
    /// semantic layer supplied occurrence information.
    pub resolver: &'a crate::go::parseutil::GoNameResolver,
    /// `(start, end)` position → node id, over the same tree `positions` resolves.
    index: &'a SpanIndex<'a>,
    pub resources: Vec<ResourceSummary>,
    pub diagnostics: Vec<DiagDescriptor>,
    pub named_binds: Vec<NamedBind>,
}

impl<'a> Sink<'a> {
    pub fn new(
        file: &'a Ast,
        resolver: &'a crate::go::parseutil::GoNameResolver,
        index: &'a SpanIndex<'a>,
    ) -> Self {
        Self {
            file,
            resolver,
            index,
            resources: Vec::new(),
            diagnostics: Vec::new(),
            named_binds: Vec::new(),
        }
    }

    /// Record a Bind to an existing resource, from its `Named(...)` call and the
    /// name literal inside it.
    fn push_named(
        &mut self,
        bind_name: String,
        resource: ResourceRef,
        call: &dyn Spanned,
        name_node: &dyn Spanned,
        metric: Option<NamedMetric>,
    ) {
        let node_id = self
            .index
            .node_id(call)
            .expect("a named call is a node with an id");
        let name_node_id = self.index.node_id(name_node).unwrap_or(node_id);
        self.named_binds.push(NamedBind {
            bind_name,
            resource,
            node_id,
            name_node_id,
            metric,
        });
    }

    /// Record a discovered resource. `ctor` is the constructor expression (its id
    /// anchors the doc comment and context region); `name_node` is the name
    /// literal (its id anchors name-level diagnostics).
    fn push(
        &mut self,
        kind: ResourceKind,
        name: String,
        name_node: &dyn Spanned,
        bind_name: Option<String>,
        ctor: &dyn Spanned,
        data: Resource,
    ) {
        let node_id = self
            .index
            .node_id(ctor)
            .expect("a resource constructor is a node with an id");
        let name_node_id = self.index.node_id(name_node).unwrap_or(node_id);
        self.resources.push(ResourceSummary {
            kind,
            name,
            disambiguator: 0,
            bind_name,
            data,
            node_id,
            name_node_id,
        });
    }

    /// Read a config in the SDK's field order, including unkeyed literals.
    fn config_literal(&mut self, expr: ExprId, ty: &str, fields: &[&str]) -> Option<ConfigLit<'a>> {
        let Some(mut cfg) = ConfigLit::from_expr(self.file, expr) else {
            self.err(
                ErrorCode::InvalidConstructorArguments,
                format!("the configuration must be a {ty} literal"),
                &expr,
            );
            return None;
        };
        if let Some(extra) = cfg.name_unkeyed(fields).first() {
            self.err(
                ErrorCode::InvalidConstructorArguments,
                format!("{ty} has {} fields", fields.len()),
                extra,
            );
            return None;
        }
        Some(cfg)
    }

    /// Record a diagnostic pointing at `node` (resolved to its id).
    pub(super) fn err(&mut self, code: ErrorCode, message: impl Into<String>, node: &dyn Spanned) {
        self.diagnostics.push(DiagDescriptor {
            code,
            message: message.into(),
            node_id: self.index.node_id(node),
        });
    }
}

/// A scope written in a constructor's config, as the SDK's three scopes are
/// named: the `Scope` field of a `secrets.Config`, a `config.Options` and a
/// metric's config.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WrittenScope {
    Service,
    Shared,
    Global,
}

/// The scope a config's `Scope` field names: `pkg.Service`, `pkg.Shared` or
/// `pkg.Global` of the import `import_path`, under whatever alias this file
/// gives it. Anything else — a variable, a call, another package's constant —
/// is an error naming the package as `pkg`, since Encore reads the scope from
/// the source.
pub(super) fn scope_field(
    sink: &Sink,
    expr: ExprId,
    pkg: &str,
    import_path: &str,
) -> Result<WrittenScope, String> {
    let ast = sink.file;
    let written = match ast.expr(expr) {
        Expr::Selector(sel) => match ast.expr(sel.x) {
            Expr::Ident(alias)
                if sink.resolver.import_path_at(ast, *alias) == Some(import_path) =>
            {
                match ast.str(sel.sel.name) {
                    "Service" => Some(WrittenScope::Service),
                    "Shared" => Some(WrittenScope::Shared),
                    "Global" => Some(WrittenScope::Global),
                    _ => None,
                }
            }
            _ => None,
        },
        Expr::Paren(p) => return scope_field(sink, p.x, pkg, import_path),
        _ => None,
    };
    written.ok_or_else(|| {
        format!(
            "the scope must be written out as {pkg}.Service, {pkg}.Shared or {pkg}.Global: \
             Encore reads it from the source"
        )
    })
}

/// A constructor's optional config, its arguments after the name: none, or
/// one `config_type` literal (`secrets.Config{…}`). Reports and returns `None`
/// for a second argument or one that is not a literal.
pub(super) fn optional_config<'a>(
    sink: &mut Sink<'a>,
    ctor: &str,
    config_type: &str,
    args: &[ExprId],
) -> Option<Option<ConfigLit<'a>>> {
    match args {
        [] => Some(None),
        [config] => match ConfigLit::from_expr(sink.file, *config) {
            Some(lit) => Some(Some(lit)),
            None => {
                sink.err(
                    ErrorCode::InvalidConstructorArguments,
                    format!("the config must be a {config_type} literal"),
                    config,
                );
                None
            }
        },
        [_, extra, ..] => {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!("{ctor} takes at most one {config_type}"),
                extra,
            );
            None
        }
    }
}

/// Postgres and ClickHouse both take a migrations directory and tags.
fn database_config(sink: &mut Sink, expr: ExprId, ty: &str) -> Option<(Option<String>, Tags)> {
    let cfg = sink.config_literal(expr, ty, &["Migrations", "Tags"])?;
    let migrations = match cfg.string("Migrations") {
        Ok(path) => path,
        Err(node) => {
            sink.err(
                ErrorCode::InvalidFieldValue,
                "Migrations must be a string literal",
                &node,
            );
            return None;
        }
    };
    Some((migrations, config_tags(sink, Some(&cfg))))
}

/// The `Tags` field of a constructor's config, if it has one: see [`tags`].
pub(super) fn config_tags(sink: &mut Sink, config: Option<&ConfigLit>) -> Tags {
    match config.and_then(|c| c.get("Tags")) {
        Some(expr) if matches!(sink.file.expr(expr), Expr::Ident(id) if sink.file.str(id.name) == "nil") => {
            Tags::new()
        }
        Some(expr) => tags(sink, expr),
        None => Tags::new(),
    }
}

/// The tags a config's `Tags` field writes, `expr`: a `map[string]string`
/// literal of string literals, read as written. Their rules are checked with
/// every language's, in [`crate::validate`]. Anything Encore cannot read from
/// the source is reported, and leaves the resource no tags; a key written
/// twice is reported, and keeps its first value.
pub(super) fn tags(sink: &mut Sink, expr: ExprId) -> Tags {
    let ast = sink.file;
    let mut tags = Tags::new();
    let Expr::CompositeLit(lit) = ast.expr(expr) else {
        sink.err(
            ErrorCode::InvalidFieldValue,
            "Tags must be a map[string]string literal: Encore reads them from the source",
            &expr,
        );
        return tags;
    };
    for &elt in ast.list(lit.elts) {
        let entry = match ast.expr(elt) {
            Expr::KeyValue(kv) => as_string(ast, kv.key)
                .zip(as_string(ast, kv.value))
                .map(|entry| (entry, kv.key)),
            _ => None,
        };
        let Some(((key, value), key_expr)) = entry else {
            sink.err(
                ErrorCode::InvalidFieldValue,
                "a tag's key and value must be string literals: Encore reads them from the \
                 source",
                &elt,
            );
            return Tags::new();
        };
        if tags.contains_key(&key) {
            sink.err(
                ErrorCode::InvalidFieldValue,
                format!("tag {key:?} is written twice"),
                &key_expr,
            );
            continue;
        }
        tags.insert(key, value);
    }
    tags
}

/// An extractor for one resource kind, selected by the import paths it cares about.
pub(crate) struct Extractor {
    pub interesting_pkgs: &'static [&'static str],
    pub run: fn(&mut Sink),
}

pub(crate) const EXTRACTORS: &[Extractor] = &[
    Extractor {
        interesting_pkgs: &["sdk.encore.dev/v2/pubsub"],
        run: pubsub_topic::run_topics,
    },
    Extractor {
        interesting_pkgs: &["sdk.encore.dev/v2/pubsub"],
        run: pubsub_subscription::run_subscriptions,
    },
    Extractor {
        interesting_pkgs: &["sdk.encore.dev/v2/storage/postgres"],
        run: postgres::run_databases,
    },
    Extractor {
        interesting_pkgs: &[clickhouse::PKG],
        run: clickhouse::run_databases,
    },
    Extractor {
        interesting_pkgs: &["sdk.encore.dev/v2/storage/objects"],
        run: objects::run_buckets,
    },
    Extractor {
        interesting_pkgs: &["sdk.encore.dev/v2/cron"],
        run: cron::run_cron_jobs,
    },
    Extractor {
        interesting_pkgs: &["sdk.encore.dev/v2/metrics"],
        run: metrics::run_metrics,
    },
    Extractor {
        interesting_pkgs: &["sdk.encore.dev/v2/storage/redis"],
        run: redis::run_redis_databases,
    },
    Extractor {
        interesting_pkgs: &["sdk.encore.dev/v2/secrets"],
        run: secret::run_secrets,
    },
    Extractor {
        interesting_pkgs: &["sdk.encore.dev/v2/config"],
        run: config::run_configs,
    },
    Extractor {
        interesting_pkgs: &[reqctx::PKG],
        run: reqctx::run_context_fields,
    },
    Extractor {
        interesting_pkgs: &[
            reqctx::PKG,
            "sdk.encore.dev/v2/storage/objects",
            "sdk.encore.dev/v2/storage/postgres",
            clickhouse::PKG,
            "sdk.encore.dev/v2/storage/redis",
            "sdk.encore.dev/v2/pubsub",
        ],
        run: named::run_named,
    },
];
