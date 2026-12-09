#![allow(non_snake_case)]
//! Request Context fields — `new Field<T>("user", {pubsub, trace})` from
//! `@encore.dev/sdk/reqctx`, bound to module-level variables (ADR 0009).
//!
//! A field is app-wide, like a global secret, so it may be declared in a
//! service or in a module outside every service. Its type argument is the
//! value's type, required as a config's is, and its schema is derived from it
//! during metadata assembly ([`crate::ts::config::ts_context_field_schema`]).
//! A field declared elsewhere is bound with `Field.named<T>("user")`
//! ([`super::named`]).

use encore_litparser::{Sp, ast};
use encore_litparser_derive::LitParser;

use crate::ir::{self, ErrorCode, Resource, ResourceKind};
use crate::ts::parseutil::{
    BindName, NamedClassResourceOptionalConfig, TrackedNames, iter_references,
};

use super::{Sink, ToEncErr, cont, written_tags};

/// The options, each a literal `true` or `false`, so the metadata can say how
/// the field travels.
#[derive(Default, LitParser)]
struct DecodedFieldConfig<'a> {
    pubsub: Option<Sp<bool>>,
    trace: Option<Sp<bool>>,
    tags: Option<&'a ast::Expression<'a>>,
}

pub(super) fn run_context_fields(sink: &mut Sink) {
    let tracked = [("@encore.dev/sdk/reqctx", "Field")];
    let names = TrackedNames::new(&tracked);
    for r in iter_references::<NamedClassResourceOptionalConfig<DecodedFieldConfig>>(
        sink.program,
        sink.semantic,
        &names,
    ) {
        let r = cont!(sink, r);
        let BindName::Named(bind) = &r.bind_name else {
            sink.err(r.expr.span.enc_err(
                ErrorCode::InvalidResourceBinding,
                "context fields must be bound to a module-level variable",
            ));
            continue;
        };
        // The value's type is the type argument: `new Field<User>("user")`.
        if r.expr.type_arguments.as_ref().map(|t| t.params.len()) != Some(1) {
            sink.err(r.expr.span.enc_err(
                ErrorCode::InvalidConstructorArguments,
                format!(
                    "a context field must name its value's type: \
                     `const {bind} = new Field<User>(\"{}\")`",
                    r.resource_name.as_str()
                ),
            ));
            continue;
        }
        if let Some(extra) = r.expr.arguments.get(2) {
            sink.err(extra.enc_err(
                ErrorCode::InvalidConstructorArguments,
                "Field takes the field's name and its options, `{ pubsub, trace }`",
            ));
            continue;
        }
        let config = r.config.unwrap_or_default();
        let flag = |f: &Option<Sp<bool>>| f.as_ref().is_some_and(|b| **b);
        let (pubsub, trace) = (flag(&config.pubsub), flag(&config.trace));
        let tags = cont!(sink, written_tags(config.tags));
        sink.push(
            ResourceKind::ContextField,
            r.resource_name.clone(),
            &r.bind_name,
            r.expr.span,
            Resource::ContextField(ir::ContextField {
                tags,
                name: r.resource_name.take(),
                pubsub,
                trace,
                json_schema: None,
            }),
        );
    }
}
