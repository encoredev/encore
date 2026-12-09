#![allow(non_snake_case)]

use encore_litparser::{Either, ast};
use encore_litparser_derive::LitParser;

use crate::ir::{self, Resource, ResourceKind};
use crate::ts::parseutil::{NamedClassResourceOptionalConfig, TrackedNames, iter_references};

use super::{Sink, cont, written_tags};

#[derive(LitParser)]
struct MigrationsConfig {
    path: encore_litparser::LocalRelPath,
    source: Option<String>,
}

#[derive(LitParser, Default)]
struct DecodedDatabaseConfig<'a> {
    migrations: Option<Either<encore_litparser::LocalRelPath, MigrationsConfig>>,
    tags: Option<&'a ast::Expression<'a>>,
}

pub(super) fn run_databases(sink: &mut Sink) {
    let names = TrackedNames::new(&[("@encore.dev/sdk/storage/postgres", "Database")]);
    for r in iter_references::<NamedClassResourceOptionalConfig<DecodedDatabaseConfig>>(
        sink.program,
        sink.semantic,
        &names,
    ) {
        let r = cont!(sink, r);
        let cfg = r.config.unwrap_or_default();
        let tags = cont!(sink, written_tags(cfg.tags));
        let (migrations_path, migrations_source) = match cfg.migrations {
            None => (None, None),
            Some(Either::Left(rel)) => (Some(rel.buf.to_string_lossy().into_owned()), None),
            Some(Either::Right(m)) => (Some(m.path.buf.to_string_lossy().into_owned()), m.source),
        };
        sink.push(
            ResourceKind::SqlDatabase,
            r.resource_name.clone(),
            &r.bind_name,
            r.expr.span,
            Resource::SqlDatabase(ir::SqlDatabase {
                tags,
                name: r.resource_name.take(),
                migrations_path,
                migrations_source,
                // Resolved during metadata assembly, where the file path is known.
                migrations_dir: None,
                migrations: Vec::new(),
            }),
        );
    }
}
