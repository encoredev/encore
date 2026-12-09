//! `postgres.NewDatabase("name", postgres.DatabaseConfig{ Migrations: "..." })`.

use crate::go::litparse::ConfigLit;
use crate::go::parseutil::{TrackedFuncs, iter_constructor_refs, string_lit};
use crate::ir::{self, ErrorCode, Resource, ResourceKind};

use super::{Sink, config_tags};

pub(super) fn run_databases(sink: &mut Sink) {
    let funcs: &[&str] = &["NewDatabase"];
    let entries = [("sdk.encore.dev/v2/storage/postgres", funcs)];
    let tracked = TrackedFuncs::new(&entries);

    for r in iter_constructor_refs(sink.file, sink.resolver, &tracked) {
        let ast = sink.file;
        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "databases must be defined as package-level variables",
                &r.call,
            );
            continue;
        }
        let Some(name_arg) = r.args.first() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "postgres.NewDatabase requires a database name and a config object",
                &r.call,
            );
            continue;
        };
        let Some(name) = string_lit(ast, *name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "database name must be a string literal",
                name_arg,
            );
            continue;
        };

        let cfg = r
            .args
            .get(1)
            .and_then(|&arg| ConfigLit::from_expr(ast, arg));
        let migrations_path = cfg.as_ref().and_then(|c| c.string("Migrations"));
        let tags = config_tags(sink, cfg.as_ref());

        sink.push(
            ResourceKind::SqlDatabase,
            name.clone(),
            name_arg,
            r.bind_name.clone(),
            &r.call,
            Resource::SqlDatabase(ir::SqlDatabase {
                tags,
                name,
                migrations_path,
                migrations_source: None,
                // Resolved during metadata assembly, where the file path is known.
                migrations_dir: None,
                migrations: Vec::new(),
            }),
        );
    }
}
