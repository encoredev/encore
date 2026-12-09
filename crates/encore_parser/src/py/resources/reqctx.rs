//! Request Context fields — `reqctx.Field[T]("user", pubsub=…, trace=…)`,
//! bound to module-level variables (ADR 0009).
//!
//! A field is app-wide, like a global secret, so it may be declared in a
//! service or in a module outside every service; the walk does not care
//! which. Its subscript is the value's type, required as a config's is, and
//! its schema is derived from it during metadata assembly
//! ([`crate::py::config::py_context_field_schema`]). A field declared
//! elsewhere is bound with `reqctx.Field[T].named("user")` ([`super::named`]).

use ruff_python_ast::Expr;
use ruff_text_size::Ranged;

use crate::ir::{self, ErrorCode, Resource, ResourceKind};
use crate::py::litparse::Kwargs;
use crate::py::parseutil::{TrackedCtors, string_lit};

use super::Sink;

/// The keyword options of `Field`, each a flag.
const OPTIONS: &[&str] = &["pubsub", "trace"];

pub(super) fn run_context_fields(sink: &mut Sink) {
    let tracked = TrackedCtors::new(&["encore.reqctx.Field"]);

    for r in sink.constructor_refs(&tracked) {
        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "context fields must be defined as module-level variables",
                r.call.range(),
            );
            continue;
        }
        let Some(name_arg) = r.args.first() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "Field requires the name of the field",
                r.call.range(),
            );
            continue;
        };
        let Some(name) = string_lit(name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "context field name must be a string literal",
                name_arg.range(),
            );
            continue;
        };
        if let Some(extra) = r.args.get(1) {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "Field takes the field's name alone; `pubsub` and `trace` are keyword arguments",
                extra.range(),
            );
            continue;
        }
        // The value's type is the subscript: `Field[User]("user")`.
        if !matches!(r.call.func.as_ref(), Expr::Subscript(_)) {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!(
                    "a context field must name its value's type: `{} = Field[User](\"{name}\")`",
                    r.bind_name.as_deref().unwrap_or("field"),
                ),
                r.call.range(),
            );
            continue;
        }

        // The options are declarative, like the name: each a literal, so the
        // metadata can say how the field travels.
        let cfg = Kwargs::from_keywords(&r.call.arguments.keywords);
        let Some(tags) = sink.tags(cfg.get("tags")) else {
            continue;
        };
        let mut flags = [false; OPTIONS.len()];
        let mut ok = true;
        for kw in &r.call.arguments.keywords {
            let Some(arg) = kw.arg.as_ref().map(|a| a.as_str()) else {
                unreachable!("`Sink::constructor_refs` refuses unpacked options");
            };
            if arg == "tags" {
                continue;
            }
            let Some(i) = OPTIONS.iter().position(|o| *o == arg) else {
                sink.err(
                    ErrorCode::InvalidConstructorArguments,
                    format!(
                        "Field has no option `{arg}`; its options are `pubsub`, `trace` and `tags`"
                    ),
                    kw.range(),
                );
                ok = false;
                continue;
            };
            match cfg.bool(arg) {
                Some(set) => flags[i] = set,
                None => {
                    sink.err(
                        ErrorCode::InvalidConstructorArguments,
                        format!("`{arg}` must be a boolean literal (`True` or `False`)"),
                        kw.value.range(),
                    );
                    ok = false;
                }
            }
        }
        if !ok {
            continue;
        }
        let [pubsub, trace] = flags;

        sink.push(
            ResourceKind::ContextField,
            name.clone(),
            name_arg.range(),
            r.bind_name.clone(),
            r.call.range(),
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
