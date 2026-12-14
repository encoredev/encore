//! `config.Config[T]("name")`, with its scope as a keyword, as a secret's:
//! `config.Config[T]("name", scope="shared")`. The value's type is the
//! subscript, `T`; resolving it and deriving its schema takes the app's
//! modules, which [`crate::py::config`] reaches during metadata assembly, so
//! the walk only checks that there is one.

use ruff_python_ast::Expr;
use ruff_text_size::Ranged;

use crate::ir::{self, ErrorCode, Resource, ResourceKind};
use crate::py::parseutil::{TrackedCtors, scope_and_tags_options, string_lit};

use super::Sink;

pub(super) fn run_configs(sink: &mut Sink) {
    let tracked = TrackedCtors::new(&["encore.config.Config"]);

    for r in sink.constructor_refs(&tracked) {
        let ctor = r.type_name().to_string();
        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "configs must be defined as module-level variables",
                r.call.range(),
            );
            continue;
        }
        let Some(name_arg) = r.args.first() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!("{ctor} requires the config's name"),
                r.call.range(),
            );
            continue;
        };
        let Some(name) = string_lit(name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "config name must be a string literal",
                name_arg.range(),
            );
            continue;
        };
        if let Some(extra) = r.args.get(1) {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "Config takes one positional name. Write scope and tags as keyword arguments",
                extra.range(),
            );
            continue;
        }
        // The value's type is the subscript: `Config[Checkout]("checkout")`.
        if !matches!(r.call.func.as_ref(), Expr::Subscript(_)) {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!(
                    "a config must name its value's type: `{} = {ctor}[MyConfig](\"{name}\")`",
                    r.bind_name.as_deref().unwrap_or("config"),
                ),
                r.call.range(),
            );
        }
        let (scope, tags) = match scope_and_tags_options(&r.call, &ctor) {
            Ok((scope, tags)) => (scope.config(), tags),
            Err((message, range)) => {
                sink.err(ErrorCode::InvalidConstructorArguments, message, range);
                continue;
            }
        };

        sink.push(
            ResourceKind::Config,
            name.clone(),
            name_arg.range(),
            r.bind_name.clone(),
            r.call.range(),
            Resource::Config(ir::Config {
                tags,
                name,
                scope,
                // Python's type expressions are read from the source during
                // lowering, where the declaring module is at hand.
                value_type: None,
                service_name: None,
                json_schema: None,
                secret_fields: Vec::new(),
            }),
        );
    }
}
