use crate::Lang;

/// An error produced by client generation.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The OpenAPI document failed to parse, or violates an invariant the
    /// parser is supposed to have enforced (canonical JSON, 3.x, no external
    /// refs, identifier operationIds).
    #[error("invalid OpenAPI document: {0}")]
    InvalidOpenApi(String),
    /// The GraphQL SDL document failed to parse or has no Query type.
    #[error("invalid GraphQL schema: {0}")]
    InvalidGraphQl(String),
    /// The compiled `google.protobuf.FileDescriptorSet` failed to decode.
    #[error("invalid protobuf descriptor set: {0}")]
    InvalidDescriptorSet(String),
    /// A requested gRPC service is not defined in the descriptor set.
    #[error("gRPC service {0:?} not found in the descriptor set")]
    UnknownGrpcService(String),
    /// The requested client library doesn't exist for the target language
    /// (e.g. Connect for Rust, tonic for Go).
    #[error("{library} is not a supported {spec} client library for {lang}")]
    UnsupportedLibrary {
        lang: Lang,
        /// The spec kind, e.g. "gRPC".
        spec: &'static str,
        /// The library's display name.
        library: &'static str,
    },
    /// The spec uses a feature the generator cannot express in the target
    /// language yet.
    #[error("cannot generate a {lang} client: {reason}")]
    Unsupported { lang: Lang, reason: String },
    /// Two of a service's exposed endpoints (across its specs) map to the
    /// same member name on the service's gateway-client namespace.
    #[error(
        "service {service:?}: exposed endpoints collide on client member {member:?}; rename one of the operations"
    )]
    GatewayMemberCollision { service: String, member: String },
    /// A gateway-client failure attributed to one service's specs, so
    /// callers can anchor the diagnostic target-side.
    #[error("service {service:?}: {source}")]
    GatewayService {
        service: String,
        #[source]
        source: Box<Error>,
    },
    /// A protoc plugin a generator ran failed, or could not be run (see
    /// [`crate::plugin`]).
    #[error("{plugin}: {message}")]
    Plugin {
        plugin: crate::plugin::Plugin,
        message: String,
    },
    /// An internal code-generation failure (e.g. the in-process prost/tonic
    /// build for Rust gRPC clients).
    #[error("code generation failed: {0}")]
    Codegen(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
