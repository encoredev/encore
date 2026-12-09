#![allow(non_snake_case)]

use std::collections::BTreeMap;

use encore_litparser::{Sp, ast};
use encore_litparser_derive::LitParser;
use encore_tstypes::{DocComments, TypeExpr};
use oxc_semantic::Semantic;

use crate::ir::{self, ErrorCode, Resource, ResourceKind};
use crate::ts::parseutil::{NamedClassResourceOptionalConfig, TrackedNames, iter_references};

use super::{EncError, Sink, ToEncErr, cont, written_tags};

#[derive(Default, LitParser)]
struct DecodedTopicConfig<'a> {
    deliveryGuarantee: Option<Sp<String>>,
    tags: Option<&'a ast::Expression<'a>>,
}

pub(super) fn run_topics(sink: &mut Sink) {
    for (class, ordered) in [("Topic", false), ("OrderedTopic", true)] {
        for r in constructors(sink.program, sink.semantic, class) {
            let r = cont!(sink, r);
            let config = r.config.unwrap_or_default();
            let delivery_guarantee = cont!(sink, delivery_guarantee(&config));
            let tags = cont!(sink, written_tags(config.tags));
            sink.push(
                ResourceKind::PubSubTopic,
                r.resource_name.clone(),
                &r.bind_name,
                r.expr.span,
                Resource::PubSubTopic(ir::Topic {
                    tags,
                    name: r.resource_name.take(),
                    delivery_guarantee,
                    ordered,
                }),
            );
        }
    }
}

fn constructors<'a>(
    program: &'a ast::Program<'a>,
    semantic: &Semantic<'a>,
    class: &str,
) -> Vec<Result<NamedClassResourceOptionalConfig<'a, DecodedTopicConfig<'a>>, EncError>> {
    let tracked = [("@encore.dev/sdk/pubsub", class)];
    iter_references(program, semantic, &TrackedNames::new(&tracked))
}

pub(in crate::ts) fn message_types<'a>(
    program: &'a ast::Program<'a>,
    semantic: &Semantic<'a>,
    docs: &DocComments,
) -> BTreeMap<String, Option<TypeExpr>> {
    let mut types = BTreeMap::new();
    for class in ["Topic", "OrderedTopic"] {
        for r in constructors(program, semantic, class).into_iter().flatten() {
            let Some(bind) = r.bind_name.name() else {
                continue;
            };
            let typ = r.expr.type_arguments.as_ref().and_then(|args| {
                let [arg] = args.params.as_slice() else {
                    return None;
                };
                Some(encore_tstypes::lower_type(arg, docs))
            });
            types.entry(bind).and_modify(|v| *v = None).or_insert(typ);
        }
    }
    types
}

fn delivery_guarantee(config: &DecodedTopicConfig) -> Result<ir::DeliveryGuarantee, EncError> {
    let Some(dg) = &config.deliveryGuarantee else {
        return Ok(ir::DeliveryGuarantee::AtLeastOnce);
    };
    match dg.as_str() {
        "at-least-once" => Ok(ir::DeliveryGuarantee::AtLeastOnce),
        "exactly-once" => Ok(ir::DeliveryGuarantee::ExactlyOnce),
        _ => Err(dg
            .span()
            .enc_err(ErrorCode::InvalidFieldValue, "invalid delivery guarantee")),
    }
}
