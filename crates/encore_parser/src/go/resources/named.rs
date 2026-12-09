//! `objects.Named("name")`, `postgres.Named("name")`, `clickhouse.Named("name")`,
//! `redis.Named("name")`,
//! `pubsub.Named[Msg]("name")` and `reqctx.Named[T]("name")`: Binds to a resource declared elsewhere — by
//! another service, possibly in another language — rather than a new one (ADR
//! 0004).

use crate::go::parseutil::{TrackedFuncs, iter_constructor_refs, string_lit};
use crate::ir::{ErrorCode, ResourceKind, ResourceRef};

use super::Sink;

/// The packages with `Named` functions, and the kind each binds.
const NAMED: &[(&str, ResourceKind)] = &[
    ("sdk.encore.dev/v2/storage/objects", ResourceKind::Bucket),
    (
        "sdk.encore.dev/v2/storage/postgres",
        ResourceKind::SqlDatabase,
    ),
    (super::clickhouse::PKG, ResourceKind::ClickHouseDatabase),
    (
        "sdk.encore.dev/v2/storage/redis",
        ResourceKind::RedisDatabase,
    ),
    ("sdk.encore.dev/v2/pubsub", ResourceKind::PubSubTopic),
    (super::reqctx::PKG, ResourceKind::ContextField),
];

pub(super) fn run_named(sink: &mut Sink) {
    for &(import_path, kind) in NAMED {
        // An ordered topic is named by its own function, as it is declared.
        let funcs: &[&str] = if kind == ResourceKind::PubSubTopic {
            &["Named", "NamedOrdered"]
        } else {
            &["Named"]
        };
        let entries = [(import_path, funcs)];
        let tracked = TrackedFuncs::new(&entries);
        for r in iter_constructor_refs(sink.file, sink.resolver, &tracked) {
            let ast = sink.file;
            let pkg = import_path.rsplit('/').next().unwrap_or(import_path);
            // A Bind is a package-level variable, like any resource's.
            let (true, Some(bind_name)) = (r.is_global, r.bind_name.clone()) else {
                sink.err(
                    ErrorCode::InvalidResourceBinding,
                    format!(
                        "{pkg}.{} must be the value of a package-level variable",
                        r.func
                    ),
                    &r.call,
                );
                continue;
            };
            let Some(name_arg) = r.args.first() else {
                sink.err(
                    ErrorCode::InvalidConstructorArguments,
                    format!("{pkg}.{} requires the name of the resource", r.func),
                    &r.call,
                );
                continue;
            };
            let Some(name) = string_lit(ast, *name_arg) else {
                sink.err(
                    ErrorCode::InvalidConstructorArguments,
                    "the resource name must be a string literal",
                    name_arg,
                );
                continue;
            };
            // `var _ = objects.Named(...)` binds nothing.
            if bind_name == "_" {
                continue;
            }
            sink.push_named(
                bind_name,
                ResourceRef { kind, name },
                &r.call,
                name_arg,
                None,
            );
        }
    }
}
