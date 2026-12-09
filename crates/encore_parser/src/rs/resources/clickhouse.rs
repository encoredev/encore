//! `clickhouse::Database::new("name")`, with its options chained onto it:
//! `Database::new("name").migrations("./migrations")`.

use syn::spanned::Spanned;

use crate::ir::{self, ErrorCode, Resource, ResourceKind, Tags};
use crate::rs::parseutil::{TrackedCtors, iter_chained_constructor_refs, string_lit};

use super::{Sink, TAG_OPTION, read_tag};

pub(super) fn run_databases(sink: &mut Sink) {
    let funcs: &[&str] = &["new"];
    let entries = [("encore::storage::clickhouse::Database", funcs)];
    let tracked = TrackedCtors::new(&entries);

    for r in iter_chained_constructor_refs(sink.file, sink.uses, &tracked) {
        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "ClickHouse databases must be defined as package-level statics",
                r.call.span(),
            );
            continue;
        }
        let [name_arg] = r.args.as_slice() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "Database::new takes the database name alone; options follow it, as in \
                 `Database::new(\"name\").migrations(\"./migrations\")`",
                r.call.span(),
            );
            continue;
        };
        let Some(name) = string_lit(name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "database name must be a string literal",
                name_arg.span(),
            );
            continue;
        };

        // The options: each a method Encore knows, set once, from a literal,
        // and the tags.
        let mut migrations_path = None;
        let mut tags = Tags::new();
        let mut valid = true;
        for option in &r.chain {
            let error = if let Some(read) = read_tag(option, &mut tags) {
                read.err()
            } else {
                match (option.method.as_str(), option.args.as_slice()) {
                    ("migrations", _) if migrations_path.is_some() => {
                        Some("`migrations` is set more than once".to_string())
                    }
                    ("migrations", [path]) => match string_lit(path) {
                        Some(path) => {
                            migrations_path = Some(path);
                            None
                        }
                        None => Some("the migrations path must be a string literal".to_string()),
                    },
                    ("migrations", _) => Some("`migrations` takes the migrations path".to_string()),
                    (method, _) => Some(format!(
                        "`{method}` is not a ClickHouse database option: a database declaration \
                         is `Database::new(…)`, optionally followed by `.migrations(…)`, and \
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
            ResourceKind::ClickHouseDatabase,
            name.clone(),
            name_arg.span(),
            r.bind_name.clone(),
            r.decl_span(),
            Resource::ClickHouseDatabase(ir::ClickHouseDatabase {
                tags,
                name,
                migrations_path,
                // Resolved during metadata assembly, where the file path is known.
                migrations_dir: None,
                migrations: Vec::new(),
            }),
        );
    }
}
