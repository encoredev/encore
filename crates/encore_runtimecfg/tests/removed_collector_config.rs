use encore_runtimecfg::pb;
use prost::Message;
use serde_json::json;

#[derive(Clone, PartialEq, Message)]
struct LegacyCollector {
    #[prost(string, tag = "1")]
    rid: String,
}

#[derive(Clone, PartialEq, Message)]
struct LegacyResources {
    #[prost(message, repeated, tag = "8")]
    trace_collectors: Vec<LegacyCollector>,
    #[prost(message, repeated, tag = "11")]
    frontends: Vec<pb::Frontend>,
}

#[derive(Clone, PartialEq, Message)]
struct LegacyDeployment {
    #[prost(string, tag = "1")]
    deploy_id: String,
    #[prost(string, repeated, tag = "12")]
    hosted_trace_collectors: Vec<String>,
}

#[test]
fn removed_collector_binary_fields_are_ignored_on_roundtrip() {
    let legacy = LegacyResources {
        trace_collectors: vec![LegacyCollector {
            rid: "old-collector".into(),
        }],
        frontends: vec![pb::Frontend {
            rid: "frontend".into(),
            encore_name: "web".into(),
            origins: vec!["https://example.com".into()],
            service: String::new(),
        }],
    };
    let decoded = pb::infrastructure::Resources::decode(legacy.encode_to_vec().as_slice()).unwrap();
    assert_eq!(decoded.frontends, legacy.frontends);
    let reencoded = LegacyResources::decode(decoded.encode_to_vec().as_slice()).unwrap();
    assert!(reencoded.trace_collectors.is_empty());
    assert_eq!(reencoded.frontends, legacy.frontends);
}

#[test]
fn removed_hosted_collector_binary_fields_are_ignored_on_roundtrip() {
    let legacy = LegacyDeployment {
        deploy_id: "deploy".into(),
        hosted_trace_collectors: vec!["old-collector".into()],
    };
    let decoded = pb::Deployment::decode(legacy.encode_to_vec().as_slice()).unwrap();
    assert_eq!(decoded.deploy_id, legacy.deploy_id);
    let reencoded = LegacyDeployment::decode(decoded.encode_to_vec().as_slice()).unwrap();
    assert!(reencoded.hosted_trace_collectors.is_empty());
    assert_eq!(reencoded.deploy_id, legacy.deploy_id);
}

#[test]
fn removed_collector_json_fields_are_rejected_even_when_empty() {
    for value in [json!([]), json!([{"rid": "old-collector"}])] {
        let error = serde_json::from_value::<pb::infrastructure::Resources>(
            json!({"trace_collectors": value}),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("unknown field `trace_collectors`")
        );
    }
}

#[test]
fn removed_hosted_collector_json_fields_are_rejected_even_when_empty() {
    for value in [json!([]), json!(["old-collector"])] {
        let error =
            serde_json::from_value::<pb::Deployment>(json!({"hosted_trace_collectors": value}))
                .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("unknown field `hosted_trace_collectors`")
        );
    }
}
