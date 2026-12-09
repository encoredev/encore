use std::io::Result;
use std::path::PathBuf;

fn main() -> Result<()> {
    let protos = [
        // The parser metadata closure, used by the svcset evaluator and
        // (via `encore_lib::metapb`) by the run orchestrator in encore_cli.
        "../../proto/encore/parser/meta/v2/meta.proto",
        "../../proto/encore/parser/meta/v2/resource.proto",
        "../../proto/encore/parser/api/v1/api.proto",
        "../../proto/encore/parser/schema/v2/schema.proto",
        "../../proto/encore/parser/source/v1/source.proto",
        // What `encore build --metadata-out` writes beside the metadata.
        "../../proto/encore/build/v1/build.proto",
        // The policy model: what a policy's CEL expressions see of an app.
        "../../proto/encore/policy/v1/policy.proto",
        // The runtime config types are not generated here: `runtimepb`
        // re-exports `encore_runtimecfg`'s, so every v2 crate shares one set.
    ];

    // Watch the whole proto tree rather than just the roots above: this list
    // happens to be complete today, but protoc validates against imports too,
    // so any newly-added import would silently go unwatched — leaving a cached
    // build compiled against protos no longer on disk.
    // CI supplies the committed tree hash; local builds keep file watching.
    // Always track the variable so switching modes also invalidates the build.
    println!("cargo:rerun-if-env-changed=ENCORE_PROTO_HASH");
    let content_tracking = std::env::var("ENCORE_PROTO_HASH").is_ok_and(|hash| !hash.is_empty());
    if !content_tracking {
        println!("cargo:rerun-if-changed=../../proto");
    }

    // Emit a FileDescriptorSet alongside the generated types so consumers can
    // render the protos dynamically (e.g. `AppData` as protojson via
    // prost-reflect in `encore_cli`'s `debug meta`).
    let descriptor_path =
        PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR not set")).join("encore_fds.bin");
    tonic_prost_build::configure()
        .emit_rerun_if_changed(!content_tracking)
        .file_descriptor_set_path(&descriptor_path)
        // Parser-metadata and build-info map fields generate BTreeMap so
        // serialized metadata is deterministic (test mode fingerprints metadata
        // content; prost HashMaps serialize in arbitrary order).
        .btree_map(".encore.parser")
        .btree_map(".encore.build")
        .btree_map(".encore.policy")
        // Descriptor sets in metadata stay encoded, keeping the options
        // prost-types does not declare.
        .extern_path(
            ".google.protobuf.FileDescriptorSet",
            "::encore_runtimecfg::descriptor_set::EncodedDescriptorSet",
        )
        .compile_protos(&protos, &["../../proto/"])?;
    Ok(())
}
