//! The signing service (encore_gateway ADR 0002): signatures and
//! verifications of calls between containers, lent by the process that holds
//! the keys to the gateway programs that may not.
//!
//! A gateway program runs user code, and the keys that sign calls would let
//! any code holding them call any service as anyone. So the supervisor keeps
//! them, and serves `encore.runtime.signing.v1.CallSigning` on a unix socket
//! ([`server`]); a gateway program calls it ([`client`]) for each request it
//! sends to another container, and for each call another container, or
//! request the Encore platform, sends it on the external port it owns. A
//! signature covers only a call's metadata headers ([`metadata`]), and the
//! platform's MAC only a request's date, method, service, path and query, so
//! only those cross the socket: no request passes through the supervisor.
//!
//! The server signs exactly as the gateway in the supervisor signs its
//! services' calls: with the target's auth method from service discovery,
//! replacing any signature the call carried. What a gateway program may have
//! signed is narrower than what it asks for:
//!
//! - a **forwarded** request, a public request the gateway sends on to the
//!   service its route names, is signed only for a service on that gateway's
//!   routes, and names no caller;
//! - the gateway's **own** call, one its service's code makes, is signed for
//!   any service, and names the gateway's service as its caller
//!   ([`gateway_caller`]), whatever the program said.
//!
//! The program is identified by the kernel, as the peer process of its
//! connection, not by anything it sends ([`server`]).

pub mod client;
pub mod metadata;
pub mod methods;
mod peer;
pub mod server;

#[cfg(test)]
mod tests;

pub use client::{Call, Error, Signed, SigningClient};
pub use server::{Client, Clients, SigningServer};

/// A process and its ancestors, as the server walks them to find the gateway
/// program a peer is or descends from. A gateway program runs the same check
/// the other way, on the socket its supervisor's front connects to: it
/// trusts what the front tells it only from an ancestor of its own (ADR
/// 0002).
pub use encore_os::process::ancestry;

/// What checking a call from another container found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Signed with one of the deployment's methods, validly: the caller it
    /// names is vouched for.
    Verified,
    /// Not signed, where the deployment accepts `noop`. Only the network
    /// can vouch for the caller: a gateway that takes public requests
    /// handles it as a public one, and the edge of a container that takes
    /// none as the app's (gateway ADR 0007).
    Unsigned,
    /// Signed invalidly, or not signed where the deployment requires it;
    /// with why.
    Refused(String),
}

/// The caller a gateway's own call names: its service, `service`, as a
/// service's calls name it, `api:<service>.<endpoint>`.
///
/// A gateway with code is a service (parser ADR 0008), so its calls are a
/// service's, trusted as any service's calls are. It has no endpoints, so the
/// endpoint is one no app can declare, `__encore/gateway`, as v1's gateway
/// named itself `api:gateway.__encore/authhandler` calling an auth handler.
/// Not `gateway:<name>`: Encore runtimes read that as a public request a
/// gateway forwarded, which may not reach private endpoints.
pub fn gateway_caller(service: &str) -> String {
    format!("api:{service}.__encore/gateway")
}
