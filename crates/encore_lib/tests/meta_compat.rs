//! The app metadata is read by the platform from the builds of every
//! release, so a message keeps its fields' numbers: what an earlier release
//! wrote is read as it meant. Each test here encodes a message as a released
//! schema has it, and decodes it with today's.

use encore_lib::metapb;
use prost::Message;

/// `GatewayCORS` as v2 released it (gateway ADR 0005): fields 1-8.
#[derive(Clone, PartialEq, Message)]
struct ReleasedGatewayCors {
    #[prost(bool, tag = "1")]
    debug: bool,
    #[prost(string, repeated, tag = "2")]
    allow_headers: Vec<String>,
    #[prost(string, repeated, tag = "3")]
    expose_headers: Vec<String>,
    #[prost(string, repeated, tag = "4")]
    allow_origins_without_credentials: Vec<String>,
    #[prost(string, repeated, tag = "5")]
    allow_origins_with_credentials: Vec<String>,
    #[prost(string, repeated, tag = "6")]
    static_allowed_headers: Vec<String>,
    #[prost(string, repeated, tag = "7")]
    static_exposed_headers: Vec<String>,
    #[prost(bool, tag = "8")]
    unsafe_allow_all_origins_with_credentials: bool,
}

#[test]
// Reads what a released build wrote, deprecated fields included.
#[allow(deprecated)]
fn gateway_cors_of_a_released_build_reads_as_it_was_written() {
    let released = ReleasedGatewayCors {
        debug: true,
        allow_headers: vec!["x-allow".into()],
        expose_headers: vec!["x-expose".into()],
        allow_origins_without_credentials: vec!["https://any.example.com".into()],
        allow_origins_with_credentials: vec!["https://app.example.com".into()],
        static_allowed_headers: vec!["x-static-allow".into()],
        static_exposed_headers: vec!["x-static-expose".into()],
        unsafe_allow_all_origins_with_credentials: true,
    };
    let read = metapb::GatewayCors::decode(released.encode_to_vec().as_slice()).unwrap();
    assert!(read.debug);
    assert_eq!(read.allow_headers, ["x-allow"]);
    assert_eq!(read.expose_headers, ["x-expose"]);
    assert_eq!(
        read.allow_origins_without_credentials,
        ["https://any.example.com"]
    );
    assert_eq!(
        read.allow_origins_with_credentials,
        ["https://app.example.com"]
    );
    assert_eq!(read.static_allowed_headers, ["x-static-allow"]);
    assert_eq!(read.static_exposed_headers, ["x-static-expose"]);
    assert!(read.unsafe_allow_all_origins_with_credentials);
    // What a released build never said reads as its default.
    assert!(!read.disabled);

    // And what today's writes, a released reader reads the same.
    let today = metapb::GatewayCors {
        debug: true,
        allow_origins_with_credentials: vec!["https://app.example.com".into()],
        disabled: true,
        ..Default::default()
    };
    let old = ReleasedGatewayCors::decode(today.encode_to_vec().as_slice()).unwrap();
    assert!(old.debug);
    assert_eq!(
        old.allow_origins_with_credentials,
        ["https://app.example.com"]
    );
    assert!(!old.unsafe_allow_all_origins_with_credentials);
}
