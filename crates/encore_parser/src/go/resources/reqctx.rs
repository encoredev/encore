//! Request Context fields — `reqctx.NewField[T]("user", reqctx.FieldConfig{
//! PubSub: …, Trace: … })`, bound to package-level variables (ADR 0009).
//!
//! A field is app-wide, like a global secret, so it may be declared in a
//! service or in a package outside every service; the walk does not care
//! which. Its type argument is the value's type, required since Go cannot
//! infer it, and its schema is derived from it during metadata assembly
//! ([`crate::go::config::go_context_field_schema`]), as a config's is. A
//! field declared elsewhere is bound with `reqctx.Named[T]("user")`
//! ([`super::named`]).

use crate::go::litparse::ConfigLit;
use crate::go::parseutil::{TrackedFuncs, iter_constructor_refs, string_lit};
use crate::ir::{self, ErrorCode, Resource, ResourceKind};

use super::Sink;

/// The SDK package declaring fields.
pub(super) const PKG: &str = "sdk.encore.dev/v2/reqctx";

/// The flags of `reqctx.FieldConfig`, in declaration order. Its `Tags`
/// follow them.
const CONFIG_FIELDS: &[&str] = &["PubSub", "Trace"];

pub(super) fn run_context_fields(sink: &mut Sink) {
    let funcs: &[&str] = &["NewField"];
    let entries = [(PKG, funcs)];
    let tracked = TrackedFuncs::new(&entries);

    for r in iter_constructor_refs(sink.file, sink.resolver, &tracked) {
        let ast = sink.file;
        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "context fields must be defined as package-level variables",
                &r.call,
            );
            continue;
        }
        let Some(name_arg) = r.args.first() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "reqctx.NewField requires the name of the field and a reqctx.FieldConfig",
                &r.call,
            );
            continue;
        };
        let Some(name) = string_lit(ast, *name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "context field name must be a string literal",
                name_arg,
            );
            continue;
        };
        if r.type_args.len() != 1 {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!(
                    "reqctx.NewField requires its value's type as the type argument, as in \
                     reqctx.NewField[UserInfo](\"{name}\", reqctx.FieldConfig{{}})"
                ),
                &r.call,
            );
            continue;
        }

        // The config is declarative, like the name: each flag is a literal,
        // so the metadata can say how the field travels.
        let mut flags = [false; CONFIG_FIELDS.len()];
        let mut tags = ir::Tags::new();
        if let Some(cfg_arg) = r.args.get(1) {
            let Some(mut cfg) = ConfigLit::from_expr(ast, *cfg_arg) else {
                sink.err(
                    ErrorCode::InvalidConstructorArguments,
                    "the field's config must be a reqctx.FieldConfig literal",
                    cfg_arg,
                );
                continue;
            };
            cfg.name_unkeyed(&[CONFIG_FIELDS[0], CONFIG_FIELDS[1], "Tags"]);
            let mut ok = true;
            for (field, value) in cfg.fields() {
                if field == "Tags" {
                    tags = super::tags(sink, value);
                    continue;
                }
                let Some(i) = CONFIG_FIELDS.iter().position(|f| *f == field) else {
                    continue;
                };
                match cfg.bool(field) {
                    Some(set) => flags[i] = set,
                    None => {
                        sink.err(
                            ErrorCode::InvalidConstructorArguments,
                            format!(
                                "FieldConfig.{field} must be a boolean literal (`true` or `false`)"
                            ),
                            &value,
                        );
                        ok = false;
                    }
                }
            }
            if !ok {
                continue;
            }
        }
        let [pubsub, trace] = flags;

        sink.push(
            ResourceKind::ContextField,
            name.clone(),
            name_arg,
            r.bind_name.clone(),
            &r.call,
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
