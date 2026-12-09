//! `secrets::Secret::new("Name")`, with its scope chained on:
//! `Secret::new("Name").shared()`, `Secret::new("Name").global()`.
//!
//! A secret without either belongs to the declaring service, a shared one is
//! shared by the whole app, and a global one is provided to every service.
//! Which service a service's own secret belongs to is a file-location question
//! the walk cannot answer, so it is resolved during metadata assembly and
//! checked in [`crate::validate`].
//!
//! An optional `.description("…")` chained on documents the secret where a doc
//! comment does not; the doc comment wins when there are both.

use syn::spanned::Spanned;

use crate::ir::{self, ErrorCode, Resource, ResourceKind, SecretScope, Tags};
use crate::rs::parseutil::{TrackedCtors, iter_chained_constructor_refs, string_lit};

use super::{Scope, Sink, TAG_OPTION, read_scope, read_tag};

pub(super) fn run_secrets(sink: &mut Sink) {
    let funcs: &[&str] = &["new"];
    let entries = [("encore::secrets::Secret", funcs)];
    let tracked = TrackedCtors::new(&entries);

    for r in iter_chained_constructor_refs(sink.file, sink.uses, &tracked) {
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
        // The options: the scope, `.shared()` or `.global()`, and
        // `.description(…)`, each set once, and the tags.
        let mut scope = Scope::Service;
        let mut description = None;
        let mut tags = Tags::new();
        let mut valid = true;
        for option in &r.chain {
            let read = read_scope(option, &mut scope).or_else(|| read_tag(option, &mut tags));
            let error = if let Some(read) = read {
                read.err()
            } else {
                match (option.method.as_str(), option.args.as_slice()) {
                    ("description", _) if description.is_some() => {
                        Some("`description` is set more than once".to_string())
                    }
                    ("description", [text]) => match string_lit(text) {
                        Some(text) => {
                            description = Some(text);
                            None
                        }
                        None => Some("the description must be a string literal".to_string()),
                    },
                    ("description", _) => Some("`description` takes the description".to_string()),
                    (method, _) => Some(format!(
                        "`{method}` is not an option of a secret: its declaration is \
                         `Secret::new(…)`, optionally followed by `.shared()` or `.global()`, \
                         `.description(…)`, and {TAG_OPTION}"
                    )),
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
            }),
        );
    }
}
