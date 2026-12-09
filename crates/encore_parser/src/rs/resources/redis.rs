//! `redis::Database::new("name")`, with its options chained onto it:
//! `Database::new("name").persistent()`.
//!
//! A Redis database is a resource of its own: there is no cluster above it,
//! and no keyspaces below it for the frontend to extract.

use syn::spanned::Spanned;

use crate::ir::{self, ErrorCode, Resource, ResourceKind, Tags};
use crate::rs::parseutil::{TrackedCtors, iter_chained_constructor_refs, string_lit};

use super::{Sink, TAG_OPTION, read_tag};

pub(super) fn run_redis_databases(sink: &mut Sink) {
    let funcs: &[&str] = &["new"];
    let entries = [("encore::storage::redis::Database", funcs)];
    let tracked = TrackedCtors::new(&entries);

    for r in iter_chained_constructor_refs(sink.file, sink.uses, &tracked) {
        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "Redis databases must be defined as package-level statics",
                r.call.span(),
            );
            continue;
        }
        let [name_arg] = r.args.as_slice() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "Database::new takes the database name alone; options follow it, as in \
                 `Database::new(\"name\").persistent()`",
                r.call.span(),
            );
            continue;
        };
        let Some(name) = string_lit(name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "Redis database name must be a string literal",
                name_arg.span(),
            );
            continue;
        };

        // The options: each a method Encore knows, set once, from a literal,
        // and the tags.
        let mut persistent = false;
        let mut tags = Tags::new();
        let mut valid = true;
        for option in &r.chain {
            let error = if let Some(read) = read_tag(option, &mut tags) {
                read.err()
            } else {
                match (option.method.as_str(), option.args.as_slice()) {
                    ("persistent", _) if persistent => {
                        Some("`persistent` is set more than once".to_string())
                    }
                    ("persistent", []) => {
                        persistent = true;
                        None
                    }
                    ("persistent", _) => Some("`persistent` takes no arguments".to_string()),
                    (method, _) => Some(format!(
                        "`{method}` is not a Redis database option: a database declaration is \
                         `Database::new(…)`, optionally followed by `.persistent()`, and \
                         {TAG_OPTION}"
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

        sink.push(
            ResourceKind::RedisDatabase,
            name.clone(),
            name_arg.span(),
            r.bind_name.clone(),
            r.decl_span(),
            Resource::RedisDatabase(ir::RedisDatabase {
                tags,
                name,
                persistent,
            }),
        );
    }
}
