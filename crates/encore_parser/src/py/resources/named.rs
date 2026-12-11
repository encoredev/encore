//! `Bucket.named("name")`, `Database.named("name")` (Postgres's, ClickHouse's
//! and Redis's),
//! `Topic.named("name")`,
//! `Field[T].named("name")`, `Secret[str].named("name")`:
//! Binds to a resource declared elsewhere — by another service, possibly in
//! another language — rather than a new one (ADR 0004).
//!
//! A shared secret is declared once in the app, like any resource, and a
//! Python service cannot import another's modules, so `named` is how a second
//! service reads it. Only a shared secret can be bound: a service's own
//! secret is its own, and a global one is given to every service without
//! being read through a Bind (see [`crate::validate::validate_secrets`]).
//!
//! Tracked like constructors, so a call anywhere but a module-level
//! assignment's value — in a function or class, under an `if`, wrapped in
//! another call — is reported rather than silently binding nothing.

use ruff_python_ast::Expr;
use ruff_text_size::Ranged;

use crate::ir::{ErrorCode, ResourceKind, ResourceRef};
use crate::py::parseutil::{TrackedCtors, string_lit};

use super::Sink;

/// The `named` class methods, by canonical path, and the kind each binds.
const NAMED: &[(&str, ResourceKind)] = &[
    ("encore.storage.objects.Bucket.named", ResourceKind::Bucket),
    (
        "encore.storage.postgres.Database.named",
        ResourceKind::SqlDatabase,
    ),
    (
        "encore.storage.clickhouse.Database.named",
        ResourceKind::ClickHouseDatabase,
    ),
    ("encore.pubsub.Topic.named", ResourceKind::PubSubTopic),
    (
        "encore.pubsub.OrderedTopic.named",
        ResourceKind::PubSubTopic,
    ),
    ("encore.reqctx.Field.named", ResourceKind::ContextField),
    (
        "encore.storage.redis.Database.named",
        ResourceKind::RedisDatabase,
    ),
    ("encore.secrets.Secret.named", ResourceKind::Secret),
    ("encore.secrets.OptionalSecret.named", ResourceKind::Secret),
];

pub(super) fn run_named(sink: &mut Sink) {
    let paths: Vec<&str> = NAMED.iter().map(|(path, _)| *path).collect();
    let tracked = TrackedCtors::new(&paths);
    for r in sink.constructor_refs(&tracked) {
        let path = r.type_path.join(".");
        let Some(&(_, kind)) = NAMED.iter().find(|(named, _)| *named == path) else {
            continue;
        };
        // `["encore", "pubsub", "Topic", "named"]` → `Topic.named`.
        let callee = r.type_path[r.type_path.len().saturating_sub(2)..].join(".");
        // A Bind is a module-level variable, like any resource's.
        let (true, Some(bind_name)) = (r.is_global, r.bind_name.clone()) else {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                format!("`{callee}` must be the value of a module-level variable"),
                r.call.range(),
            );
            continue;
        };
        if let Some(extra) = r
            .args
            .get(1)
            .or_else(|| r.call.arguments.keywords.first().map(|kw| &kw.value))
        {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!("`{callee}` takes only the resource name"),
                extra.range(),
            );
            continue;
        }
        let Some(name_arg) = r.args.first() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!("`{callee}` requires the name of the resource"),
                r.call.range(),
            );
            continue;
        };
        let Some(name) = string_lit(name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "the resource name must be a string literal",
                name_arg.range(),
            );
            continue;
        };
        // `Secret[str].named(…)` / `OptionalSecret[str].named(…)`: the type
        // argument is the attribute's value.
        if kind == ResourceKind::Secret
            && let Expr::Attribute(a) = r.call.func.as_ref()
        {
            let cls = if path == "encore.secrets.OptionalSecret.named" {
                "OptionalSecret"
            } else {
                "Secret"
            };
            let error = super::secret::type_argument_error(&a.value, cls, &name, ".named");
            if let Some((message, range)) = error {
                sink.err(ErrorCode::InvalidConstructorArguments, message, range);
                continue;
            }
        }
        sink.push_named(
            bind_name,
            ResourceRef { kind, name },
            r.call.range(),
            name_arg.range(),
            None,
        );
    }
}
