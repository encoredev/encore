//! Instrumentation scopes specified in `semconv/model/`.

pub const RUNTIME: &str = "encore.runtime";
pub const SDK: &str = "encore.sdk";
pub const GATEWAY_EDGE: &str = "encore.gateway.edge";
/// Gateway scope used in older traces.
pub const GATEWAY_LEGACY: &str = "encore-gateway";
pub const GATEWAY_MIDDLEWARE: &str = "encore.gateway.middleware";
pub const PLATFORM_GATEWAY: &str = "encore.platform.gateway";
pub const PLATFORM_SUPERVISOR: &str = "encore.platform.supervisor";
pub const PLATFORM_INFRA_PROXY: &str = "encore.platform.infra_proxy";

/// Gateway request and forwarding scopes, excluding application middleware.
pub fn is_gateway_hop(scope: &str) -> bool {
    matches!(scope, GATEWAY_EDGE | PLATFORM_GATEWAY | GATEWAY_LEGACY)
}

/// Runtime and SDK scopes, including the legacy SDK name.
pub fn is_runtime(scope: &str) -> bool {
    matches!(scope, RUNTIME | SDK | "encore")
}
