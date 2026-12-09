//! The wire protocol of Encore's service-to-service request auth: the
//! `x-encore-meta-*` headers a call carries ([`meta`]), Request Context
//! among them ([`reqctx`]), and the `ENCORE1-HMAC-SHA3-256` signature over
//! them ([`svcauth`]).
//!
//! The gateway links it to sign calls on its services' behalf, which hold no
//! keys, and to verify the calls it receives, and so does the signing
//! service (`encore_call_signing`), which signs and verifies them for gateway
//! programs, which hold none either. The signature is also produced
//! and checked by the old Encore.go runtime (`runtimes/go`), so a call either
//! can make must sign the same. `x-encore-service`, which only the gateway
//! sends, is hashed only when present.
//!
//! It also holds the MAC the Encore platform signs its requests with
//! ([`platform`]), which the gateway, or the signing service for a gateway
//! program, verifies.
//!
//! What a call's headers *mean* to the service receiving it — who the caller
//! is, its trace context — is for the service's own code to read.

mod encoreauth;
pub mod meta;
pub mod platform;
pub mod reqctx;
pub mod svcauth;

/// Whether `name`, lowercase, is an `x-encore-` header spelled with `_` for
/// any `-`, as `x_encore_meta_ctx_user` or `x-encore-meta_ctx-user` are.
///
/// No header of Encore's has a `_` in its name, but CGI, and WSGI after it,
/// give both spellings of a header one environ key
/// (`HTTP_X_ENCORE_META_CTX_USER`), so an app served through WSGI reads
/// such a header as the one Encore sends. Whoever sends it, it is not
/// Encore: a gateway removes it from every request it passes on.
pub fn is_underscored_encore_header(name: &str) -> bool {
    const PREFIX: &[u8] = b"x-encore-";
    let name = name.as_bytes();
    name.contains(&b'_')
        && name.len() >= PREFIX.len()
        && name
            .iter()
            .zip(PREFIX)
            .all(|(b, p)| b == p || (*b == b'_' && *p == b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_encore_header_spelled_with_underscores_is_told_apart() {
        for name in [
            "x_encore_meta_ctx_user",
            "x_encore-meta_ctx-user",
            "x-encore-meta-ctx_user",
            "x_encore_cron_execution",
            "x-encore_client-ip",
        ] {
            assert!(is_underscored_encore_header(name), "{name}");
        }
        for name in [
            "x-encore-meta-ctx-user",
            "x-encore-cron-execution",
            "x_encoreish",
            "x_custom_header",
            "x-encore",
        ] {
            assert!(!is_underscored_encore_header(name), "{name}");
        }
    }
}
