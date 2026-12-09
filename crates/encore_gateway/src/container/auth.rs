//! Signing and verifying calls between containers.
//!
//! Services in a container hold no signing keys: their slices say `noop`. The
//! gateway verifies each call arriving from another container against the
//! deployment's auth methods, and signs each request it sends to another
//! container with that service's method, from service discovery. It uses
//! `encore_reqauth`, the protocol and code the SDK signs with. Its signatures
//! also cover `x-encore-service`, so a captured call cannot be redirected to
//! another service.
//!
//! `noop` signs nothing, so only the network can vouch for a caller. Where
//! the deployment accepts it, a call that is not signed is let in: as the
//! app's, with the identity it claims, where the public does not reach the
//! container, and as a public request, without it, where it does (ADR 0007).
//!
//! A gateway program holds no keys (ADR 0002): its gateway has the
//! supervisor's signing service sign and verify for it ([`Signing::Service`]),
//! with the same methods, over a unix socket. Only a call's metadata crosses
//! it.
//!
//! Requests from the Encore platform carry its MAC in `x-encore-auth`
//! ([`encore_reqauth::platform`]), checked with the platform's keys, which
//! only the supervisor holds: here, in its edge, or by its signing service
//! for a gateway program on the external port, as calls are. Only what the
//! MAC covers crosses the socket. Services see one verified as a call whose
//! caller is the platform.

use std::time::SystemTime;

use encore_call_signing::{Call, SigningClient, methods};
use encore_reqauth::meta::MetaKey;
use encore_reqauth::platform;
use encore_reqauth::svcauth::{self, ServiceAuthMethod};
use encore_runtime_proxy::SERVICE_HEADER;
use pingora::ErrorType;
use pingora::http::RequestHeader;

/// How methods, and the platform's keys, are read from the runtime config,
/// and which methods accept unsigned calls: shared with the signing service
/// (ADR 0002), so that what a gateway program has signed and verified there is
/// what the gateway signs and verifies here.
pub(crate) use methods::{Method, accepts_unsigned, method, platform_keys};

/// The name of the method that neither signs nor checks, as calls carry it.
const NOOP: &str = "noop";

/// The MAC `req`, which carries `x-encore-auth`, says the platform signed it
/// with, and what the MAC covers.
fn platform_signed(req: &RequestHeader) -> Result<(&str, platform::Signed<'_>), String> {
    let header = |name: &str| req.headers.get(name).and_then(|v| v.to_str().ok());
    let mac = header(platform::AUTH_HEADER)
        .ok_or_else(|| format!("{} is not ascii", platform::AUTH_HEADER))?;
    let signed = platform::Signed {
        date: header(http::header::DATE.as_str()).unwrap_or_default(),
        method: req.method.as_str(),
        service: header(SERVICE_HEADER),
        path: req.uri.path(),
        query: req.uri.query(),
    };
    Ok((mac, signed))
}

/// Names the platform as the caller of `req`, a request from it the gateway
/// verified.
pub(crate) fn mark_platform(req: &mut RequestHeader) -> pingora::Result<()> {
    req.insert_header(MetaKey::Caller.header_key(), platform::CALLER)?;
    Ok(())
}

/// Removes the caller of `req` when it names the platform, which only a
/// gateway that verified the platform's signature does ([`mark_platform`]).
pub(crate) fn strip_platform_caller(req: &mut RequestHeader) {
    let names_platform = req
        .headers
        .get_all(MetaKey::Caller.header_key())
        .iter()
        .any(|v| v.as_bytes().trim_ascii() == platform::CALLER.as_bytes());
    if names_platform {
        req.remove_header(MetaKey::Caller.header_key());
    }
}

/// What checking a call from another container found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Signed with one of the deployment's methods, validly: the caller it
    /// names is vouched for.
    Verified,
    /// Not signed, where the deployment accepts `noop`. Only the network
    /// can vouch for the caller: whether it does is the container's to say
    /// ([`Tables::takes_public_requests`](super::Tables)).
    Unsigned,
}

/// Who signs and verifies the calls between containers a gateway sends and
/// takes.
pub(crate) enum Signing {
    /// The gateway, with the keys its slice holds
    /// ([`Tables::inbound`](super::Tables), and each service's signer): the
    /// supervisor's edge.
    Keys,
    /// The supervisor's signing service, for a gateway program, whose slice
    /// holds no keys. It signs a public request the gateway forwards only
    /// for a service on the gateway's routes.
    Service(Box<SigningClient>),
}

impl Signing {
    /// Checks a call from another container: against `inbound` with the
    /// keys, or by the signing service. A call the signing service cannot be
    /// asked about is refused, and logged: a gateway that cannot check a
    /// call lets in none.
    pub(crate) async fn verify(
        &self,
        inbound: &[Method],
        req: &RequestHeader,
    ) -> Result<Verdict, String> {
        let client = match self {
            Signing::Keys => return verify(inbound, req, SystemTime::now()),
            Signing::Service(client) => client,
        };
        match client.verify(&req.headers).await {
            Ok(encore_call_signing::Verdict::Verified) => Ok(Verdict::Verified),
            Ok(encore_call_signing::Verdict::Unsigned) => Ok(Verdict::Unsigned),
            Ok(encore_call_signing::Verdict::Refused(reason)) => Err(reason),
            Err(err) => {
                tracing::error!("a call from another container could not be checked: {err}");
                Err(format!("the signing service could not check it: {err}"))
            }
        }
    }

    /// Checks `req`, which carries `x-encore-auth`, as a request from the
    /// platform: with `keys`, the platform's, or by the signing service. One
    /// the signing service cannot be asked about is refused, and logged: a
    /// gateway that cannot check a request lets in none.
    pub(crate) async fn verify_platform(
        &self,
        keys: &[svcauth::EncoreAuthKey],
        req: &RequestHeader,
    ) -> Result<(), String> {
        let (mac, signed) = platform_signed(req)?;
        match self {
            Signing::Keys => methods::verify_platform(keys, mac, &signed, SystemTime::now()),
            Signing::Service(client) => match client.verify_platform(mac, &signed).await {
                Ok(verdict) => verdict,
                Err(err) => {
                    tracing::error!("a request from the platform could not be checked: {err}");
                    Err(format!("the signing service could not check it: {err}"))
                }
            },
        }
    }

    /// How a request for `service` in another container is signed: with
    /// its method from `signers` (its service discovery entry's), or by the
    /// signing service.
    pub(crate) fn signer(
        &self,
        signers: &std::collections::HashMap<String, Method>,
        service: &str,
    ) -> pingora::Result<Signer> {
        match self {
            Signing::Service(client) => Ok(Signer::Service(client.as_ref().clone())),
            Signing::Keys => match signers.get(service) {
                Some(method) => Ok(Signer::Key(method.clone())),
                None => Err(pingora::Error::explain(
                    ErrorType::InternalError,
                    format!(
                        "calls to {service} cannot be signed: its service discovery entry's \
                         auth method is unusable"
                    ),
                )),
            },
        }
    }
}

/// How a request for a service in another container is signed.
#[derive(Clone)]
pub(crate) enum Signer {
    /// With this method, whose keys the gateway holds.
    Key(Method),
    /// By the signing service, as a public request the gateway forwards.
    Service(SigningClient),
}

impl std::fmt::Debug for Signer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Signer::Key(method) => write!(f, "Key({})", method.name()),
            Signer::Service(client) => write!(f, "Service({})", client.socket().display()),
        }
    }
}

impl Signer {
    /// Signs `req`, for `service`, replacing any signature it carried.
    ///
    /// By the signing service, the signed metadata replaces every metadata
    /// header `req` carried. One that cannot be reached fails the request as
    /// unavailable; one that refuses, as an internal error: the gateway
    /// forwards only what its routes allow, so a refusal means the
    /// supervisor and the program disagree about them. Either is logged,
    /// with why, which the client is not told.
    pub(crate) async fn sign(&self, service: &str, req: &mut RequestHeader) -> pingora::Result<()> {
        let client = match self {
            Signer::Key(method) => return sign(method.as_ref(), req),
            Signer::Service(client) => client,
        };
        let signed = client
            .sign(Call::Forwarded { service }, &req.headers)
            .await
            .and_then(|signed| signed.apply_to_request(req));
        let err = match signed {
            Ok(()) => return Ok(()),
            Err(err) => err,
        };
        tracing::error!(
            service,
            "a request for another container could not be signed: {err}"
        );
        let (status, message) = match err {
            encore_call_signing::Error::Unreachable { .. } => {
                (503, "the service is currently unavailable")
            }
            _ => (500, "an internal error occurred"),
        };
        Err(pingora::Error::explain(
            ErrorType::HTTPStatus(status),
            message,
        ))
    }
}

/// Checks a call from another container against the deployment's methods,
/// saying why it is refused, as the signing service checks one for a
/// gateway program ([`methods::verify`]).
pub(crate) fn verify(
    inbound: &[Method],
    req: &RequestHeader,
    now: SystemTime,
) -> Result<Verdict, String> {
    match methods::verify(inbound, req, now) {
        encore_call_signing::Verdict::Verified => Ok(Verdict::Verified),
        encore_call_signing::Verdict::Unsigned => Ok(Verdict::Unsigned),
        encore_call_signing::Verdict::Refused(reason) => Err(reason),
    }
}

/// Signs `req` for another container with `method`, replacing any signature
/// it carried, so a relayed call is signed afresh rather than replayed.
pub(crate) fn sign(method: &dyn ServiceAuthMethod, req: &mut RequestHeader) -> pingora::Result<()> {
    strip_signature(req);
    method.sign(req, SystemTime::now()).map_err(|err| {
        pingora::Error::explain(
            ErrorType::InternalError,
            format!("signing the call for the next hop: {err:#}"),
        )
    })?;
    req.insert_header(MetaKey::SvcAuthMethod.header_key(), method.name())?;
    Ok(())
}

/// Marks a call the gateway took as the app's, verified or not, or a request
/// from the platform it verified, for a service in this container: a
/// signature, of no use past the gateway, is removed, and it names `noop`,
/// the one method a service's slice gives it, since the service verifies
/// nothing itself.
pub(crate) fn mark_for_service(req: &mut RequestHeader) -> pingora::Result<()> {
    strip_signature(req);
    req.insert_header(MetaKey::SvcAuthMethod.header_key(), NOOP)?;
    Ok(())
}

/// Removes a call's signature, keeping the identity it vouched for.
fn strip_signature(req: &mut RequestHeader) {
    for key in [
        MetaKey::SvcAuthEncoreAuthHash,
        MetaKey::SvcAuthEncoreAuthDate,
    ] {
        req.remove_header(key.header_key());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_reqauth::meta::MetaMap;
    use encore_runtimecfg::pb;
    use pb::secret_data::{Encoding, Source};
    use pb::service_auth::{AuthMethod, EncoreAuth, NoopAuth};

    fn env() -> pb::Environment {
        pb::Environment {
            app_slug: "app".into(),
            env_name: "prod".into(),
            ..Default::default()
        }
    }

    fn keyed(id: u32, key: &[u8]) -> pb::ServiceAuth {
        pb::ServiceAuth {
            auth_method: Some(AuthMethod::EncoreAuth(EncoreAuth {
                auth_keys: vec![pb::EncoreAuthKey {
                    id,
                    data: Some(pb::SecretData {
                        source: Some(Source::Embedded(key.to_vec())),
                        sub_path: None,
                        encoding: Encoding::None as i32,
                    }),
                }],
            })),
        }
    }

    fn noop() -> pb::ServiceAuth {
        pb::ServiceAuth {
            auth_method: Some(AuthMethod::Noop(NoopAuth {})),
        }
    }

    fn built(auth: &pb::ServiceAuth) -> Method {
        method(&env(), auth, &mut Vec::new()).expect("usable")
    }

    fn call() -> RequestHeader {
        let mut req = RequestHeader::build("GET", b"/users/1", None).unwrap();
        req.insert_header("x-encore-meta-version", "1").unwrap();
        req.insert_header("x-encore-meta-caller", "api:billing.charge")
            .unwrap();
        req.insert_header("x-encore-meta-callee", "users.get")
            .unwrap();
        req
    }

    #[test]
    fn a_signed_call_verifies_with_the_same_key() {
        let method = built(&keyed(1, b"secret"));
        let mut req = call();
        sign(method.as_ref(), &mut req).unwrap();
        assert_eq!(req.get_meta(MetaKey::SvcAuthMethod), Some("encore-auth"));
        assert_eq!(
            verify(&[method], &req, SystemTime::now()),
            Ok(Verdict::Verified)
        );
    }

    #[test]
    fn a_forged_or_tampered_call_is_refused() {
        let inbound = [built(&keyed(1, b"secret"))];

        let unsigned = call();
        assert!(
            verify(&inbound, &unsigned, SystemTime::now())
                .unwrap_err()
                .contains("not signed")
        );

        let mut other_key = call();
        sign(built(&keyed(1, b"other")).as_ref(), &mut other_key).unwrap();
        assert!(
            verify(&inbound, &other_key, SystemTime::now())
                .unwrap_err()
                .contains("invalid")
        );

        let mut tampered = call();
        sign(inbound[0].as_ref(), &mut tampered).unwrap();
        tampered
            .insert_header("x-encore-meta-caller", "api:admin.delete")
            .unwrap();
        assert!(
            verify(&inbound, &tampered, SystemTime::now())
                .unwrap_err()
                .contains("invalid")
        );

        let mut claims_noop = call();
        claims_noop
            .insert_header("x-encore-meta-svc-auth-method", "noop")
            .unwrap();
        assert!(
            verify(&inbound, &claims_noop, SystemTime::now())
                .unwrap_err()
                .contains("does not accept")
        );
    }

    #[test]
    fn noop_lets_in_calls_that_name_it_or_no_method_unverified() {
        let inbound = [built(&noop())];
        assert_eq!(
            verify(&inbound, &call(), SystemTime::now()),
            Ok(Verdict::Unsigned)
        );
        let mut named = call();
        mark_for_service(&mut named).unwrap();
        assert_eq!(
            verify(&inbound, &named, SystemTime::now()),
            Ok(Verdict::Unsigned)
        );
        assert!(accepts_unsigned(&inbound));
    }

    /// Beside a key, `noop` lets unsigned calls in unverified, and a call
    /// that claims a signature is still held to it.
    #[test]
    fn noop_beside_a_key_verifies_only_signed_calls() {
        let inbound = [built(&keyed(1, b"secret")), built(&noop())];

        let mut signed = call();
        sign(inbound[0].as_ref(), &mut signed).unwrap();
        assert_eq!(
            verify(&inbound, &signed, SystemTime::now()),
            Ok(Verdict::Verified)
        );

        assert_eq!(
            verify(&inbound, &call(), SystemTime::now()),
            Ok(Verdict::Unsigned)
        );

        let mut forged = call();
        sign(built(&keyed(1, b"other")).as_ref(), &mut forged).unwrap();
        assert!(
            verify(&inbound, &forged, SystemTime::now())
                .unwrap_err()
                .contains("invalid")
        );
    }

    #[test]
    fn no_methods_refuse_every_call() {
        assert!(
            verify(&[], &call(), SystemTime::now())
                .unwrap_err()
                .contains("no auth methods")
        );
    }

    #[test]
    fn a_verified_call_reaches_the_service_as_noop_without_its_signature() {
        let method = built(&keyed(1, b"secret"));
        let mut req = call();
        sign(method.as_ref(), &mut req).unwrap();
        mark_for_service(&mut req).unwrap();
        assert_eq!(req.get_meta(MetaKey::SvcAuthMethod), Some("noop"));
        assert_eq!(req.get_meta(MetaKey::SvcAuthEncoreAuthHash), None);
        assert_eq!(req.get_meta(MetaKey::SvcAuthEncoreAuthDate), None);
        assert_eq!(
            req.get_meta(MetaKey::Caller),
            Some("api:billing.charge"),
            "the identity it vouched for stays"
        );
    }

    #[test]
    fn signing_replaces_the_signature_a_request_carried() {
        let first = built(&keyed(1, b"first"));
        let next = built(&keyed(2, b"next"));
        let mut req = call();
        sign(first.as_ref(), &mut req).unwrap();
        sign(next.as_ref(), &mut req).unwrap();
        assert_eq!(
            verify(&[next], &req, SystemTime::now()),
            Ok(Verdict::Verified)
        );
        assert!(verify(&[first], &req, SystemTime::now()).is_err());
    }

    #[test]
    fn keys_resolve_from_the_environment_and_say_when_they_cannot() {
        let var = "ENCORE_GATEWAY_AUTH_TEST_KEY";
        let from_env = pb::ServiceAuth {
            auth_method: Some(AuthMethod::EncoreAuth(EncoreAuth {
                auth_keys: vec![pb::EncoreAuthKey {
                    id: 7,
                    data: Some(pb::SecretData {
                        source: Some(Source::Env(var.into())),
                        sub_path: None,
                        encoding: Encoding::None as i32,
                    }),
                }],
            })),
        };
        let mut warnings = Vec::new();
        assert!(
            method(&env(), &from_env, &mut warnings).is_none(),
            "a method whose only key cannot be read is not used"
        );
        assert!(warnings[0].contains("auth key 7"), "{warnings:?}");
        assert!(warnings[1].contains("no usable keys"), "{warnings:?}");

        // SAFETY: only this test reads or writes its variable, and nothing in
        // this test binary reads the environment in a way that races a write.
        unsafe { std::env::set_var(var, "secret") };
        let mut warnings = Vec::new();
        let method = method(&env(), &from_env, &mut warnings).expect("usable");
        assert!(warnings.is_empty(), "{warnings:?}");
        // Read once, when the method is built.
        // SAFETY: as above.
        unsafe { std::env::remove_var(var) };
        let mut req = call();
        sign(method.as_ref(), &mut req).unwrap();
        assert_eq!(
            verify(&[built(&keyed(7, b"secret"))], &req, SystemTime::now()),
            Ok(Verdict::Verified),
            "an env-var key signs as the same embedded key"
        );
    }

    #[test]
    fn a_key_that_cannot_be_read_is_left_out() {
        let mut auth = keyed(1, b"secret");
        let Some(AuthMethod::EncoreAuth(encore_auth)) = &mut auth.auth_method else {
            unreachable!()
        };
        encore_auth.auth_keys.push(pb::EncoreAuthKey {
            id: 2,
            data: Some(pb::SecretData {
                source: Some(Source::Env("ENCORE_GATEWAY_AUTH_TEST_UNSET".into())),
                sub_path: None,
                encoding: Encoding::None as i32,
            }),
        });
        let mut warnings = Vec::new();
        let method = method(&env(), &auth, &mut warnings).expect("usable");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("auth key 2"), "{warnings:?}");
        // Key 2 is the latest, and would sign, had it been read.
        let mut req = call();
        sign(method.as_ref(), &mut req).unwrap();
        assert_eq!(
            verify(&[built(&keyed(1, b"secret"))], &req, SystemTime::now()),
            Ok(Verdict::Verified)
        );
    }

    /// The gateway routes on the header the signature covers.
    #[test]
    fn the_header_routed_on_is_the_one_signed() {
        assert_eq!(
            encore_runtime_proxy::SERVICE_HEADER,
            MetaKey::Service.header_key()
        );
    }

    #[test]
    fn a_call_signed_for_one_service_is_refused_for_another() {
        let method = built(&keyed(1, b"secret"));
        let mut req = call();
        req.insert_header("x-encore-service", "billing").unwrap();
        sign(method.as_ref(), &mut req).unwrap();
        assert_eq!(
            verify(std::slice::from_ref(&method), &req, SystemTime::now()),
            Ok(Verdict::Verified)
        );

        req.insert_header("x-encore-service", "users").unwrap();
        assert!(
            verify(&[method], &req, SystemTime::now())
                .unwrap_err()
                .contains("invalid")
        );
    }

    #[test]
    fn a_call_signed_for_another_environment_is_refused() {
        let staging = pb::Environment {
            env_name: "staging".into(),
            ..env()
        };
        let in_staging = method(&staging, &keyed(1, b"shared"), &mut Vec::new()).unwrap();
        let mut req = call();
        sign(in_staging.as_ref(), &mut req).unwrap();
        assert!(
            verify(&[built(&keyed(1, b"shared"))], &req, SystemTime::now())
                .unwrap_err()
                .contains("staging"),
            "the key is shared, the environment is not"
        );
    }

    #[test]
    fn encore_auth_without_keys_is_not_used() {
        let empty = pb::ServiceAuth {
            auth_method: Some(AuthMethod::EncoreAuth(EncoreAuth { auth_keys: vec![] })),
        };
        let mut warnings = Vec::new();
        assert!(method(&env(), &empty, &mut warnings).is_none());
        assert!(warnings[0].contains("no usable keys"), "{warnings:?}");
    }

    #[test]
    fn an_empty_key_is_not_used_since_anyone_can_sign_with_it() {
        let mut warnings = Vec::new();
        assert!(
            method(&env(), &keyed(1, b""), &mut warnings).is_none(),
            "a method whose only key is empty is not used"
        );
        assert!(warnings[0].contains("auth key 1 is empty"), "{warnings:?}");
        assert!(warnings[1].contains("no usable keys"), "{warnings:?}");

        // Nor is a platform key: a request signed with an empty one is
        // refused.
        let cfg = pb::RuntimeConfig {
            encore_platform: Some(pb::EncorePlatform {
                platform_signing_keys: vec![pb::EncoreAuthKey {
                    id: 2,
                    data: Some(pb::SecretData {
                        source: Some(Source::Embedded(Vec::new())),
                        sub_path: None,
                        encoding: Encoding::None as i32,
                    }),
                }],
                encore_cloud: None,
            }),
            ..Default::default()
        };
        let mut warnings = Vec::new();
        let keys = platform_keys(&cfg, &mut warnings);
        assert!(
            warnings[0].contains("platform key 2 is empty"),
            "{warnings:?}"
        );
        let now = SystemTime::now();
        let date = httpdate::fmt_http_date(now);
        let signed = platform::Signed {
            date: &date,
            method: "POST",
            service: Some("users"),
            path: "/internal/purge",
            query: None,
        };
        let forged = platform::sign(2, b"", &signed);
        assert!(methods::verify_platform(&keys, &forged, &signed, now).is_err());
    }
}
