//! `secrets.Secret[str]("Name")` and `secrets.OptionalSecret[str]("Name")`,
//! with options as keywords:
//! `secrets.Secret[str]("Name", scope="shared")`,
//! `secrets.OptionalSecret[str]("Name", required_in="production")`.
//!
//! The scope is the declaring service's own without one, or shared or global,
//! written as a string literal. Which service a service's own secret belongs
//! to is a file-location question the walk cannot answer, so it is resolved
//! during metadata assembly and checked in [`crate::validate`].
//!
//! A secret holds a `str` for now: its type argument must be `str`.
//!
//! An optional `description="…"` keyword documents the secret: Python has no doc
//! comment on an assignment, so this is how a Python secret is documented.

use std::collections::HashSet;

use ruff_python_ast::{Expr, Stmt};
use ruff_text_size::{Ranged, TextRange};

use crate::ir::{self, ErrorCode, Resource, ResourceKind, SecretScope};
use crate::py::parseutil::{Scope, TrackedCtors, scope_value, string_lit};

use super::Sink;

pub(super) fn run_secrets(sink: &mut Sink) {
    let tracked = TrackedCtors::new(&["encore.secrets.Secret", "encore.secrets.OptionalSecret"]);

    // A secret constructed as a dataclass field's default names the secret a
    // config's field reads: it is that config's to declare (see
    // `crate::py::config`), not a misplaced declaration.
    let field_defaults = class_field_defaults(sink.body);
    for r in sink.constructor_refs(&tracked) {
        if !r.is_global && field_defaults.contains(&r.call.range()) {
            continue;
        }
        let optional = r.type_path.last().map(String::as_str) == Some("OptionalSecret");
        let cls = if optional { "OptionalSecret" } else { "Secret" };
        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "secrets must be defined as module-level variables",
                r.call.range(),
            );
            continue;
        }
        let Some(name_arg) = r.args.first() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!("{cls} requires a secret name"),
                r.call.range(),
            );
            continue;
        };
        let Some(name) = string_lit(name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "secret name must be a string literal",
                name_arg.range(),
            );
            continue;
        };
        if let Some((message, range)) = type_argument_error(&r.call.func, cls, &name, "") {
            sink.err(ErrorCode::InvalidConstructorArguments, message, range);
            continue;
        }
        if let Some(extra) = r.args.get(1) {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!(
                    "a secret takes its name alone; its options are keyword arguments, \
                     as in `{cls}[str](\"Name\", scope=\"shared\", description=\"…\")`"
                ),
                extra.range(),
            );
            continue;
        }
        // The options, keywords: `scope`, `description`, `tags` (and
        // `required_in` for `OptionalSecret`).
        let mut scope = Scope::Service;
        let mut description = None;
        let mut required_in = None;
        let mut tags = ir::Tags::new();
        let mut valid = true;
        for kw in &r.call.arguments.keywords {
            let error = match kw.arg.as_ref().map(|a| a.as_str()) {
                Some("scope") => match scope_value(&kw.value) {
                    Ok(read) => {
                        scope = read;
                        None
                    }
                    Err(message) => Some((
                        ErrorCode::InvalidConstructorArguments,
                        message,
                        kw.value.range(),
                    )),
                },
                Some("description") => match string_lit(&kw.value) {
                    Some(text) => {
                        description = Some(text);
                        None
                    }
                    None => Some((
                        ErrorCode::InvalidConstructorArguments,
                        "the description must be a string literal".to_string(),
                        kw.value.range(),
                    )),
                },
                Some("required_in") if optional => match string_lit(&kw.value) {
                    Some(text) => match ir::check_envset(&text) {
                        Ok(()) => {
                            required_in = Some(text);
                            None
                        }
                        Err(msg) => Some((ErrorCode::InvalidFieldValue, msg, kw.value.range())),
                    },
                    None => Some((
                        ErrorCode::InvalidFieldValue,
                        "required_in must be a string literal".to_string(),
                        kw.value.range(),
                    )),
                },
                Some("tags") => match crate::py::litparse::tags(Some(&kw.value)) {
                    Ok(read) => {
                        tags = read;
                        None
                    }
                    Err((msg, range)) => Some((ErrorCode::InvalidConstructorArguments, msg, range)),
                },
                Some(arg) => {
                    let allowed = if optional {
                        "`scope`, `description`, `required_in` and `tags`"
                    } else {
                        "`scope`, `description` and `tags`"
                    };
                    Some((
                        ErrorCode::InvalidConstructorArguments,
                        format!("`{arg}` is not an option of a secret: its options are {allowed}"),
                        kw.range(),
                    ))
                }
                None => unreachable!("`Sink::constructor_refs` refuses unpacked options"),
            };
            if let Some((code, message, range)) = error {
                sink.err(code, message, range);
                valid = false;
            }
        }
        if !valid {
            continue;
        }
        let scope = scope.secret();
        // A global secret is given to every service: reading it is no usage
        // to track.
        let bind_name = match scope {
            SecretScope::Global => None,
            _ => r.bind_name.clone(),
        };

        sink.push(
            ResourceKind::Secret,
            name.clone(),
            name_arg.range(),
            bind_name,
            r.call.range(),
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

/// What is wrong with the type argument of the secret `name`, if anything:
/// `ty` is the subscripted class, `Secret[str]` or `OptionalSecret[str]`, as
/// written before `method` and the call. A secret holds a `str`, and must say so.
pub(super) fn type_argument_error(
    ty: &Expr,
    cls: &str,
    name: &str,
    method: &str,
) -> Option<(String, TextRange)> {
    let Expr::Subscript(s) = ty else {
        return Some((
            format!("a secret must name the type of its value: `{cls}[str]{method}(\"{name}\")`"),
            ty.range(),
        ));
    };
    match s.slice.as_ref() {
        Expr::Name(n) if n.id.as_str() == "str" => None,
        other => Some((
            format!("a secret holds a `str`: declare it as `{cls}[str]{method}(\"{name}\")`"),
            other.range(),
        )),
    }
}

/// The ranges of the calls that are the defaults of annotated fields in the
/// module's classes: `api_key: Secret[str] = Secret[str]("Key")`.
fn class_field_defaults(body: &[Stmt]) -> HashSet<TextRange> {
    let mut out = HashSet::new();
    for stmt in body {
        let Stmt::ClassDef(class) = stmt else {
            continue;
        };
        for field in class.body.iter() {
            if let Stmt::AnnAssign(a) = field
                && let Some(Expr::Call(call)) = a.value.as_deref()
            {
                out.insert(call.range());
            }
        }
    }
    out
}
