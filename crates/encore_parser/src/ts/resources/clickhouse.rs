//! `new Database("name", { migrations: "./migrations" })` of
//! `@encore.dev/sdk/storage/clickhouse`.
//!
//! Migrations are in Encore's layout only, so `migrations` is the path alone:
//! there is no `{ path, source }` form, as a Postgres database has.

#![allow(non_snake_case)]

use encore_litparser::{LitParser, ast};
use encore_litparser_derive::LitParser;

use crate::ir::{self, ErrorCode, Resource, ResourceKind};
use crate::ts::parseutil::{NamedClassResourceOptionalConfig, TrackedNames, iter_references};

use super::{EncError, Sink, ToEncErr, cont, written_tags};

pub(super) const MODULE: &str = "@encore.dev/sdk/storage/clickhouse";

#[derive(LitParser, Default)]
struct DecodedDatabaseConfig<'a> {
    migrations: Option<&'a ast::Expression<'a>>,
    tags: Option<&'a ast::Expression<'a>>,
}

/// The `migrations` option: a path relative to the declaring file.
fn migrations_path(expr: Option<&ast::Expression>) -> Result<Option<String>, EncError> {
    let Some(expr) = expr else {
        return Ok(None);
    };
    if let ast::Expression::ObjectExpression(_) = expr.without_parentheses() {
        return Err(expr.enc_err(
            ErrorCode::InvalidConfig,
            "ClickHouse `migrations` must be a directory path string, e.g. \
             `migrations: \"./migrations\"` (ClickHouse migrations do not accept a `source` option)",
        ));
    }
    let path = encore_litparser::LocalRelPath::parse_lit(expr)?;
    Ok(Some(path.buf.to_string_lossy().into_owned()))
}

pub(super) fn run_databases(sink: &mut Sink) {
    let names = TrackedNames::new(&[(MODULE, "Database")]);
    for r in iter_references::<NamedClassResourceOptionalConfig<DecodedDatabaseConfig>>(
        sink.program,
        sink.semantic,
        &names,
    ) {
        let r = cont!(sink, r);
        let cfg = r.config.unwrap_or_default();
        let tags = cont!(sink, written_tags(cfg.tags));
        let migrations_path = cont!(sink, migrations_path(cfg.migrations));
        sink.push(
            ResourceKind::ClickHouseDatabase,
            r.resource_name.clone(),
            &r.bind_name,
            r.expr.span,
            Resource::ClickHouseDatabase(ir::ClickHouseDatabase {
                tags,
                name: r.resource_name.take(),
                migrations_path,
                // Resolved during metadata assembly, where the file path is known.
                migrations_dir: None,
                migrations: Vec::new(),
            }),
        );
    }
}
