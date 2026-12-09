//! `config::Config::new("name")`, declared with its value's type:
//! `static CHECKOUT: Config<Checkout> = Config::new("checkout");`, and its
//! scope chained on as a secret's is: `Config::new("flags").shared()`,
//! `.global()`, and its tags: `.tag("team", "growth")`.
//!
//! The value's type is kept as written; resolving it, and deriving its schema,
//! takes the crate's module tree, which [`crate::rs::config`] reaches during
//! metadata assembly.

use syn::spanned::Spanned;

use crate::ir::{self, ConfigScope, ErrorCode, Resource, ResourceKind};
use crate::rs::parseutil::{TrackedCtors, iter_chained_constructor_refs, string_lit};
use crate::rs::types::type_expr;

use super::{Scope, Sink, declared_scope};

pub(super) fn run_configs(sink: &mut Sink) {
    let funcs: &[&str] = &["new"];
    let entries = [("encore::config::Config", funcs)];
    let tracked = TrackedCtors::new(&entries);

    for r in iter_chained_constructor_refs(sink.file, sink.uses, &tracked) {
        let ctor = r.type_name().to_string();
        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "configs must be defined as package-level statics",
                r.call.span(),
            );
            continue;
        }
        let Some(name_arg) = r.args.first() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "a config's `new` requires the config's name",
                r.call.span(),
            );
            continue;
        };
        let Some(name) = string_lit(name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "config name must be a string literal",
                name_arg.span(),
            );
            continue;
        };
        let Some((scope, tags)) = declared_scope(sink, &r) else {
            continue;
        };
        let scope = match scope {
            Scope::Service => ConfigScope::Service,
            Scope::Shared => ConfigScope::Shared,
            Scope::Global => ConfigScope::Global,
        };

        // The value's type is the declared type's argument: `Config<Checkout>`.
        let value_type = match r.ty.as_ref().map(type_expr) {
            Some(ir::TypeExpr::Path { args, .. }) if args.len() == 1 => args.into_iter().next(),
            _ => None,
        };
        if value_type.is_none() {
            // Diagnostics anchor at expressions; the constructor stands for
            // the declaration.
            let span = r.call.span();
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!(
                    "a config's static must name its value's type: \
                     `static {}: {ctor}<MyConfig> = {ctor}::new(\"{name}\");`",
                    r.bind_name.as_deref().unwrap_or("CONFIG"),
                ),
                span,
            );
        }

        sink.push(
            ResourceKind::Config,
            name.clone(),
            name_arg.span(),
            r.bind_name.clone(),
            r.decl_span(),
            Resource::Config(ir::Config {
                tags,
                name,
                scope,
                value_type,
                service_name: None,
                json_schema: None,
                secret_fields: Vec::new(),
            }),
        );
    }
}
