//! `metrics::Counter::new("name")` and the `UpDownCounter`, `Gauge` and
//! `Histogram` variants, each with a `…Group` form, and their options chained
//! on: `Histogram::new("latency").unit("s").buckets(&[0.1, 1.0])`. The metric
//! kind is the constructed type's name.
//!
//! Each has three scopes, chained on as a secret's is: a metric is local to
//! the service that declares it, `.shared()` shares it between services, and
//! `.global()` makes it the whole app's. Which service a local metric belongs
//! to is a file-location question the walk cannot answer, so it is resolved
//! during metadata assembly and checked in [`crate::validate`].
//!
//! `Counter::named("name")`, and every other type's `named`, binds a
//! shared or global metric declared elsewhere: in another crate, possibly in
//! another language. It states the kind and labels, which [`crate::validate`]
//! holds to the declaration's; the scope and the rest are the declaration's,
//! so nothing is chained onto it.
//!
//! A group's label type is its static's first type argument:
//! `CounterGroup<Outcome>`. It is recorded as this file names it; the
//! `#[derive(Labels)]` struct it resolves to across the crate gives the labels,
//! during metadata assembly (see [`crate::rs::labels`]).

use std::collections::HashMap;

use syn::spanned::Spanned;

use crate::ir::{self, ErrorCode, NamedMetric, Resource, ResourceKind, ResourceRef, SymbolRef};
use crate::rs::parseutil::{TrackedCtors, iter_chained_constructor_refs, string_lit};
use crate::rs::usage::{UseItem, use_items};

use super::{Scope, Sink, TAG_OPTION, read_scope, read_tag};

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

/// Every metric type's path: `encore::metrics::{Kind}{Group,}`.
fn type_paths() -> Vec<String> {
    KINDS
        .iter()
        .flat_map(|(kind, _)| {
            ["", "Group"]
                .into_iter()
                .map(move |group| format!("encore::metrics::{kind}{group}"))
        })
        .collect()
}

/// A metric type's kind and whether it is a group, by its name.
fn metric_type(type_name: &str) -> Option<(&'static ir::MetricKind, bool)> {
    let (kind_name, group) = match type_name.strip_suffix("Group") {
        Some(rest) => (rest, true),
        None => (type_name, false),
    };
    let (_, kind) = KINDS.iter().find(|(name, _)| *name == kind_name)?;
    Some((kind, group))
}

pub(super) fn run_metrics(sink: &mut Sink) {
    let funcs: &[&str] = &["new"];
    let paths = type_paths();
    let entries: Vec<(&str, &[&str])> = paths.iter().map(|p| (p.as_str(), funcs)).collect();
    let tracked = TrackedCtors::new(&entries);
    let uses = use_items(sink.file);
    let aliases = type_aliases(&sink.file.items);

    for r in iter_chained_constructor_refs(sink.file, sink.uses, &tracked) {
        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "metrics must be defined as package-level statics",
                r.call.span(),
            );
            continue;
        }
        let type_name = r.type_name().to_string();
        let Some((kind, group)) = metric_type(&type_name) else {
            continue;
        };
        let histogram = matches!(kind, ir::MetricKind::Histogram { .. });
        let [name_arg] = r.args.as_slice() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!(
                    "{type_name}::new takes the metric name alone; options follow it, as in \
                     `{type_name}::new(\"name\").unit(\"s\")`"
                ),
                r.call.span(),
            );
            continue;
        };
        let Some(name) = string_lit(name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "metric name must be a string literal",
                name_arg.span(),
            );
            continue;
        };
        let label_type = if group {
            let Some(target) = r.ty.as_ref().and_then(|ty| label_type(ty, &uses, &aliases)) else {
                sink.err(
                    ErrorCode::InvalidConstructorArguments,
                    format!(
                        "a {type_name}'s label type must be named in its static's type, as in \
                         `{type_name}<Outcome>`"
                    ),
                    r.call.span(),
                );
                continue;
            };
            Some(target)
        } else {
            None
        };

        // The options: each a method Encore knows, set once.
        let mut scope = Scope::Service;
        let mut unit = None;
        let mut description = None;
        let mut buckets = Vec::new();
        let mut tags = ir::Tags::new();
        let mut seen: Vec<&str> = Vec::new();
        let mut valid = true;
        for option in &r.chain {
            let method = option.method.as_str();
            let text = |what: &str| match option.args.as_slice() {
                [text] => string_lit(text).ok_or(format!("the {what} must be a string literal")),
                _ => Err(format!("`{method}` takes the {what}")),
            };
            let error = if let Some(read) = read_scope(option, &mut scope) {
                read.err()
            } else if let Some(read) = read_tag(option, &mut tags) {
                read.err()
            } else if seen.contains(&method) {
                Some(format!("`{method}` is set more than once"))
            } else {
                match method {
                    "unit" => text("unit").map(|t| unit = Some(t)).err(),
                    "description" => text("description").map(|t| description = Some(t)).err(),
                    "buckets" if histogram => match option.args.as_slice() {
                        [bounds] => bucket_bounds(bounds).map(|b| buckets = b).err(),
                        _ => Some("`buckets` takes the buckets' upper bounds".to_string()),
                    },
                    _ => {
                        let options = if histogram {
                            "`.shared()` or `.global()`, `.unit(…)`, `.description(…)` and \
                             `.buckets(…)`"
                        } else {
                            "`.shared()` or `.global()`, `.unit(…)` and `.description(…)`"
                        };
                        Some(format!(
                            "`{method}` is not an option of a {type_name}: its declaration is \
                             `{type_name}::new(…)`, optionally followed by {options}, and \
                             {TAG_OPTION}"
                        ))
                    }
                }
            };
            seen.push(method);
            if let Some(message) = error {
                sink.err(ErrorCode::InvalidConstructorArguments, message, option.span);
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
            name_arg.span(),
            r.bind_name.clone(),
            r.decl_span(),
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
                scope: match scope {
                    Scope::Service => ir::MetricScope::Service,
                    Scope::Shared => ir::MetricScope::Shared,
                    Scope::Global => ir::MetricScope::Global,
                },
                service_name: None,
                unit,
                description,
            }),
        );
    }
    reject_alias_constructors(sink, &sink.file.items, &aliases, &paths);
}

pub(super) fn run_named_metrics(sink: &mut Sink) {
    let funcs: &[&str] = &["named"];
    let paths = type_paths();
    let entries: Vec<(&str, &[&str])> = paths.iter().map(|p| (p.as_str(), funcs)).collect();
    let tracked = TrackedCtors::new(&entries);
    let uses = use_items(sink.file);
    let aliases = type_aliases(&sink.file.items);

    for r in iter_chained_constructor_refs(sink.file, sink.uses, &tracked) {
        let type_name = r.type_name().to_string();
        let Some((kind, group)) = metric_type(&type_name) else {
            continue;
        };
        let callee = format!("{type_name}::named");
        // A Bind is a module-level static, like any resource's.
        let (true, Some(bind_name)) = (r.is_global, r.bind_name.clone()) else {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                format!("`{callee}` must initialize a module-level `static`"),
                r.call.span(),
            );
            continue;
        };
        if let Some(option) = r.chain.first() {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!(
                    "`{}` cannot be set on `{callee}`; configure options where the metric is declared",
                    option.method
                ),
                option.span,
            );
            continue;
        }
        let [name_arg] = r.args.as_slice() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!("`{callee}` takes the name of the metric alone"),
                r.call.span(),
            );
            continue;
        };
        let Some(name) = string_lit(name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "metric name must be a string literal",
                name_arg.span(),
            );
            continue;
        };
        let label_type = if group {
            let Some(target) = r.ty.as_ref().and_then(|ty| label_type(ty, &uses, &aliases)) else {
                sink.err(
                    ErrorCode::InvalidConstructorArguments,
                    format!(
                        "a {type_name}'s label type must be named in its static's type, as in \
                         `{type_name}<Outcome>`"
                    ),
                    r.call.span(),
                );
                continue;
            };
            Some(target)
        } else {
            None
        };
        sink.push_named(
            bind_name,
            ResourceRef {
                kind: ResourceKind::Metric,
                name,
            },
            r.call.span(),
            name_arg.span(),
            Some(NamedMetric {
                kind: kind.clone(),
                label_type,
            }),
        );
    }
}

/// Reports the module-level metrics of `items` constructed through an alias
/// of their type (`Requests::new`), which the walk does not read.
fn reject_alias_constructors(
    sink: &mut Sink,
    items: &[syn::Item],
    aliases: &HashMap<String, syn::Type>,
    paths: &[String],
) {
    for item in items {
        let expr = match item {
            syn::Item::Static(s) => s.expr.as_ref(),
            syn::Item::Const(c) => c.expr.as_ref(),
            syn::Item::Mod(m) => {
                if let Some((_, inner)) = &m.content {
                    reject_alias_constructors(sink, inner, aliases, paths);
                }
                continue;
            }
            _ => continue,
        };
        let mut expr = expr;
        while let syn::Expr::MethodCall(method) = expr {
            expr = method.receiver.as_ref();
        }
        let syn::Expr::Call(call) = expr else {
            continue;
        };
        let syn::Expr::Path(func) = call.func.as_ref() else {
            continue;
        };
        let [alias, ctor] = func.path.segments.iter().collect::<Vec<_>>()[..] else {
            continue;
        };
        if !matches!(ctor.ident.to_string().as_str(), "new" | "named") {
            continue;
        }
        let Some(syn::Type::Path(aliased)) = aliases.get(&alias.ident.to_string()) else {
            continue;
        };
        let segments: Vec<String> = aliased
            .path
            .segments
            .iter()
            .map(|s| s.ident.to_string())
            .collect();
        let is_metric = sink
            .uses
            .resolve_path(&segments)
            .iter()
            .any(|p| paths.contains(&p.join("::")));
        let Some(type_name) = segments.last().filter(|_| is_metric) else {
            continue;
        };
        sink.err(
            ErrorCode::InvalidConstructorArguments,
            format!(
                "`{}::{}` constructs a metric through a type alias; use `{type_name}::{}` directly",
                alias.ident, ctor.ident, ctor.ident
            ),
            call.span(),
        );
    }
}

/// The type aliases of `items`, their inline modules' too, by name.
fn type_aliases(items: &[syn::Item]) -> HashMap<String, syn::Type> {
    let mut out = HashMap::new();
    for item in items {
        match item {
            syn::Item::Type(t) if t.generics.params.is_empty() => {
                out.insert(t.ident.to_string(), (*t.ty).clone());
            }
            syn::Item::Mod(m) => {
                if let Some((_, inner)) = &m.content {
                    out.extend(type_aliases(inner));
                }
            }
            _ => {}
        }
    }
    out
}

/// The label type a group's declared type names, as this file sees it: the
/// first type argument of `CounterGroup<Outcome>`, through the file's `use`s
/// and its aliases of the group's type (`type Requests = CounterGroup<Outcome>`).
fn label_type(
    ty: &syn::Type,
    uses: &[UseItem],
    aliases: &HashMap<String, syn::Type>,
) -> Option<SymbolRef> {
    let mut ty = ty;
    // Bounds a cycle of aliases.
    for _ in 0..8 {
        let syn::Type::Path(p) = ty else {
            break;
        };
        let alias = match p.path.segments.iter().collect::<Vec<_>>().as_slice() {
            [only] if only.arguments.is_none() => aliases.get(&only.ident.to_string()),
            _ => None,
        };
        match alias {
            Some(aliased) => ty = aliased,
            None => break,
        }
    }
    let syn::Type::Path(p) = ty else {
        return None;
    };
    let syn::PathArguments::AngleBracketed(args) = &p.path.segments.last()?.arguments else {
        return None;
    };
    let labels = args.args.iter().find_map(|arg| match arg {
        syn::GenericArgument::Type(syn::Type::Path(t)) if t.qself.is_none() => Some(&t.path),
        _ => None,
    })?;
    let segments: Vec<String> = labels
        .segments
        .iter()
        .map(|s| s.ident.to_string())
        .collect();
    let (first, rest) = segments.split_first()?;
    // A `use`d leading name expands to the path it names.
    let expanded: Vec<String> = match uses.iter().find(|u| u.local == *first) {
        Some(item) => item.path.iter().chain(rest).cloned().collect(),
        None => segments.clone(),
    };
    let (name, module) = expanded.split_last()?;
    Some(match module {
        [] => SymbolRef::Local(name.clone()),
        _ => SymbolRef::Import {
            specifier: module.join("::"),
            name: name.clone(),
        },
    })
}

/// A histogram's bucket bounds, written out: `&[0.1, 1.0, 10.0]`.
fn bucket_bounds(expr: &syn::Expr) -> Result<Vec<f64>, String> {
    let written_out =
        || "buckets must be literal numbers, e.g. `.buckets(&[0.1, 1.0])`".to_string();
    let syn::Expr::Reference(r) = expr else {
        return Err(written_out());
    };
    let syn::Expr::Array(array) = r.expr.as_ref() else {
        return Err(written_out());
    };
    array
        .elems
        .iter()
        .map(|e| number(e).ok_or_else(written_out))
        .collect()
}

/// A number literal's value, with an optional minus.
fn number(expr: &syn::Expr) -> Option<f64> {
    match expr {
        syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Float(f),
            ..
        }) => f.base10_parse().ok(),
        syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Int(i),
            ..
        }) => i.base10_parse::<i64>().ok().map(|i| i as f64),
        syn::Expr::Unary(u) if matches!(u.op, syn::UnOp::Neg(_)) => number(&u.expr).map(|v| -v),
        _ => None,
    }
}
