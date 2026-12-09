//! Authentication supplies a verified tenant and versioned export policy.

use async_trait::async_trait;
use http::HeaderMap;

use crate::ExportPolicy;
use crate::tenant::TenantId;

/// A verified tenant and its verified export policy.
#[derive(Debug, Clone, PartialEq)]
pub struct Admission {
    pub tenant: TenantId,
    pub policy: ExportPolicy,
}

/// Why an export request is refused. Variants map directly to their gRPC status codes.
/// Resolver messages are sent to clients unchanged: use generic, credential-free text.
/// Never include request headers, endpoint values or generated protobuf Debug.
/// Destination-factory messages are instead redacted by the library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejection {
    /// Without valid credentials.
    Unauthenticated(String),
    /// Credentials that may not export here.
    PermissionDenied(String),
    /// Undecidable for now, e.g. the resolver's credential source is
    /// unreachable. Clients retry.
    Unavailable(String),
}

impl From<Rejection> for tonic::Status {
    fn from(rejection: Rejection) -> Self {
        match rejection {
            Rejection::Unauthenticated(msg) => tonic::Status::unauthenticated(msg),
            Rejection::PermissionDenied(msg) => tonic::Status::permission_denied(msg),
            Rejection::Unavailable(msg) => tonic::Status::unavailable(msg),
        }
    }
}

/// Verifies a request and supplies its tenant and authenticated policy.
/// Borrows gRPC headers once per request. Destination authorization/allowlisting belongs to the resolver; endpoint
/// syntax checks do not authorize SSRF targets. Resolvers must also authorize
/// credential sources and process identity use when host credentials are enabled.
/// Incoming headers are never retained.
#[async_trait]
pub trait AdmissionResolver: Send + Sync + 'static {
    async fn resolve(&self, request: &HeaderMap) -> Result<Admission, Rejection>;

    /// Supplies a verified outbound bearer for a fixed collector.
    #[cfg(feature = "binary")]
    async fn resolve_with_bearer(
        &self,
        request: &HeaderMap,
    ) -> Result<
        (
            Admission,
            Option<tonic::metadata::MetadataValue<tonic::metadata::Ascii>>,
        ),
        Rejection,
    > {
        self.resolve(request)
            .await
            .map(|admission| (admission, None))
    }

    /// The last value marks an unrevisioned fallback that cannot replace a verified policy.
    #[cfg(feature = "binary")]
    async fn resolve_with_policy(
        &self,
        request: &HeaderMap,
    ) -> Result<
        (
            Admission,
            Option<tonic::metadata::MetadataValue<tonic::metadata::Ascii>>,
            bool,
        ),
        Rejection,
    > {
        self.resolve_with_bearer(request)
            .await
            .map(|(admission, bearer)| (admission, bearer, false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejections_map_to_grpc_codes() {
        let code = |r: Rejection| tonic::Status::from(r).code();
        assert_eq!(
            code(Rejection::Unauthenticated("x".into())),
            tonic::Code::Unauthenticated
        );
        assert_eq!(
            code(Rejection::PermissionDenied("x".into())),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            code(Rejection::Unavailable("x".into())),
            tonic::Code::Unavailable
        );
    }
}
