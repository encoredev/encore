//! The container spec is baked into an image layer, so two builds of the same
//! app must encode it to the same bytes or the layer digest churns.

use encore_runtimecfg::pb::{ContainerSpec, Process, process};
use prost::Message;

fn spec_with_env(env: &[(&str, &str)]) -> ContainerSpec {
    ContainerSpec {
        version: 1,
        processes: vec![Process {
            id: "users".into(),
            command: vec!["/app/users".into()],
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            role: process::Role::Service.into(),
            ..Default::default()
        }],
        listen: None,
        metrics: Vec::new(),
        reqctx_fields: Vec::new(),
        app_configs: Vec::new(),
        gateways_with_code: Vec::new(),
        gateway_cors: Default::default(),
        gateway_paths: Default::default(),
        gateway_csrf: Default::default(),
        worker_subscriptions: Vec::new(),
        topics: Vec::new(),
    }
}

#[test]
fn encoding_does_not_depend_on_env_insertion_order() {
    // Enough entries that a hash-ordered map matching by chance is negligible.
    let keys: Vec<String> = (0..16).map(|i| format!("VAR_{i:02}")).collect();
    let forward: Vec<(&str, &str)> = keys.iter().map(|k| (k.as_str(), "v")).collect();
    let reverse: Vec<(&str, &str)> = forward.iter().rev().copied().collect();

    let forward = spec_with_env(&forward);
    let reverse = spec_with_env(&reverse);

    assert_eq!(forward.encode_to_vec(), reverse.encode_to_vec());
}
