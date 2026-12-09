//! The headers that cross the socket: a call's metadata.
//!
//! A call's signature covers its metadata headers and nothing else
//! (`encore_reqauth::svcauth`): `x-correlation-id`, `x-encore-service`,
//! `x-encore-gateway`, `x-encore-frontend`, and
//! the `x-encore-meta-*` headers but the signature's own, Request Context
//! among them. `traceparent` and `tracestate` are not covered, as anything on
//! the way may rewrite them, so they stay with the request.

use std::str::FromStr;

use encore_reqauth::meta::MetaKey;
use encore_reqauth::reqctx;
use encore_runtimecfg::signing::Header;
use http::{HeaderMap, HeaderName, HeaderValue};

/// Whether a call's signature covers the header `name`, lowercase.
pub fn is_signed(name: &str) -> bool {
    use MetaKey::*;
    match MetaKey::from_str(name) {
        // A relay's signature alone covers the client, host and relay ID, but
        // they cross with the rest, so the signing service verifies a relay
        // as the gateway does.
        Ok(
            XCorrelationId | Version | UserId | UserData | Caller | Callee | Service | Gateway
            | Frontend | ClientIp | ForwardedHost | RelayId,
        ) => true,
        Ok(
            TraceParent
            | TraceState
            | SvcAuthMethod
            | SvcAuthEncoreAuthHash
            | SvcAuthEncoreAuthDate,
        ) => false,
        Err(_) => reqctx::is_field_header(name),
    }
}

/// Whether the header `name`, lowercase, is part of a call's signature: the
/// method that made it, or what it made.
pub fn is_signature(name: &str) -> bool {
    matches!(
        MetaKey::from_str(name),
        Ok(MetaKey::SvcAuthMethod
            | MetaKey::SvcAuthEncoreAuthHash
            | MetaKey::SvcAuthEncoreAuthDate)
    )
}

/// Whether the header `name`, lowercase, is a call's metadata: covered by
/// its signature, or the signature itself.
pub fn is_metadata(name: &str) -> bool {
    is_signed(name) || is_signature(name)
}

/// The headers of `headers` that `keep` keeps, as they cross the socket.
pub(crate) fn to_wire(headers: &HeaderMap, keep: fn(&str) -> bool) -> Vec<Header> {
    headers
        .iter()
        .filter(|(name, _)| keep(name.as_str()))
        .map(|(name, value)| Header {
            name: name.as_str().to_string(),
            value: value.as_bytes().to_vec(),
        })
        .collect()
}

/// The headers of `wire` that `keep` keeps, refusing any that is not a valid
/// header, whether kept or not.
pub(crate) fn from_wire(wire: Vec<Header>, keep: fn(&str) -> bool) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();
    for Header { name, value } in wire {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| format!("{name:?} is not a header name"))?;
        let value = HeaderValue::from_bytes(&value)
            .map_err(|_| format!("the value of {name} is not a header value"))?;
        if keep(name.as_str()) {
            headers.append(name, value);
        }
    }
    Ok(headers)
}
