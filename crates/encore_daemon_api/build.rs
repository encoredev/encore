//! Generates the buffa message types and the ConnectRPC service traits and
//! clients for the daemon's API (`encore.daemon.v3`) and the OTLP types it
//! serves.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Watch the whole proto tree, so an edit to any of these — or to anything
    // they import — reruns codegen instead of leaving a cached build compiled
    // against protos no longer on disk.
    // CI supplies the committed tree hash; local builds keep file watching.
    // Always track the variable so switching modes also invalidates the build.
    println!("cargo:rerun-if-env-changed=ENCORE_PROTO_HASH");
    let content_tracking = std::env::var("ENCORE_PROTO_HASH").is_ok_and(|hash| !hash.is_empty());
    if !content_tracking {
        println!("cargo:rerun-if-changed=../../proto");
    }

    connectrpc_build::Config::new()
        .emit_rerun_directives(!content_tracking)
        .files(&[
            "../../proto/encore/daemon/v3/common.proto",
            "../../proto/encore/daemon/v3/host.proto",
            "../../proto/encore/daemon/v3/apps.proto",
            "../../proto/encore/daemon/v3/workspaces.proto",
            "../../proto/encore/daemon/v3/sessions.proto",
            "../../proto/encore/daemon/v3/telemetry.proto",
            "../../proto/encore/daemon/v3/postgres.proto",
            "../../proto/encore/daemon/v3/clickhouse.proto",
            "../../proto/encore/daemon/v3/objects.proto",
            "../../proto/encore/daemon/v3/pubsub.proto",
            "../../proto/encore/daemon/v3/redis.proto",
            "../../proto/encore/daemon/v3/namespaces.proto",
            "../../proto/encore/daemon/v3/secrets.proto",
            "../../proto/encore/daemon/v3/configs.proto",
            "../../proto/encore/daemon/v3/policies.proto",
            "../../proto/encore/daemon/v3/jobs.proto",
            "../../proto/encore/daemon/v3/builds.proto",
            "../../proto/encore/daemon/v3/mcp.proto",
            "../../proto/encore/daemon/v3/product_telemetry.proto",
            "../../proto/encore/daemon/v3/migrations.proto",
            "../../proto/encore/daemon/v3/components.proto",
            "../../proto/encore/daemon/v3/bug_reports.proto",
            "../../proto/encore/daemon/v3/cors.proto",
            // OTLP: the trace types Telemetry.GetTrace serves, and the export
            // requests the daemon keeps them encoded as.
            "../../proto/opentelemetry/proto/common/v1/common.proto",
            "../../proto/opentelemetry/proto/resource/v1/resource.proto",
            "../../proto/opentelemetry/proto/trace/v1/trace.proto",
            "../../proto/opentelemetry/proto/logs/v1/logs.proto",
            "../../proto/opentelemetry/proto/collector/trace/v1/trace_service.proto",
            "../../proto/opentelemetry/proto/collector/logs/v1/logs_service.proto",
        ])
        .includes(&["../../proto"])
        // A root manifest that nests every generated package into a module
        // tree, so cross-package references resolve. Included via
        // `connectrpc::include_generated!()`.
        .include_file("_connectrpc.rs")
        .compile()?;
    Ok(())
}
