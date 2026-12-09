use encore_runtimecfg::pb::{self, telemetry_destination::Kind};
pub fn destination(rid: &str) -> pb::TelemetryDestination {
    pb::TelemetryDestination {
        rid: rid.into(),
        kind: Some(Kind::OtlpGrpc(pb::OtlpGrpc {
            endpoint: "http://127.0.0.1:4317".into(),
            ..Default::default()
        })),
    }
}
