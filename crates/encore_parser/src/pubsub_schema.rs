//! Compile Pub/Sub body recording rules from the topic's metadata.

use encore_lib::{metapb, runtimepb};

use crate::schema_redaction::json_rules;

/// Returns no rule for payload formats or schema constructs we cannot scrub.
pub fn redaction(topic: &metapb::PubSubTopic) -> Option<runtimepb::RedactionRules> {
    let metapb::pub_sub_topic::Payload::Json(schema) = topic.payload.as_ref()? else {
        return None;
    };
    Some(runtimepb::RedactionRules {
        rules: Some(runtimepb::redaction_rules::Rules::Json(json_rules(schema)?)),
    })
}
