//! `Bucket::named("name")`, `Database::named("name")` (Postgres's, ClickHouse's
//! and Redis's),
//! `Topic::named("name")` (and `OrderedTopic`'s), `reqctx::Field::named("name")`: Binds to a resource declared elsewhere — by another
//! service, possibly in another language — rather than a new one (ADR 0004).
//!
//! Tracked like constructors, so a call anywhere but a module-level `static`'s
//! initializer — in a function body, a function-local `static`, wrapped in
//! another call — is reported rather than silently binding nothing. So is one
//! with options chained onto it: a named resource is configured where it is
//! declared.

use syn::spanned::Spanned;

use crate::ir::{self, ErrorCode, ResourceKind, ResourceRef};
use crate::rs::parseutil::{TrackedCtors, iter_chained_constructor_refs, string_lit};
use crate::rs::types::type_expr;

use super::Sink;

/// The types with a `named` constructor, and the kind each binds.
const NAMED: &[(&str, ResourceKind)] = &[
    ("encore::objects::Bucket", ResourceKind::Bucket),
    (
        "encore::storage::postgres::Database",
        ResourceKind::SqlDatabase,
    ),
    (
        "encore::storage::clickhouse::Database",
        ResourceKind::ClickHouseDatabase,
    ),
    (
        "encore::storage::redis::Database",
        ResourceKind::RedisDatabase,
    ),
    ("encore::pubsub::Topic", ResourceKind::PubSubTopic),
    ("encore::pubsub::OrderedTopic", ResourceKind::PubSubTopic),
    ("encore::reqctx::Field", ResourceKind::ContextField),
];

pub(super) fn run_named(sink: &mut Sink) {
    let funcs: &[&str] = &["named"];
    let entries: Vec<(&str, &[&str])> = NAMED.iter().map(|(ty, _)| (*ty, funcs)).collect();
    let tracked = TrackedCtors::new(&entries);
    for r in iter_chained_constructor_refs(sink.file, sink.uses, &tracked) {
        let path = r.type_path.join("::");
        let Some(&(_, kind)) = NAMED.iter().find(|(ty, _)| *ty == path) else {
            continue;
        };
        let callee = format!("{}::named", r.type_name());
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
                    "`{}` cannot be set on `{callee}`; configure options where the resource is declared",
                    option.method
                ),
                option.span,
            );
            continue;
        }
        let Some(name_arg) = r.args.first() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!("`{callee}` requires the name of the resource"),
                r.call.span(),
            );
            continue;
        };
        let Some(name) = string_lit(name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "the resource name must be a string literal",
                name_arg.span(),
            );
            continue;
        };
        // A field's schema is its static's type argument's, checked against
        // the declaration's, so the static names it, as `Field::new`'s must.
        let typed = matches!(
            r.ty.as_ref().map(type_expr),
            Some(ir::TypeExpr::Path { args, .. }) if args.len() == 1
        );
        if kind == ResourceKind::ContextField && !typed {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!(
                    "a context field's static must name its value's type: \
                     `static {bind_name}: Field<User> = Field::named(\"{name}\");`",
                ),
                r.call.span(),
            );
            continue;
        }
        sink.push_named(
            bind_name,
            ResourceRef { kind, name },
            r.call.span(),
            name_arg.span(),
            None,
        );
    }
}
