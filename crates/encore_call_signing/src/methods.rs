//! The auth methods calls between containers are signed and verified with,
//! read from the runtime config, and the check of a request from the Encore
//! platform. The supervisor's gateway
//! (`encore_gateway`'s `container::auth`) reads them here too, so that a call
//! a gateway program has signed is signed as one the supervisor sends, and a
//! call it has verified is held to what the supervisor holds calls to.

use std::sync::Arc;
use std::time::SystemTime;

use encore_reqauth::meta::{MetaKey, MetaMap, MetaMapMut};
use encore_reqauth::platform;
use encore_reqauth::svcauth::{self, ServiceAuthMethod};
use encore_runtimecfg::pb;
use encore_runtimecfg::pb::service_auth::AuthMethod;
use encore_runtimecfg::secretdata;
use http::HeaderMap;

use crate::Verdict;

/// A way of signing and verifying calls.
pub type Method = Arc<dyn ServiceAuthMethod>;

/// The name of the method that neither signs nor checks, as calls carry it.
const NOOP: &str = "noop";

/// The method `auth` describes, for the environment `env` names. `None` when
/// it cannot be used, with why in `warnings`: an `encore-auth` method with no
/// keys it can read signs and verifies nothing.
///
/// Keys are read here, once. One that cannot be read, or is empty, is left
/// out, with a warning. An `encore-auth` method accepts only calls signed for
/// `env`'s app and environment, so a key shared between environments does not
/// let a call from one into another.
pub fn method(
    env: &pb::Environment,
    auth: &pb::ServiceAuth,
    warnings: &mut Vec<String>,
) -> Option<Method> {
    match &auth.auth_method {
        None | Some(AuthMethod::Noop(_)) => Some(Arc::new(svcauth::Noop)),
        Some(AuthMethod::EncoreAuth(encore_auth)) => {
            let keys = keys("auth key", &encore_auth.auth_keys, warnings);
            if keys.is_empty() {
                warnings.push("an encore-auth method has no usable keys; not using it".to_string());
                return None;
            }
            Some(Arc::new(svcauth::EncoreAuth::for_environment(
                env.app_slug.clone(),
                env.env_name.clone(),
                keys,
            )))
        }
    }
}

/// The keys requests from the platform are verified with, from `cfg`'s
/// `encore_platform`, read once. One that cannot be read, or is empty, is left
/// out, with why in `warnings`. With none, every such request is refused.
pub fn platform_keys(
    cfg: &pb::RuntimeConfig,
    warnings: &mut Vec<String>,
) -> Vec<svcauth::EncoreAuthKey> {
    let platform = cfg
        .encore_platform
        .as_ref()
        .map_or(&[][..], |p| &p.platform_signing_keys[..]);
    keys("platform key", platform, warnings)
}

/// `keys`, read once. One that cannot be read is left out, with why in
/// `warnings`, which name it as `what`; so is an empty one, which signs as
/// anyone can.
fn keys(
    what: &str,
    keys: &[pb::EncoreAuthKey],
    warnings: &mut Vec<String>,
) -> Vec<svcauth::EncoreAuthKey> {
    keys.iter()
        .filter_map(|key| match key.data.as_ref().map(secretdata::resolve) {
            Some(Ok(data)) if data.is_empty() => {
                warnings.push(format!("{what} {} is empty; not using it", key.id));
                None
            }
            Some(Ok(data)) => Some(svcauth::EncoreAuthKey {
                key_id: key.id,
                data: Box::new(data),
            }),
            Some(Err(err)) => {
                warnings.push(format!("{what} {}: {err}; not using it", key.id));
                None
            }
            None => {
                warnings.push(format!("{what} {} has no data; not using it", key.id));
                None
            }
        })
        .collect()
}

/// Whether `inbound` lets in calls that are not signed: as the app's where
/// the public does not reach the container, else as public requests.
pub fn accepts_unsigned(inbound: &[Method]) -> bool {
    inbound.iter().any(|m| m.name() == NOOP)
}

/// Checks a call from another container against the deployment's methods.
///
/// The call names its method in `x-encore-meta-svc-auth-method`, as every
/// Encore runtime writes it, and is checked with the configured method of that
/// name. A call naming `noop`, or no method, is [`Verdict::Unsigned`] where
/// `noop` is configured, and refused elsewhere.
pub fn verify(inbound: &[Method], call: &dyn MetaMap, now: SystemTime) -> Verdict {
    if inbound.is_empty() {
        return Verdict::Refused(
            "calls between services are refused: the deployment configures no auth methods"
                .to_string(),
        );
    }
    match call.get_meta(MetaKey::SvcAuthMethod) {
        None | Some(NOOP) if accepts_unsigned(inbound) => Verdict::Unsigned,
        None => Verdict::Refused("the call is not signed".to_string()),
        Some(name) => {
            let Some(method) = inbound.iter().find(|m| m.name() == name) else {
                return Verdict::Refused(format!(
                    "the call is signed with {name:?}, which this deployment does not accept"
                ));
            };
            match method.verify(call, now) {
                Ok(()) => Verdict::Verified,
                Err(err) => Verdict::Refused(format!("the call's signature is invalid: {err}")),
            }
        }
    }
}

/// Checks `mac`, a request's `x-encore-auth`, as the Encore platform's
/// signature of `signed`, what it covers, with `keys`, the platform's: as the
/// supervisor's edge checks the platform's requests it takes, and its signing
/// service those a gateway program takes. Says why it is refused.
pub fn verify_platform(
    keys: &[svcauth::EncoreAuthKey],
    mac: &str,
    signed: &platform::Signed<'_>,
    now: SystemTime,
) -> Result<(), String> {
    if keys.is_empty() {
        return Err(
            "requests from the platform are refused: the deployment configures no platform keys"
                .to_string(),
        );
    }
    platform::verify(keys, mac, signed, now)
        .map_err(|err| format!("the platform signature is invalid: {err}"))
}

/// Signs `call`, which carries no signature, with `method`, naming the
/// method as every Encore runtime does.
pub(crate) fn sign(
    method: &dyn ServiceAuthMethod,
    call: &mut HeaderMap,
    now: SystemTime,
) -> Result<(), String> {
    method
        .sign(call, now)
        .map_err(|err| format!("signing the call: {err:#}"))?;
    call.set(MetaKey::SvcAuthMethod, method.name().to_string())
        .map_err(|err| format!("naming the call's auth method: {err:#}"))
}
