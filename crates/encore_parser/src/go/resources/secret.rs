//! Secrets — `secrets.New[T]("Name")`, with an optional config:
//! `secrets.New[T]("Name", secrets.Config{Scope: secrets.Shared, Description:
//! "…"})`, bound to package-level variables.
//!
//! The config's `Scope` is as the Rust SDK's builders give it: by default a
//! secret belongs to the declaring service, `secrets.Shared` gives it one
//! value for the whole app that its readers are granted, and `secrets.Global`
//! one every service may read without being granted. It must be written out,
//! since the scope is read from the source. Which service a service's own
//! secret belongs to is a file-location question the walk cannot answer (it
//! never sees the path), so that is resolved during metadata assembly and
//! checked in [`crate::validate`].
//!
//! The type argument is the value's type, which the SDK's constraint holds to
//! `string`; it is required, since Go cannot infer it.
//!
//! The config's `Description` documents the secret where a doc comment does
//! not; the doc comment wins when there are both.

use crate::go::parseutil::{TrackedFuncs, iter_constructor_refs, string_lit};
use crate::ir::{self, ErrorCode, Resource, ResourceKind, SecretScope, Tags};

use super::{Sink, WrittenScope, optional_config, scope_field};

const PKG: &str = "sdk.encore.dev/v2/secrets";

pub(super) fn run_secrets(sink: &mut Sink) {
    let funcs: &[&str] = &["New"];
    let entries = [(PKG, funcs)];
    let tracked = TrackedFuncs::new(&entries);

    for r in iter_constructor_refs(sink.file, sink.resolver, &tracked) {
        let ast = sink.file;
        let ctor = "secrets.New";

        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "secrets must be defined as package-level variables",
                &r.call,
            );
            continue;
        }

        if r.type_args.is_empty() {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!("{ctor} requires a type argument, as in {ctor}[string](\"Name\")"),
                &r.call,
            );
            continue;
        }

        let Some((name_arg, rest)) = r.args.split_first() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!("{ctor} requires the name of the secret"),
                &r.call,
            );
            continue;
        };
        let Some(name) = string_lit(ast, *name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "secret name must be a string literal",
                name_arg,
            );
            continue;
        };

        // The config, which is optional: `secrets.New[T]("Name")` is the
        // usual declaration.
        let Some(config) = optional_config(sink, ctor, "secrets.Config", rest) else {
            continue;
        };
        let mut scope = SecretScope::Service;
        let mut description = None;
        let mut tags = Tags::new();
        if let Some(mut config) = config {
            // The SDK's config fields, in declaration order.
            if let Some(extra) = config
                .name_unkeyed(&["Description", "Scope", "Tags"])
                .first()
            {
                sink.err(
                    ErrorCode::InvalidConstructorArguments,
                    "a secrets.Config has 3 fields",
                    extra,
                );
                continue;
            }
            let mut valid = true;
            for (field, value) in config.fields() {
                let error = match field {
                    "Description" => string_lit(ast, value)
                        .map(|text| description = Some(text))
                        .ok_or_else(|| "the description must be a string literal".to_string())
                        .err(),
                    "Scope" => scope_field(sink, value, "secrets", PKG)
                        .map(|written| {
                            scope = match written {
                                WrittenScope::Service => SecretScope::Service,
                                WrittenScope::Shared => SecretScope::Shared,
                                WrittenScope::Global => SecretScope::Global,
                            }
                        })
                        .err(),
                    "Tags" => {
                        tags = super::tags(sink, value);
                        None
                    }
                    _ => Some(format!(
                        "`{field}` is not a field Encore reads of a secrets.Config"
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
            ResourceKind::Secret,
            name.clone(),
            name_arg,
            r.bind_name.clone(),
            &r.call,
            Resource::Secret(ir::Secret {
                tags,
                name,
                scope,
                service_name: None,
                description,
            }),
        );
    }
}
