#![allow(non_snake_case)]

use encore_litparser::{GetSpan, Sp, ast};
use encore_litparser_derive::LitParser;

use crate::ir::{self, ErrorCode, Resource, ResourceKind};
use crate::ts::parseutil::{NamedClassResource, TrackedNames, ident_text, iter_references};

use super::{EncError, Sink, ToEncErr, cont, written_tags};

#[derive(LitParser)]
struct DecodedSubscriptionConfig<'a> {
    #[allow(dead_code)]
    handler: &'a ast::Expression<'a>,
    #[allow(dead_code)]
    encoding: Option<String>,
    #[allow(dead_code)]
    decode: Option<&'a ast::Expression<'a>>,
    maxConcurrency: Option<Sp<i64>>,
    ackDeadline: Option<Sp<std::time::Duration>>,
    messageRetention: Option<Sp<std::time::Duration>>,
    retryPolicy: Option<DecodedRetryPolicy<'a>>,
    /// A string, or a template literal with nothing interpolated: see
    /// [`filter`].
    filter: Option<&'a ast::Expression<'a>>,
    /// The Worker that consumes it (ADR 0014), written as [`filter`] is: see
    /// [`worker`].
    worker: Option<&'a ast::Expression<'a>>,
    tags: Option<&'a ast::Expression<'a>>,
}

#[derive(LitParser)]
struct DecodedRetryPolicy<'a> {
    minBackoff: Option<Sp<std::time::Duration>>,
    maxBackoff: Option<Sp<std::time::Duration>>,
    maxAttempts: Option<Sp<i32>>,
    /// What `maxAttempts` replaced: read to say so.
    maxRetries: Option<&'a ast::Expression<'a>>,
}

/// A string written out: a string literal, or a template literal with
/// nothing interpolated.
fn written_string(expr: &ast::Expression) -> Option<String> {
    match expr {
        ast::Expression::StringLiteral(s) => Some(s.value.to_string()),
        ast::Expression::TemplateLiteral(t) if t.expressions.is_empty() => t
            .quasis
            .first()
            .and_then(|q| q.value.cooked.as_ref())
            .map(|c| c.to_string()),
        _ => None,
    }
}

/// The filter a `filter` value says: a string written out that is a filter
/// both clouds can take.
fn filter(expr: &ast::Expression) -> Result<String, EncError> {
    let Some(source) = written_string(expr) else {
        return Err(expr.span().enc_err(
            ErrorCode::InvalidPubSubFilter,
            "filter must be a string literal, e.g. `'attrs.region == \"eu\"'`",
        ));
    };
    ir::check_subscription_filter(&source)
        .map_err(|msg| expr.span().enc_err(ErrorCode::InvalidPubSubFilter, msg))?;
    Ok(source)
}

/// The Worker a `worker` value names: a string written out, which validation
/// checks the service declares.
fn worker(expr: &ast::Expression) -> Result<String, EncError> {
    written_string(expr).ok_or_else(|| {
        expr.span().enc_err(
            ErrorCode::InvalidFieldValue,
            "worker must be a string literal, e.g. `\"fulfillment\"`",
        )
    })
}

pub(super) fn run_subscriptions(sink: &mut Sink) {
    let names = TrackedNames::new(&[("@encore.dev/sdk/pubsub", "Subscription")]);
    // new Subscription(topic, "name", { ...config })
    for r in iter_references::<NamedClassResource<DecodedSubscriptionConfig, 1, 2>>(
        sink.program,
        sink.semantic,
        &names,
    ) {
        let r = cont!(sink, r);
        let topic = r
            .expr
            .arguments
            .first()
            .and_then(|a| a.as_expression())
            .and_then(ident_text);
        let cfg = &r.config;
        let retry = cfg.retryPolicy.as_ref();
        let ms = |value: Option<&Sp<std::time::Duration>>, default: u64| {
            let Some(d) = value else { return Ok(default) };
            if d.as_millis() > u128::from(ir::MAX_SUBSCRIPTION_DURATION_MS)
                || d.subsec_nanos() % 1_000_000 != 0
            {
                return Err(d.enc_err(
                    ErrorCode::InvalidFieldValue,
                    "subscription durations must fit in signed 64-bit nanoseconds and use whole milliseconds",
                ));
            }
            Ok(d.as_millis() as u64)
        };
        let ack_deadline_ms = cont!(sink, ms(cfg.ackDeadline.as_ref(), 30_000));
        let message_retention_ms = cont!(sink, ms(cfg.messageRetention.as_ref(), 7 * 86_400_000));
        let min_retry_backoff_ms =
            cont!(sink, ms(retry.and_then(|p| p.minBackoff.as_ref()), 10_000));
        let max_retry_backoff_ms =
            cont!(sink, ms(retry.and_then(|p| p.maxBackoff.as_ref()), 600_000));
        if let Some(expr) = retry.and_then(|p| p.maxRetries) {
            sink.err(expr.span().enc_err(
                ErrorCode::InvalidFieldValue,
                "maxRetries has been replaced by maxAttempts, which counts the first delivery \
                 too: `maxRetries: 4` is `maxAttempts: 5`",
            ));
            continue;
        }
        let filter = match cfg.filter {
            None => None,
            Some(expr) => Some(cont!(sink, filter(expr))),
        };
        let worker = match cfg.worker {
            None => None,
            Some(expr) => Some(cont!(sink, worker(expr))),
        };
        let tags = cont!(sink, written_tags(cfg.tags));
        let max_concurrency = cfg.maxConcurrency.as_ref().and_then(|v| {
            let n = ir::check_max_concurrency(**v);
            if n.is_none() {
                sink.err(v.enc_err(
                    ErrorCode::InvalidFieldValue,
                    "maxConcurrency must be between 1 and 2147483647",
                ));
            }
            n
        });
        // One out of range is reported, and the subscription recorded with
        // the default.
        let max_attempts = match retry.and_then(|p| p.maxAttempts.as_ref()) {
            None => ir::DEFAULT_MAX_ATTEMPTS,
            Some(v) => ir::check_max_attempts(i64::from(**v)).unwrap_or_else(|| {
                sink.err(v.enc_err(
                    ErrorCode::InvalidFieldValue,
                    "maxAttempts must be between 1 and 100",
                ));
                ir::DEFAULT_MAX_ATTEMPTS
            }),
        };
        sink.push(
            ResourceKind::PubSubSubscription,
            r.resource_name.clone(),
            &r.bind_name,
            r.expr.span,
            Resource::PubSubSubscription(ir::Subscription {
                tags,
                name: r.resource_name.take(),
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
