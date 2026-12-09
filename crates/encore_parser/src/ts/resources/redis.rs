//! `new Database("name", { persistent: … })` of
//! `@encore.dev/sdk/storage/redis`.
//!
//! A Redis database is a resource of its own: there is no cluster above it,
//! and no keyspaces below it for the frontend to extract.

#![allow(non_snake_case)]

use encore_litparser::{Sp, ast};
use encore_litparser_derive::LitParser;

use crate::ir::{self, Resource, ResourceKind};
use crate::ts::parseutil::{NamedClassResourceOptionalConfig, TrackedNames, iter_references};

use super::{Sink, cont, written_tags};

#[derive(LitParser, Default)]
struct DecodedDatabaseConfig<'a> {
    persistent: Option<Sp<bool>>,
    tags: Option<&'a ast::Expression<'a>>,
}

pub(super) fn run_databases(sink: &mut Sink) {
    let names = TrackedNames::new(&[("@encore.dev/sdk/storage/redis", "Database")]);
    for r in iter_references::<NamedClassResourceOptionalConfig<DecodedDatabaseConfig>>(
        sink.program,
        sink.semantic,
        &names,
    ) {
        let r = cont!(sink, r);
        let cfg = r.config.unwrap_or_default();
        let persistent = cfg.persistent.as_ref().is_some_and(|p| **p);
        let tags = cont!(sink, written_tags(cfg.tags));
        sink.push(
            ResourceKind::RedisDatabase,
            r.resource_name.clone(),
            &r.bind_name,
            r.expr.span,
            Resource::RedisDatabase(ir::RedisDatabase {
                tags,
                name: r.resource_name.take(),
                persistent,
            }),
        );
    }
}
