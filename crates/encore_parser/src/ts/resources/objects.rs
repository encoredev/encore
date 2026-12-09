#![allow(non_snake_case)]

use encore_litparser::{Sp, ast};
use encore_litparser_derive::LitParser;
use oxc_span::Span;

use crate::ir::{
    ErrorCode, Lang, LifecycleField, Resource, ResourceKind, StorageClass, WrittenBucket,
    WrittenRule,
};
use crate::ts::parseutil::{NamedClassResourceOptionalConfig, TrackedNames, iter_references};

use super::{EncError, Sink, cont, written_tags};

#[derive(LitParser, Default)]
struct DecodedBucketConfig<'a> {
    versioned: Option<bool>,
    public: Option<bool>,
    storageClass: Option<Sp<String>>,
    lifecycle: Option<Sp<Vec<Sp<DecodedLifecycleRule>>>>,
    retention: Option<DecodedRetention>,
    objectRetention: Option<bool>,
    tags: Option<&'a ast::Expression<'a>>,
}

#[derive(LitParser)]
struct DecodedRetention {
    days: Sp<i64>,
}

#[derive(LitParser)]
struct DecodedLifecycleRule {
    prefix: Option<String>,
    moveToInfrequentAfterDays: Option<Sp<i64>>,
    moveToColdAfterDays: Option<Sp<i64>>,
    deleteAfterDays: Option<Sp<i64>>,
    deleteNoncurrentAfterDays: Option<Sp<i64>>,
    keepNoncurrentVersions: Option<Sp<i64>>,
}

impl DecodedLifecycleRule {
    fn written(self, span: Span) -> WrittenRule<Span> {
        let values = [
            (
                LifecycleField::MoveToInfrequentAfterDays,
                self.moveToInfrequentAfterDays,
            ),
            (
                LifecycleField::MoveToColdAfterDays,
                self.moveToColdAfterDays,
            ),
            (LifecycleField::DeleteAfterDays, self.deleteAfterDays),
            (
                LifecycleField::DeleteNoncurrentAfterDays,
                self.deleteNoncurrentAfterDays,
            ),
            (
                LifecycleField::KeepNoncurrentVersions,
                self.keepNoncurrentVersions,
            ),
        ];
        WrittenRule {
            span,
            prefix: self.prefix,
            values: values
                .into_iter()
                .filter_map(|(field, value)| value.map(|v| (field, *v.get(), v.span())))
                .collect(),
        }
    }
}

pub(super) fn run_buckets(sink: &mut Sink) {
    let names = TrackedNames::new(&[("@encore.dev/sdk/storage/objects", "Bucket")]);
    for r in iter_references::<NamedClassResourceOptionalConfig<DecodedBucketConfig>>(
        sink.program,
        sink.semantic,
        &names,
    ) {
        let r = cont!(sink, r);
        let cfg = r.config.unwrap_or_default();
        let mut written = WrittenBucket::new(Lang::TypeScript, r.resource_name.get().clone());
        written.versioned = cfg.versioned.unwrap_or(false);
        written.public = cfg.public.unwrap_or(false);
        written.object_retention = cfg.objectRetention.unwrap_or(false);
        written.tags = cont!(sink, written_tags(cfg.tags));
        if let Some(class) = cfg.storageClass {
            let Some(storage_class) = StorageClass::from_name(class.get()) else {
                sink.err(EncError {
                    code: ErrorCode::InvalidFieldValue,
                    span: class.span(),
                    message: format!(
                        "unknown storage class \"{}\": expected \"standard\", \"infrequent\", \"cold\", or \"auto\"",
                        class.get()
                    ),
                });
                continue;
            };
            written.storage_class = Some((storage_class, class.span()));
        }
        if let Some(rules) = cfg.lifecycle {
            let (span, rules) = rules.split();
            let rules = rules
                .into_iter()
                .map(|rule| {
                    let (span, rule) = rule.split();
                    rule.written(span)
                })
                .collect();
            written.lifecycle = Some((rules, span));
        }
        if let Some(retention) = cfg.retention {
            written.retention_days = Some((*retention.days.get(), retention.days.span()));
        }

        let (bucket, diagnostics) = written.check();
        for (code, message, span) in diagnostics {
            sink.err(EncError {
                code,
                span,
                message,
            });
        }
        sink.push(
            ResourceKind::Bucket,
            r.resource_name,
            &r.bind_name,
            r.expr.span,
            Resource::Bucket(bucket),
        );
    }
}
