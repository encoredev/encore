use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use crate::encore::runtime::v1 as pb;
use encore::runtime::v1::SecretData;
use encore::runtime::v1::secret_data::Source;

use crate::encore;
use crate::encore::runtime::v1::secret_data::Encoding;
use crate::names::EncoreName;

use encore_runtimecfg::EVERY_SERVICE;
/// Resolution is shared with the gateway, which resolves its signing keys the
/// same way.
pub use encore_runtimecfg::secretdata::ResolveError;
use encore_runtimecfg::secretdata::resolve;

/// Resolves the application secrets given to the services this process hosts.
///
/// The runtime config lists each value with the services it is given to
/// (`AppSecret.services`, `"*"` for every service). A secret name has one scope
/// across the app, so the values given to one service have distinct names, and
/// a lookup is by name alone: two services may still hold different values
/// under one name, each in its own entry.
pub struct Manager {
    secrets: HashMap<EncoreName, Arc<Secret>>,
    /// Whether a secret the process is given no value of reads as the zero
    /// value: see [`Manager::unset_reads_empty`].
    unset_reads_empty: bool,
}

/// How closely a value given to this process fits it, best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Fit {
    /// Given to every service, or to the first hosted service.
    First,
    /// Given only to another hosted service.
    Other,
}

impl Manager {
    /// `hosted` is the services this process hosts, the first one first. A
    /// process running one service is given the secrets that name it and those
    /// given to every service; with no hosted service, only the latter.
    ///
    /// A process hosting several — `encore exec` hosts every service, as does
    /// an `encore test` process outside any service — is given the secrets of
    /// any of them, so a shared secret
    /// reaches whichever of its readers asks. Two services' own values of one
    /// name are one too many: the first hosted service's own wins, the rule
    /// service-scoped lookups have always had in such a process, and without
    /// one neither is served.
    ///
    /// Two values of one name that fit equally well are a deployer's mistake;
    /// neither is served, rather than guessing which credential is meant.
    pub fn new(app_secrets: Vec<pb::AppSecret>, hosted: &[String]) -> Self {
        let mut best: HashMap<EncoreName, (Fit, Option<SecretData>)> = HashMap::new();
        for secret in app_secrets {
            let fit = secret
                .services
                .iter()
                .filter_map(|s| {
                    if s == EVERY_SERVICE || hosted.first() == Some(s) {
                        Some(Fit::First)
                    } else if hosted.contains(s) {
                        Some(Fit::Other)
                    } else {
                        None
                    }
                })
                .min();
            let (Some(fit), Some(data)) = (fit, secret.data) else {
                continue;
            };
            let name = EncoreName::from(secret.encore_name);
            match best.get_mut(&name) {
                None => {
                    best.insert(name, (fit, Some(data)));
                }
                Some(held) if fit < held.0 => *held = (fit, Some(data)),
                // As good as the one held: neither is served.
                Some(held) if fit == held.0 => held.1 = None,
                Some(_) => {}
            }
        }
        let secrets = best
            .into_iter()
            .filter_map(|(name, (_, data))| match data {
                Some(data) => Some((name, Arc::new(Secret::new(data)))),
                None => {
                    tracing::error!(
                        "runtime config specifies multiple values for secret {name}; ignoring both"
                    );
                    None
                }
            })
            .collect();
        Self {
            secrets,
            unset_reads_empty: false,
        }
    }

    /// Makes a secret the process is given no value of read as the zero
    /// value, `""`, like one set empty, rather than fail: for local
    /// development (`encore run`, `encore test`), where a secret lacks a value
    /// until the developer sets it. Off by default, so a deployment missing a
    /// secret fails where it is read.
    pub fn with_unset_reads_empty(mut self, unset_reads_empty: bool) -> Self {
        self.unset_reads_empty = unset_reads_empty;
        self
    }

    /// Whether a secret [`get`](Self::get) has no value of reads as the zero
    /// value, `""`, rather than failing: only where the app runs locally. The
    /// SDKs ask this to decide what an unset secret reads as.
    pub fn unset_reads_empty(&self) -> bool {
        self.unset_reads_empty
    }

    /// Retrieve the secret `name` given to the service this process hosts,
    /// whatever its scope: a name has one scope across the app.
    pub fn get(&self, name: EncoreName) -> Option<Arc<Secret>> {
        self.secrets.get(&name).cloned()
    }

    pub fn load(&self, data: SecretData) -> Secret {
        Secret::new(data)
    }
}

pub struct Secret {
    data: SecretData,
    resolved: OnceLock<ResolveResult<Vec<u8>>>,
}

impl Secret {
    fn new(data: SecretData) -> Self {
        Self {
            data,
            resolved: OnceLock::new(),
        }
    }

    pub fn new_for_test(plaintext: &'static str) -> Self {
        Self::new(SecretData {
            source: Some(Source::Embedded(plaintext.as_bytes().to_vec())),
            sub_path: None,
            encoding: Encoding::None as i32,
        })
    }

    pub fn get(&self) -> Result<&[u8], ResolveError> {
        let result = self.resolved.get_or_init(|| resolve(&self.data)).as_deref();
        match result {
            Ok(bytes) => Ok(bytes),
            Err(err) => Err(*err),
        }
    }
}

type ResolveResult<T> = Result<T, ResolveError>;

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds an `AppSecret` with an embedded plaintext value.
    fn app_secret(name: &str, value: &str, services: &[&str]) -> pb::AppSecret {
        pb::AppSecret {
            rid: format!("secret:{name}"),
            encore_name: name.to_string(),
            data: Some(SecretData {
                source: Some(Source::Embedded(value.as_bytes().to_vec())),
                sub_path: None,
                encoding: Encoding::None as i32,
            }),
            services: services.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn value(mgr: &Manager, name: &str) -> Option<Vec<u8>> {
        Some(mgr.get(name.into())?.get().unwrap().to_vec())
    }

    /// A service is given its own value of a name others hold too, the shared
    /// secrets it reads, and the global ones; nothing else.
    #[test]
    fn a_service_is_given_the_secrets_that_name_it() {
        let mgr = Manager::new(
            vec![
                app_secret("APIKey", "users-value", &["users"]),
                app_secret("APIKey", "billing-value", &["billing"]),
                app_secret("Signing", "s", &["billing", "users"]),
                app_secret("Webhook", "w", &["billing"]),
                app_secret("Telemetry", "t", &["*"]),
                app_secret("Nobody", "n", &[]),
            ],
            &["users".to_string()],
        );
        assert_eq!(value(&mgr, "APIKey").as_deref(), Some(&b"users-value"[..]));
        assert_eq!(value(&mgr, "Signing").as_deref(), Some(&b"s"[..]));
        assert_eq!(value(&mgr, "Telemetry").as_deref(), Some(&b"t"[..]));
        assert_eq!(value(&mgr, "Webhook"), None);
        assert_eq!(value(&mgr, "Nobody"), None);
    }

    /// A process hosting no service is given only what every service is.
    #[test]
    fn without_a_hosted_service_only_secrets_for_every_service_resolve() {
        let mgr = Manager::new(
            vec![
                app_secret("Global", "g", &["*"]),
                app_secret("Scoped", "v", &["users"]),
            ],
            &[],
        );
        assert_eq!(value(&mgr, "Global").as_deref(), Some(&b"g"[..]));
        assert_eq!(value(&mgr, "Scoped"), None);
    }

    /// Two values of one name for the same service: neither is served.
    #[test]
    fn two_values_of_one_name_are_refused() {
        let mgr = Manager::new(
            vec![
                app_secret("APIKey", "a", &["users"]),
                app_secret("APIKey", "b", &["*"]),
                app_secret("Other", "o", &["users"]),
            ],
            &["users".to_string()],
        );
        assert_eq!(value(&mgr, "APIKey"), None);
        assert_eq!(value(&mgr, "Other").as_deref(), Some(&b"o"[..]));
    }

    fn hosted(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    /// `encore exec` hosts every service in one process, as does an `encore
    /// test` process outside any service: a
    /// shared secret reaches it when any hosted service reads it, not only
    /// when the first one does.
    #[test]
    fn a_process_hosting_several_services_is_given_each_ones_secrets() {
        let mgr = Manager::new(
            vec![
                app_secret("Signing", "s", &["users"]),
                app_secret("Webhook", "w", &["billing"]),
                app_secret("Elsewhere", "e", &["orders"]),
            ],
            &hosted(&["billing", "users"]),
        );
        assert_eq!(value(&mgr, "Signing").as_deref(), Some(&b"s"[..]));
        assert_eq!(value(&mgr, "Webhook").as_deref(), Some(&b"w"[..]));
        assert_eq!(value(&mgr, "Elsewhere"), None);
    }

    /// Two hosted services' own values of one name: the first hosted
    /// service's wins; without it, neither is served.
    #[test]
    fn of_two_hosted_services_own_values_the_first_ones_wins() {
        let secrets = || {
            vec![
                app_secret("APIKey", "users-value", &["users"]),
                app_secret("APIKey", "billing-value", &["billing"]),
            ]
        };
        let mgr = Manager::new(secrets(), &hosted(&["users", "billing"]));
        assert_eq!(value(&mgr, "APIKey").as_deref(), Some(&b"users-value"[..]));

        let mgr = Manager::new(secrets(), &hosted(&["orders", "billing", "users"]));
        assert_eq!(value(&mgr, "APIKey"), None);
    }

    #[test]
    fn an_unset_secret_reads_as_empty_only_where_asked() {
        // A deployment missing a secret fails where it is read, by default.
        let deployed = Manager::new(vec![], &["svc".to_string()]);
        assert!(deployed.get("ApiKey".into()).is_none());
        assert!(!deployed.unset_reads_empty());

        let local = Manager::new(vec![], &["svc".to_string()]).with_unset_reads_empty(true);
        assert!(local.unset_reads_empty());
    }
}
