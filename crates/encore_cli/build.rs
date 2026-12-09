use std::io::Result;

fn main() -> Result<()> {
    // The SDK core's gRPC service, and the daemon's own messages beside it.
    // The service imports the parser/runtime protos (for the TestOrchestration
    // messages); `extern_path` points those references at the types
    // `encore_lib` already generates, so they are not regenerated here and the
    // daemon shares `encore_lib`'s `RuntimeConfig`/`AppData` types.
    let protos = [
        "../../proto/encore/daemon/v2/daemon.proto",
        "../../proto/encore/daemon/v2/internal.proto",
    ];

    // Watch the whole proto tree, not just daemon.proto. The imports are
    // extern_path'd so they are not regenerated here, but protoc still
    // validates daemon.proto against them — a removed message has to fail the
    // build rather than be masked by a stale cache.
    // CI supplies the committed tree hash; local builds keep file watching.
    // Always track the variable so switching modes also invalidates the build.
    println!("cargo:rerun-if-env-changed=ENCORE_PROTO_HASH");
    let content_tracking = std::env::var("ENCORE_PROTO_HASH").is_ok_and(|hash| !hash.is_empty());
    if !content_tracking {
        println!("cargo:rerun-if-changed=../../proto");
    }

    tonic_prost_build::configure()
        .emit_rerun_if_changed(!content_tracking)
        .extern_path(
            ".encore.runtime.v1",
            "::encore_lib::proto::encore::runtime::v1",
        )
        .extern_path(
            ".encore.parser.meta.v2",
            "::encore_lib::proto::encore::parser::meta::v2",
        )
        .extern_path(
            ".encore.parser.api.v1",
            "::encore_lib::proto::encore::parser::api::v1",
        )
        .extern_path(
            ".encore.parser.schema.v2",
            "::encore_lib::proto::encore::parser::schema::v2",
        )
        .extern_path(
            ".encore.parser.source.v1",
            "::encore_lib::proto::encore::parser::source::v1",
        )
        .compile_protos(&protos, &["../../proto/"])?;
    Ok(())
}
