//! `pubsub.NewTopic[Msg]("name", pubsub.TopicConfig{ExactlyOnce: …})` and
//! `pubsub.NewOrderedTopic[Msg](…)`, as the Rust SDK's `Topic::new` and
//! `OrderedTopic::new`.

use crate::go::litparse::ConfigLit;
use crate::go::parseutil::{TrackedFuncs, iter_constructor_refs, string_lit};
use crate::ir::{self, ErrorCode, Resource, ResourceKind};

use super::{Sink, config_tags};

pub(super) fn run_topics(sink: &mut Sink) {
    let funcs: &[&str] = &["NewTopic", "NewOrderedTopic"];
    let entries = [("sdk.encore.dev/v2/pubsub", funcs)];
    let tracked = TrackedFuncs::new(&entries);

    for r in iter_constructor_refs(sink.file, sink.resolver, &tracked) {
        let ast = sink.file;
        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "topics must be defined as package-level variables",
                &r.call,
            );
            continue;
        }
        let [name_arg, cfg_arg] = r.args.as_slice() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!(
                    "pubsub.{} takes the topic name and a pubsub.TopicConfig",
                    r.func
                ),
                &r.call,
            );
            continue;
        };
        let Some(name) = string_lit(ast, *name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "topic name must be a string literal",
                name_arg,
            );
            continue;
        };
        let Some(cfg) = ConfigLit::from_expr(ast, *cfg_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "the configuration must be a pubsub.TopicConfig literal",
                cfg_arg,
            );
            continue;
        };
        // A value Encore cannot read is not taken as the default.
        let exactly_once = match cfg.get("ExactlyOnce") {
            None => false,
            Some(node) => match cfg.bool("ExactlyOnce") {
                Some(exactly_once) => exactly_once,
                None => {
                    sink.err(
                        ErrorCode::InvalidFieldValue,
                        "ExactlyOnce must be true or false",
                        &node,
                    );
                    continue;
                }
            },
        };

        let tags = config_tags(sink, Some(&cfg));

        sink.push(
            ResourceKind::PubSubTopic,
            name.clone(),
            name_arg,
            r.bind_name.clone(),
            &r.call,
            Resource::PubSubTopic(ir::Topic {
                tags,
                name,
                delivery_guarantee: if exactly_once {
                    ir::DeliveryGuarantee::ExactlyOnce
                } else {
                    ir::DeliveryGuarantee::AtLeastOnce
                },
                ordered: r.func == "NewOrderedTopic",
            }),
        );
    }
}
