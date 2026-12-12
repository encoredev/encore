//! Secrets — `secrets.New[T]("Name")` and `secrets.NewOptional[T]("Name")`,
//! with an optional config:
//! `secrets.New[T]("Name", secrets.Config{Scope: secrets.Shared, Description: "…"})`
//! or `secrets.NewOptional[T]("Name", secrets.OptionalConfig{RequiredIn: "production"})`,
//! bound to package-level variables.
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

use encore_goparser::flat::{Expr, ExprId};

use crate::go::parseutil::{TrackedFuncs, iter_constructor_refs, string_lit};
use crate::ir::{self, ErrorCode, Resource, ResourceKind, SecretScope, Tags};

use super::{Sink, WrittenScope, optional_config, scope_field};

const PKG: &str = "sdk.encore.dev/v2/secrets";
const ENV_PKG: &str = "sdk.encore.dev/v2/env";

pub(super) fn run_secrets(sink: &mut Sink) {
    let funcs: &[&str] = &["New", "NewOptional"];
    let entries = [(PKG, funcs)];
    let tracked = TrackedFuncs::new(&entries);

    for r in iter_constructor_refs(sink.file, sink.resolver, &tracked) {
        let ast = sink.file;
        let optional = r.func == "NewOptional";
        let ctor = if optional {
            "secrets.NewOptional"
        } else {
            "secrets.New"
        };
        let config_type = if optional {
            "secrets.OptionalConfig"
        } else {
            "secrets.Config"
        };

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
        let Some(config) = optional_config(sink, ctor, config_type, rest) else {
            continue;
        };
        let mut scope = SecretScope::Service;
        let mut description = None;
        let mut required_in = None;
        let mut tags = Tags::new();
        if let Some(mut config) = config {
            // The SDK's config fields, in declaration order.
            let field_names: &[&str] = if optional {
                &["Description", "Scope", "Tags", "RequiredIn"]
            } else {
                &["Description", "Scope", "Tags"]
            };
            if let Some(extra) = config.name_unkeyed(field_names).first() {
                sink.err(
                    ErrorCode::InvalidConstructorArguments,
                    format!("a {config_type} has {} fields", field_names.len()),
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
                    "RequiredIn" if optional => match envset_field(sink, value) {
                        Ok(source) => match ir::check_envset(&source) {
                            Ok(()) => {
                                required_in = Some(source);
                                None
                            }
                            Err(msg) => Some(msg),
                        },
                        Err(msg) => Some(msg),
                    },
                    _ => Some(format!(
                        "`{field}` is not a field Encore reads of a {config_type}"
                    )),
                };
                if let Some(message) = error {
                    let code = if field == "RequiredIn" {
                        ErrorCode::InvalidFieldValue
                    } else {
                        ErrorCode::InvalidConstructorArguments
                    };
                    sink.err(code, message, &value);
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
                optional,
                required_in,
            }),
        );
    }
}

/// Reads a Go `env.Set` field value: either a string literal (`"production"`),
/// an `env.Set("...")` conversion, or one of the `env` package's predefined
/// `Set` constants (`env.Production`, `env.Development`, `env.Preview`,
/// `env.Local`, `env.Test`, `env.Deployed`, `env.All`, `env.None`).
fn envset_field(sink: &Sink, expr: ExprId) -> Result<String, String> {
    let ast = sink.file;
    if let Some(s) = string_lit(ast, expr) {
        return Ok(s);
    }
    match ast.expr(expr) {
        Expr::Paren(p) => envset_field(sink, p.x),
        Expr::Selector(sel) => {
            if let Expr::Ident(alias) = ast.expr(sel.x)
                && sink.resolver.import_path_at(ast, *alias) == Some(ENV_PKG)
            {
                let value = match ast.str(sel.sel.name) {
                    "Production" => Some("production"),
                    "Development" => Some("development"),
                    "Preview" => Some("preview"),
                    "Local" => Some("local"),
                    "Test" => Some("test"),
                    "Deployed" => Some("deployed"),
                    "All" => Some("all"),
                    "None" => Some("none"),
                    _ => None,
                };
                if let Some(v) = value {
                    return Ok(v.to_string());
                }
            }
            Err(
                "RequiredIn must be a string literal (e.g. \"production\") or an env.Set constant \
                 such as env.Production"
                    .to_string(),
            )
        }
        Expr::Call(call) if ast.list(call.args).len() == 1 => {
            if let Expr::Selector(sel) = ast.expr(call.fun)
                && let Expr::Ident(alias) = ast.expr(sel.x)
                && sink.resolver.import_path_at(ast, *alias) == Some(ENV_PKG)
                && ast.str(sel.sel.name) == "Set"
                && let Some(s) = string_lit(ast, ast.list(call.args)[0])
            {
                return Ok(s);
            }
            Err(
                "RequiredIn must be a string literal (e.g. \"production\") or an env.Set constant \
                 such as env.Production"
                    .to_string(),
            )
        }
        _ => Err(
            "RequiredIn must be a string literal (e.g. \"production\") or an env.Set constant \
             such as env.Production"
                .to_string(),
        ),
    }
}
