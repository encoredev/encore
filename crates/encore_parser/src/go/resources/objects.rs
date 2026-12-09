//! `objects.NewBucket("name", objects.BucketConfig{ Versioned: …, Public: …,
//! StorageClass: objects.StorageCold, Lifecycle: []objects.LifecycleRule{…},
//! Retention: objects.Retention{Days: n}, ObjectRetention: … })`.
//!
//! A Go zero value is "not set": a rule's `0` days, an empty `Prefix` and
//! `Retention{}` state nothing.

use encore_goparser::flat::{Expr, ExprId};

use crate::go::litparse::{ConfigLit, as_string};
use crate::go::parseutil::{TrackedFuncs, iter_constructor_refs, string_lit};
use crate::ir::{
    ErrorCode, Lang, LifecycleField, Resource, ResourceKind, StorageClass, WrittenBucket,
    WrittenRule,
};

use super::{Sink, config_tags};

const OBJECTS: &str = "sdk.encore.dev/v2/storage/objects";

/// `objects.LifecycleRule`'s fields, in declaration order, for an unkeyed
/// literal.
/// `objects.BucketConfig`'s fields, in declaration order, for an unkeyed
/// literal.
const CONFIG_FIELDS: &[&str] = &[
    "Public",
    "Versioned",
    "StorageClass",
    "Lifecycle",
    "Retention",
    "ObjectRetention",
    "Tags",
];

/// `objects.LifecycleRule`'s fields, in declaration order.
const RULE_FIELDS: &[&str] = &[
    "Prefix",
    "MoveToInfrequentAfterDays",
    "MoveToColdAfterDays",
    "DeleteAfterDays",
    "DeleteNoncurrentAfterDays",
    "KeepNoncurrentVersions",
];

pub(super) fn run_buckets(sink: &mut Sink) {
    let funcs: &[&str] = &["NewBucket"];
    let entries = [(OBJECTS, funcs)];
    let tracked = TrackedFuncs::new(&entries);

    for r in iter_constructor_refs(sink.file, sink.resolver, &tracked) {
        let ast = sink.file;
        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "buckets must be defined as package-level variables",
                &r.call,
            );
            continue;
        }
        let Some(name_arg) = r.args.first() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "objects.NewBucket requires a bucket name and a config object",
                &r.call,
            );
            continue;
        };
        let Some(name) = string_lit(ast, *name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "bucket name must be a string literal",
                name_arg,
            );
            continue;
        };

        // A config Encore can't read is not taken as the default: that would
        // quietly drop versioning, retention or lifecycle rules.
        let cfg = match r.args.get(1) {
            None => None,
            Some(&arg) => match ConfigLit::from_expr(ast, arg) {
                Some(mut cfg) => {
                    if let Some(extra) = cfg.name_unkeyed(CONFIG_FIELDS).first() {
                        sink.err(
                            ErrorCode::InvalidConstructorArguments,
                            format!("an objects.BucketConfig has {} fields", CONFIG_FIELDS.len()),
                            extra,
                        );
                        continue;
                    }
                    Some(cfg)
                }
                None => {
                    sink.err(
                        ErrorCode::InvalidConstructorArguments,
                        "the configuration must be an objects.BucketConfig literal",
                        &arg,
                    );
                    continue;
                }
            },
        };
        let mut written = WrittenBucket::new(Lang::Go, name.clone());
        if let Some(cfg) = &cfg {
            let mut unreadable = false;
            for (field, value) in [
                ("Versioned", &mut written.versioned),
                ("Public", &mut written.public),
                ("ObjectRetention", &mut written.object_retention),
            ] {
                let Some(node) = cfg.get(field) else { continue };
                match cfg.bool(field) {
                    Some(b) => *value = b,
                    None => {
                        sink.err(
                            ErrorCode::InvalidFieldValue,
                            format!("{field} must be true or false"),
                            &node,
                        );
                        unreadable = true;
                    }
                }
            }
            if unreadable {
                continue;
            }
            match read_config(sink, cfg, &mut written) {
                Ok(()) => {}
                Err((code, message, at)) => {
                    sink.err(code, message, &at);
                    continue;
                }
            }
            written.tags = config_tags(sink, Some(cfg));
        }

        let (bucket, diagnostics) = written.check();
        for (code, message, at) in diagnostics {
            sink.err(code, message, &at);
        }
        sink.push(
            ResourceKind::Bucket,
            name,
            name_arg,
            r.bind_name.clone(),
            &r.call,
            Resource::Bucket(bucket),
        );
    }
}

type ReadError = (ErrorCode, String, ExprId);

/// Reads the storage class, lifecycle rules and retention into `written`.
fn read_config(
    sink: &Sink,
    cfg: &ConfigLit,
    written: &mut WrittenBucket<ExprId>,
) -> Result<(), ReadError> {
    let ast = sink.file;
    if let Some(expr) = cfg.get("StorageClass") {
        let class = match ast.expr(expr) {
            Expr::Selector(sel) => match ast.expr(sel.x) {
                Expr::Ident(alias)
                    if sink.resolver.import_path_at(ast, *alias) == Some(OBJECTS) =>
                {
                    match ast.str(sel.sel.name) {
                        "StorageStandard" => Some(StorageClass::Standard),
                        "StorageInfrequent" => Some(StorageClass::Infrequent),
                        "StorageCold" => Some(StorageClass::Cold),
                        "StorageAuto" => Some(StorageClass::Auto),
                        _ => None,
                    }
                }
                _ => None,
            },
            // The constants' values, written out.
            _ => as_string(ast, expr).and_then(|s| StorageClass::from_name(&s)),
        };
        let class = class.ok_or_else(|| {
            (
                ErrorCode::InvalidFieldValue,
                "StorageClass must be written out as objects.StorageStandard, \
                 objects.StorageInfrequent, objects.StorageCold or objects.StorageAuto: Encore \
                 reads it from the source"
                    .to_string(),
                expr,
            )
        })?;
        written.storage_class = Some((class, expr));
    }
    if let Some(expr) = cfg.get("Lifecycle") {
        let Expr::CompositeLit(list) = ast.expr(expr) else {
            return Err((
                ErrorCode::InvalidConfig,
                "Lifecycle must be a []objects.LifecycleRule composite literal".to_string(),
                expr,
            ));
        };
        let mut rules = Vec::new();
        for &elt in ast.list(list.elts) {
            rules.push(read_rule(sink, elt)?);
        }
        written.lifecycle = Some((rules, expr));
    }
    if let Some(expr) = cfg.get("Retention") {
        let mut retention = ConfigLit::from_expr(ast, expr).ok_or_else(|| {
            (
                ErrorCode::InvalidConfig,
                "Retention must be an objects.Retention literal, as in \
                 objects.Retention{Days: 2555}"
                    .to_string(),
                expr,
            )
        })?;
        if let Some(&extra) = retention.name_unkeyed(&["Days"]).first() {
            return Err((
                ErrorCode::InvalidConfig,
                "an objects.Retention has 1 field".to_string(),
                extra,
            ));
        }
        if let Some(days) = retention.get("Days") {
            let value = int_field(&retention, "Days", days)?;
            if value != 0 {
                written.retention_days = Some((value, days));
            }
        }
    }
    Ok(())
}

/// One element of the `Lifecycle` slice: an `objects.LifecycleRule` literal,
/// typed or not.
fn read_rule(sink: &Sink, elt: ExprId) -> Result<WrittenRule<ExprId>, ReadError> {
    let ast = sink.file;
    let mut rule = ConfigLit::from_expr(ast, elt).ok_or_else(|| {
        (
            ErrorCode::InvalidConfig,
            "a lifecycle rule must be an objects.LifecycleRule literal: Encore reads it from the \
             source"
                .to_string(),
            elt,
        )
    })?;
    if let Some(&extra) = rule.name_unkeyed(RULE_FIELDS).first() {
        return Err((
            ErrorCode::InvalidConfig,
            format!("an objects.LifecycleRule has {} fields", RULE_FIELDS.len()),
            extra,
        ));
    }
    let mut written = WrittenRule {
        span: elt,
        prefix: None,
        values: Vec::new(),
    };
    for (field, value) in rule.fields() {
        if field == "Prefix" {
            let prefix = as_string(ast, value).ok_or_else(|| {
                (
                    ErrorCode::InvalidConfig,
                    "Prefix must be a string literal".to_string(),
                    value,
                )
            })?;
            written.prefix = Some(prefix).filter(|p| !p.is_empty());
            continue;
        }
        let Some(action) = LifecycleField::from_name(Lang::Go, field) else {
            continue;
        };
        let days = int_field(&rule, field, value)?;
        if days != 0 {
            written.values.push((action, days, value));
        }
    }
    Ok(written)
}

fn int_field(cfg: &ConfigLit, field: &str, value: ExprId) -> Result<i64, ReadError> {
    cfg.int(field).ok_or_else(|| {
        (
            ErrorCode::InvalidConfig,
            format!("{field} must be an integer literal"),
            value,
        )
    })
}
