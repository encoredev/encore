//! The policy model's generated types and descriptors: what a CEL evaluator
//! type-checks policies against.

use encore_lib::policypb;
use prost::Message;

/// The descriptor set ships the policy package, with the messages and enums
/// policies name.
#[test]
fn the_descriptor_set_holds_the_policy_model() {
    let fds = prost_types::FileDescriptorSet::decode(encore_lib::FILE_DESCRIPTOR_SET).unwrap();
    let file = fds
        .file
        .iter()
        .find(|f| f.package() == "encore.policy.v1")
        .expect("the policy package");
    let messages: Vec<&str> = file.message_type.iter().map(|m| m.name()).collect();
    for name in [
        "App",
        "Domain",
        "Service",
        "Frontend",
        "Gateway",
        "Resource",
        "Endpoint",
        "Crossing",
        "ResourceLink",
        "ServiceLink",
        "SubscriptionLink",
        "ExposureLink",
        "Policy",
    ] {
        assert!(messages.contains(&name), "{name} in {messages:?}");
    }
    let enums: Vec<&str> = file.enum_type.iter().map(|e| e.name()).collect();
    assert_eq!(enums, ["Access", "Operation"]);
}

/// A link carries its ends and its crossing whole, and survives encoding.
#[test]
fn a_link_round_trips() {
    let root = policypb::Domain {
        ancestry: vec![String::new()],
        ..Default::default()
    };
    let billing = policypb::Domain {
        id: "billing".into(),
        name: "billing".into(),
        parent: Some(String::new()),
        ancestry: vec![String::new(), "billing".into()],
        depth: 1,
        tags: [("data".to_string(), "pci".to_string())].into(),
        ..Default::default()
    };
    let link = policypb::ResourceLink {
        service: Some(policypb::Service {
            name: "reports".into(),
            domain: Some(root.clone()),
            ..Default::default()
        }),
        resource: Some(policypb::Resource {
            id: "postgres_database:ledger".into(),
            kind: policypb::resource::Kind::PostgresDatabase as i32,
            name: "ledger".into(),
            domain: Some(billing.clone()),
            details: Some(policypb::resource::Details::PostgresDatabase(
                policypb::resource::PostgresDatabase {},
            )),
            ..Default::default()
        }),
        operations: vec![policypb::Operation::PostgresRead as i32],
        access: policypb::Access::Read as i32,
        crossing: Some(policypb::Crossing {
            common: Some(root),
            exits: vec![],
            enters: vec![billing],
        }),
        ..Default::default()
    };
    let decoded = policypb::ResourceLink::decode(link.encode_to_vec().as_slice()).unwrap();
    assert_eq!(decoded, link);
}
