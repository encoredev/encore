//! `pubsub.Subscription(TOPIC, "name", handler=h, ack_deadline="30s", ...)`.
//!
//! Unlike Rust/Go (a nested `RetryPolicy` object), the Pythonic SDK passes the
//! retry settings as flat keyword arguments (`min_backoff`, `max_backoff`,
//! `max_attempts`), so they are read straight off the call's keywords.

use ruff_text_size::Ranged;

use crate::ir::{self, ErrorCode, Resource, ResourceKind};
use crate::py::litparse::{as_int, parse_duration_ms};
use crate::py::parseutil::{TrackedCtors, ident_text, string_lit};

use super::Sink;

/// Defaults mirror the Go/Rust subscription extractors (all in milliseconds).
const DEFAULT_ACK_DEADLINE_MS: u64 = 30_000;
const DEFAULT_RETENTION_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const DEFAULT_MIN_BACKOFF_MS: u64 = 10_000;
const DEFAULT_MAX_BACKOFF_MS: u64 = 10 * 60 * 1000;

pub(super) fn run_subscriptions(sink: &mut Sink) {
    let tracked = TrackedCtors::new(&["encore.pubsub.Subscription"]);

    for r in sink.constructor_refs(&tracked) {
        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "subscriptions must be defined as module-level variables",
                r.call.range(),
            );
            continue;
        }
        let topic = r.args.first().and_then(ident_text);
        let Some(name_arg) = r.args.get(1) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "Subscription requires a topic and a subscription name",
                r.call.range(),
            );
            continue;
        };
        let Some(name) = string_lit(name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "subscription name must be a string literal",
                name_arg.range(),
            );
            continue;
        };

        let Some(cfg) = sink.options(
            &r,
            2,
            &[
                "handler",
                "ack_deadline",
                "message_retention",
                "min_backoff",
                "max_backoff",
                "max_attempts",
                "max_retries",
                "max_concurrency",
                "filter",
                "worker",
                "tags",
            ],
        ) else {
            continue;
        };
        let Some(tags) = sink.tags(cfg.get("tags")) else {
            continue;
        };
        let mut duration = |field: &str, default: u64| {
            let Some(expr) = cfg.optional(field) else {
                return Some(default);
            };
            let message = match string_lit(expr).as_deref().and_then(parse_duration_ms) {
                Some(ms) if ms <= ir::MAX_SUBSCRIPTION_DURATION_MS => return Some(ms),
                Some(_) => format!("{field} is too large to represent in nanoseconds"),
                None => format!(
                    r#"{field} must be a duration string literal such as "30s" or "1h30m". Use whole numbers with ms, s, m, h, d or w"#
                ),
            };
            sink.err(ErrorCode::InvalidFieldValue, message, expr.range());
            None
        };
        let (
            Some(ack_deadline_ms),
            Some(message_retention_ms),
            Some(min_retry_backoff_ms),
            Some(max_retry_backoff_ms),
        ) = (
            duration("ack_deadline", DEFAULT_ACK_DEADLINE_MS),
            duration("message_retention", DEFAULT_RETENTION_MS),
            duration("min_backoff", DEFAULT_MIN_BACKOFF_MS),
            duration("max_backoff", DEFAULT_MAX_BACKOFF_MS),
        )
        else {
            continue;
        };

        // One out of range is reported, and the subscription recorded with the
        // default, as `None` is.
        let max_concurrency = match cfg.optional("max_concurrency") {
            None => None,
            Some(expr) => {
                let n = as_int(expr).and_then(ir::check_max_concurrency);
                if n.is_none() {
                    sink.err(
                        ErrorCode::InvalidFieldValue,
                        "max_concurrency must be an integer literal between 1 and 2147483647",
                        expr.range(),
                    );
                }
                n
            }
        };
        if let Some(expr) = cfg.get("max_retries") {
            sink.err(
                ErrorCode::InvalidFieldValue,
                "max_retries has been replaced by max_attempts, which counts the first delivery \
                 too: `max_retries=4` is `max_attempts=5`",
                expr.range(),
            );
            continue;
        }
        let max_attempts = match cfg.optional("max_attempts") {
            None => ir::DEFAULT_MAX_ATTEMPTS,
            Some(expr) => as_int(expr)
                .and_then(ir::check_max_attempts)
                .unwrap_or_else(|| {
                    sink.err(
                        ErrorCode::InvalidFieldValue,
                        "max_attempts must be an integer literal between 1 and 100",
                        expr.range(),
                    );
                    ir::DEFAULT_MAX_ATTEMPTS
                }),
        };

        // A string written out, which both clouds can take.
        let filter = match cfg.optional("filter") {
            None => None,
            Some(expr) => {
                let Some(source) = string_lit(expr) else {
                    sink.err(
                        ErrorCode::InvalidPubSubFilter,
                        "filter must be a string literal, e.g. `'attrs.region == \"eu\"'`",
                        expr.range(),
                    );
                    continue;
                };
                if let Err(message) = ir::check_subscription_filter(&source) {
                    sink.err(ErrorCode::InvalidPubSubFilter, message, expr.range());
                    continue;
                }
                Some(source)
            }
        };

        // A name written out, which validation checks the service declares.
        let worker = match cfg.optional("worker") {
            None => None,
            Some(expr) => match string_lit(expr) {
                Some(worker) => Some(worker),
                None => {
                    sink.err(
                        ErrorCode::InvalidFieldValue,
                        "worker must be a string literal, e.g. `\"fulfillment\"`",
                        expr.range(),
                    );
                    continue;
                }
            },
        };

        if cfg.optional("handler").is_none() {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "Subscription requires a handler, as in `handler=handle_order`",
                cfg.get("handler").map_or(r.call.range(), Ranged::range),
            );
            continue;
        }

        sink.push(
            ResourceKind::PubSubSubscription,
            name.clone(),
            name_arg.range(),
            r.bind_name.clone(),
            r.call.range(),
            Resource::PubSubSubscription(ir::Subscription {
                tags,
                name,
                topic,
                topic_target: None,
                ack_deadline_ms,
                message_retention_ms,
                min_retry_backoff_ms,
                max_retry_backoff_ms,
                max_attempts,
                max_concurrency,
                filter,
                worker,
            }),
        );
    }
}
