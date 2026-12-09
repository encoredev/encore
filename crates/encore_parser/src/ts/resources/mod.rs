//! Per-resource extraction from a parsed TypeScript module. Ported from
//! `tsparser`'s `parser::resources::infra::*`, but emitting span-free
//! [`crate::ir`] summaries and returning diagnostics as values.
//!
//! Milestone 1 covers resource *creation* only (the `new X(...)` / `secret(...)`
//! forms). Reference forms (`.named()`, `.ref()`) and any type-parameter
//! resolution (message/label/value types) are intentionally out of scope.
//!
//! Each resource kind lives in its own submodule (mirroring tsparser's
//! `resources::infra::*`); this module holds the shared [`Sink`], the [`cont!`]
//! macro, and the [`EXTRACTORS`] registry that selects them by import.

mod clickhouse;
mod config;
mod cron;
mod metrics;
mod named;
mod objects;
mod postgres;
mod pubsub_subscription;
pub(super) mod pubsub_topic;
mod redis;
mod reqctx;
mod secret;

use encore_litparser::{LitParser, ParseError, Sp};
use oxc_ast::ast;
use oxc_semantic::Semantic;
use oxc_span::{GetSpan, Span};

use crate::ir::{
    self, ErrorCode, NamedBind, NamedMetric, Resource, ResourceKind, ResourceRef, ResourceSummary,
};
use crate::ts::SpanIndex;

use super::parseutil::BindName;

/// An error carrying an Encore [`ErrorCode`], produced at the TypeScript →
/// Encore boundary.
///
/// The generic `encore_litparser` decoder reports facts (`span` + `message`) and
/// knows nothing about Encore codes — keeping the shared crate language- and
/// product-agnostic. This wrapper is where a code gets attached: a plain
/// [`ParseError`] propagated with `?` converts here, defaulting to the catch-all
/// [`ErrorCode::InvalidConfig`], while a site that wants a specific code builds
/// one with [`ToEncErr::enc_err`]. Upgrading a generic decode error to a
/// dedicated code is therefore a one-line, local change.
pub(crate) struct EncError {
    pub code: ErrorCode,
    pub span: Span,
    pub message: String,
}

impl From<ParseError> for EncError {
    fn from(e: ParseError) -> Self {
        EncError {
            code: ErrorCode::InvalidConfig,
            span: e.span,
            message: e.message,
        }
    }
}

/// Build an [`EncError`] with an explicit [`ErrorCode`] from anything with a
/// span — the coded analogue of `encore_litparser`'s `ToParseErr::parse_err`.
pub(crate) trait ToEncErr {
    fn enc_err<S: Into<String>>(&self, code: ErrorCode, message: S) -> EncError;
}

impl<T: GetSpan> ToEncErr for T {
    fn enc_err<S: Into<String>>(&self, code: ErrorCode, message: S) -> EncError {
        EncError {
            code,
            span: self.span(),
            message: message.into(),
        }
    }
}

/// Output sink shared by all extractors during a module walk.
///
/// Everything it produces is span-free: resources and diagnostics carry the
/// [`NodeId`](crate::ir::NodeId) of the relevant expression (looked up in
/// `index`) rather than a resolved `SourceRange`, so the summary survives span
/// churn. The salsa layer turns those ids back into ranges/docs.
pub(crate) struct Sink<'a, 's> {
    /// The parsed module the references are discovered in.
    pub program: &'a ast::Program<'a>,
    /// The semantic tables resolving identifiers and providing parent links.
    pub semantic: &'s Semantic<'a>,
    /// Span → expression-id index over the same tree (see [`SpanIndex`]).
    index: &'s SpanIndex<'s>,
    pub resources: Vec<ResourceSummary>,
    pub diagnostics: Vec<ir::DiagDescriptor>,
    pub named_binds: Vec<NamedBind>,
}

impl<'a, 's> Sink<'a, 's> {
    pub fn new(
        program: &'a ast::Program<'a>,
        semantic: &'s Semantic<'a>,
        index: &'s SpanIndex<'s>,
    ) -> Self {
        Self {
            program,
            semantic,
            index,
            resources: Vec::new(),
            diagnostics: Vec::new(),
            named_binds: Vec::new(),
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
            .lookup(call)
            .expect("a named call is an expression with an id");
        let name_node_id = self.index.lookup(name).unwrap_or(node_id);
        self.named_binds.push(NamedBind {
            bind_name,
            resource,
            node_id,
            name_node_id,
            metric,
        });
    }

    fn push(
        &mut self,
        kind: ResourceKind,
        name: Sp<String>,
        bind_name: &BindName,
        span: Span,
        data: Resource,
    ) {
        let node_id = self
            .index
            .lookup(span)
            .expect("a resource constructor is an expression with an id");
        // The name literal is its own expression, so this normally resolves to a
        // tight span; fall back to the constructor if it somehow doesn't.
        let name_node_id = self.index.lookup(name.span()).unwrap_or(node_id);
        self.resources.push(ResourceSummary {
            kind,
            name: name.take(),
            disambiguator: 0,
            bind_name: bind_name.name(),
            data,
            node_id,
            name_node_id,
        });
    }

    /// Record a diagnostic. Accepts anything convertible to an [`EncError`], so
    /// a bare [`ParseError`] (from `?`-propagated `encore_litparser` decoding)
    /// lands here with the generic [`ErrorCode::InvalidConfig`], while a coded
    /// [`EncError`] keeps its specific code.
    fn err(&mut self, err: impl Into<EncError>) {
        let err = err.into();
        self.diagnostics.push(ir::DiagDescriptor {
            code: err.code,
            message: err.message,
            node_id: self.index.lookup(err.span),
        });
    }
}

/// Run `$expr`, reporting an error diagnostic and skipping the iteration on `Err`.
macro_rules! cont {
    ($sink:expr, $expr:expr) => {
        match $expr {
            Ok(v) => v,
            Err(err) => {
                $sink.err(err);
                continue;
            }
        }
    };
}
pub(crate) use cont;

/// A config's options: its `scope` and its `tags`.
#[derive(encore_litparser_derive::LitParser)]
struct ScopeOptions<'a> {
    scope: Option<Sp<String>>,
    tags: Option<&'a ast::Expression<'a>>,
}

/// The scope and tags a config is declared with: its optional second
/// argument, an object literal whose `scope` is a string literal, as in
/// `config<T>("name", { scope: "shared" })`. Without one the scope is
/// `scopes`' first, the service's own; otherwise `scopes` is what
/// `"service"`, `"shared"` and `"global"` are.
fn options_scope<'a, S>(
    call: &'a ast::CallExpression<'a>,
    callee: &str,
    scopes: [S; 3],
) -> Result<(S, ir::Tags), EncError> {
    if call.arguments.len() > 2 {
        return Err(call.span.enc_err(
            ErrorCode::InvalidConstructorArguments,
            format!(
                "{callee}() takes the name as a string literal and, optionally, its options: \
                 `{callee}(\"Name\", {{ scope: \"shared\" }})`"
            ),
        ));
    }
    let Some(arg) = call.arguments.get(1) else {
        let [service, ..] = scopes;
        return Ok((service, ir::Tags::new()));
    };
    let Some(expr) = arg.as_expression() else {
        return Err(arg.span().enc_err(
            ErrorCode::InvalidConstructorArguments,
            "expected the options as an object literal",
        ));
    };
    let options = ScopeOptions::parse_lit(expr)?;
    let scope = written_scope(options.scope.as_ref(), scopes)?;
    Ok((scope, written_tags(options.tags)?))
}

/// The scope written as a `scope` option, `scopes`' first when there is none:
/// `scopes` is what `"service"`, `"shared"` and `"global"` are. The literal
/// decoding has rejected a value that is not a string literal.
fn written_scope<S>(written: Option<&Sp<String>>, scopes: [S; 3]) -> Result<S, EncError> {
    let [service, shared, global] = scopes;
    let Some(written) = written else {
        return Ok(service);
    };
    match written.as_str() {
        "service" => Ok(service),
        "shared" => Ok(shared),
        "global" => Ok(global),
        other => Err(written.span().enc_err(
            ErrorCode::InvalidFieldValue,
            format!("invalid scope \"{other}\": expected \"service\", \"shared\", or \"global\""),
        )),
    }
}

/// A declaration's `tags` option, read as written: an object literal whose
/// keys are identifiers or string literals and whose values are string
/// literals, as in `tags: { data: "pci" }`. Empty when there is none. The
/// rules tags follow are checked with every language's, in
/// [`crate::validate`].
fn written_tags(tags: Option<&ast::Expression>) -> Result<ir::Tags, EncError> {
    const WRITTEN_OUT: &str = "tags must be written out as an object literal of string \
                               literals, as in `tags: { data: \"pci\" }`";
    let Some(tags) = tags else {
        return Ok(ir::Tags::new());
    };
    let ast::Expression::ObjectExpression(object) = tags.without_parentheses() else {
        return Err(tags.enc_err(ErrorCode::InvalidConstructorArguments, WRITTEN_OUT));
    };
    let mut out = ir::Tags::new();
    for property in &object.properties {
        let ast::ObjectPropertyKind::ObjectProperty(kv) = property else {
            return Err(property.enc_err(ErrorCode::InvalidConstructorArguments, WRITTEN_OUT));
        };
        let key = match &kv.key {
            _ if kv.computed || kv.method || kv.kind != ast::PropertyKind::Init => None,
            ast::PropertyKey::StaticIdentifier(ident) => Some(ident.name.to_string()),
            ast::PropertyKey::StringLiteral(lit) => Some(lit.value.to_string()),
            _ => None,
        };
        let Some(key) = key else {
            return Err(kv
                .key
                .enc_err(ErrorCode::InvalidConstructorArguments, WRITTEN_OUT));
        };
        let value = match kv.value.without_parentheses() {
            ast::Expression::StringLiteral(lit) => lit.value.to_string(),
            ast::Expression::TemplateLiteral(tpl)
                if tpl.expressions.is_empty()
                    && tpl.quasis.first().is_some_and(|q| q.value.cooked.is_some()) =>
            {
                tpl.quasis[0].value.cooked.as_ref().unwrap().to_string()
            }
            _ => {
                return Err(kv
                    .value
                    .enc_err(ErrorCode::InvalidConstructorArguments, WRITTEN_OUT));
            }
        };
        if out.insert(key.clone(), value).is_some() {
            return Err(kv.enc_err(
                ErrorCode::InvalidConstructorArguments,
                format!("tag \"{key}\" is written twice"),
            ));
        }
    }
    Ok(out)
}

/// An extractor for one resource kind, selected by the packages it cares about.
pub(crate) struct Extractor {
    pub interesting_pkgs: &'static [&'static str],
    pub run: fn(&mut Sink),
}

// Every resource class lives in the Infra SDK (`@encore.dev/sdk`).
pub(crate) const EXTRACTORS: &[Extractor] = &[
    Extractor {
        interesting_pkgs: &["@encore.dev/sdk/pubsub"],
        run: pubsub_topic::run_topics,
    },
    Extractor {
        interesting_pkgs: &["@encore.dev/sdk/pubsub"],
        run: pubsub_subscription::run_subscriptions,
    },
    Extractor {
        interesting_pkgs: &["@encore.dev/sdk/storage/postgres"],
        run: postgres::run_databases,
    },
    Extractor {
        interesting_pkgs: &[clickhouse::MODULE],
        run: clickhouse::run_databases,
    },
    Extractor {
        interesting_pkgs: &["@encore.dev/sdk/storage/objects"],
        run: objects::run_buckets,
    },
    Extractor {
        interesting_pkgs: &["@encore.dev/sdk/cron"],
        run: cron::run_cron_jobs,
    },
    Extractor {
        interesting_pkgs: &["@encore.dev/sdk/config"],
        run: secret::run_secrets,
    },
    Extractor {
        interesting_pkgs: &["@encore.dev/sdk/config"],
        run: config::run_configs,
    },
    Extractor {
        interesting_pkgs: &["@encore.dev/sdk/metrics"],
        run: metrics::run_metrics,
    },
    Extractor {
        interesting_pkgs: &["@encore.dev/sdk/metrics"],
        run: metrics::run_named_metrics,
    },
    Extractor {
        interesting_pkgs: &["@encore.dev/sdk/storage/redis"],
        run: redis::run_databases,
    },
    Extractor {
        interesting_pkgs: &["@encore.dev/sdk/reqctx"],
        run: reqctx::run_context_fields,
    },
    Extractor {
        interesting_pkgs: &[
            "@encore.dev/sdk/storage/objects",
            "@encore.dev/sdk/storage/postgres",
            clickhouse::MODULE,
            "@encore.dev/sdk/storage/redis",
            "@encore.dev/sdk/pubsub",
            "@encore.dev/sdk/reqctx",
        ],
        run: named::run_named,
    },
];
