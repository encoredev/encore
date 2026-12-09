//! `pubsub::Topic::new("name")` and `pubsub::OrderedTopic::new("name")`, with
//! their options chained on: `Topic::new("name").exactly_once()`.

use syn::spanned::Spanned;

use crate::ir::{self, ErrorCode, Resource, ResourceKind, Tags};
use crate::rs::parseutil::{TrackedCtors, iter_chained_constructor_refs, string_lit};

use super::{Sink, TAG_OPTION, read_tag};

pub(super) fn run_topics(sink: &mut Sink) {
    let funcs: &[&str] = &["new"];
    let entries = [
        ("encore::pubsub::Topic", funcs),
        ("encore::pubsub::OrderedTopic", funcs),
    ];
    let tracked = TrackedCtors::new(&entries);

    for r in iter_chained_constructor_refs(sink.file, sink.uses, &tracked) {
        if !r.is_global {
            sink.err(
                ErrorCode::InvalidResourceBinding,
                "topics must be defined as package-level statics",
                r.call.span(),
            );
            continue;
        }
        let [name_arg] = r.args.as_slice() else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                format!(
                    "{0}::new takes the topic name alone; options follow it, as in \
                     `{0}::new(\"name\").exactly_once()`",
                    r.type_name()
                ),
                r.call.span(),
            );
            continue;
        };
        let Some(name) = string_lit(name_arg) else {
            sink.err(
                ErrorCode::InvalidConstructorArguments,
                "topic name must be a string literal",
                name_arg.span(),
            );
            continue;
        };

        // The options: each a method Encore knows, taking nothing, set once,
        // and the tags.
        let mut exactly_once = false;
        let mut tags = Tags::new();
        let mut valid = true;
        for option in &r.chain {
            let error = if let Some(read) = read_tag(option, &mut tags) {
                read.err()
            } else {
                match option.method.as_str() {
                    "exactly_once" if !option.args.is_empty() => {
                        Some("`exactly_once` takes no arguments".to_string())
                    }
                    "exactly_once" if exactly_once => {
                        Some("`exactly_once` is set more than once".to_string())
                    }
                    "exactly_once" => {
                        exactly_once = true;
                        None
                    }
                    method => Some(format!(
                        "`{method}` is not a topic option: a topic declaration is `Topic::new(…)`, \
                         optionally followed by `.exactly_once()`, and {TAG_OPTION}"
                    )),
                }
            };
            if let Some(message) = error {
                sink.err(ErrorCode::InvalidConstructorArguments, message, option.span);
                valid = false;
            }
        }
        if !valid {
            continue;
        }

        sink.push(
            ResourceKind::PubSubTopic,
            name.clone(),
            name_arg.span(),
            r.bind_name.clone(),
            r.decl_span(),
            Resource::PubSubTopic(ir::Topic {
                tags,
                name,
                delivery_guarantee: if exactly_once {
                    ir::DeliveryGuarantee::ExactlyOnce
                } else {
                    ir::DeliveryGuarantee::AtLeastOnce
                },
                ordered: r.type_name() == "OrderedTopic",
            }),
        );
    }
}
