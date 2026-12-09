//! Gateway Client generation: one TypeScript file per gateway, covering
//! exactly the gateway's exposed surface, namespaced per service.
//!
//! Unlike the self-contained service-to-service clients, the emitted file
//! builds on `@encore.dev/frontend` (the frontend SDK): the base-URL check
//! (the client's required `baseURL` option), the shared `CallClient` request
//! core (headers, per-request auth hook, `APIError`), and the streaming
//! primitives. See encore_parser ADR 0018.
//!
//! A system test suite's client ([`GatewayClientRequest::system_test`]) is
//! the same file with one more default, from `@encore.dev/sdk/testing`: its
//! base URL is the gateway's in the test session, and its requests carry the
//! test they are made for, so it needs no options.
//!
//! Exposure is the caller's: it passes only what the gateway exposes, at the
//! paths the gateway takes it at (the parser's gateway surface, from the
//! app's expose rules): OpenAPI documents with only those operations, the
//! GraphQL entries exposed, at their paths, and per gRPC entry the methods.
//! A service with nothing left is omitted; a gateway with no exposed
//! endpoints yields no files.

mod ts;

use crate::{Error, GeneratedClient, SpecInput};

/// The input to [`generate_gateway_client`]: a gateway and, per service,
/// the declared API specs in their native forms.
pub struct GatewayClientRequest<'a> {
    /// The gateway's name, e.g. `"api"`. Names the generated file, and the
    /// gateway its base URL is configured for.
    pub gateway: &'a str,
    /// Whether the client is a system test suite's, whose tests run against
    /// the app's test session: with no `baseURL` option it calls the
    /// gateway there, and each request carries the test it is made for,
    /// whatever the client's own headers say of that.
    pub system_test: bool,
    /// The app's services and their specs. Services with nothing exposed on
    /// the gateway cost nothing; order is irrelevant (output is sorted).
    pub services: Vec<GatewayService<'a>>,
}

/// One service's API specs, as the gateway exposes them.
pub struct GatewayService<'a> {
    pub name: &'a str,
    /// The service's specs exposed on the gateway, in declaration order.
    pub specs: Vec<GatewaySpec<'a>>,
}

/// One spec of a service, as the gateway exposes it.
pub struct GatewaySpec<'a> {
    /// An OpenAPI document with only the operations exposed, under the
    /// paths the gateway takes them at; a GraphQL entry at its path there.
    pub input: SpecInput<'a>,
    /// For a gRPC entry, the methods exposed, by fully-qualified name
    /// (`shop.v1.ProductService.List`). `None`: every method of its
    /// services.
    pub grpc_methods: Option<&'a [String]>,
}

impl<'a> From<SpecInput<'a>> for GatewaySpec<'a> {
    fn from(input: SpecInput<'a>) -> Self {
        GatewaySpec {
            input,
            grpc_methods: None,
        }
    }
}

/// Generates the gateway's TypeScript client, with no protoc plugin to run.
/// Returns no files when nothing is exposed on the gateway.
pub fn generate_gateway_client(req: &GatewayClientRequest<'_>) -> Result<GeneratedClient, Error> {
    generate_gateway_client_with(req, &crate::plugin::NoPlugins)
}

/// Generates the gateway's TypeScript client, running the protoc plugins its
/// generator needs with `plugins`. Returns no files when nothing is exposed
/// on the gateway.
pub fn generate_gateway_client_with(
    req: &GatewayClientRequest<'_>,
    plugins: &dyn crate::plugin::Plugins,
) -> Result<GeneratedClient, Error> {
    ts::generate(req, plugins)
}
