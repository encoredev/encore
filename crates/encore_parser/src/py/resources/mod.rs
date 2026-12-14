//! Per-resource extraction from a parsed Python file, the Python counterpart of
//! [`crate::rs::resources`]. Each resource kind lives in its own submodule and
//! emits span-free [`crate::ir`] summaries; locations are carried as
//! [`NodeId`](crate::ir::NodeId)s (looked up in the [`SpanIndex`]) so the walk can
//! backdate on span churn.
//!
//! Milestone-1 scope mirrors the Go/Rust sides: resource *creation* only.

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

use ruff_python_ast::Stmt;
use ruff_text_size::{Ranged, TextRange};

use crate::ir::{
    DiagDescriptor, ErrorCode, NamedBind, NamedMetric, Resource, ResourceKind, ResourceRef,
    ResourceSummary,
};

use super::ids::SpanIndex;
use super::litparse::Kwargs;
use super::parseutil::{ConstructorRef, ImportTable, TrackedCtors, iter_constructor_refs};

/// Output sink shared by all extractors during a file walk. Everything it produces
/// is span-free (node ids, not ranges); the salsa layer turns those ids back into
/// ranges.
pub(crate) struct Sink<'a> {
    /// The module body being walked.
    pub body: &'a [Stmt],
    /// The file's resolved imports.
    pub imports: &'a ImportTable,
    /// Range → node id, over the same tree `positions` resolves.
    index: &'a SpanIndex<'a>,
    pub resources: Vec<ResourceSummary>,
    /// Binds to resources declared elsewhere, by `named`.
    pub named_binds: Vec<NamedBind>,
    pub diagnostics: Vec<DiagDescriptor>,
}

impl<'a> Sink<'a> {
    pub fn new(body: &'a [Stmt], imports: &'a ImportTable, index: &'a SpanIndex) -> Self {
        Self {
            body,
            imports,
            index,
            resources: Vec::new(),
            named_binds: Vec::new(),
            diagnostics: Vec::new(),
        }
    }

    /// Record a Bind to an existing resource, from its `named` call's range and
    /// the name literal inside it.
    fn push_named(
        &mut self,
        bind_name: String,
        resource: ResourceRef,
        call: TextRange,
        name: TextRange,
        metric: Option<NamedMetric>,
    ) {
        let node_id = self
            .index
            .node_id(call)
            .expect("a named call is an expression with an id");
        let name_node_id = self.index.node_id(name).unwrap_or(node_id);
        self.named_binds.push(NamedBind {
            bind_name,
            resource,
            node_id,
            name_node_id,
            metric,
        });
    }

    /// Record a discovered resource. `ctor` is the constructor expression's range
    /// (its id anchors the context region); `name_range` is the name literal's
    /// range (its id anchors name-level diagnostics).
    fn push(
        &mut self,
        kind: ResourceKind,
        name: String,
        name_range: TextRange,
        bind_name: Option<String>,
        ctor: TextRange,
        data: Resource,
    ) {
        let node_id = self
            .index
            .node_id(ctor)
            .expect("a resource constructor is an expression with an id");
        let name_node_id = self.index.node_id(name_range).unwrap_or(node_id);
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

    /// The calls of `tracked` constructors in the file, as
    /// [`iter_constructor_refs`] finds them, less those at module level that
    /// unpack their arguments (`*args`, `**kwargs`): Encore reads a
    /// resource's arguments when the app is built, so one it can't see is
    /// refused rather than taken as the default.
    fn constructor_refs(&mut self, tracked: &TrackedCtors) -> Vec<ConstructorRef> {
        let mut refs = iter_constructor_refs(self.body, self.imports, tracked);
        refs.retain(|r| {
            if !r.is_global {
                return true;
            }
            let callee = r.type_path.last().map(String::as_str).unwrap_or("");
            let arguments = &r.call.arguments;
            if let Some(kw) = arguments.keywords.iter().find(|kw| kw.arg.is_none()) {
                self.err(
                    ErrorCode::InvalidConstructorArguments,
                    format!(
                        "a {callee}'s options cannot be unpacked: Encore reads them when the \
                         app is built, so write each out as a keyword argument"
                    ),
                    kw.value.range(),
                );
                return false;
            }
            if let Some(arg) = arguments.args.iter().find(|a| a.is_starred_expr()) {
                self.err(
                    ErrorCode::InvalidConstructorArguments,
                    format!(
                        "a {callee}'s arguments cannot be unpacked: Encore reads them when the \
                         app is built, so write each out"
                    ),
                    arg.range(),
                );
                return false;
            }
            true
        });
        refs
    }

    /// Reject arguments that a keyword lookup alone would silently ignore.
    fn options(&mut self, r: &ConstructorRef, positional: usize, names: &[&str]) -> Option<Kwargs> {
        if let Some(extra) = r.args.get(positional) {
            self.err(
                ErrorCode::InvalidConstructorArguments,
                format!(
                    "unexpected positional argument to {}. Write options as keyword arguments",
                    r.type_name()
                ),
                extra.range(),
            );
            return None;
        }
        let keywords = &r.call.arguments.keywords;
        for kw in keywords {
            let name = kw
                .arg
                .as_deref()
                .expect("constructor_refs rejects unpacking");
            if !names.contains(&name) {
                self.err(
                    ErrorCode::InvalidConstructorArguments,
                    format!("{} has no option `{name}`", r.type_name()),
                    kw.value.range(),
                );
                return None;
            }
        }
        Some(Kwargs::from_keywords(keywords))
    }

    /// The tags of a declaration whose `tags=` keyword is `value`, as
    /// [`crate::py::litparse::tags`] reads them; `None`, with the problem
    /// reported, when they can't be read.
    fn tags(&mut self, value: Option<&ruff_python_ast::Expr>) -> Option<crate::ir::Tags> {
        match crate::py::litparse::tags(value) {
            Ok(tags) => Some(tags),
            Err((message, range)) => {
                self.err(ErrorCode::InvalidFieldValue, message, range);
                None
            }
        }
    }

    /// Record a diagnostic pointing at `range` (resolved to its id).
    fn err(&mut self, code: ErrorCode, message: impl Into<String>, range: TextRange) {
        self.diagnostics.push(DiagDescriptor {
            code,
            message: message.into(),
            node_id: self.index.node_id(range),
        });
    }
}

/// An extractor for one resource kind, selected by the `encore.<module>` paths its
/// resources live in (gated against the file's resolved calls).
pub(crate) struct Extractor {
    pub interesting_pkgs: &'static [&'static str],
    pub run: fn(&mut Sink),
}

pub(crate) const EXTRACTORS: &[Extractor] = &[
    Extractor {
        interesting_pkgs: &["encore.pubsub"],
        run: pubsub_topic::run_topics,
    },
    Extractor {
        interesting_pkgs: &["encore.pubsub"],
        run: pubsub_subscription::run_subscriptions,
    },
    Extractor {
        interesting_pkgs: &["encore.storage.postgres"],
        run: postgres::run_databases,
    },
    Extractor {
        interesting_pkgs: &[clickhouse::MODULE],
        run: clickhouse::run_databases,
    },
    Extractor {
        interesting_pkgs: &["encore.storage.objects"],
        run: objects::run_buckets,
    },
    Extractor {
        interesting_pkgs: &["encore.cron"],
        run: cron::run_cron_jobs,
    },
    Extractor {
        interesting_pkgs: &["encore.metrics"],
        run: metrics::run_metrics,
    },
    Extractor {
        interesting_pkgs: &["encore.metrics"],
        run: metrics::run_named_metrics,
    },
    Extractor {
        interesting_pkgs: &["encore.storage.redis"],
        run: redis::run_databases,
    },
    Extractor {
        interesting_pkgs: &["encore.secrets"],
        run: secret::run_secrets,
    },
    Extractor {
        interesting_pkgs: &["encore.config"],
        run: config::run_configs,
    },
    Extractor {
        interesting_pkgs: &["encore.reqctx"],
        run: reqctx::run_context_fields,
    },
    Extractor {
        interesting_pkgs: &[
            "encore.storage.objects",
            "encore.storage.postgres",
            clickhouse::MODULE,
            "encore.storage.redis",
            "encore.pubsub",
            "encore.reqctx",
            "encore.secrets",
        ],
        run: named::run_named,
    },
];
