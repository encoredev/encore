//! `new Counter("name", { scope, unit, description })` and the
//! `UpDownCounter`, `Histogram` and `Gauge` classes, each with a `…Group`
//! class taking its label type as its type argument: `new
//! HistogramGroup<Outcome>("latency", { unit: "s", buckets: [0.1, 1] })`. The
//! kind is the class's name.
//!
//! Each comes in three scopes, as a secret does, set by its `scope` option:
//! by default it is local to the service that declares it, `"shared"` is
//! shared between services, and `"global"` is the whole app's. Which service a
//! local metric belongs to is a file-location question the walk cannot
//! answer, so it is resolved during metadata assembly and checked in
//! [`crate::validate`].
//!
//! `Counter.named("name")`, `CounterGroup.named<Outcome>("name")` and the
//! other kinds' bind a shared or global metric declared elsewhere, by another
//! service, possibly in another language: a Bind states the kind and labels,
//! which [`crate::validate`] holds to the declaration's; the scope and the
//! rest are the declaration's.
//!
//! Both passes track the same imported classes: the declaration pass reads
//! `new X(…)` and skips `X.named(…)`, the named pass the reverse.
//!
//! A group's label type is recorded as this file names it; the interface or
//! type alias it resolves to gives the labels, during metadata assembly (see
//! [`crate::ts::labels`]).

use encore_litparser::{LitParser, Sp, ast};
use encore_litparser_derive::LitParser;
use oxc_ast::AstKind;
use oxc_semantic::{NodeId as AstNodeId, Semantic};
use oxc_span::{GetSpan, Span};

use crate::ir::{self, ErrorCode, NamedMetric, Resource, ResourceKind, ResourceRef, SymbolRef};
use crate::ts::parseutil::{
    BindName, ReferenceParser, TrackedNames, enclosing_new_expr, extract_resource_name,
    iter_references, top_level_bind,
};

use super::{EncError, Sink, ToEncErr, cont, written_scope, written_tags};

/// The metric kinds, by the name of their class.
const KINDS: &[(&str, ir::MetricKind)] = &[
    ("Counter", ir::MetricKind::Counter),
    ("UpDownCounter", ir::MetricKind::UpDownCounter),
    (
        "Histogram",
        ir::MetricKind::Histogram {
            buckets: Vec::new(),
        },
    ),
    ("Gauge", ir::MetricKind::Gauge),
];

#[derive(LitParser)]
struct DecodedMetricOptions<'a> {
    scope: Option<Sp<String>>,
    unit: Option<String>,
    description: Option<String>,
    buckets: Option<Sp<Vec<&'a ast::Expression<'a>>>>,
    tags: Option<&'a ast::Expression<'a>>,
}

/// A group's label type as written: `Outcome` or `ns.Outcome`.
enum LabelTypeName {
    Plain(String),
    Qualified { namespace: String, name: String },
}

/// `new Class("name", { ...options })`, bound to a module-level variable.
struct MetricCall<'a> {
    name: Sp<String>,
    bind_name: BindName,
    span: Span,
    options: Option<DecodedMetricOptions<'a>>,
    /// The first type argument; its span when it is not a type's name.
    label_type: Option<Result<LabelTypeName, Span>>,
}

impl<'a> ReferenceParser<'a> for MetricCall<'a> {
    fn parse_resource_reference(
        semantic: &Semantic<'a>,
        node: AstNodeId,
    ) -> Result<Option<Self>, EncError> {
        // `Class.named(…)` is not in a `new`: the named pass reads it.
        let Some((new_node, expr)) = enclosing_new_expr(semantic, node) else {
            return Ok(None);
        };
        let bind_name = top_level_bind(semantic, new_node)?;
        let args = expr.arguments.as_slice();
        let name = match args.first().and_then(|a| a.as_expression()) {
            Some(ast::Expression::StringLiteral(s)) => Sp::new(s.span, s.value.to_string()),
            Some(arg) => {
                return Err(arg.span().enc_err(
                    ErrorCode::InvalidConstructorArguments,
                    "metric name must be a string literal",
                ));
            }
            None => {
                return Err(expr.span.enc_err(
                    ErrorCode::InvalidConstructorArguments,
                    "metric constructor requires a name as a string literal",
                ));
            }
        };
        let options = match args.get(1) {
            Some(arg) => match arg.as_expression() {
                Some(e) => Some(DecodedMetricOptions::parse_lit(e)?),
                None => {
                    return Err(arg.span().enc_err(
                        ErrorCode::InvalidConstructorArguments,
                        "expected the options as an object literal",
                    ));
                }
            },
            None => None,
        };
        let label_type = expr
            .type_arguments
            .as_ref()
            .and_then(|t| t.params.first())
            .map(label_type_name);
        Ok(Some(Self {
            name,
            bind_name,
            span: expr.span,
            options,
            label_type,
        }))
    }
}

/// A group's label type as this file names it, from its type argument as
/// written to `class`, used as `example` shows (`new CounterGroup<Labels>`,
/// `CounterGroup.named<Labels>`); `None`, reported, if it names none.
fn group_label_type(
    sink: &mut Sink,
    written: Option<Result<LabelTypeName, Span>>,
    class: &str,
    example: &str,
    span: Span,
) -> Option<SymbolRef> {
    match written {
        Some(Ok(LabelTypeName::Plain(name))) => Some(SymbolRef::Local(name)),
        Some(Ok(LabelTypeName::Qualified { namespace, name })) => {
            let Some(specifier) = namespace_specifier(sink.program, &namespace) else {
                sink.err(span.enc_err(
                    ErrorCode::InvalidConstructorArguments,
                    format!("`{namespace}` is not a namespace import"),
                ));
                return None;
            };
            Some(SymbolRef::Import { specifier, name })
        }
        Some(Err(span)) => {
            sink.err(span.enc_err(
                ErrorCode::InvalidConstructorArguments,
                format!(
                    "a {class}'s label type must be an interface or type alias, named as in \
                     `{example}<Labels>(\"name\")`"
                ),
            ));
            None
        }
        None => {
            sink.err(span.enc_err(
                ErrorCode::InvalidConstructorArguments,
                format!(
                    "a {class}'s label type must be given as its type argument, as in \
                     `{example}<Labels>(\"name\")`"
                ),
            ));
            None
        }
    }
}

fn label_type_name(ty: &ast::TSType) -> Result<LabelTypeName, Span> {
    let ast::TSType::TSTypeReference(r) = ty else {
        return Err(ty.span());
    };
    if r.type_arguments.is_some() {
        return Err(ty.span());
    }
    match &r.type_name {
        ast::TSTypeName::IdentifierReference(id) => Ok(LabelTypeName::Plain(id.name.to_string())),
        ast::TSTypeName::QualifiedName(q) => match &q.left {
            ast::TSTypeName::IdentifierReference(ns) => Ok(LabelTypeName::Qualified {
                namespace: ns.name.to_string(),
                name: q.right.name.to_string(),
            }),
            _ => Err(ty.span()),
        },
        _ => Err(ty.span()),
    }
}

/// The specifier the module's `import * as namespace` imports.
fn namespace_specifier(program: &ast::Program, namespace: &str) -> Option<String> {
    program.body.iter().find_map(|stmt| {
        let ast::Statement::ImportDeclaration(import) = stmt else {
            return None;
        };
        let specifiers = import.specifiers.as_ref()?;
        specifiers
            .iter()
            .any(|s| {
                matches!(
                    s,
                    ast::ImportDeclarationSpecifier::ImportNamespaceSpecifier(ns)
                        if ns.local.name == namespace
                )
            })
            .then(|| import.source.value.to_string())
    })
}

/// A bucket bound written out: a number, with an optional minus.
fn number(expr: &ast::Expression) -> Option<f64> {
    match expr {
        ast::Expression::NumericLiteral(n) => Some(n.value),
        ast::Expression::UnaryExpression(u) if u.operator.as_str() == "-" => {
            number(&u.argument).map(|v| -v)
        }
        ast::Expression::ParenthesizedExpression(p) => number(&p.expression),
        _ => None,
    }
}

/// Each class's name and kind, and whether it is a group.
fn classes() -> Vec<(String, ir::MetricKind, bool)> {
    let mut out = Vec::new();
    for (name, kind) in KINDS {
        out.push((format!("{name}Group"), kind.clone(), true));
        out.push((name.to_string(), kind.clone(), false));
    }
    out
}

/// One pass per class: an aliased import reads as its alias, and the
/// tracked-name set is what knows which export it is.
pub(super) fn run_metrics(sink: &mut Sink) {
    for (class, kind, group) in classes() {
        let entries = [("@encore.dev/sdk/metrics", class.as_str())];
        let names = TrackedNames::new(&entries);
        for r in iter_references::<MetricCall>(sink.program, sink.semantic, &names) {
            let r = cont!(sink, r);
            let label_type = if group {
                let example = format!("new {class}");
                let Some(target) = group_label_type(sink, r.label_type, &class, &example, r.span)
                else {
                    continue;
                };
                Some(target)
            } else {
                None
            };
            let (scope, unit, description, buckets, tags) = match r.options {
                Some(o) => (o.scope, o.unit, o.description, o.buckets, o.tags),
                None => (None, None, None, None, None),
            };
            let tags = cont!(sink, written_tags(tags));
            let scope = cont!(
                sink,
                written_scope(
                    scope.as_ref(),
                    [
                        ir::MetricScope::Service,
                        ir::MetricScope::Shared,
                        ir::MetricScope::Global,
                    ],
                )
            );
            let histogram = matches!(kind, ir::MetricKind::Histogram { .. });
            let buckets = match buckets {
                Some(b) if !histogram => {
                    sink.err(b.span().enc_err(
                        ErrorCode::InvalidConstructorArguments,
                        format!(
                            "`buckets` is not an option of {class}: only a histogram has buckets"
                        ),
                    ));
                    continue;
                }
                Some(b) => match b.iter().map(|e| number(e)).collect::<Option<Vec<f64>>>() {
                    Some(bounds) => bounds,
                    None => {
                        sink.err(b.span().enc_err(
                            ErrorCode::InvalidConstructorArguments,
                            "buckets must be literal numbers, e.g. `buckets: [0.1, 1, 10]`",
                        ));
                        continue;
                    }
                },
                None => Vec::new(),
            };

            // Name validation is a separate query (see `crate::validate`);
            // extraction records what's there, validation decides whether it's
            // valid.
            sink.push(
                ResourceKind::Metric,
                r.name.clone(),
                &r.bind_name,
                r.span,
                Resource::Metric(ir::Metric {
                    tags,
                    name: r.name.take(),
                    kind: if histogram {
                        ir::MetricKind::Histogram { buckets }
                    } else {
                        kind.clone()
                    },
                    labels: Vec::new(),
                    label_type,
                    scope,
                    service_name: None,
                    unit,
                    description,
                }),
            );
        }
    }
}

/// `Class.named("name")`, bound to a module-level variable.
struct NamedMetricCall {
    bind_name: String,
    name: Sp<String>,
    span: Span,
    /// The first type argument; its span when it is not a type's name.
    label_type: Option<Result<LabelTypeName, Span>>,
    /// Whether it is passed more than the name.
    extra_args: bool,
}

impl<'a> ReferenceParser<'a> for NamedMetricCall {
    fn parse_resource_reference(
        semantic: &Semantic<'a>,
        node: AstNodeId,
    ) -> Result<Option<Self>, EncError> {
        let nodes = semantic.nodes();
        let class_span = nodes.kind(node).span();
        let mut ancestors = nodes.ancestors_enumerated(node);
        let Some((_, member)) = ancestors.next() else {
            return Ok(None);
        };
        let AstKind::StaticMemberExpression(member) = member.kind() else {
            return Ok(None);
        };
        if member.object.span() != class_span || member.property.name != "named" {
            return Ok(None);
        }
        let Some((call_node, call)) = ancestors.next() else {
            return Ok(None);
        };
        let AstKind::CallExpression(call) = call.kind() else {
            return Ok(None);
        };
        if call.callee.span() != member.span {
            return Ok(None);
        }
        let name = extract_resource_name(call.span, &call.arguments, 0)?;
        let BindName::Named(bind_name) = top_level_bind(semantic, call_node)? else {
            return Err(call.span.enc_err(
                ErrorCode::InvalidResourceBinding,
                "a named metric must be bound to a variable",
            ));
        };
        let label_type = call
            .type_arguments
            .as_ref()
            .and_then(|t| t.params.first())
            .map(label_type_name);
        Ok(Some(NamedMetricCall {
            bind_name,
            name,
            span: call.span,
            label_type,
            extra_args: call.arguments.len() > 1,
        }))
    }
}

/// `named` on every class: the scope is the declaration's.
pub(super) fn run_named_metrics(sink: &mut Sink) {
    for (class, kind, group) in classes() {
        let entries = [("@encore.dev/sdk/metrics", class.as_str())];
        let names = TrackedNames::new(&entries);
        for r in iter_references::<NamedMetricCall>(sink.program, sink.semantic, &names) {
            let r = cont!(sink, r);
            let callee = format!("{class}.named");
            if r.extra_args {
                sink.err(r.span.enc_err(
                    ErrorCode::InvalidConstructorArguments,
                    format!(
                        "`{callee}` only accepts the metric name; configure options where the metric is declared"
                    ),
                ));
                continue;
            }
            let label_type = if group {
                let Some(target) = group_label_type(sink, r.label_type, &class, &callee, r.span)
                else {
                    continue;
                };
                Some(target)
            } else {
                None
            };
            let name_span = r.name.span();
            sink.push_named(
                r.bind_name,
                ResourceRef {
                    kind: ResourceKind::Metric,
                    name: r.name.take(),
                },
                r.span,
                name_span,
                Some(NamedMetric {
                    kind: kind.clone(),
                    label_type,
                }),
            );
        }
    }
}
