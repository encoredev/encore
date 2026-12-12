//! `secrets::Secret::new("Name")` and `secrets::OptionalSecret::new("Name")`,
//! with options chained on:
//! `Secret::new("Name").shared()`, `Secret::new("Name").global()`,
//! `OptionalSecret::new("Name").required_in("production")`.
//!
//! A secret without `.shared()` or `.global()` belongs to the declaring
//! service, a shared one is shared by the whole app, and a global one is
//! provided to every service. Which service a service's own secret belongs to
//! is a file-location question the walk cannot answer, so it is resolved during
//! metadata assembly and checked in [`crate::validate`].
//!
//! An optional `.description("…")` chained on documents the secret where a doc
//! comment does not; the doc comment wins when there are both.

use syn::spanned::Spanned;

use crate::ir::{self, ErrorCode, Resource, ResourceKind, SecretScope, Tags};
use crate::rs::parseutil::{TrackedCtors, UseTable, iter_chained_constructor_refs, string_lit};

use super::{Scope, Sink, TAG_OPTION, read_scope, read_tag};

pub(super) fn run_secrets(sink: &mut Sink) {
    let funcs: &[&str] = &["new"];
    let entries = [
        ("encore::secrets::Secret", funcs),
        ("encore::secrets::OptionalSecret", funcs),
    ];
    let tracked = TrackedCtors::new(&entries);

    for r in iter_chained_constructor_refs(sink.file, sink.uses, &tracked) {
        let optional = r.type_path.last().map(String::as_str) == Some("OptionalSecret");
        let type_name = if optional { "OptionalSecret" } else { "Secret" };
        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "secrets must be defined as package-level statics",
                r.call.span(),
            );
            continue;
        }
        let Some(name_arg) = r.args.first() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "a secret's `new` requires the secret's name",
                r.call.span(),
            );
            continue;
        };
        let Some(name) = string_lit(name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "secret name must be a string literal",
                name_arg.span(),
            );
            continue;
        };
        // The options: the scope, `.shared()` or `.global()`, `.description(…)`,
        // `.required_in(…)` (for `OptionalSecret`), each set once, and the tags.
        let mut scope = Scope::Service;
        let mut description = None;
        let mut required_in = None;
        let mut tags = Tags::new();
        let mut valid = true;
        for option in &r.chain {
            let read = read_scope(option, &mut scope).or_else(|| read_tag(option, &mut tags));
            let error = if let Some(read) = read {
                read.err()
                    .map(|m| (ErrorCode::InvalidConstructorArguments, m, option.span))
            } else {
                match (option.method.as_str(), option.args.as_slice()) {
                    ("description", _) if description.is_some() => Some((
                        ErrorCode::InvalidConstructorArguments,
                        "`description` is set more than once".to_string(),
                        option.span,
                    )),
                    ("description", [text]) => match string_lit(text) {
                        Some(text) => {
                            description = Some(text);
                            None
                        }
                        None => Some((
                            ErrorCode::InvalidConstructorArguments,
                            "the description must be a string literal".to_string(),
                            text.span(),
                        )),
                    },
                    ("description", _) => Some((
                        ErrorCode::InvalidConstructorArguments,
                        "`description` takes the description".to_string(),
                        option.span,
                    )),
                    ("required_in", _) if optional && required_in.is_some() => Some((
                        ErrorCode::InvalidConstructorArguments,
                        "`required_in` is set more than once".to_string(),
                        option.span,
                    )),
                    ("required_in", [arg]) if optional => match envset_expr(arg, &r.uses) {
                        Ok(text) => match ir::check_envset(&text) {
                            Ok(()) => {
                                required_in = Some(text);
                                None
                            }
                            Err(msg) => Some((ErrorCode::InvalidFieldValue, msg, arg.span())),
                        },
                        Err(msg) => Some((ErrorCode::InvalidFieldValue, msg, arg.span())),
                    },
                    ("required_in", _) if optional => Some((
                        ErrorCode::InvalidConstructorArguments,
                        "`required_in` takes an environment set expression".to_string(),
                        option.span,
                    )),
                    (method, _) => {
                        let extra = if optional {
                            " `.required_in(…)`,"
                        } else {
                            ""
                        };
                        Some((
                            ErrorCode::InvalidConstructorArguments,
                            format!(
                                "`{method}` is not an option of a secret: its declaration is \
                                 `{type_name}::new(…)`, optionally followed by `.shared()` or \
                                 `.global()`,{extra} `.description(…)`, and {TAG_OPTION}"
                            ),
                            option.span,
                        ))
                    }
                }
            };
            if let Some((code, message, span)) = error {
                sink.err(code, message, span);
                valid = false;
            }
        }
        if !valid {
            continue;
        }
        let scope = match scope {
            Scope::Service => SecretScope::Service,
            Scope::Shared => SecretScope::Shared,
            Scope::Global => SecretScope::Global,
        };

        sink.push(
            ResourceKind::Secret,
            name.clone(),
            name_arg.span(),
            r.bind_name.clone(),
            r.decl_span(),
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

/// Reads an environment set expression from a Rust argument: either a string
/// literal (`"production"`) or one of `encore::env`'s predefined `EnvSet`
/// constants (`env::PRODUCTION`, `env::DEVELOPMENT`, `env::PREVIEW`,
/// `env::LOCAL`, `env::TEST`, `env::DEPLOYED`, `env::ALL`, `env::NONE`),
/// verified through `uses` to resolve to `encore::env`.
fn envset_expr(expr: &syn::Expr, uses: &UseTable) -> Result<String, String> {
    if let Some(s) = string_lit(expr) {
        return Ok(s);
    }
    if let syn::Expr::Path(p) = expr
        && p.qself.is_none()
    {
        let segs: Vec<String> = p
            .path
            .segments
            .iter()
            .map(|s| s.ident.to_string())
            .collect();
        let can_resolve =
            p.path.leading_colon.is_none() || segs.first().map(String::as_str) == Some("encore");
        if can_resolve {
            for candidate in uses.resolve_value_path(&segs) {
                if candidate.len() == 3 && candidate[0] == "encore" && candidate[1] == "env" {
                    let value = match candidate[2].as_str() {
                        "PRODUCTION" => Some("production"),
                        "DEVELOPMENT" => Some("development"),
                        "PREVIEW" => Some("preview"),
                        "LOCAL" => Some("local"),
                        "TEST" => Some("test"),
                        "DEPLOYED" => Some("deployed"),
                        "ALL" => Some("all"),
                        "NONE" => Some("none"),
                        _ => None,
                    };
                    if let Some(v) = value {
                        return Ok(v.to_string());
                    }
                }
            }
        }
    }
    Err(
        "`required_in` must be a string literal (e.g. \"production\") or an `encore::env` \
         constant such as `env::PRODUCTION`"
            .to_string(),
    )
}
