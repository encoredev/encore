//! The environment variables a runtime config gives services' processes
//! (`Resources.env_vars`): which may be given, to whom, and what each
//! resolves to.
//!
//! The supervisor sets them, in the environment of each process of the
//! services they are given to: a service's main process, its gateway program
//! and its Workers. No slice of the runtime config holds them
//! ([`crate::slice`]): a process reads them from its environment, as it reads
//! every other variable.
//!
//! A name is one an `.env` file can set (`encore_lib::dotenv`): ASCII
//! letters, digits, `_` and `.`, not starting with a digit or `.`. The
//! runtime's own names are dropped ([`left_out`]), as `encore run` sets its
//! own over an `.env` file's: every name starting with [`RESERVED_PREFIX`],
//! which is how Encore names the variables the supervisor and the SDKs read
//! and set, and [`RESERVED_NAMES`], which the supervisor sets for every
//! service. The parser leaves them out of the metadata, so a deployer gives
//! one only from an older build's, whose service then starts without it
//! rather than not at all.
//!
//! A value is a [`pb::SecretData`], resolved as a secret's is, or a template:
//! text with the values of app secrets in it (`${secret:<name>}` where it was
//! written). A template's secrets are those given to the service the value is
//! resolved for ([`app_secret_for`]), so one entry resolves to each service's
//! own value of a service-scoped secret.
//!
//! An env var is given to the services it names, or to every service when it
//! names [`EVERY_SERVICE`] alone. A service it names gets its value over a
//! `"*"` entry's of the same name, as a service's own `.env` file is over the
//! app root's: a deployer gives the values most services share once, and
//! names a service only where its value differs.

use std::collections::{BTreeMap, BTreeSet};

use crate::secretdata::{self, ResolveError};
use crate::{EVERY_SERVICE, pb};

/// Every variable whose name starts with it is the runtime's: what the
/// supervisor sets for a process (`ENCORE_RUNTIME_CONFIG`, `ENCORE_SERVICE`,
/// `ENCORE_LISTEN_ADDR`, …), what it keeps from them, and what the SDKs read.
pub const RESERVED_PREFIX: &str = "ENCORE_";

/// The other names the runtime sets itself: `PORT`, a service's own port.
pub const RESERVED_NAMES: &[&str] = &["PORT"];

/// Why a runtime config's env vars are unusable.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EnvVarError {
    #[error(
        "environment variable {0:?} is not a valid name: use ASCII letters, digits, '_' and \
         '.', starting with a letter or '_'"
    )]
    InvalidName(String),
    #[error(
        "environment variable {name:?} is given to the service {service:?}, which neither the \
         image runs nor the runtime config names"
    )]
    UnknownService { name: String, service: String },
    #[error("environment variable {name:?} is given to the service {service:?} twice")]
    Twice { name: String, service: String },
    #[error(
        "environment variable {name:?} is given to every service (\"*\") and to named \
         services in one entry: \"*\" stands alone"
    )]
    EveryServiceWithOthers { name: String },
    #[error("environment variable {name:?} is given to every service (\"*\") twice")]
    EveryServiceTwice { name: String },
    #[error("environment variable {name:?} has both a value and a template: give one")]
    ValueAndTemplate { name: String },
    #[error("environment variable {name:?} reads a secret with no name")]
    UnnamedSecret { name: String },
}

/// Why an env var's value could not be resolved. Never holds the value.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ValueError {
    #[error("environment variable {name:?} has no value")]
    Missing { name: String },
    #[error("environment variable {name:?}: resolving its value: {source}")]
    Resolve {
        name: String,
        #[source]
        source: ResolveError,
    },
    #[error("environment variable {name:?}: its value is not UTF-8")]
    NotUtf8 { name: String },
    #[error("environment variable {name:?}: its value holds a NUL byte")]
    Nul { name: String },
    #[error(
        "environment variable {name:?} reads the secret {secret:?}, which is not given to the \
         service {service:?}"
    )]
    SecretNotGiven {
        name: String,
        secret: String,
        service: String,
    },
    #[error("environment variable {name:?}: resolving the secret {secret:?}: {source}")]
    ResolveSecret {
        name: String,
        secret: String,
        #[source]
        source: ResolveError,
    },
}

/// Whether `name` is a name an env var may have: ASCII letters, digits, `_`
/// and `.`, not starting with a digit or `.`.
pub fn is_valid_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
}

/// Whether `name` is the runtime's own, which no env var is given as.
pub fn is_reserved(name: &str) -> bool {
    name.starts_with(RESERVED_PREFIX) || RESERVED_NAMES.contains(&name)
}

/// The env vars `cfg` gives: its entries but those of the runtime's own names
/// ([`left_out`]).
pub fn of(cfg: &pb::RuntimeConfig) -> impl Iterator<Item = &pb::EnvVar> {
    entries(cfg).filter(|var| !is_reserved(&var.name))
}

/// The names of `cfg`'s entries that are the runtime's own ([`is_reserved`]),
/// sorted: no process is given them, which the supervisor warns of.
pub fn left_out(cfg: &pb::RuntimeConfig) -> BTreeSet<&str> {
    entries(cfg)
        .map(|var| var.name.as_str())
        .filter(|name| is_reserved(name))
        .collect()
}

/// Every env var entry of `cfg`.
fn entries(cfg: &pb::RuntimeConfig) -> impl Iterator<Item = &pb::EnvVar> {
    cfg.infra
        .iter()
        .flat_map(|i| &i.resources)
        .flat_map(|r| &r.env_vars)
}

/// Whether `var` is given to every service: it names [`EVERY_SERVICE`].
pub fn is_for_every_service(var: &pb::EnvVar) -> bool {
    var.services.iter().any(|s| s == EVERY_SERVICE)
}

/// Whether `cfg` gives `var` to the processes of `service`: `var` names it,
/// or is given to every service and no entry of the same name names it.
pub fn gives(cfg: &pb::RuntimeConfig, var: &pb::EnvVar, service: &str) -> bool {
    let names = |v: &pb::EnvVar| v.services.iter().any(|s| s == service);
    names(var) || (is_for_every_service(var) && !of(cfg).any(|v| v.name == var.name && names(v)))
}

/// The env vars `cfg` gives the processes of `service`, at most one per name
/// once [`check`] has passed: the entries naming it, and of those given to
/// every service, the ones none of its own entries replace.
pub fn given_to<'a>(
    cfg: &'a pb::RuntimeConfig,
    service: &'a str,
) -> impl Iterator<Item = &'a pb::EnvVar> {
    of(cfg).filter(move |var| gives(cfg, var, service))
}

/// Checks that each env var `cfg` gives has a valid name that is not the
/// runtime's, and is given to services that exist, each named at most once
/// per name, or to every service ([`EVERY_SERVICE`] alone) at most once per
/// name.
///
/// A service exists when `image` — the services the container's image runs —
/// has it, or the runtime config names it, as a hosted service or one service
/// discovery reaches: a deployer may give one runtime config the env vars of
/// services in other containers, as it does secrets.
pub fn check<'a>(
    cfg: &'a pb::RuntimeConfig,
    image: impl IntoIterator<Item = &'a str>,
) -> Result<(), EnvVarError> {
    let deployment = cfg.deployment.as_ref();
    let hosted = deployment
        .into_iter()
        .flat_map(|d| &d.hosted_services)
        .map(|h| h.name.as_str());
    let discovered = deployment
        .into_iter()
        .flat_map(|d| &d.service_discovery)
        .flat_map(|sd| sd.services.keys())
        .map(String::as_str);
    let known: BTreeSet<&str> = image.into_iter().chain(hosted).chain(discovered).collect();

    let mut given: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut for_every: BTreeSet<&str> = BTreeSet::new();
    for var in of(cfg) {
        let name = var.name.as_str();
        if !is_valid_name(name) {
            return Err(EnvVarError::InvalidName(var.name.clone()));
        }
        if var.value.is_some() && var.template.is_some() {
            return Err(EnvVarError::ValueAndTemplate {
                name: var.name.clone(),
            });
        }
        if secrets_read(var).any(str::is_empty) {
            return Err(EnvVarError::UnnamedSecret {
                name: var.name.clone(),
            });
        }
        if is_for_every_service(var) {
            if var.services.len() != 1 {
                return Err(EnvVarError::EveryServiceWithOthers {
                    name: var.name.clone(),
                });
            }
            if !for_every.insert(name) {
                return Err(EnvVarError::EveryServiceTwice {
                    name: var.name.clone(),
                });
            }
            continue;
        }
        for service in &var.services {
            if !known.contains(service.as_str()) {
                return Err(EnvVarError::UnknownService {
                    name: var.name.clone(),
                    service: service.clone(),
                });
            }
            if !given.entry(service.as_str()).or_default().insert(name) {
                return Err(EnvVarError::Twice {
                    name: var.name.clone(),
                    service: service.clone(),
                });
            }
        }
    }
    Ok(())
}

/// How text a deployer's settings set an env var to reads a secret
/// ([`parse_template_text`]): `${secret:<name>}`.
pub const SECRET_REF_OPEN: &str = "${secret:";

/// The template that `text`, an env var's value as a deployer's settings write
/// it (the infra config's `env`), is: text, with the value of the secret
/// `<name>` where it writes `${secret:<name>}`, as an `.env` file does.
/// `\${secret:` is that text itself; nothing else is special, so text that
/// reads no secret is as written. `None` when it is as written: it reads no
/// secret and escapes nothing.
pub fn parse_template_text(text: &str) -> Result<Option<pb::env_var::Template>, String> {
    use pb::env_var::template::{Part as P, part::Part};
    let mut parts: Vec<P> = Vec::new();
    let mut literal = String::new();
    let mut rest = text;
    let mut special = false;
    while let Some(at) = rest.find(SECRET_REF_OPEN) {
        special = true;
        if rest[..at].ends_with('\\') {
            literal.push_str(&rest[..at - 1]);
            literal.push_str(SECRET_REF_OPEN);
            rest = &rest[at + SECRET_REF_OPEN.len()..];
            continue;
        }
        literal.push_str(&rest[..at]);
        let after = &rest[at + SECRET_REF_OPEN.len()..];
        let Some(end) = after.find('}') else {
            return Err(format!("`{SECRET_REF_OPEN}` is not closed with `}}`"));
        };
        let name = &after[..end];
        if !is_secret_name(name) {
            return Err(format!(
                "`{SECRET_REF_OPEN}{name}}}` names no secret: a secret's name is letters, \
                 digits and `_`, starting with a letter or `_`"
            ));
        }
        if !literal.is_empty() {
            parts.push(P {
                part: Some(Part::Text(std::mem::take(&mut literal))),
            });
        }
        parts.push(P {
            part: Some(Part::Secret(name.to_string())),
        });
        rest = &after[end + 1..];
    }
    if !special {
        return Ok(None);
    }
    literal.push_str(rest);
    if !literal.is_empty() {
        parts.push(P {
            part: Some(Part::Text(literal)),
        });
    }
    Ok(Some(pb::env_var::Template { parts }))
}

/// The text [`parse_template_text`] reads as `template`, `${secret:` in its
/// text written `\${secret:`. `None` when there is none: a text part ending in
/// `\` just before a secret would read as the escape.
pub fn template_text(template: &pb::env_var::Template) -> Option<String> {
    use pb::env_var::template::part::Part;
    let mut out = String::new();
    for part in &template.parts {
        match &part.part {
            Some(Part::Text(text)) => out.push_str(&text.replace(SECRET_REF_OPEN, "\\${secret:")),
            Some(Part::Secret(name)) => {
                if out.ends_with('\\') {
                    return None;
                }
                out.push_str(SECRET_REF_OPEN);
                out.push_str(name);
                out.push('}');
            }
            None => {}
        }
    }
    Some(out)
}

/// Whether `name` is a name `${secret:<name>}` may give: an identifier, as
/// every secret's name is.
fn is_secret_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_alphanumeric() || c == '_')
}

/// Whether `var`'s value is a template, which resolves to a value of its own
/// for each service it is given to ([`resolve`]).
pub fn is_template(var: &pb::EnvVar) -> bool {
    var.template.is_some()
}

/// The encore names of the app secrets `var`'s template reads, in order; none
/// for a value.
pub fn secrets_read(var: &pb::EnvVar) -> impl Iterator<Item = &str> {
    use pb::env_var::template::part::Part;
    var.template
        .iter()
        .flat_map(|t| &t.parts)
        .filter_map(|p| match &p.part {
            Some(Part::Secret(name)) => Some(name.as_str()),
            _ => None,
        })
}

/// The app secret `cfg` gives `service` named `name`: an entry of that encore
/// name naming the service, or every service. A service is given at most one
/// value per name.
pub fn app_secret_for<'a>(
    cfg: &'a pb::RuntimeConfig,
    name: &str,
    service: &str,
) -> Option<&'a pb::AppSecret> {
    cfg.infra
        .iter()
        .flat_map(|i| &i.resources)
        .flat_map(|r| &r.app_secrets)
        .find(|secret| {
            secret.encore_name == name
                && secret
                    .services
                    .iter()
                    .any(|s| s == EVERY_SERVICE || s == service)
        })
}

/// The value of `var` for the processes of `service`, reading the environment
/// through `lookup`: its value resolved as a secret's is
/// ([`secretdata::resolve_with`]), or its template with the value of each
/// secret `cfg` gives `service` in it ([`app_secret_for`]). Text without a
/// NUL byte, which no process environment can hold. An error names the
/// variable, and the secret it was reading, but never a value.
pub fn resolve(
    cfg: &pb::RuntimeConfig,
    var: &pb::EnvVar,
    service: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<String, ValueError> {
    use pb::env_var::template::part::Part;
    let name = || var.name.clone();
    let bytes = match (&var.value, &var.template) {
        (Some(data), _) => {
            secretdata::resolve_with(data, &lookup).map_err(|source| ValueError::Resolve {
                name: name(),
                source,
            })?
        }
        (None, Some(template)) => {
            let mut out = Vec::new();
            for part in &template.parts {
                match &part.part {
                    Some(Part::Text(text)) => out.extend_from_slice(text.as_bytes()),
                    Some(Part::Secret(secret)) => {
                        let data = app_secret_for(cfg, secret, service)
                            .and_then(|s| s.data.as_ref())
                            .ok_or_else(|| ValueError::SecretNotGiven {
                                name: name(),
                                secret: secret.clone(),
                                service: service.to_string(),
                            })?;
                        let value = secretdata::resolve_with(data, &lookup).map_err(|source| {
                            ValueError::ResolveSecret {
                                name: name(),
                                secret: secret.clone(),
                                source,
                            }
                        })?;
                        out.extend(value);
                    }
                    None => {}
                }
            }
            out
        }
        (None, None) => return Err(ValueError::Missing { name: name() }),
    };
    let value = String::from_utf8(bytes).map_err(|_| ValueError::NotUtf8 { name: name() })?;
    if value.contains('\0') {
        return Err(ValueError::Nul { name: name() });
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pb::secret_data::{Encoding, Source, SubPath};

    fn embedded(value: &str) -> Option<pb::SecretData> {
        Some(pb::SecretData {
            source: Some(Source::Embedded(value.as_bytes().to_vec())),
            ..Default::default()
        })
    }

    fn var(name: &str, services: &[&str], value: &str) -> pb::EnvVar {
        pb::EnvVar {
            name: name.to_string(),
            services: services.iter().map(|s| s.to_string()).collect(),
            value: embedded(value),
            template: None,
        }
    }

    /// An env var given to `services` whose value is `parts`: text, or a
    /// secret's name after `$`.
    fn templated(name: &str, services: &[&str], parts: &[&str]) -> pb::EnvVar {
        use pb::env_var::template::{Part as P, part::Part};
        pb::EnvVar {
            name: name.to_string(),
            services: services.iter().map(|s| s.to_string()).collect(),
            value: None,
            template: Some(pb::env_var::Template {
                parts: parts
                    .iter()
                    .map(|p| P {
                        part: Some(match p.strip_prefix('$') {
                            Some(secret) => Part::Secret(secret.to_string()),
                            None => Part::Text(p.to_string()),
                        }),
                    })
                    .collect(),
            }),
        }
    }

    fn app_secret(name: &str, services: &[&str], value: &str) -> pb::AppSecret {
        pb::AppSecret {
            rid: format!("secret:{name}"),
            encore_name: name.to_string(),
            data: embedded(value),
            services: services.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// A config hosting `users`, reaching `billing` in another container,
    /// and giving `vars`.
    fn config(vars: Vec<pb::EnvVar>) -> pb::RuntimeConfig {
        pb::RuntimeConfig {
            infra: Some(pb::Infrastructure {
                resources: Some(pb::infrastructure::Resources {
                    env_vars: vars,
                    ..Default::default()
                }),
                credentials: None,
            }),
            deployment: Some(pb::Deployment {
                hosted_services: vec![pb::HostedService {
                    name: "users".into(),
                    ..Default::default()
                }],
                service_discovery: Some(pb::ServiceDiscovery {
                    services: [("billing".to_string(), Default::default())].into(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn names_are_those_an_env_file_can_set() {
        for name in ["A", "_A", "a1", "LOG_LEVEL", "spring.profiles.active", "_"] {
            assert!(is_valid_name(name), "{name}");
        }
        for name in ["", "1A", ".A", "A-B", "A B", "A=B", "Ä", "A\0"] {
            assert!(!is_valid_name(name), "{name:?}");
        }
    }

    #[test]
    fn the_runtimes_names_are_reserved() {
        for name in ["ENCORE_RUNTIME_CONFIG", "ENCORE_SERVICE", "ENCORE_", "PORT"] {
            assert!(is_reserved(name), "{name}");
        }
        for name in ["ENCORE", "encore_x", "MY_ENCORE_X", "PORTS", "port"] {
            assert!(!is_reserved(name), "{name}");
        }
    }

    #[test]
    fn accepts_values_for_the_images_and_the_configs_services() {
        let cfg = config(vec![
            var("A", &["users", "billing", "jobs"], "1"),
            var("B", &["users"], "2"),
            // One value for one service, another for the rest.
            var("C", &["users"], "3"),
            var("C", &["billing", "jobs"], "4"),
            var("D", &[], "5"),
        ]);
        assert_eq!(check(&cfg, ["jobs"]), Ok(()));
        let users: Vec<&str> = given_to(&cfg, "users").map(|v| v.name.as_str()).collect();
        assert_eq!(users, ["A", "B", "C"]);
        let jobs: Vec<&str> = given_to(&cfg, "jobs").map(|v| v.name.as_str()).collect();
        assert_eq!(jobs, ["A", "C"]);
    }

    #[test]
    fn refuses_an_invalid_name() {
        let cfg = config(vec![var("MY-VAR", &["users"], "x")]);
        assert_eq!(
            check(&cfg, []),
            Err(EnvVarError::InvalidName("MY-VAR".into()))
        );
    }

    #[test]
    fn drops_a_reserved_name() {
        for name in ["ENCORE_RUNTIME_CONFIG", "ENCORE_ANYTHING", "PORT"] {
            let cfg = config(vec![
                var(name, &["users"], "x"),
                var(name, &["users"], "given twice"),
                var("KEPT", &["users"], "y"),
            ]);
            assert_eq!(check(&cfg, ["users"]), Ok(()), "{name}");
            let users: Vec<&str> = given_to(&cfg, "users").map(|v| v.name.as_str()).collect();
            assert_eq!(users, ["KEPT"], "{name}");
            assert_eq!(left_out(&cfg), BTreeSet::from([name]));
        }
    }

    #[test]
    fn refuses_a_name_given_twice_to_a_service() {
        let cfg = config(vec![
            var("A", &["billing"], "1"),
            var("A", &["jobs", "billing"], "2"),
        ]);
        assert_eq!(
            check(&cfg, ["jobs"]),
            Err(EnvVarError::Twice {
                name: "A".into(),
                service: "billing".into()
            })
        );

        let listed_twice = config(vec![var("A", &["users", "users"], "1")]);
        assert!(matches!(
            check(&listed_twice, []),
            Err(EnvVarError::Twice { .. })
        ));
    }

    #[test]
    fn refuses_an_unknown_service() {
        let cfg = config(vec![var("A", &["users", "user"], "1")]);
        assert_eq!(
            check(&cfg, ["jobs"]),
            Err(EnvVarError::UnknownService {
                name: "A".into(),
                service: "user".into()
            })
        );
    }

    #[test]
    fn a_value_for_every_service_is_under_a_services_own() {
        let cfg = config(vec![
            var("STAGE", &["*"], "root"),
            var("STAGE", &["users"], "users"),
            var("SHARED", &["*"], "shared"),
            var("OWN", &["billing"], "own"),
        ]);
        assert_eq!(check(&cfg, ["jobs"]), Ok(()));
        let given = |service| -> Vec<(&str, &[u8])> {
            given_to(&cfg, service)
                .map(|v| {
                    let Some(Source::Embedded(value)) = &v.value.as_ref().unwrap().source else {
                        unreachable!()
                    };
                    (v.name.as_str(), value.as_slice())
                })
                .collect()
        };
        assert_eq!(
            given("users"),
            [("STAGE", &b"users"[..]), ("SHARED", b"shared")]
        );
        assert_eq!(
            given("jobs"),
            [("STAGE", &b"root"[..]), ("SHARED", b"shared")]
        );
        assert_eq!(
            given("billing"),
            [
                ("STAGE", &b"root"[..]),
                ("SHARED", b"shared"),
                ("OWN", b"own")
            ]
        );
    }

    #[test]
    fn every_service_stands_alone_once_per_name() {
        let mixed = config(vec![var("A", &["*", "users"], "1")]);
        assert_eq!(
            check(&mixed, []),
            Err(EnvVarError::EveryServiceWithOthers { name: "A".into() })
        );
        let twice = config(vec![var("A", &["*"], "1"), var("A", &["*"], "2")]);
        assert_eq!(
            check(&twice, []),
            Err(EnvVarError::EveryServiceTwice { name: "A".into() })
        );
        // A service's own value under "*" is not one given twice, but two of
        // its own are.
        let own_twice = config(vec![
            var("A", &["*"], "1"),
            var("A", &["users"], "2"),
            var("A", &["users"], "3"),
        ]);
        assert!(matches!(
            check(&own_twice, []),
            Err(EnvVarError::Twice { .. })
        ));
    }

    #[test]
    fn values_resolve_as_secrets_do() {
        let none = |_: &str| None;
        assert_eq!(
            resolve(&config(vec![]), &var("A", &[], "plain"), "users", none).unwrap(),
            "plain"
        );

        let from_env = pb::EnvVar {
            name: "TOKEN".into(),
            services: Vec::new(),
            value: Some(pb::SecretData {
                source: Some(Source::Env("SECRETS".into())),
                encoding: Encoding::None as i32,
                sub_path: Some(SubPath::JsonKey("token".into())),
            }),
            template: None,
        };
        let secrets =
            |name: &str| (name == "SECRETS").then(|| r#"{"token": "s3cret"}"#.to_string());
        assert_eq!(
            resolve(&config(vec![]), &from_env, "users", secrets).unwrap(),
            "s3cret"
        );

        let err = resolve(&config(vec![]), &from_env, "users", none).unwrap_err();
        assert_eq!(
            err,
            ValueError::Resolve {
                name: "TOKEN".into(),
                source: ResolveError::EnvVarNotFound
            }
        );
        assert!(err.to_string().contains("\"TOKEN\""), "{err}");
    }

    #[test]
    fn values_that_no_environment_holds_are_refused_without_saying_them() {
        let missing = pb::EnvVar {
            value: None,
            ..var("A", &[], "")
        };
        assert_eq!(
            resolve(&config(vec![]), &missing, "users", |_| None),
            Err(ValueError::Missing { name: "A".into() })
        );

        let binary = pb::EnvVar {
            value: Some(pb::SecretData {
                source: Some(Source::Embedded(vec![0xff, 0xfe])),
                ..Default::default()
            }),
            ..var("A", &[], "")
        };
        assert_eq!(
            resolve(&config(vec![]), &binary, "users", |_| None),
            Err(ValueError::NotUtf8 { name: "A".into() })
        );

        let nul = var("A", &[], "sec\0ret");
        let err = resolve(&config(vec![]), &nul, "users", |_| None).unwrap_err();
        assert_eq!(err, ValueError::Nul { name: "A".into() });
        assert!(!err.to_string().contains("sec"), "{err}");
    }

    #[test]
    fn a_template_reads_the_secrets_given_to_each_service() {
        let mut cfg = config(vec![templated(
            "DATABASE_URL",
            &["*"],
            &["postgres://app:", "$DbPassword", "@db/app"],
        )]);
        let resources = cfg.infra.as_mut().unwrap().resources.as_mut().unwrap();
        resources.app_secrets = vec![
            // A service-scoped secret of one name, a value for each service.
            app_secret("DbPassword", &["users"], "users-pw"),
            app_secret("DbPassword", &["billing"], "billing-pw"),
        ];
        assert_eq!(check(&cfg, ["jobs"]), Ok(()));
        let var = &cfg
            .infra
            .as_ref()
            .unwrap()
            .resources
            .as_ref()
            .unwrap()
            .env_vars[0];
        assert!(is_template(var));
        assert_eq!(secrets_read(var).collect::<Vec<_>>(), ["DbPassword"]);
        assert_eq!(
            resolve(&cfg, var, "users", |_| None).unwrap(),
            "postgres://app:users-pw@db/app"
        );
        assert_eq!(
            resolve(&cfg, var, "billing", |_| None).unwrap(),
            "postgres://app:billing-pw@db/app"
        );

        // A service given no such secret can't start with it.
        let err = resolve(&cfg, var, "jobs", |_| None).unwrap_err();
        assert_eq!(
            err,
            ValueError::SecretNotGiven {
                name: "DATABASE_URL".into(),
                secret: "DbPassword".into(),
                service: "jobs".into(),
            }
        );
    }

    #[test]
    fn a_template_secret_resolves_as_the_secret_does_without_saying_it() {
        let mut cfg = config(vec![templated("TOKEN", &["users"], &["$Token"])]);
        let resources = cfg.infra.as_mut().unwrap().resources.as_mut().unwrap();
        resources.app_secrets = vec![pb::AppSecret {
            data: Some(pb::SecretData {
                source: Some(Source::Env("SECRETS".into())),
                encoding: Encoding::None as i32,
                sub_path: Some(SubPath::JsonKey("token".into())),
            }),
            ..app_secret("Token", &["*"], "")
        }];
        let var = cfg
            .infra
            .as_ref()
            .unwrap()
            .resources
            .as_ref()
            .unwrap()
            .env_vars[0]
            .clone();
        let secrets =
            |name: &str| (name == "SECRETS").then(|| r#"{"token": "s3cret"}"#.to_string());
        assert_eq!(resolve(&cfg, &var, "users", secrets).unwrap(), "s3cret");
        let err = resolve(&cfg, &var, "users", |_| None).unwrap_err();
        assert_eq!(
            err,
            ValueError::ResolveSecret {
                name: "TOKEN".into(),
                secret: "Token".into(),
                source: ResolveError::EnvVarNotFound,
            }
        );
    }

    #[test]
    fn a_template_is_instead_of_a_value_and_names_its_secrets() {
        let both = pb::EnvVar {
            value: embedded("x"),
            ..templated("A", &["users"], &["text"])
        };
        assert_eq!(
            check(&config(vec![both]), []),
            Err(EnvVarError::ValueAndTemplate { name: "A".into() })
        );
        let unnamed = templated("A", &["users"], &["$"]);
        assert_eq!(
            check(&config(vec![unnamed]), []),
            Err(EnvVarError::UnnamedSecret { name: "A".into() })
        );
    }

    fn parts(template: &pb::env_var::Template) -> Vec<String> {
        use pb::env_var::template::part::Part;
        template
            .parts
            .iter()
            .map(|p| match &p.part {
                Some(Part::Text(text)) => text.clone(),
                Some(Part::Secret(name)) => format!("${name}"),
                None => String::new(),
            })
            .collect()
    }

    #[test]
    fn text_reads_a_secret_where_it_writes_one() {
        let template = parse_template_text("postgres://app:${secret:DbPassword}@db")
            .unwrap()
            .unwrap();
        assert_eq!(parts(&template), ["postgres://app:", "$DbPassword", "@db"]);
        assert_eq!(
            template_text(&template).unwrap(),
            "postgres://app:${secret:DbPassword}@db"
        );

        // Text that reads none is as written, `$` and `\` included.
        for text in ["plain", "a$b", "${HOME}", "C:\\dir", "${secret"] {
            assert_eq!(parse_template_text(text), Ok(None), "{text}");
        }

        // An escaped reference is text, and round-trips.
        let escaped = parse_template_text("\\${secret:X}").unwrap().unwrap();
        assert_eq!(parts(&escaped), ["${secret:X}"]);
        assert_eq!(template_text(&escaped).unwrap(), "\\${secret:X}");

        // A reference that names no secret is an error.
        for text in ["${secret:}", "${secret:my-key}", "${secret:Key"] {
            assert!(parse_template_text(text).is_err(), "{text}");
        }

        // A backslash just before a secret can't be written.
        let unwritable = templated("A", &[], &["dir\\", "$Key"]).template.unwrap();
        assert_eq!(template_text(&unwritable), None);
    }
}
