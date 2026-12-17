//! The runtime configuration an Encore process starts with, shared by every v2
//! crate that builds one, reads one or cuts one up.
//!
//! [`pb`] holds the generated `encore.runtime.v1` types: [`pb::RuntimeConfig`],
//! injected into a process when it starts, and [`pb::ContainerSpec`], baked
//! into an image. They are generated here and nowhere else among the v2 crates
//! — `encore_lib` and `encore_sdk_core` re-export them — so a config built by
//! the CLI, sliced by the supervisor and read by the SDK is one Rust type
//! throughout.
//!
//! - [`encoding`] turns a config into, and back out of, the forms a process is
//!   handed it in.
//! - [`env_vars`] checks the environment variables a config gives services,
//!   and resolves their values.
//! - [`infracfg`] converts the user-facing JSON infra config into a runtime
//!   config.
//! - [`sampling`] validates head-sampling rules.
//! - [`load_from_env`] finds a process's config in its environment.
//! - [`slice`] cuts a container's config into the part each of its processes
//!   is handed.
//! - `push` (the `push` feature) is the gRPC service a process takes Pub/Sub
//!   push messages on, at the socket its config names.
//! - `signing` (the `signing` feature) is the gRPC service a gateway program
//!   has its calls signed and verified on, by the supervisor that holds the
//!   keys.

use std::path::PathBuf;

/// How long a container's processes take to shut down when its runtime config
/// does not say: the SDK's own default, which the supervisor waits for, and
/// which a deployer only lengthens for a Worker declared to take longer.
pub const DEFAULT_GRACEFUL_SHUTDOWN: std::time::Duration = std::time::Duration::from_secs(5);

pub mod csrf;
pub mod descriptor_set;
pub mod encoding;
pub mod env_vars;
pub mod infracfg;
mod json;
pub mod observability;
pub mod origins;
pub mod redact;
pub mod route_match;
pub mod sampling;
pub mod scrub;
pub mod secretdata;
pub mod slice;

pub use origins::{OriginError, check_origins};

/// The generated `encore.runtime.v1` package.
///
/// Removed standalone collector fields are ignored in binary protobuf and
/// discarded on re-encoding. Their tags and names remain reserved. JSON
/// rejects these fields, including empty arrays, as unknown configuration.
pub mod pb {
    include!("generated/encore.runtime.v1.rs");

    impl gateway::Cors {
        /// The origins allowed to make requests with credentials. The
        /// message is shared with v1's runtimes, whose oneof also says
        /// "every origin" (`unsafe_allow_all_origins_with_credentials`);
        /// gateway ADR 0006 has no such thing, so that reads as none.
        pub fn credentialed_origins(&self) -> &[String] {
            match &self.allowed_origins_with_credentials {
                Some(gateway::cors::AllowedOriginsWithCredentials::AllowedOrigins(list)) => {
                    &list.allowed_origins
                }
                _ => &[],
            }
        }

        /// Whether the config says "every origin, with credentials", which
        /// only v1's runtimes honor.
        // Says whether the config uses it, so that it can be refused.
        #[allow(deprecated)]
        pub fn unsafe_all_origins(&self) -> bool {
            matches!(
                self.allowed_origins_with_credentials,
                Some(
                    gateway::cors::AllowedOriginsWithCredentials::UnsafeAllowAllOriginsWithCredentials(
                        true
                    )
                )
            )
        }

        /// Sets the origins allowed with credentials to `origins`.
        pub fn set_credentialed_origins(&mut self, origins: Vec<String>) {
            self.allowed_origins_with_credentials = credentialed(origins);
        }

        /// The origins allowed with credentials, to change: none if the
        /// config said "every origin", which v2 does not honor.
        pub fn credentialed_origins_mut(&mut self) -> &mut Vec<String> {
            if !matches!(
                self.allowed_origins_with_credentials,
                Some(gateway::cors::AllowedOriginsWithCredentials::AllowedOrigins(_))
            ) {
                self.set_credentialed_origins(Vec::new());
            }
            match &mut self.allowed_origins_with_credentials {
                Some(gateway::cors::AllowedOriginsWithCredentials::AllowedOrigins(list)) => {
                    &mut list.allowed_origins
                }
                _ => unreachable!("set above"),
            }
        }
    }

    /// `origins` as a gateway's CORS lists the origins it allows with
    /// credentials.
    pub fn credentialed<S: Into<String>>(
        origins: impl IntoIterator<Item = S>,
    ) -> Option<gateway::cors::AllowedOriginsWithCredentials> {
        Some(
            gateway::cors::AllowedOriginsWithCredentials::AllowedOrigins(
                gateway::CorsAllowedOrigins {
                    allowed_origins: origins.into_iter().map(Into::into).collect(),
                },
            ),
        )
    }
}

/// The generated `encore.runtime.push.v1` package: the `PubSubPush` service a
/// process serves at its runtime config's `HostedService.push_socket`, and
/// the client `encore-pubsub-push` delivers with, for the gateway and the
/// supervisor.
#[cfg(feature = "push")]
// Tonic's generated API returns its unboxed Status type.
#[allow(clippy::result_large_err)]
pub mod push {
    include!("generated/encore.runtime.push.v1.rs");
}

/// The generated `encore.runtime.signing.v1` package: the `CallSigning`
/// service the supervisor serves its gateway programs, which hold no signing
/// keys, and the client they call it with (`encore-call-signing`).
#[cfg(feature = "signing")]
// Tonic's generated API returns its unboxed Status type.
#[allow(clippy::result_large_err)]
pub mod signing {
    include!("generated/encore.runtime.signing.v1.rs");
}

/// The `AppSecret.services` entry that gives a secret to every service.
pub const EVERY_SERVICE: &str = "*";

/// Holds a runtime config, encoded as [`encoding::encode_env_value`] does.
pub const RUNTIME_CONFIG_ENV: &str = "ENCORE_RUNTIME_CONFIG";

/// Names a file holding a runtime config, read as [`encoding::decode_file`]
/// does.
pub const RUNTIME_CONFIG_PATH_ENV: &str = "ENCORE_RUNTIME_CONFIG_PATH";

/// Names a JSON infra config, converted by [`infracfg::map_infra_to_runtime`].
pub const INFRA_CONFIG_PATH_ENV: &str = "ENCORE_INFRA_CONFIG_PATH";

/// Why a runtime config could not be loaded from the environment.
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("{var} is not valid unicode")]
    NotUnicode { var: &'static str },

    #[error("could not read {}", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("{}: {source}", path.display())]
    InfraConfig {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },

    // The packed secrets error only names its source variable. Other
    // mapping errors can contain values supplied by the environment.
    #[error("{}{}", path.display(), match source {
        infracfg::MapError::Secrets(_) => format!(": {source}"),
        _ => " is not a valid infra config".to_owned(),
    })]
    MapInfraConfig {
        path: PathBuf,
        #[source]
        source: infracfg::MapError,
    },

    #[error("{} is not a usable infra config", path.display())]
    InfraConfigRoutes {
        path: PathBuf,
        #[source]
        source: RouteError,
    },

    #[error("{} is not a usable infra config", path.display())]
    InfraConfigOrigins {
        path: PathBuf,
        #[source]
        source: OriginError,
    },
    #[error("{from} does not hold a valid runtime config")]
    Decode {
        /// The variable or file the config was read from.
        from: String,
        #[source]
        source: encoding::DecodeError,
    },
}

/// Why a runtime config's routes are unusable.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("route {path:?} of service {service:?}: {problem}")]
pub struct RouteError {
    pub service: String,
    pub path: String,
    pub problem: String,
}

/// Checks that each route of every service `cfg` hosts lists its redaction
/// rules usably: each entry names a rule kind, none twice, and each JSON rule
/// has valid [`scrub`] entries.
pub fn check_routes(cfg: &pb::RuntimeConfig) -> Result<(), RouteError> {
    use pb::endpoint::Recording;
    use pb::redaction_rules::Rules;
    let Some(deployment) = &cfg.deployment else {
        return Ok(());
    };
    let colocated = deployment
        .gateway_program
        .iter()
        .flat_map(|p| &p.colocated_services);
    for service in deployment.hosted_services.iter().chain(colocated) {
        for route in &service.routes {
            let Some(Recording::Redaction(redaction)) =
                route.endpoint.as_ref().and_then(|e| e.recording.as_ref())
            else {
                continue;
            };
            for (direction, listed) in [
                ("request", &redaction.request),
                ("response", &redaction.response),
            ] {
                let mut seen = Vec::new();
                for entry in listed {
                    let problem = match &entry.rules {
                        None => Some(format!("a {direction} redaction entry names no rule")),
                        Some(rules) => {
                            let format = match rules {
                                Rules::Protobuf(_) => "protobuf",
                                Rules::Json(_) => "json",
                                Rules::Form(_) => "form",
                                Rules::Omit(_) => "omit",
                            };
                            let twice = seen.contains(&format);
                            seen.push(format);
                            let unread = match rules {
                                Rules::Json(j) => {
                                    j.paths.iter().find_map(|p| scrub::validate(p).err())
                                }
                                Rules::Protobuf(_) | Rules::Form(_) | Rules::Omit(_) => None,
                            };
                            match (twice, unread) {
                                (true, _) => {
                                    Some(format!("{direction} redaction lists {format} twice"))
                                }
                                (false, Some(err)) => Some(format!("{direction} redaction: {err}")),
                                (false, None) => None,
                            }
                        }
                    };
                    if let Some(problem) = problem {
                        return Err(RouteError {
                            service: service.name.clone(),
                            path: route.path.clone(),
                            problem,
                        });
                    }
                }
            }
        }
    }
    Ok(())
}

/// Loads a process's runtime config from its environment.
///
/// Looks, in order, for an infra config named by `ENCORE_INFRA_CONFIG_PATH`,
/// a config in `ENCORE_RUNTIME_CONFIG`, and a config file named by
/// `ENCORE_RUNTIME_CONFIG_PATH`. Returns `None` if none of them is set.
///
/// The infra config coming first is long-standing behaviour, and the reason a
/// process handed a runtime config must never also inherit
/// `ENCORE_INFRA_CONFIG_PATH`: it would win.
pub fn load_from_env() -> Result<Option<pb::RuntimeConfig>, LoadError> {
    load(|name| std::env::var(name))
}

/// [`load_from_env`], reading variables through `lookup` so the precedence can
/// be tested without touching the process environment.
fn load(
    lookup: impl Fn(&str) -> Result<String, std::env::VarError>,
) -> Result<Option<pb::RuntimeConfig>, LoadError> {
    let var = |name: &'static str| match lookup(name) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(LoadError::NotUnicode { var: name }),
    };

    if let Some(path) = var(INFRA_CONFIG_PATH_ENV)? {
        let path = PathBuf::from(path);
        let json = std::fs::read_to_string(&path).map_err(|source| LoadError::Read {
            path: path.clone(),
            source,
        })?;
        let infra = infracfg::parse(&json, &lookup).map_err(|source| LoadError::InfraConfig {
            path: path.clone(),
            source,
        })?;
        let cfg =
            infracfg::map_with_env(infra, &lookup).map_err(|source| LoadError::MapInfraConfig {
                path: path.clone(),
                source,
            })?;
        check_routes(&cfg).map_err(|source| LoadError::InfraConfigRoutes {
            path: path.clone(),
            source,
        })?;
        check_origins(&cfg).map_err(|source| LoadError::InfraConfigOrigins { path, source })?;
        return Ok(Some(cfg));
    }

    if let Some(value) = var(RUNTIME_CONFIG_ENV)? {
        return encoding::decode_env_value(&value)
            .map(Some)
            .map_err(|source| LoadError::Decode {
                from: RUNTIME_CONFIG_ENV.to_string(),
                source,
            });
    }

    if let Some(path) = var(RUNTIME_CONFIG_PATH_ENV)? {
        let path = PathBuf::from(path);
        let bytes = std::fs::read(&path).map_err(|source| LoadError::Read {
            path: path.clone(),
            source,
        })?;
        return encoding::decode_file(&bytes)
            .map(Some)
            .map_err(|source| LoadError::Decode {
                from: path.display().to_string(),
                source,
            });
    }

    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::env::VarError;

    use super::*;

    fn lookup_in(vars: HashMap<&'static str, String>) -> impl Fn(&str) -> Result<String, VarError> {
        move |name| vars.get(name).cloned().ok_or(VarError::NotPresent)
    }

    fn config_for(app_id: &str) -> pb::RuntimeConfig {
        pb::RuntimeConfig {
            environment: Some(pb::Environment {
                app_id: app_id.to_string(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn nothing_set_is_none() {
        let cfg = load(lookup_in(HashMap::new())).unwrap();
        assert_eq!(cfg, None);
    }

    #[test]
    fn env_value_is_read() {
        let vars = HashMap::from([(
            RUNTIME_CONFIG_ENV,
            encoding::encode_env_value(&config_for("from-env")),
        )]);
        assert_eq!(load(lookup_in(vars)).unwrap(), Some(config_for("from-env")));
    }

    fn config_file(cfg: &pb::RuntimeConfig) -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), prost::Message::encode_to_vec(cfg)).unwrap();
        file
    }

    #[test]
    fn env_value_wins_over_path() {
        let file = config_file(&config_for("from-file"));

        let vars = HashMap::from([
            (
                RUNTIME_CONFIG_ENV,
                encoding::encode_env_value(&config_for("from-env")),
            ),
            (RUNTIME_CONFIG_PATH_ENV, file.path().display().to_string()),
        ]);
        assert_eq!(load(lookup_in(vars)).unwrap(), Some(config_for("from-env")));
    }

    #[test]
    fn path_is_read_when_env_value_is_absent() {
        let file = config_file(&config_for("from-file"));
        let vars = HashMap::from([(RUNTIME_CONFIG_PATH_ENV, file.path().display().to_string())]);
        assert_eq!(
            load(lookup_in(vars)).unwrap(),
            Some(config_for("from-file"))
        );
    }

    #[test]
    fn infra_config_wins_over_runtime_config() {
        let fixtures = format!("{}/resources/test", env!("CARGO_MANIFEST_DIR"));
        let vars = HashMap::from([
            (
                INFRA_CONFIG_PATH_ENV,
                format!("{fixtures}/infra.config.json"),
            ),
            (
                RUNTIME_CONFIG_ENV,
                encoding::encode_env_value(&config_for("from-env")),
            ),
        ]);

        // The converted fixture, as `infracfg`'s own test pins it.
        let expected = std::fs::read(format!("{fixtures}/runtime.pb")).unwrap();
        let expected = <pb::RuntimeConfig as prost::Message>::decode(expected.as_slice()).unwrap();
        assert_eq!(load(lookup_in(vars)).unwrap(), Some(expected));
    }

    #[test]
    fn infra_load_errors_identify_bad_inputs_without_showing_values() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().display().to_string();
        for (config, value, expected) in [
            (
                r#"{"sql_servers":[{"host":"${INPUT}"}]}"#,
                None,
                "sql_servers[0].host: environment variable INPUT is not set",
            ),
            (
                r#"{"sql_servers":[{"databases":{"users":{"max_connections":"${INPUT}"}}}]}"#,
                Some("sensitive"),
                "sql_servers[0].databases.users.max_connections: environment variable INPUT must contain an integer",
            ),
            (
                r#"{"redis":"${INPUT}"}"#,
                Some(r#"{"sensitive":{"max_connections":-1}}"#),
                "redis: environment variable INPUT: max_connections must be a non-negative 32-bit integer",
            ),
            (
                r#"{"secrets":"${INPUT}"}"#,
                Some("sensitive"),
                "secrets: environment variable INPUT must contain a JSON object of strings",
            ),
            (
                r#"{"sql_servers":"${INPUT}"}"#,
                Some(r#"[{"databases":{"sensitive":{"username":[]}},"host":"db"}]"#),
                "sql_servers: invalid value from environment variable INPUT",
            ),
        ] {
            std::fs::write(file.path(), config).unwrap();
            let mut vars = HashMap::from([(INFRA_CONFIG_PATH_ENV, path.clone())]);
            if let Some(value) = value {
                vars.insert("INPUT", value.to_owned());
            }
            let message = load(lookup_in(vars)).unwrap_err().to_string();
            assert!(
                message.contains(&format!("{path}: {expected}")),
                "{message}"
            );
            assert!(!message.contains("sensitive"), "{message}");
        }
    }

    #[test]
    fn infra_substitutes_typed_fields_and_keeps_secret_sources() {
        use pb::secret_data::{Source, SubPath};
        let file = tempfile::NamedTempFile::new().unwrap();
        let config = serde_json::json!({
            "sql_servers": [{
                "host": "${host}:${PORT}",
                "tls_config": {"disabled": "${NO_TLS}"},
                "databases": {"orders": {
                    "username": "${USER}", "password": "${PASSWORD}",
                    "max_connections": "${POOL}"
                }}
            }],
            "redis": {"cache": {
                "host": "localhost", "database_index": {"$env": "INDEX"},
                "auth": {"type": "acl", "username": {"$env": "USER"}, "password": "${PASSWORD}"}
            }},
            "clickhouse_servers": [{"url": "http://localhost", "databases": {"events": {
                "admin_user": {"username": "${USER}", "password": "${PASSWORD}"}
            }}}],
            "secrets": "${SECRETS}"
        });
        let vars = HashMap::from([
            (INFRA_CONFIG_PATH_ENV, file.path().display().to_string()),
            ("host", "sql".into()),
            ("PORT", "5432".into()),
            ("USER", "001".into()),
            ("POOL", "25".into()),
            ("INDEX", "0".into()),
            ("NO_TLS", "true".into()),
            ("SECRETS", r#"{"Key":"value"}"#.into()),
        ]);
        let read = |config: &serde_json::Value| {
            std::fs::write(file.path(), config.to_string()).unwrap();
            load(lookup_in(vars.clone()))
                .unwrap()
                .unwrap()
                .infra
                .unwrap()
        };
        let infra = read(&config);
        let mut legacy = config;
        legacy["sql_servers"][0]["databases"]["orders"]["username"] =
            serde_json::json!({"$env": "USER"});
        legacy["secrets"] = serde_json::json!({"$env": "SECRETS"});
        assert_eq!(infra, read(&legacy));
        let creds = infra.credentials.unwrap();
        let role = &creds.sql_roles[0];
        assert_eq!(role.username, "001");
        let password = Some(Source::Env("PASSWORD".into()));
        assert_eq!(role.password.as_ref().unwrap().source, password);
        let Some(pb::redis_role::Auth::Acl(acl)) = &creds.redis_roles[0].auth else {
            panic!("expected acl")
        };
        assert_eq!(acl.username, "001");
        assert_eq!(acl.password.as_ref().unwrap().source, password);
        assert_eq!(creds.clickhouse_users[0].username, "001");
        assert_eq!(
            creds.clickhouse_users[0].password.as_ref().unwrap().source,
            password
        );
        let resources = infra.resources.unwrap();
        let sql = &resources.sql_clusters[0];
        assert_eq!(sql.servers[0].host, "sql:5432");
        assert!(sql.servers[0].tls_config.is_none());
        assert_eq!(sql.databases[0].conn_pools[0].max_connections, 25);
        let data = resources.app_secrets[0].data.as_ref().unwrap();
        assert_eq!(data.source, Some(Source::Env("SECRETS".into())));
        assert_eq!(data.sub_path, Some(SubPath::JsonKey("Key".into())));
        assert_eq!(
            crate::secretdata::resolve_with(data, |key| vars.get(key).cloned()).unwrap(),
            b"value"
        );
    }

    #[test]
    fn an_infra_config_with_an_invalid_scrub_path_does_not_load() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let infra = r#"{"hosted_services": ["users"], "services": {"users": {"routes": [{
            "path": "/a", "endpoint": {"name": "A", "redaction": {
                "request": [{"json": {"paths": [{"entries": [{}]}]}}]
            }}
        }]}}}"#;
        std::fs::write(file.path(), infra).unwrap();
        let vars = HashMap::from([(INFRA_CONFIG_PATH_ENV, file.path().display().to_string())]);
        let err = load(lookup_in(vars)).unwrap_err();
        assert!(matches!(err, LoadError::InfraConfigRoutes { .. }), "{err}");
    }

    /// A frontend a service hosts is listed at the origins of the gateways
    /// that route its service (gateway ADR 0008); two gateways on one host
    /// still do not load.
    #[test]
    fn an_infra_config_with_a_frontend_on_a_gateways_host_loads() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let infra = r#"{
            "gateways": {"api": {"origins": ["https://app.example.com"]}},
            "frontends": {"web": {"origins": ["https://app.example.com"]}}
        }"#;
        std::fs::write(file.path(), infra).unwrap();
        let vars = HashMap::from([(INFRA_CONFIG_PATH_ENV, file.path().display().to_string())]);
        let cfg = load(lookup_in(vars))
            .unwrap()
            .expect("an infra config is given");
        let resources = cfg.infra.unwrap().resources.unwrap();
        assert_eq!(resources.frontends[0].origins, ["https://app.example.com"]);

        let infra = r#"{
            "gateways": {
                "api": {"origins": ["https://app.example.com"]},
                "admin": {"origins": ["https://app.example.com"]}
            }
        }"#;
        std::fs::write(file.path(), infra).unwrap();
        let vars = HashMap::from([(INFRA_CONFIG_PATH_ENV, file.path().display().to_string())]);
        let err = load(lookup_in(vars)).unwrap_err();
        let LoadError::InfraConfigOrigins { source, .. } = &err else {
            panic!("{err}");
        };
        assert_eq!(
            source.problem,
            "has the host app.example.com, which is gateway \"admin\"'s"
        );
    }

    #[test]
    fn an_infra_config_with_a_gateway_without_origins_does_not_load() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), r#"{"hosted_gateways": ["api"]}"#).unwrap();
        let vars = HashMap::from([(INFRA_CONFIG_PATH_ENV, file.path().display().to_string())]);
        let err = load(lookup_in(vars)).unwrap_err();
        let LoadError::InfraConfigOrigins { source, .. } = &err else {
            panic!("{err}");
        };
        assert_eq!(source.component, "gateway \"api\"");
        assert!(source.problem.starts_with("has no origins"), "{err}");
    }

    #[test]
    fn a_bad_value_names_where_it_came_from() {
        let vars = HashMap::from([(RUNTIME_CONFIG_ENV, "not base64!".to_string())]);
        let err = load(lookup_in(vars)).unwrap_err();
        assert!(
            err.to_string().contains(RUNTIME_CONFIG_ENV),
            "error does not name the variable: {err}"
        );
    }
}
