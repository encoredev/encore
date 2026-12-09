//! `redis.NewDatabase("name", redis.DatabaseConfig{ Persistent: … })`.
//!
//! A Redis database is a resource of its own: there is no cluster above it,
//! and no keyspaces below it for the frontend to extract.

use crate::go::litparse::ConfigLit;
use crate::go::parseutil::{TrackedFuncs, iter_constructor_refs, string_lit};
use crate::ir::{self, ErrorCode, Resource, ResourceKind};

use super::{Sink, config_tags};

pub(super) fn run_redis_databases(sink: &mut Sink) {
    let funcs: &[&str] = &["NewDatabase"];
    let entries = [("sdk.encore.dev/v2/storage/redis", funcs)];
    let tracked = TrackedFuncs::new(&entries);

    for r in iter_constructor_refs(sink.file, sink.resolver, &tracked) {
        let ast = sink.file;
        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "Redis databases must be defined as package-level variables",
                &r.call,
            );
            continue;
        }
        let [name_arg, cfg_arg] = r.args.as_slice() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "redis.NewDatabase takes the database name and a redis.DatabaseConfig",
                &r.call,
            );
            continue;
        };
        let Some(name) = string_lit(ast, *name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "Redis database name must be a string literal",
                name_arg,
            );
            continue;
        };
        let Some(cfg) = ConfigLit::from_expr(ast, *cfg_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "the configuration must be a redis.DatabaseConfig literal",
                cfg_arg,
            );
            continue;
        };

        // Each field Encore reads must be one it can read: a literal, not a
        // value that would quietly be taken as the default.
        let persistent = match cfg.get("Persistent") {
            None => false,
            Some(node) => match cfg.bool("Persistent") {
                Some(persistent) => persistent,
                None => {
                    sink.err(
                        ErrorCode::InvalidFieldValue,
                        "Persistent must be true or false",
                        &node,
                    );
                    continue;
                }
            },
        };

        let tags = config_tags(sink, Some(&cfg));

        sink.push(
            ResourceKind::RedisDatabase,
            name.clone(),
            name_arg,
            r.bind_name.clone(),
            &r.call,
            Resource::RedisDatabase(ir::RedisDatabase {
                tags,
                name,
                persistent,
            }),
        );
    }
}
