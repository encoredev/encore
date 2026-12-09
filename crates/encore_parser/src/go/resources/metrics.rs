//! `metrics.NewCounter[V]("name")`, with an optional
//! `metrics.CounterConfig{…}`, and the `UpDownCounter`, `Gauge` and
//! `Histogram` variants, each with a `…Group` form whose first type argument
//! is its label type. The metric kind is the constructor's name.
//!
//! Each comes in three scopes, as a secret does, given by the config's `Scope`
//! field: `metrics.Service` (the default) is local to the service that
//! declares it, `metrics.Shared` is shared between services, and
//! `metrics.Global` is the whole app's. The scope must be written out, since
//! it is read from the source. Which service a local metric belongs to is a
//! file-location question the walk cannot answer, so it is resolved during
//! metadata assembly and checked in [`crate::validate`].
//!
//! `metrics.NamedCounter[V]("name")`, `NamedCounterGroup[L, V]("name")` and
//! the other kinds' bind a shared or global metric declared elsewhere, by
//! another service, possibly in another language. The handles are every
//! scope's, so a Bind states the kind and labels, which [`crate::validate`]
//! holds to the declaration's; the rest is the declaration's.
//!
//! A group's label type is recorded as this file names it; the struct it
//! resolves to gives the labels during metadata assembly (see
//! [`crate::go::labels`]).

use encore_goparser::flat::{Ast, Expr, ExprId};
use encore_goparser::token::Token;

use crate::go::litparse::ConfigLit;
use crate::go::parseutil::{ConstructorRef, TrackedFuncs, iter_constructor_refs, string_lit};
use crate::ir::{self, ErrorCode, NamedMetric, Resource, ResourceKind, ResourceRef, SymbolRef};

use super::{Sink, WrittenScope, optional_config, scope_field};

const PKG: &str = "sdk.encore.dev/v2/metrics";

/// The metric kinds, by the name of their plain form.
const KINDS: &[(&str, ir::MetricKind)] = &[
    ("Counter", ir::MetricKind::Counter),
    ("UpDownCounter", ir::MetricKind::UpDownCounter),
    ("Gauge", ir::MetricKind::Gauge),
    (
        "Histogram",
        ir::MetricKind::Histogram {
            buckets: Vec::new(),
        },
    ),
];

/// Every metric constructor, `New{Kind}{Group,}`, and `named` function,
/// `Named{Kind}{Group,}`.
pub(crate) const CONSTRUCTORS: &[&str] = &[
    "NewCounter",
    "NewCounterGroup",
    "NewUpDownCounter",
    "NewUpDownCounterGroup",
    "NewGauge",
    "NewGaugeGroup",
    "NewHistogram",
    "NewHistogramGroup",
    "NamedCounter",
    "NamedCounterGroup",
    "NamedUpDownCounter",
    "NamedUpDownCounterGroup",
    "NamedGauge",
    "NamedGaugeGroup",
    "NamedHistogram",
    "NamedHistogramGroup",
];

pub(super) fn run_metrics(sink: &mut Sink) {
    let entries = [(PKG, CONSTRUCTORS)];
    let tracked = TrackedFuncs::new(&entries);

    for r in iter_constructor_refs(sink.file, sink.resolver, &tracked) {
        let ast = sink.file;
        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "metrics must be defined as package-level variables",
                &r.call,
            );
            continue;
        }
        let func = r.func.as_str();
        if let Some(rest) = func.strip_prefix("Named") {
            push_named(sink, &r, rest);
            continue;
        }
        let rest = func.strip_prefix("New").unwrap_or(func);
        let (kind_name, group) = match rest.strip_suffix("Group") {
            Some(kind) => (kind, true),
            None => (rest, false),
        };
        let Some((_, kind)) = KINDS.iter().find(|(name, _)| *name == kind_name) else {
            continue;
        };
        let histogram = matches!(kind, ir::MetricKind::Histogram { .. });
        let config_type = format!("metrics.{kind_name}Config");
        let Some((name_arg, rest)) = r.args.split_first() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!("metrics.{func} takes the metric name and an optional {config_type}"),
                &r.call,
            );
            continue;
        };
        let Some(name) = string_lit(ast, *name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "metric name must be a string literal",
                name_arg,
            );
            continue;
        };
        let label_type = if group {
            let Some(target) = r.type_args.first().and_then(|&ty| label_type(sink, ty)) else {
                sink.err(
                    ErrorCode::InvalidConstructorArguments,
                    format!(
                        "a metric group's label type must be a named struct type, its first \
                         type argument: `metrics.{func}[Labels, …]`"
                    ),
                    &r.call,
                );
                continue;
            };
            Some(target)
        } else {
            None
        };

        // The config, which is optional: without one, the defaults.
        let Some(config) = optional_config(sink, &format!("metrics.{func}"), &config_type, rest)
        else {
            continue;
        };
        let mut config = config.unwrap_or_else(|| ConfigLit::empty(ast));
        // The SDK's config fields, in declaration order.
        let field_order: &[&str] = if histogram {
            &["Unit", "Description", "Buckets", "Scope", "Tags"]
        } else {
            &["Unit", "Description", "Scope", "Tags"]
        };
        if let Some(extra) = config.name_unkeyed(field_order).first() {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!("a {config_type} has {} fields", field_order.len()),
                extra,
            );
            continue;
        }
        let mut unit = None;
        let mut description = None;
        let mut buckets = Vec::new();
        let mut scope = ir::MetricScope::Service;
        let mut tags = ir::Tags::new();
        let mut valid = true;
        for (field, value) in config.fields() {
            let text = |what: &str| {
                string_lit(ast, value).ok_or_else(|| format!("the {what} must be a string literal"))
            };
            let error = match field {
                "Unit" => text("unit").map(|t| unit = Some(t)).err(),
                "Description" => text("description").map(|t| description = Some(t)).err(),
                // Only a histogram's config has buckets; the compiler checks.
                "Buckets" if histogram => bucket_bounds(ast, value).map(|b| buckets = b).err(),
                "Scope" => scope_field(sink, value, "metrics", PKG)
                    .map(|written| {
                        scope = match written {
                            WrittenScope::Service => ir::MetricScope::Service,
                            WrittenScope::Shared => ir::MetricScope::Shared,
                            WrittenScope::Global => ir::MetricScope::Global,
                        }
                    })
                    .err(),
                "Tags" => {
                    tags = super::tags(sink, value);
                    None
                }
                _ => Some(format!(
                    "`{field}` is not a field Encore reads of a {config_type}"
                )),
            };
            if let Some(message) = error {
                sink.err(ErrorCode::InvalidConstructorArguments, message, &value);
                valid = false;
            }
        }
        if !valid {
            continue;
        }

        // Name validation is a separate query (see `crate::validate`); extraction
        // records what's there, validation decides whether it's valid.
        sink.push(
            ResourceKind::Metric,
            name.clone(),
            name_arg,
            r.bind_name.clone(),
            &r.call,
            Resource::Metric(ir::Metric {
                tags,
                name,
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

/// `metrics.Named{rest}(…)`: a Bind to a metric declared elsewhere.
fn push_named(sink: &mut Sink, r: &ConstructorRef, rest: &str) {
    let ast = sink.file;
    let func = &r.func;
    let (kind_name, group) = match rest.strip_suffix("Group") {
        Some(kind) => (kind, true),
        None => (rest, false),
    };
    let Some((_, kind)) = KINDS.iter().find(|(name, _)| *name == kind_name) else {
        return;
    };
    // A Bind is a package-level variable, like any resource's.
    let (true, Some(bind_name)) = (r.is_global, r.bind_name.clone()) else {
        sink.err(
            ErrorCode::InvalidResourceBinding,
            format!("metrics.{func} must be the value of a package-level variable"),
            &r.call,
        );
        return;
    };
    let [name_arg] = r.args.as_slice() else {
        sink.err(
            ErrorCode::InvalidConstructorArguments,
            format!(
                "metrics.{func} only accepts the metric name; configure options where the metric is declared"
            ),
            &r.call,
        );
        return;
    };
    let Some(name) = string_lit(ast, *name_arg) else {
        sink.err(
            ErrorCode::InvalidConstructorArguments,
            "metric name must be a string literal",
            name_arg,
        );
        return;
    };
    let label_type = if group {
        let Some(target) = r.type_args.first().and_then(|&ty| label_type(sink, ty)) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!(
                    "a metric group's label type must be a named struct type, its first type \
                     argument: `metrics.{func}[Labels, …]`"
                ),
                &r.call,
            );
            return;
        };
        Some(target)
    } else {
        None
    };
    // `var _ = metrics.NamedCounter(...)` binds nothing.
    if bind_name == "_" {
        return;
    }
    sink.push_named(
        bind_name,
        ResourceRef {
            kind: ResourceKind::Metric,
            name,
        },
        &r.call,
        name_arg,
        Some(NamedMetric {
            kind: kind.clone(),
            label_type,
        }),
    );
}

/// The label type a group's type argument names, as this file sees it: `L`
/// of this package, or `pkg.L` of an import.
fn label_type(sink: &Sink, ty: ExprId) -> Option<SymbolRef> {
    let ast = sink.file;
    match ast.expr(ty) {
        Expr::Ident(id) => Some(SymbolRef::Local(ast.str(id.name).to_string())),
        Expr::Selector(sel) => {
            let Expr::Ident(pkg) = ast.expr(sel.x) else {
                return None;
            };
            Some(SymbolRef::Import {
                specifier: sink.resolver.import_path_at(ast, *pkg)?.to_string(),
                name: ast.str(sel.sel.name).to_string(),
            })
        }
        Expr::Paren(p) => label_type(sink, p.x),
        _ => None,
    }
}

/// A histogram's bucket bounds, written out: `[]float64{0.1, 1, 10}`.
fn bucket_bounds(ast: &Ast, expr: ExprId) -> Result<Vec<f64>, String> {
    let written_out = || "buckets must be literal numbers, e.g. `[]float64{0.1, 1}`".to_string();
    let Expr::CompositeLit(lit) = ast.expr(expr) else {
        return Err(written_out());
    };
    ast.list(lit.elts)
        .iter()
        .map(|&e| number(ast, e).ok_or_else(written_out))
        .collect()
}

/// A number literal's value, with an optional sign.
fn number(ast: &Ast, expr: ExprId) -> Option<f64> {
    match ast.expr(expr) {
        Expr::BasicLit(lit) if matches!(lit.kind, Token::Int | Token::Float) => {
            ast.str(lit.value).replace('_', "").parse::<f64>().ok()
        }
        Expr::Paren(p) => number(ast, p.x),
        Expr::Unary(u) if u.op == Token::Sub => number(ast, u.x).map(|v| -v),
        Expr::Unary(u) if u.op == Token::Add => number(ast, u.x),
        _ => None,
    }
}
