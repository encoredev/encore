//! `pubsub.Topic("name", exactly_once=True)`.
//! `pubsub.OrderedTopic("name", exactly_once=True)`.

use ruff_text_size::Ranged;

use crate::ir::{self, ErrorCode, Resource, ResourceKind};
use crate::py::parseutil::{TrackedCtors, string_lit};

use super::Sink;

pub(super) fn run_topics(sink: &mut Sink) {
    let tracked = TrackedCtors::new(&["encore.pubsub.Topic", "encore.pubsub.OrderedTopic"]);

    for r in sink.constructor_refs(&tracked) {
        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "topics must be defined as module-level variables",
                r.call.range(),
            );
            continue;
        }
        let Some(name_arg) = r.args.first() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "Topic requires a topic name",
                r.call.range(),
            );
            continue;
        };
        let Some(name) = string_lit(name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "topic name must be a string literal",
                name_arg.range(),
            );
            continue;
        };

        let Some(cfg) = sink.options(&r, 1, &["exactly_once", "tags", "ordering_attribute"]) else {
            continue;
        };
        let Some(tags) = sink.tags(cfg.get("tags")) else {
            continue;
        };
        if let Some(value) = cfg.get("ordering_attribute") {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "ordering_attribute is no longer supported; declare an OrderedTopic and pass ordering_key when publishing",
                value.range(),
            );
            continue;
        }
        let ordered = r.type_name() == "OrderedTopic";
        let delivery_guarantee = match cfg.get("exactly_once") {
            None => ir::DeliveryGuarantee::AtLeastOnce,
            Some(value) => match cfg.bool("exactly_once") {
                Some(true) => ir::DeliveryGuarantee::ExactlyOnce,
                Some(false) => ir::DeliveryGuarantee::AtLeastOnce,
                None => {
                    sink.err(
                        ErrorCode::InvalidFieldValue,
                        "exactly_once must be a boolean literal",
                        value.range(),
                    );
                    continue;
                }
            },
        };

        sink.push(
            ResourceKind::PubSubTopic,
            name.clone(),
            name_arg.range(),
            r.bind_name.clone(),
            r.call.range(),
            Resource::PubSubTopic(ir::Topic {
                tags,
                name,
                delivery_guarantee,
                ordered,
            }),
        );
    }
}
