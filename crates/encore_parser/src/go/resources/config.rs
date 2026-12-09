//! Configs — `config.New[T]("name")`, with optional options for a scope other
//! than the service's: `config.New[T]("name", config.Options{Scope:
//! config.Shared})` or `config.Global`, bound to package-level variables.
//!
//! The scope is read as a secret's is, and must be written out. The type
//! argument is the value's type; resolving it and deriving its schema takes
//! the Go type layer, which [`crate::go::config`] reaches during metadata
//! assembly, finding the type argument again from the declaration.

use crate::go::parseutil::{TrackedFuncs, iter_constructor_refs, string_lit};
use crate::ir::{self, ConfigScope, ErrorCode, Resource, ResourceKind, Tags};

use super::{Sink, WrittenScope, optional_config, scope_field};

const PKG: &str = "sdk.encore.dev/v2/config";

/// The constructors, as [`super::TRACKED_CONSTRUCTORS`] lists them.
pub(super) const CONSTRUCTORS: &[&str] = &["New"];

pub(super) fn run_configs(sink: &mut Sink) {
    let entries = [(PKG, CONSTRUCTORS)];
    let tracked = TrackedFuncs::new(&entries);

    for r in iter_constructor_refs(sink.file, sink.resolver, &tracked) {
        let ast = sink.file;
        let ctor = "config.New";

        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "configs must be defined as package-level variables",
                &r.call,
            );
            continue;
        }
        let Some((name_arg, opts)) = r.args.split_first() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!("{ctor} requires the name of the config"),
                &r.call,
            );
            continue;
        };
        let Some(name) = string_lit(ast, *name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "config name must be a string literal",
                name_arg,
            );
            continue;
        };
        if r.type_args.len() != 1 {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!(
                    "{ctor} requires its value's type as the type argument, as in \
                     {ctor}[MyConfig](\"{name}\")"
                ),
                &r.call,
            );
            continue;
        }
        let Some(options) = optional_config(sink, ctor, "config.Options", opts) else {
            continue;
        };
        let mut scope = ConfigScope::Service;
        let mut tags = Tags::new();
        if let Some(mut options) = options {
            if let Some(extra) = options.name_unkeyed(&["Scope", "Tags"]).first() {
                sink.err(
                    ErrorCode::InvalidConstructorArguments,
                    "a config.Options has 2 fields",
                    extra,
                );
                continue;
            }
            let mut valid = true;
            for (field, value) in options.fields() {
                let error = match field {
                    "Scope" => scope_field(sink, value, "config", PKG)
                        .map(|written| {
                            scope = match written {
                                WrittenScope::Service => ConfigScope::Service,
                                WrittenScope::Shared => ConfigScope::Shared,
                                WrittenScope::Global => ConfigScope::Global,
                            }
                        })
                        .err(),
                    "Tags" => {
                        tags = super::tags(sink, value);
                        None
                    }
                    _ => Some(format!(
                        "`{field}` is not a field Encore reads of a config.Options"
                    )),
                };
                if let Some(message) = error {
                    sink.err(ErrorCode::InvalidConstructorArguments, message, &value);
                    valid = false;
                }
            }
            if !valid {
                continue;
            }
        }

        sink.push(
            ResourceKind::Config,
            name.clone(),
            name_arg,
            r.bind_name.clone(),
            &r.call,
            Resource::Config(ir::Config {
                tags,
                name,
                scope,
                // Rust's syntactic form; the Go lowering reads the type
                // argument from the declaration itself.
                value_type: None,
                service_name: None,
                json_schema: None,
                secret_fields: Vec::new(),
            }),
        );
    }
}
