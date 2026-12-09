//! `objects::Bucket::new("name")`, with its options chained onto it:
//! `Bucket::new("name").public().versioned().storage_class(StorageClass::Cold)
//! .lifecycle(&[LifecycleRule::new().delete_after_days(30)])
//! .retention(Retention::days(2555)).object_retention()`.

use proc_macro2::Span;
use syn::spanned::Spanned;

use crate::ir::{
    ErrorCode, Lang, LifecycleField, Resource, ResourceKind, StorageClass, WrittenBucket,
    WrittenRule,
};
use crate::rs::litparse::int_value;
use crate::rs::parseutil::{TrackedCtors, UseTable, iter_chained_constructor_refs, string_lit};

use super::{Sink, TAG_OPTION, read_tag};

const OPTIONS: &str = "a bucket declaration is `Bucket::new(…)`, optionally followed by \
    `.public()`, `.versioned()`, `.storage_class(…)`, `.lifecycle(&[…])`, `.retention(…)` and \
    `.object_retention()`";

pub(super) fn run_buckets(sink: &mut Sink) {
    let funcs: &[&str] = &["new"];
    let entries = [("encore::objects::Bucket", funcs)];
    let tracked = TrackedCtors::new(&entries);

    for r in iter_chained_constructor_refs(sink.file, sink.uses, &tracked) {
        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "buckets must be defined as package-level statics",
                r.call.span(),
            );
            continue;
        }
        let [name_arg] = r.args.as_slice() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "Bucket::new takes the bucket name alone; options follow it, as in \
                 `Bucket::new(\"name\").public().versioned()`",
                r.call.span(),
            );
            continue;
        };
        let Some(name) = string_lit(name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "bucket name must be a string literal",
                name_arg.span(),
            );
            continue;
        };

        // The options: each a method Encore knows, set once.
        let mut written = WrittenBucket::new(Lang::Rust, name.clone());
        let mut seen: Vec<&str> = Vec::new();
        let mut valid = true;
        for option in &r.chain {
            let result = if let Some(read) = read_tag(option, &mut written.tags) {
                read
            } else if seen.contains(&option.method.as_str()) {
                Err(format!("`{}` is set more than once", option.method))
            } else {
                read_option(
                    sink.uses,
                    &option.method,
                    &option.args,
                    option.span,
                    &mut written,
                )
            };
            match result {
                Ok(()) => seen.push(&option.method),
                Err(message) => {
                    sink.err(ErrorCode::InvalidConstructorArguments, message, option.span);
                    valid = false;
                }
            }
        }
        if !valid {
            continue;
        }

        let (bucket, diagnostics) = written.check();
        for (code, message, span) in diagnostics {
            sink.err(code, message, span);
        }
        sink.push(
            ResourceKind::Bucket,
            name,
            name_arg.span(),
            r.bind_name.clone(),
            r.decl_span(),
            Resource::Bucket(bucket),
        );
    }
}

/// Reads one option chained onto `Bucket::new` into `written`.
fn read_option(
    uses: &UseTable,
    method: &str,
    args: &[syn::Expr],
    span: Span,
    written: &mut WrittenBucket<Span>,
) -> Result<(), String> {
    let flag = match method {
        "versioned" => Some(&mut written.versioned),
        "public" => Some(&mut written.public),
        "object_retention" => Some(&mut written.object_retention),
        _ => None,
    };
    if let Some(flag) = flag {
        if !args.is_empty() {
            return Err(format!("`{method}` takes no arguments"));
        }
        *flag = true;
        return Ok(());
    }
    let one = || match args {
        [arg] => Ok(arg),
        _ => Err(format!("`{method}` takes one argument")),
    };
    match method {
        "storage_class" => {
            let arg = one()?;
            let class = sdk_path(uses, arg, &["StorageClass"]).and_then(|variant| {
                Some(match variant.as_str() {
                    "Standard" => StorageClass::Standard,
                    "Infrequent" => StorageClass::Infrequent,
                    "Cold" => StorageClass::Cold,
                    "Auto" => StorageClass::Auto,
                    _ => return None,
                })
            });
            let class = class.ok_or(
                "`storage_class` takes `StorageClass::Standard`, `StorageClass::Infrequent`, \
                 `StorageClass::Cold` or `StorageClass::Auto`, written out",
            )?;
            written.storage_class = Some((class, arg.span()));
        }
        "lifecycle" => {
            let arg = one()?;
            let array = match arg {
                syn::Expr::Reference(r) => match r.expr.as_ref() {
                    syn::Expr::Array(a) => Some(a),
                    _ => None,
                },
                syn::Expr::Array(a) => Some(a),
                _ => None,
            };
            let array = array.ok_or(
                "`lifecycle` takes the rules written out, as in \
                 `.lifecycle(&[LifecycleRule::new().delete_after_days(30)])`",
            )?;
            let rules = array
                .elems
                .iter()
                .map(|elt| read_rule(uses, elt))
                .collect::<Result<_, _>>()?;
            written.lifecycle = Some((rules, span));
        }
        "retention" => {
            let arg = one()?;
            let days = match arg {
                syn::Expr::Call(call)
                    if call.args.len() == 1
                        && sdk_path(uses, &call.func, &["Retention"]).as_deref()
                            == Some("days") =>
                {
                    int_value(&call.args[0]).map(|days| (days, call.args[0].span()))
                }
                _ => None,
            };
            written.retention_days = Some(days.ok_or(
                "`retention` takes `Retention::days(n)`, with the number of days written out",
            )?);
        }
        _ => {
            return Err(format!(
                "`{method}` is not a bucket option: {OPTIONS}, and {TAG_OPTION}"
            ));
        }
    }
    Ok(())
}

/// One rule of `.lifecycle(&[…])`: `LifecycleRule::new()` with its fields
/// chained onto it, each set once.
fn read_rule(uses: &UseTable, elt: &syn::Expr) -> Result<WrittenRule<Span>, String> {
    let not_a_rule = || {
        "a lifecycle rule is `LifecycleRule::new()` followed by its fields, written out, as in \
         `LifecycleRule::new().prefix(\"tmp/\").delete_after_days(1)`"
            .to_string()
    };
    let mut calls = Vec::new();
    let mut cursor = elt;
    while let syn::Expr::MethodCall(call) = cursor {
        calls.push(call);
        cursor = &call.receiver;
    }
    match cursor {
        syn::Expr::Call(new)
            if new.args.is_empty()
                && sdk_path(uses, &new.func, &["LifecycleRule"]).as_deref() == Some("new") => {}
        _ => return Err(not_a_rule()),
    }
    let mut rule = WrittenRule {
        span: elt.span(),
        prefix: None,
        values: Vec::new(),
    };
    let mut seen = Vec::new();
    for call in calls.into_iter().rev() {
        let method = call.method.to_string();
        if seen.contains(&method) {
            return Err(format!(
                "`{method}` is set more than once in a lifecycle rule"
            ));
        }
        let [arg] = call.args.iter().collect::<Vec<_>>()[..] else {
            return Err(format!("`{method}` takes one argument"));
        };
        if method == "prefix" {
            rule.prefix = Some(string_lit(arg).ok_or("`prefix` takes a string literal")?);
        } else {
            let field = LifecycleField::from_name(Lang::Rust, &method).ok_or_else(not_a_rule)?;
            let days =
                int_value(arg).ok_or_else(|| format!("`{method}` takes a number, written out"))?;
            rule.values.push((field, days, arg.span()));
        }
        seen.push(method);
    }
    Ok(rule)
}

/// The last segment of a path in `encore::objects` under `ty`
/// (`StorageClass::Cold` → `Cold`), resolved through the file's `use`s.
fn sdk_path(uses: &UseTable, expr: &syn::Expr, ty: &[&str]) -> Option<String> {
    let syn::Expr::Path(p) = expr else {
        return None;
    };
    if p.qself.is_some() {
        return None;
    }
    let segs: Vec<String> = p
        .path
        .segments
        .iter()
        .map(|s| s.ident.to_string())
        .collect();
    uses.resolve_path(&segs).into_iter().find_map(|path| {
        let (last, prefix) = path.split_last()?;
        let want = ["encore", "objects"].iter().chain(ty);
        (prefix.len() == 2 + ty.len() && prefix.iter().zip(want).all(|(a, b)| a == b))
            .then(|| last.clone())
    })
}
