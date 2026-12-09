//! Generates the suite's messages with prost, and the service's server with
//! tonic, from `../../proto`, compiled with protox so that no protoc is
//! needed. The service is declared by hand rather than from the proto, for
//! Echo and Newer to answer bytes (`crate::RawCodec`) where the other
//! methods decode messages.

use std::path::Path;

fn main() {
    let proto = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../proto");
    println!("cargo:rerun-if-changed={}", proto.display());
    let fds = protox::compile(["conformance/v1/conformance.proto"], [&proto]).unwrap();
    prost_build::Config::new().compile_fds(fds).unwrap();

    let prost = "tonic_prost::ProstCodec";
    let raw = "crate::RawCodec";
    let method = |name: &str, route: &str, input: &str, output: &str, codec: &str| {
        tonic_build::manual::Method::builder()
            .name(name)
            .route_name(route)
            .input_type(input)
            .output_type(output)
            .codec_path(codec)
    };
    let service = tonic_build::manual::Service::builder()
        .name("Conformance")
        .package("conformance.v1")
        .method(method("echo", "Echo", "::bytes::Bytes", "::bytes::Bytes", raw).build())
        .method(method("newer", "Newer", "::bytes::Bytes", "::bytes::Bytes", raw).build())
        .method(method("inspect", "Inspect", "super::Empty", "super::Seen", prost).build())
        .method(method("fail", "Fail", "super::FailRequest", "super::Empty", prost).build())
        .method(
            method(
                "stall",
                "Stall",
                "super::StallRequest",
                "super::Empty",
                prost,
            )
            .build(),
        )
        .method(
            method(
                "count",
                "Count",
                "super::CountRequest",
                "super::Item",
                prost,
            )
            .server_streaming()
            .build(),
        )
        .method(
            method("sum", "Sum", "super::Item", "super::Item", prost)
                .client_streaming()
                .build(),
        )
        .method(
            method("chat", "Chat", "super::Item", "super::Item", prost)
                .client_streaming()
                .server_streaming()
                .build(),
        )
        .build();
    tonic_build::manual::Builder::new()
        .build_client(false)
        .compile(&[service]);
}
