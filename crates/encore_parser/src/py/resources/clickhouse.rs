//! `clickhouse.Database("name", migrations="...", tags={...})`.

use ruff_python_ast::Expr;
use ruff_text_size::Ranged;

use crate::ir::{self, ErrorCode, Resource, ResourceKind};
use crate::py::litparse::Kwargs;
use crate::py::parseutil::{TrackedCtors, string_lit};

use super::Sink;

pub(super) const MODULE: &str = "encore.storage.clickhouse";

pub(super) fn run_databases(sink: &mut Sink) {
    let tracked = TrackedCtors::new(&["encore.storage.clickhouse.Database"]);

    for r in sink.constructor_refs(&tracked) {
        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "ClickHouse databases must be defined as module-level variables",
                r.call.range(),
            );
            continue;
        }
        if r.args.len() != 1
            || r.call
                .arguments
                .keywords
                .iter()
                .any(|kw| !matches!(kw.arg.as_deref(), Some("migrations" | "tags")))
        {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "Database requires one positional name and the optional keywords migrations \
                 and tags",
                r.call.range(),
            );
            continue;
        }
        let Some(name_arg) = r.args.first() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "Database requires a database name",
                r.call.range(),
            );
            continue;
        };
        let Some(name) = string_lit(name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "database name must be a string literal",
                name_arg.range(),
            );
            continue;
        };

        let cfg = Kwargs::from_keywords(&r.call.arguments.keywords);
        let Some(tags) = sink.tags(cfg.get("tags")) else {
            continue;
        };
        let migrations_path = match cfg.get("migrations") {
            None | Some(Expr::NoneLiteral(_)) => None,
            Some(expr) => {
                let Some(path) = string_lit(expr) else {
                    sink.err(
                        ErrorCode::InvalidConstructorArguments,
                        "migrations must be a string literal or None",
                        expr.range(),
                    );
                    continue;
                };
                if path.is_empty()
                    || path.starts_with('/')
                    || path.contains('\\')
                    || path.contains(':')
                    || path.split('/').any(|p| p == "..")
                    || !path.split('/').any(|p| !p.is_empty() && p != ".")
                {
                    sink.err(
                        ErrorCode::InvalidConstructorArguments,
                        "migrations must be a slash-separated path to a subdirectory",
                        expr.range(),
                    );
                    continue;
                }
                Some(path)
            }
        };

        sink.push(
            ResourceKind::ClickHouseDatabase,
            name.clone(),
            name_arg.range(),
            r.bind_name.clone(),
            r.call.range(),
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
