//! `objects.Bucket("name", versioned=True, public=False, storage_class="cold",
//! lifecycle=[objects.LifecycleRule(...)], retention=objects.Retention(days=n),
//! object_retention=True)`.
//!
//! A keyword given `None` is not given, as the SDK's defaults read.

use ruff_python_ast::{Expr, ExprCall};
use ruff_text_size::{Ranged, TextRange};

use crate::ir::{
    ErrorCode, Lang, LifecycleField, Resource, ResourceKind, StorageClass, WrittenBucket,
    WrittenRule,
};
use crate::py::litparse::{Kwargs, as_int, as_string};
use crate::py::parseutil::{TrackedCtors, sdk_constant, string_lit};

use super::Sink;

pub(super) fn run_buckets(sink: &mut Sink) {
    let tracked = TrackedCtors::new(&["encore.storage.objects.Bucket"]);

    for r in sink.constructor_refs(&tracked) {
        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "buckets must be defined as module-level variables",
                r.call.range(),
            );
            continue;
        }
        let Some(name_arg) = r.args.first() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "Bucket requires a bucket name",
                r.call.range(),
            );
            continue;
        };
        let Some(name) = string_lit(name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "bucket name must be a string literal",
                name_arg.range(),
            );
            continue;
        };

        let Some(cfg) = sink.options(
            &r,
            1,
            &[
                "versioned",
                "public",
                "object_retention",
                "storage_class",
                "lifecycle",
                "retention",
                "tags",
            ],
        ) else {
            continue;
        };
        let mut written = WrittenBucket::new(Lang::Python, name.clone());
        let Some(tags) = sink.tags(cfg.get("tags")) else {
            continue;
        };
        written.tags = tags;
        // A value Encore can't read is not taken as the default: that would
        // quietly drop versioning or retention.
        let mut unreadable = false;
        for (field, value) in [
            ("versioned", &mut written.versioned),
            ("public", &mut written.public),
            ("object_retention", &mut written.object_retention),
        ] {
            let Some(node) = cfg.get(field) else { continue };
            match cfg.bool(field) {
                Some(b) => *value = b,
                None => {
                    sink.err(
                        ErrorCode::InvalidFieldValue,
                        format!("{field} must be a boolean literal"),
                        node.range(),
                    );
                    unreadable = true;
                }
            }
        }
        if unreadable {
            continue;
        }
        if let Err((code, message, range)) = read_config(sink, &cfg, &mut written) {
            sink.err(code, message, range);
            continue;
        }

        let (bucket, diagnostics) = written.check();
        for (code, message, range) in diagnostics {
            sink.err(code, message, range);
        }
        sink.push(
            ResourceKind::Bucket,
            name,
            name_arg.range(),
            r.bind_name.clone(),
            r.call.range(),
            Resource::Bucket(bucket),
        );
    }
}

type ReadError = (ErrorCode, String, TextRange);

/// Reads the storage class, lifecycle rules and retention into `written`.
fn read_config(
    sink: &Sink,
    cfg: &Kwargs,
    written: &mut WrittenBucket<TextRange>,
) -> Result<(), ReadError> {
    if let Some(expr) = cfg.optional("storage_class") {
        let class = as_string(expr)
            .and_then(|s| StorageClass::from_name(&s))
            .ok_or_else(|| {
                (
                    ErrorCode::InvalidFieldValue,
                    "storage_class must be \"standard\", \"infrequent\", \"cold\" or \"auto\", \
                     written out"
                        .to_string(),
                    expr.range(),
                )
            })?;
        written.storage_class = Some((class, expr.range()));
    }
    if let Some(expr) = cfg.optional("lifecycle") {
        let elts = match expr {
            Expr::List(l) => &l.elts,
            Expr::Tuple(t) => &t.elts,
            _ => {
                return Err((
                    ErrorCode::InvalidConfig,
                    "lifecycle must be a literal list of `objects.LifecycleRule(...)` calls"
                        .to_string(),
                    expr.range(),
                ));
            }
        };
        let mut rules = Vec::new();
        for elt in elts {
            rules.push(read_rule(sink, elt)?);
        }
        written.lifecycle = Some((rules, expr.range()));
    }
    if let Some(expr) = cfg.optional("retention") {
        let call = sdk_call(sink, expr, "Retention").ok_or_else(|| {
            (
                ErrorCode::InvalidConfig,
                "retention must be objects.Retention(days=…) written out".to_string(),
                expr.range(),
            )
        })?;
        let days = match (&call.arguments.args[..], &call.arguments.keywords[..]) {
            ([days], []) => Some(days),
            ([], [kw]) if kw.arg.as_ref().is_some_and(|a| a.as_str() == "days") => Some(&kw.value),
            _ => None,
        };
        let days = days
            .and_then(|d| Some((as_int(d)?, d.range())))
            .ok_or_else(|| {
                (
                    ErrorCode::InvalidConfig,
                    "objects.Retention takes the number of days, written out, as in \
                     objects.Retention(days=2555)"
                        .to_string(),
                    call.range(),
                )
            })?;
        written.retention_days = Some(days);
    }
    Ok(())
}

/// `expr` as a call of the SDK's `encore.storage.objects.<name>`, however the
/// module imports it.
fn sdk_call<'e>(sink: &Sink, expr: &'e Expr, name: &str) -> Option<&'e ExprCall> {
    let Expr::Call(call) = expr else {
        return None;
    };
    sdk_constant(&call.func, sink.imports, |path| {
        matches!(path, [encore, storage, objects, n]
            if encore == "encore" && storage == "storage" && objects == "objects" && n == name)
    })?;
    Some(call)
}

/// One element of the `lifecycle` list: `objects.LifecycleRule(...)` with
/// keyword arguments.
fn read_rule(sink: &Sink, elt: &Expr) -> Result<WrittenRule<TextRange>, ReadError> {
    let call = sdk_call(sink, elt, "LifecycleRule")
        .filter(|call| call.arguments.args.is_empty())
        .ok_or_else(|| {
            (
                ErrorCode::InvalidConfig,
                "a lifecycle rule must be objects.LifecycleRule(...) with keyword arguments, \
                 written out: Encore reads it from the source"
                    .to_string(),
                elt.range(),
            )
        })?;
    let mut rule = WrittenRule {
        span: call.range(),
        prefix: None,
        values: Vec::new(),
    };
    for kw in &call.arguments.keywords {
        let Some(field) = &kw.arg else {
            return Err((
                ErrorCode::InvalidConfig,
                "lifecycle rule arguments must be written directly, not unpacked with `**`"
                    .to_string(),
                kw.value.range(),
            ));
        };
        let value = &kw.value;
        if field.as_str() == "prefix" {
            if value.is_none_literal_expr() {
                continue;
            }
            let prefix = as_string(value).ok_or_else(|| {
                (
                    ErrorCode::InvalidConfig,
                    "prefix must be a string literal".to_string(),
                    value.range(),
                )
            })?;
            rule.prefix = Some(prefix);
            continue;
        }
        let Some(action) = LifecycleField::from_name(Lang::Python, field.as_str()) else {
            return Err((
                ErrorCode::InvalidConstructorArguments,
                format!("LifecycleRule has no option `{field}`"),
                value.range(),
            ));
        };
        if value.is_none_literal_expr() {
            continue;
        }
        let days = as_int(value).ok_or_else(|| {
            (
                ErrorCode::InvalidConfig,
                format!("{field} must be an integer literal"),
                value.range(),
            )
        })?;
        rule.values.push((action, days, value.range()));
    }
    Ok(rule)
}
