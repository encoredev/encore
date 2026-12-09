//! Per-resource extraction from a parsed Rust file, the Rust counterpart of
//! [`crate::go::resources`]. Each resource kind lives in its own submodule and
//! emits span-free [`crate::ir`] summaries; locations are carried as
//! [`NodeId`](crate::ir::NodeId)s (looked up in the [`SpanIndex`]) so the walk can
//! backdate on span churn.
//!
//! Milestone-1 scope mirrors the Go side: resource *creation* only.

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

use proc_macro2::Span;

use crate::ir::{
    DiagDescriptor, ErrorCode, NamedBind, NamedMetric, Resource, ResourceKind, ResourceRef,
    ResourceSummary, Tags,
};

use super::ids::SpanIndex;
use super::parseutil::{ChainCall, ConstructorRef, UseTable, string_lit};

/// Output sink shared by all extractors during a file walk. Everything it
/// produces is span-free (node ids, not ranges); the salsa layer turns those ids
/// back into ranges/docs.
pub(crate) struct Sink<'a> {
    /// The typed `syn::File` being walked.
    pub file: &'a syn::File,
    /// The file's resolved `use` imports.
    pub uses: &'a UseTable,
    /// Span → node id, over the same tree `positions` resolves.
    index: &'a SpanIndex,
    pub resources: Vec<ResourceSummary>,
    /// Binds to resources declared elsewhere, by `named`.
    pub named_binds: Vec<NamedBind>,
    pub diagnostics: Vec<DiagDescriptor>,
}

impl<'a> Sink<'a> {
    pub fn new(file: &'a syn::File, uses: &'a UseTable, index: &'a SpanIndex) -> Self {
        Self {
            file,
            uses,
            index,
            resources: Vec::new(),
            named_binds: Vec::new(),
            diagnostics: Vec::new(),
        }
    }

    /// Record a Bind to an existing resource, from its `named` call's span and
    /// the name literal inside it.
    fn push_named(
        &mut self,
        bind_name: String,
        resource: ResourceRef,
        call: Span,
        name: Span,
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

    /// Record a discovered resource. `ctor` is the constructor expression's span
    /// (its id anchors the doc comment and context region); `name_span` is the
    /// name literal's span (its id anchors name-level diagnostics).
    fn push(
        &mut self,
        kind: ResourceKind,
        name: String,
        name_span: Span,
        bind_name: Option<String>,
        ctor: Span,
        data: Resource,
    ) {
        let node_id = self
            .index
            .node_id(ctor)
            .expect("a resource constructor is an expression with an id");
        let name_node_id = self.index.node_id(name_span).unwrap_or(node_id);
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

    /// Record a diagnostic pointing at `span` (resolved to its id).
    fn err(&mut self, code: ErrorCode, message: impl Into<String>, span: Span) {
        self.diagnostics.push(DiagDescriptor {
            code,
            message: message.into(),
            node_id: self.index.node_id(span),
        });
    }
}

/// The scope a declaration's chained options give it: `.shared()` or
/// `.global()`, the service's own without either.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    Service,
    Shared,
    Global,
}

/// The options a declaration with a scope and nothing else may be followed by.
const SCOPE_OPTIONS: &str = "`.shared()` or `.global()`";

/// How a declaration's tags follow it, for the messages that list its
/// options. Every declaration takes them.
const TAG_OPTION: &str = "`.tag(\"key\", \"value\")` for each tag";

/// Reads `option` into `tags` if it is a tag, `.tag("key", "value")`: `None`
/// if it is not one, and otherwise whether it is written as one must be: a
/// key and a value, each a string literal, with a key not tagged already.
/// What a key and a value may be is checked for every language alike, by
/// [`crate::validate`].
fn read_tag(option: &ChainCall, tags: &mut Tags) -> Option<Result<(), String>> {
    if option.method != "tag" {
        return None;
    }
    let [key, value] = option.args.as_slice() else {
        return Some(Err(
            "`tag` takes the tag's key and its value: `.tag(\"data\", \"pci\")`".to_string(),
        ));
    };
    let (Some(key), Some(value)) = (string_lit(key), string_lit(value)) else {
        return Some(Err(
            "a tag's key and value must be string literals: Encore reads them from the source"
                .to_string(),
        ));
    };
    Some(match tags.entry(key) {
        std::collections::btree_map::Entry::Occupied(tag) => {
            Err(format!("the tag `{}` is set more than once", tag.key()))
        }
        std::collections::btree_map::Entry::Vacant(tag) => {
            tag.insert(value);
            Ok(())
        }
    })
}

/// Reads `option` into `scope` if it is a scope option, `.shared()` or
/// `.global()`: `None` if it is not one, and otherwise whether it is written
/// as one must be: without arguments, and after no other scope option.
fn read_scope(option: &ChainCall, scope: &mut Scope) -> Option<Result<(), String>> {
    let read = match option.method.as_str() {
        "shared" => Scope::Shared,
        "global" => Scope::Global,
        _ => return None,
    };
    Some(if !option.args.is_empty() {
        Err(format!("`{}` takes no arguments", option.method))
    } else if *scope != Scope::Service {
        Err(format!(
            "the scope is set more than once: use {SCOPE_OPTIONS}, or omit for service scope"
        ))
    } else {
        *scope = read;
        Ok(())
    })
}

/// The scope and tags of a declaration whose only options are those, as a
/// config's are: `Config::new("flags").shared().tag("team", "growth")`.
/// `None`, with each mistake reported, for an option that is neither or one
/// written wrong.
fn declared_scope(sink: &mut Sink, r: &ConstructorRef) -> Option<(Scope, Tags)> {
    let mut scope = Scope::Service;
    let mut tags = Tags::new();
    let mut valid = true;
    for option in &r.chain {
        let read = read_scope(option, &mut scope).or_else(|| read_tag(option, &mut tags));
        let error = match read {
            Some(read) => read.err(),
            None => Some(format!(
                "`{}` is not an option of a {}: its declaration is `{}::new(…)`, optionally \
                 followed by {SCOPE_OPTIONS}, and {TAG_OPTION}",
                option.method,
                r.type_name(),
                r.type_name(),
            )),
        };
        if let Some(message) = error {
            sink.err(ErrorCode::InvalidConstructorArguments, message, option.span);
            valid = false;
        }
    }
    valid.then_some((scope, tags))
}

/// An extractor for one resource kind, selected by the `encore::<module>` paths
/// it cares about (gated against the file's imports).
pub(crate) struct Extractor {
    pub interesting_pkgs: &'static [&'static str],
    pub run: fn(&mut Sink),
}

pub(crate) const EXTRACTORS: &[Extractor] = &[
    Extractor {
        interesting_pkgs: &["encore::pubsub"],
        run: pubsub_topic::run_topics,
    },
    Extractor {
        interesting_pkgs: &["encore::pubsub"],
        run: pubsub_subscription::run_subscriptions,
    },
    Extractor {
        interesting_pkgs: &["encore::storage"],
        run: postgres::run_databases,
    },
    Extractor {
        interesting_pkgs: &["encore::storage"],
        run: clickhouse::run_databases,
    },
    Extractor {
        interesting_pkgs: &["encore::objects"],
        run: objects::run_buckets,
    },
    Extractor {
        interesting_pkgs: &["encore::cron"],
        run: cron::run_cron_jobs,
    },
    Extractor {
        interesting_pkgs: &["encore::metrics"],
        run: metrics::run_metrics,
    },
    Extractor {
        interesting_pkgs: &["encore::metrics"],
        run: metrics::run_named_metrics,
    },
    Extractor {
        interesting_pkgs: &["encore::storage"],
        run: redis::run_redis_databases,
    },
    Extractor {
        interesting_pkgs: &["encore::secrets"],
        run: secret::run_secrets,
    },
    Extractor {
        interesting_pkgs: &["encore::config"],
        run: config::run_configs,
    },
    Extractor {
        interesting_pkgs: &["encore::reqctx"],
        run: reqctx::run_context_fields,
    },
    Extractor {
        interesting_pkgs: &[
            "encore::objects",
            "encore::storage",
            "encore::pubsub",
            "encore::reqctx",
        ],
        run: named::run_named,
    },
];
