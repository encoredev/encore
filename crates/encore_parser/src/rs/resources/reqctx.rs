//! Request Context fields — `reqctx::Field::new("user")`, with their options
//! chained on (`.pubsub()`, `.trace()`), initializing module-level statics
//! whose type gives the value's: `static USER: Field<User> =
//! Field::new("user");` (ADR 0009).
//!
//! A field is app-wide, like a global secret, so it may be declared in a
//! service or in a module outside every service. Its schema is derived from
//! the static's type during metadata assembly
//! ([`crate::rs::config::rs_context_field_schema`]). A field declared
//! elsewhere is bound with `Field::named("user")` ([`super::named`]).

use syn::spanned::Spanned;

use crate::ir::{self, ErrorCode, Resource, ResourceKind, Tags};
use crate::rs::parseutil::{TrackedCtors, iter_chained_constructor_refs, string_lit};
use crate::rs::types::type_expr;

use super::{Sink, TAG_OPTION, read_tag};

pub(super) fn run_context_fields(sink: &mut Sink) {
    let funcs: &[&str] = &["new"];
    let entries = [("encore::reqctx::Field", funcs)];
    let tracked = TrackedCtors::new(&entries);

    for r in iter_chained_constructor_refs(sink.file, sink.uses, &tracked) {
        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "context fields must be defined as module-level statics",
                r.call.span(),
            );
            continue;
        }
        let [name_arg] = r.args.as_slice() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "Field::new takes the field's name alone; options follow it, as in \
                 `Field::new(\"user\").pubsub()`",
                r.call.span(),
            );
            continue;
        };
        let Some(name) = string_lit(name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "context field name must be a string literal",
                name_arg.span(),
            );
            continue;
        };
        // The value's type is the static's type's argument: `Field<User>`.
        let typed = matches!(
            r.ty.as_ref().map(type_expr),
            Some(ir::TypeExpr::Path { args, .. }) if args.len() == 1
        );
        if !typed {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!(
                    "a context field's static must name its value's type: \
                     `static {}: Field<User> = Field::new(\"{name}\");`",
                    r.bind_name.as_deref().unwrap_or("FIELD"),
                ),
                r.call.span(),
            );
            continue;
        }

        // The options: each a method Encore knows, taking nothing, set once,
        // and the tags.
        let (mut pubsub, mut trace) = (false, false);
        let mut tags = Tags::new();
        let mut valid = true;
        for option in &r.chain {
            if let Some(read) = read_tag(option, &mut tags) {
                if let Err(message) = read {
                    sink.err(ErrorCode::InvalidConstructorArguments, message, option.span);
                    valid = false;
                }
                continue;
            }
            let flag = match option.method.as_str() {
                "pubsub" => Some(&mut pubsub),
                "trace" => Some(&mut trace),
                _ => None,
            };
            let error = match flag {
                None => Some(format!(
                    "`{}` is not a context field option: a field is declared \
                     `Field::new(…)`, optionally followed by `.pubsub()` and `.trace()`, \
                     and {TAG_OPTION}",
                    option.method
                )),
                Some(_) if !option.args.is_empty() => {
                    Some(format!("`{}` takes no arguments", option.method))
                }
                Some(set) if *set => Some(format!("`{}` is set more than once", option.method)),
                Some(set) => {
                    *set = true;
                    None
                }
            };
            if let Some(message) = error {
                sink.err(ErrorCode::InvalidConstructorArguments, message, option.span);
                valid = false;
            }
        }
        if !valid {
            continue;
        }

        sink.push(
            ResourceKind::ContextField,
            name.clone(),
            name_arg.span(),
            r.bind_name.clone(),
            r.decl_span(),
            Resource::ContextField(ir::ContextField {
                tags,
                name,
                pubsub,
                trace,
                json_schema: None,
            }),
        );
    }
}
