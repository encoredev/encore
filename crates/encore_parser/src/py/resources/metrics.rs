//! `metrics.Counter("name")` and the `UpDownCounter`, `Gauge` and `Histogram`
//! variants, each with a `…Group` form, and their options as keyword
//! arguments: `metrics.Histogram("latency", unit="s", buckets=[0.1, 1])`. The
//! metric kind is the constructed type's name.
//!
//! Each is of one of three scopes, as a secret is, given by the `scope`
//! keyword: the service that declares it (the default), shared between
//! services (`scope="shared"`), or the whole app's (`scope="global"`). Which
//! service a local metric belongs to is a file-location question the walk
//! cannot answer, so it is resolved during metadata assembly and checked in
//! [`crate::validate`].
//!
//! `Counter.named("name")`, and the other kinds' and groups' `named`, binds a
//! shared or global metric declared elsewhere, possibly in another language.
//! It states the kind and labels, not the scope; [`crate::validate`] holds
//! them to the declaration's. The rest is the declaration's, so it takes no
//! options.
//!
//! A group's label type is its subscript: `CounterGroup[Outcome]("name")`. It
//! is recorded as this module names it; the `TypedDict` or dataclass it
//! resolves to across modules gives the labels, during metadata assembly (see
//! [`crate::py::labels`]).

use ruff_python_ast::{Expr, Number, Stmt, UnaryOp};
use ruff_text_size::Ranged;

use crate::ir::{self, ErrorCode, NamedMetric, Resource, ResourceKind, ResourceRef, SymbolRef};
use crate::py::parseutil::{Scope, TrackedCtors, scope_value, string_lit};
use crate::py::usage::module_symbol;

use super::Sink;

/// The metric kinds, by the name of their plain type.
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

pub(super) fn run_metrics(sink: &mut Sink) {
    let paths: Vec<String> = KINDS
        .iter()
        .flat_map(|(kind, _)| {
            ["", "Group"]
                .into_iter()
                .map(move |group| format!("encore.metrics.{kind}{group}"))
        })
        .collect();
    let entries: Vec<&str> = paths.iter().map(String::as_str).collect();
    let tracked = TrackedCtors::new(&entries);

    for r in sink.constructor_refs(&tracked) {
        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "metrics must be defined as module-level variables",
                r.call.range(),
            );
            continue;
        }
        let type_name = r.type_name().to_string();
        let (kind_name, group) = match type_name.strip_suffix("Group") {
            Some(rest) => (rest, true),
            None => (type_name.as_str(), false),
        };
        let Some((_, kind)) = KINDS.iter().find(|(name, _)| *name == kind_name) else {
            continue;
        };
        let histogram = matches!(kind, ir::MetricKind::Histogram { .. });
        let [name_arg] = r.args.as_slice() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!(
                    "{type_name} takes the metric name alone; options are keyword arguments, \
                     as in `{type_name}(\"name\", unit=\"s\")`"
                ),
                r.call.range(),
            );
            continue;
        };
        let Some(name) = string_lit(name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "metric name must be a string literal",
                name_arg.range(),
            );
            continue;
        };
        let subscript = match r.call.func.as_ref() {
            Expr::Subscript(s) => Some(s.slice.as_ref()),
            _ => None,
        };
        let label_type = match (group, subscript) {
            (false, _) => None,
            (true, Some(slice)) => {
                let Some(target) = label_type(sink.body, slice) else {
                    sink.err(
                        ErrorCode::InvalidConstructorArguments,
                        format!(
                            "a {type_name}'s label type must be a TypedDict or a dataclass \
                             named by its subscript, as in `{type_name}[Outcome](\"name\")`"
                        ),
                        slice.range(),
                    );
                    continue;
                };
                Some(target)
            }
            (true, None) => {
                sink.err(
                    ErrorCode::InvalidConstructorArguments,
                    format!(
                        "a {type_name}'s label type must be named by its subscript, as in \
                         `{type_name}[Outcome](\"name\")`"
                    ),
                    r.call.range(),
                );
                continue;
            }
        };

        // The options: each a keyword Encore knows.
        let mut scope = Scope::Service;
        let mut unit = None;
        let mut description = None;
        let mut buckets = Vec::new();
        let mut tags = ir::Tags::new();
        let mut valid = true;
        for kw in &r.call.arguments.keywords {
            let text = |what: &str| {
                string_lit(&kw.value).ok_or(format!("the {what} must be a string literal"))
            };
            let error = match kw.arg.as_ref().map(|a| a.as_str()) {
                Some("scope") => scope_value(&kw.value).map(|s| scope = s).err(),
                Some("unit") => text("unit").map(|t| unit = Some(t)).err(),
                Some("description") => text("description").map(|t| description = Some(t)).err(),
                Some("buckets") if histogram => bucket_bounds(&kw.value).map(|b| buckets = b).err(),
                Some("tags") => crate::py::litparse::tags(Some(&kw.value))
                    .map(|t| tags = t)
                    .err()
                    .map(|(message, _)| message),
                Some(arg) => {
                    let options = if histogram {
                        "`scope`, `unit`, `description`, `buckets` and `tags`"
                    } else {
                        "`scope`, `unit`, `description` and `tags`"
                    };
                    Some(format!(
                        "`{arg}` is not an option of a {type_name}: its options are {options}"
                    ))
                }
                None => unreachable!("`Sink::constructor_refs` refuses unpacked options"),
            };
            if let Some(message) = error {
                sink.err(ErrorCode::InvalidConstructorArguments, message, kw.range());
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
            name_arg.range(),
            r.bind_name.clone(),
            r.call.range(),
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
                scope: scope.metric(),
                service_name: None,
                unit,
                description,
            }),
        );
    }
}

pub(super) fn run_named_metrics(sink: &mut Sink) {
    let paths: Vec<String> = KINDS
        .iter()
        .flat_map(|(kind, _)| {
            ["", "Group"]
                .into_iter()
                .map(move |group| format!("encore.metrics.{kind}{group}.named"))
        })
        .collect();
    let entries: Vec<&str> = paths.iter().map(String::as_str).collect();
    let tracked = TrackedCtors::new(&entries);

    for r in sink.constructor_refs(&tracked) {
        // `[…, "CounterGroup", "named"]`.
        let type_name = r.type_path[r.type_path.len().saturating_sub(2)].clone();
        let callee = format!("{type_name}.named");
        let (kind_name, group) = match type_name.strip_suffix("Group") {
            Some(rest) => (rest, true),
            None => (type_name.as_str(), false),
        };
        let Some((_, kind)) = KINDS.iter().find(|(name, _)| *name == kind_name) else {
            continue;
        };
        // A Bind is a module-level variable, like any resource's.
        let (true, Some(bind_name)) = (r.is_global, r.bind_name.clone()) else {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                format!("`{callee}` must be the value of a module-level variable"),
                r.call.range(),
            );
            continue;
        };
        let ([name_arg], true) = (r.args.as_slice(), r.call.arguments.keywords.is_empty()) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!(
                    "`{callee}` only accepts the metric name; configure options where the metric is declared"
                ),
                r.call.range(),
            );
            continue;
        };
        let Some(name) = string_lit(name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "metric name must be a string literal",
                name_arg.range(),
            );
            continue;
        };
        // `CounterGroup[Outcome].named(…)`: the subscript is the
        // attribute's value.
        let subscript = match r.call.func.as_ref() {
            Expr::Attribute(a) => match a.value.as_ref() {
                Expr::Subscript(s) => Some(s.slice.as_ref()),
                _ => None,
            },
            _ => None,
        };
        let label_type = match (group, subscript) {
            (false, _) => None,
            (true, Some(slice)) => {
                let Some(target) = label_type(sink.body, slice) else {
                    sink.err(
                        ErrorCode::InvalidConstructorArguments,
                        format!(
                            "a {type_name}'s label type must be a TypedDict or a dataclass \
                             named by its subscript, as in `{type_name}[Outcome].named(\"name\")`"
                        ),
                        slice.range(),
                    );
                    continue;
                };
                Some(target)
            }
            (true, None) => {
                sink.err(
                    ErrorCode::InvalidConstructorArguments,
                    format!(
                        "a {type_name}'s label type must be named by its subscript, as in \
                         `{type_name}[Outcome].named(\"name\")`"
                    ),
                    r.call.range(),
                );
                continue;
            }
        };
        sink.push_named(
            bind_name,
            ResourceRef {
                kind: ResourceKind::Metric,
                name,
            },
            r.call.range(),
            name_arg.range(),
            Some(NamedMetric {
                kind: kind.clone(),
                label_type,
            }),
        );
    }
}

/// The label type a group's subscript names, as this module sees it: a name
/// or dotted path, through the module's imports, or one written as a string.
fn label_type(body: &[Stmt], slice: &Expr) -> Option<SymbolRef> {
    let segments: Vec<String> = match slice {
        Expr::StringLiteral(s) => s.value.to_str().split('.').map(str::to_string).collect(),
        _ => segments(slice)?,
    };
    if segments.iter().any(String::is_empty) {
        return None;
    }
    module_symbol(body, &segments)
}

/// A name/attribute chain as dotted segments.
fn segments(expr: &Expr) -> Option<Vec<String>> {
    match expr {
        Expr::Name(n) => Some(vec![n.id.to_string()]),
        Expr::Attribute(a) => {
            let mut segs = segments(&a.value)?;
            segs.push(a.attr.to_string());
            Some(segs)
        }
        _ => None,
    }
}

/// A histogram's bucket bounds, written out: `[0.1, 1, 10]`.
fn bucket_bounds(expr: &Expr) -> Result<Vec<f64>, String> {
    let written_out = || "buckets must be literal numbers, e.g. `buckets=[0.1, 1]`".to_string();
    let elts = match expr {
        Expr::List(l) => &l.elts,
        Expr::Tuple(t) => &t.elts,
        _ => return Err(written_out()),
    };
    elts.iter()
        .map(|e| number(e).ok_or_else(written_out))
        .collect()
}

/// A number literal's value, with an optional minus.
fn number(expr: &Expr) -> Option<f64> {
    match expr {
        Expr::NumberLiteral(n) => match &n.value {
            Number::Float(f) => Some(*f),
            Number::Int(i) => i.as_i64().map(|i| i as f64),
            Number::Complex { .. } => None,
        },
        Expr::UnaryOp(u) if u.op == UnaryOp::USub => number(&u.operand).map(|v| -v),
        _ => None,
    }
}
