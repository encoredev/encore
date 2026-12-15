//! `pubsub::Subscription::new(&TOPIC, "name", handler)`, with its options
//! chained on: `.ack_deadline(Duration::from_secs(60)).max_attempts(5)`. Its
//! `.worker("name")` names the Worker of the service that consumes it (ADR
//! 0014).

use syn::spanned::Spanned;

use crate::ir::{self, ErrorCode, Resource, ResourceKind};
use crate::rs::litparse::{duration_ms, int_value};
use crate::rs::parseutil::{
    ChainCall, TrackedCtors, ident_text, iter_chained_constructor_refs, string_lit,
};

use super::{Sink, TAG_OPTION, read_tag};

/// Defaults mirror the Go subscription extractor (all in milliseconds).
const DEFAULT_ACK_DEADLINE_MS: u64 = 30_000;
const DEFAULT_RETENTION_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const DEFAULT_MIN_BACKOFF_MS: u64 = 10_000;
const DEFAULT_MAX_BACKOFF_MS: u64 = 10 * 60 * 1000;

/// What `filter` takes.
const FILTER_LITERAL: &str = "`filter` must be a string literal, e.g. \
    `.filter(r#\"attrs.region == \"eu\"\"#)`";

/// The one argument an option takes, read by `read`.
fn option_arg<T>(
    option: &ChainCall,
    read: impl Fn(&syn::Expr) -> Option<T>,
    expected: &str,
) -> Result<T, String> {
    match option.args.as_slice() {
        [arg] => read(arg).ok_or_else(|| format!("`{}` takes {expected}", option.method)),
        _ => Err(format!("`{}` takes {expected}", option.method)),
    }
}

pub(super) fn run_subscriptions(sink: &mut Sink) {
    let funcs: &[&str] = &["new"];
    let entries = [("encore::pubsub::Subscription", funcs)];
    let tracked = TrackedCtors::new(&entries);

    for r in iter_chained_constructor_refs(sink.file, sink.uses, &tracked) {
        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "subscriptions must be defined as package-level statics",
                r.call.span(),
            );
            continue;
        }
        let topic = r.args.first().and_then(ident_text);
        let (Some(name_arg), 3) = (r.args.get(1), r.args.len()) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "Subscription::new takes a topic, a subscription name, and a handler; options \
                 follow it, as in `Subscription::new(&TOPIC, \"name\", handler).max_attempts(5)`",
                r.call.span(),
            );
            continue;
        };
        let Some(name) = string_lit(name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "subscription name must be a string literal",
                name_arg.span(),
            );
            continue;
        };

        let mut subscription = ir::Subscription {
            tags: Default::default(),
            name: name.clone(),
            topic,
            topic_target: None,
            ack_deadline_ms: DEFAULT_ACK_DEADLINE_MS,
            max_lease_duration_ms: None,
            message_retention_ms: DEFAULT_RETENTION_MS,
            min_retry_backoff_ms: DEFAULT_MIN_BACKOFF_MS,
            max_retry_backoff_ms: DEFAULT_MAX_BACKOFF_MS,
            max_attempts: ir::DEFAULT_MAX_ATTEMPTS,
            max_concurrency: None,
            filter: None,
            worker: None,
        };

        // The options: each a method Encore knows, set once, from a value it
        // can read — a duration written `Duration::from_secs(…)` or
        // `Duration::from_millis(…)`, or a number.
        const DURATION: &str =
            "a duration, as `Duration::from_secs(…)` or `Duration::from_millis(…)`";
        let mut seen: Vec<&str> = Vec::new();
        let mut valid = true;
        for option in &r.chain {
            let method = option.method.as_str();
            let result = if let Some(read) = read_tag(option, &mut subscription.tags) {
                read
            } else if seen.contains(&method) {
                Err(format!("`{method}` is set more than once"))
            } else {
                match method {
                    "ack_deadline" => option_arg(option, duration_ms, DURATION)
                        .map(|ms| subscription.ack_deadline_ms = ms),
                    "max_lease_duration" => option_arg(option, duration_ms, DURATION)
                        .map(|ms| subscription.max_lease_duration_ms = Some(ms)),
                    "message_retention" => option_arg(option, duration_ms, DURATION)
                        .map(|ms| subscription.message_retention_ms = ms),
                    "min_backoff" => option_arg(option, duration_ms, DURATION)
                        .map(|ms| subscription.min_retry_backoff_ms = ms),
                    "max_backoff" => option_arg(option, duration_ms, DURATION)
                        .map(|ms| subscription.max_retry_backoff_ms = ms),
                    "max_attempts" => option_arg(option, int_value, "a number")
                        .and_then(|n| {
                            ir::check_max_attempts(n).ok_or_else(|| {
                                "`max_attempts` must be between 1 and 100".to_string()
                            })
                        })
                        .map(|n| subscription.max_attempts = n),
                    "max_retries" => Err(
                        "`max_retries` has been replaced by `max_attempts`, which counts the \
                         first delivery too: `.max_retries(4)` is `.max_attempts(5)`"
                            .to_string(),
                    ),
                    "retry_forever" => Err(
                        "`retry_forever` has been removed: a message is attempted at most 100 \
                         times, as `.max_attempts(100)` and the default say, and then goes to \
                         the dead-letter queue"
                            .to_string(),
                    ),
                    "max_concurrency" => option_arg(option, int_value, "a number")
                        .and_then(|n| {
                            ir::check_max_concurrency(n).ok_or_else(|| {
                                "`max_concurrency` must be between 1 and 2147483647".to_string()
                            })
                        })
                        .map(|n| subscription.max_concurrency = Some(n)),
                    // Reported as an invalid filter, not an invalid option.
                    "filter" => {
                        let checked = match option.args.as_slice() {
                            [arg] => string_lit(arg)
                                .ok_or_else(|| (FILTER_LITERAL.to_string(), arg.span()))
                                .and_then(|source| {
                                    ir::check_subscription_filter(&source)
                                        .map(|()| source)
                                        .map_err(|message| (message, arg.span()))
                                }),
                            _ => Err((FILTER_LITERAL.to_string(), option.span)),
                        };
                        match checked {
                            Ok(source) => subscription.filter = Some(source),
                            Err((message, span)) => {
                                sink.err(ErrorCode::InvalidPubSubFilter, message, span);
                                valid = false;
                            }
                        }
                        Ok(())
                    }
                    // A name written out, which validation checks the service
                    // declares.
                    "worker" => option_arg(
                        option,
                        string_lit,
                        "`worker` must be a string literal, e.g. `.worker(\"fulfillment\")`",
                    )
                    .map(|name| subscription.worker = Some(name)),
                    _ => Err(format!(
                        "`{method}` is not a subscription option: the options are \
                         `ack_deadline`, `max_lease_duration`, `message_retention`, `min_backoff`, `max_backoff`, \
                         `max_attempts`, `max_concurrency`, `filter` and \
                         `worker`, and {TAG_OPTION}"
                    )),
                }
            };
            seen.push(method);
            if let Err(message) = result {
                sink.err(ErrorCode::InvalidConstructorArguments, message, option.span);
                valid = false;
            }
        }
        if !valid {
            continue;
        }

        // Anchored at the constructor itself, where the usage walk records the
        // topic it is passed: the two are matched by it.
        sink.push(
            ResourceKind::PubSubSubscription,
            name,
            name_arg.span(),
            r.bind_name.clone(),
            r.call.span(),
            Resource::PubSubSubscription(subscription),
        );
    }
}
