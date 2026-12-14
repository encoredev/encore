//! `pubsub.NewSubscription(topic, "name", pubsub.SubscriptionConfig[Msg]{ … })`,
//! with the Rust SDK's options as fields: `AckDeadline`, `MessageRetention`,
//! `MinBackoff`, `MaxBackoff`, `MaxAttempts`, `MaxConcurrency` and `Filter`;
//! and `Worker`, the Worker of the service that consumes it (ADR 0014).

use crate::go::parseutil::{GoNameResolver, TrackedFuncs, iter_constructor_refs, string_lit};
use crate::ir::{self, ErrorCode, Resource, ResourceKind};

use super::{Sink, config_tags};

/// Defaults mirror the TypeScript subscription extractor (all in milliseconds).
const DEFAULT_ACK_DEADLINE_MS: u64 = 30_000;
const DEFAULT_RETENTION_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const DEFAULT_MIN_BACKOFF_MS: u64 = 10_000;
const DEFAULT_MAX_BACKOFF_MS: u64 = 10 * 60 * 1000;

pub(super) fn run_subscriptions(sink: &mut Sink) {
    let funcs: &[&str] = &["NewSubscription"];
    let entries = [("sdk.encore.dev/v2/pubsub", funcs)];
    let tracked = TrackedFuncs::new(&entries);

    'subscriptions: for r in iter_constructor_refs(sink.file, sink.resolver, &tracked) {
        let ast = sink.file;
        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "subscriptions must be defined as package-level variables",
                &r.call,
            );
            continue;
        }
        let [topic_arg, name_arg, cfg_arg] = r.args.as_slice() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "pubsub.NewSubscription takes a topic, the subscription name, and a \
                 pubsub.SubscriptionConfig",
                &r.call,
            );
            continue;
        };
        let topic = GoNameResolver::reference_text(ast, *topic_arg);
        let topic_target = sink.resolver.resolve_target(ast, *topic_arg);
        let Some(name) = string_lit(ast, *name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "subscription name must be a string literal",
                name_arg,
            );
            continue;
        };
        let Some(cfg) = sink.config_literal(
            *cfg_arg,
            "pubsub.SubscriptionConfig",
            &[
                "Handler",
                "AckDeadline",
                "MessageRetention",
                "MinBackoff",
                "MaxBackoff",
                "MaxAttempts",
                "MaxConcurrency",
                "Filter",
                "Worker",
                "Tags",
            ],
        ) else {
            continue;
        };

        // Each option is a value Encore can read, or an error: one it cannot is
        // not taken as the default.
        let mut durations = [
            ("AckDeadline", DEFAULT_ACK_DEADLINE_MS),
            ("MessageRetention", DEFAULT_RETENTION_MS),
            ("MinBackoff", DEFAULT_MIN_BACKOFF_MS),
            ("MaxBackoff", DEFAULT_MAX_BACKOFF_MS),
        ];
        for (field, value) in &mut durations {
            let Some(node) = cfg.get(field) else {
                continue;
            };
            match cfg.duration_ms(field, sink.resolver) {
                Some(ms) => *value = ms,
                None => {
                    sink.err(
                        ErrorCode::InvalidFieldValue,
                        format!("{field} must be a non-negative constant duration in whole milliseconds, such as 30 * time.Second"),
                        &node,
                    );
                    continue 'subscriptions;
                }
            }
        }
        let [
            (_, ack_deadline_ms),
            (_, message_retention_ms),
            (_, min_backoff_ms),
            (_, max_backoff_ms),
        ] = durations;

        // A non-negative count; or none, for the cloud's default.
        let max_concurrency = match cfg.get("MaxConcurrency") {
            None => None,
            Some(node) => match cfg
                .int("MaxConcurrency")
                .and_then(ir::check_max_concurrency)
            {
                Some(n) => Some(n),
                _ => {
                    sink.err(
                        ErrorCode::InvalidFieldValue,
                        "MaxConcurrency must be an integer literal between 1 and 2147483647",
                        &node,
                    );
                    continue;
                }
            },
        };
        if let Some(node) = cfg.get("MaxRetries") {
            sink.err(
                ErrorCode::InvalidFieldValue,
                "MaxRetries has been replaced by MaxAttempts, which counts the first delivery \
                 too: MaxRetries: 4 is MaxAttempts: 5",
                &node,
            );
            continue;
        }
        let max_attempts = match cfg.get("MaxAttempts") {
            None => ir::DEFAULT_MAX_ATTEMPTS,
            Some(node) => match cfg.int("MaxAttempts").and_then(ir::check_max_attempts) {
                Some(n) => n,
                None => {
                    sink.err(
                        ErrorCode::InvalidFieldValue,
                        "MaxAttempts must be an integer literal between 1 and 100",
                        &node,
                    );
                    continue;
                }
            },
        };

        // A string written out, which both clouds can take.
        let filter = match cfg.get("Filter") {
            None => None,
            Some(node) => {
                let Some(source) = string_lit(ast, node) else {
                    sink.err(
                        ErrorCode::InvalidPubSubFilter,
                        "Filter must be a string literal, e.g. `attrs.region == \"eu\"`",
                        &node,
                    );
                    continue;
                };
                if source.is_empty() {
                    None
                } else {
                    if let Err(message) = ir::check_subscription_filter(&source) {
                        sink.err(ErrorCode::InvalidPubSubFilter, message, &node);
                        continue;
                    }
                    Some(source)
                }
            }
        };

        // A name written out, which validation checks the service declares.
        let worker = match cfg.get("Worker") {
            None => None,
            Some(node) => match string_lit(ast, node) {
                Some(worker) => (!worker.is_empty()).then_some(worker),
                None => {
                    sink.err(
                        ErrorCode::InvalidFieldValue,
                        "Worker must be a string literal, e.g. \"fulfillment\"",
                        &node,
                    );
                    continue;
                }
            },
        };

        let tags = config_tags(sink, Some(&cfg));

        sink.push(
            ResourceKind::PubSubSubscription,
            name.clone(),
            name_arg,
            r.bind_name.clone(),
            &r.call,
            Resource::PubSubSubscription(ir::Subscription {
                tags,
                name,
                topic,
                topic_target,
                ack_deadline_ms,
                message_retention_ms,
                min_retry_backoff_ms: min_backoff_ms,
                max_retry_backoff_ms: max_backoff_ms,
                max_attempts,
                max_concurrency,
                filter,
                worker,
            }),
        );
    }
}
