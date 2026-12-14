//! `redis.Database("name")` or `redis.Database(name="name")`, optionally with
//! `persistent=True`.

use ruff_text_size::Ranged;

use crate::ir::{self, ErrorCode, Resource, ResourceKind};
use crate::py::parseutil::{TrackedCtors, string_lit};

use super::Sink;

pub(super) fn run_databases(sink: &mut Sink) {
    let tracked = TrackedCtors::new(&["encore.storage.redis.Database"]);

    for r in sink.constructor_refs(&tracked) {
        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "databases must be defined as module-level variables",
                r.call.range(),
            );
            continue;
        }
        let Some(kwargs) = sink.options(&r, 1, &["name", "persistent", "tags"]) else {
            continue;
        };
        let Some(tags) = sink.tags(kwargs.get("tags")) else {
            continue;
        };
        if !r.args.is_empty() && kwargs.get("name").is_some() {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "Database name must be supplied only once",
                r.call.range(),
            );
            continue;
        }
        let Some(name_arg) = r.args.first().or_else(|| kwargs.get("name")) else {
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

        // Read from the declaration, so a literal: one Encore cannot read is
        // reported rather than taken as the default.
        let persistent = match kwargs.get("persistent") {
            None => false,
            Some(node) => match kwargs.bool("persistent") {
                Some(persistent) => persistent,
                None => {
                    sink.err(
                        ErrorCode::InvalidFieldValue,
                        "persistent must be True or False",
                        node.range(),
                    );
                    continue;
                }
            },
        };

        sink.push(
            ResourceKind::RedisDatabase,
            name.clone(),
            name_arg.range(),
            r.bind_name.clone(),
            r.call.range(),
            Resource::RedisDatabase(ir::RedisDatabase {
                tags,
                name,
                persistent,
            }),
        );
    }
}
