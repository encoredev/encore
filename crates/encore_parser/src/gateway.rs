//! Gateway-configuration frontend: turns the contents of an
//! `encore.gateway.json` file into the language-agnostic [`crate::ir::Gateway`].
//!
//! The config-file analogue of [`crate::service`] and [`crate::frontend`], but
//! much smaller: a stock gateway declares no code (one with code is a Service
//! with a `gateway` section, ADR 0008), so there is no `lang` and no
//! strategy machinery to resolve. Unknown top-level keys are rejected rather
//! than tolerated — the file has few enough fields that a typo is far more
//! likely than a forward-compatible extension, and silently ignoring a
//! misspelled `cors` would leave an origin quietly unallowed.

use serde::Deserialize;

use crate::ir::{Cors, Csrf, Gateway, GatewayExpose, GatewayHost, GatewayPaths};
use crate::service::{ConfigError, DEFAULT_GATEWAY_REMOVED, check_component_name};

/// The on-disk shape of an `encore.gateway.json` file.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    name: Option<String>,
    /// The JSON schema an editor checks the file against, named by URL.
    /// Encore ignores it.
    #[serde(default, rename = "$schema")]
    #[allow(dead_code)]
    schema: Option<serde::de::IgnoredAny>,
    /// What `default` once said, read only to refuse it.
    #[serde(default)]
    default: Option<serde_json::Value>,
    #[serde(default)]
    cors: Option<Cors>,
    #[serde(default)]
    paths: Option<GatewayPaths>,
    #[serde(default)]
    csrf: Option<Csrf>,
    #[serde(default)]
    expose: Option<serde_json::Value>,
    #[serde(default)]
    tags: Option<serde_json::Value>,
}

/// Parse the contents of an `encore.gateway.json` file at `file_path` into a
/// [`Gateway`], returning a human-readable message describing the first problem
/// found. `file_path`'s parent directory becomes the gateway's
/// [`root_dir`](Gateway::root_dir).
pub fn parse_config(text: &str, file_path: &str) -> Result<Gateway, String> {
    parse_config_at(text, file_path).map_err(|e| e.message)
}

/// [`parse_config`], with the position of a problem that is about one value.
///
/// A gateway's name follows the service-name rule: it names the generated
/// client's file, and the gateway a frontend configures it for.
pub(crate) fn parse_config_at(text: &str, file_path: &str) -> Result<Gateway, ConfigError> {
    let raw: RawConfig = serde_json::from_str(text).map_err(|e| {
        format!(
            "invalid encore.gateway.json: {e}{}",
            cors_key_hint(&e.to_string())
        )
    })?;

    let name = check_component_name(text, "encore.gateway.json", "gateway", raw.name)?;
    if raw.default.is_some() {
        return Err(DEFAULT_GATEWAY_REMOVED.to_string().into());
    }
    let expose = match raw.expose {
        None => Vec::new(),
        Some(value) => crate::expose::parse_rules(value, "\"expose\"", "service")?
            .into_iter()
            .map(|(service, route)| GatewayExpose { service, route })
            .collect(),
    };

    Ok(Gateway {
        name,
        cors: raw.cors,
        paths: raw.paths,
        csrf: raw.csrf,
        root_dir: root_dir(file_path),
        host: GatewayHost::Stock,
        expose,
        frontends: Vec::new(),
        tags: crate::tags::from_config(text, raw.tags)?,
        domain: None,
    })
}

/// A pointer to the key meant, for an error about a CORS key spelled the way
/// it once was, kebab-case: `cors` takes snake_case keys, as
/// `encore.service.json` does. Empty for any other error.
pub(crate) fn cors_key_hint(error: &str) -> String {
    let Some(key) = error
        .split_once("unknown field `")
        .and_then(|(_, rest)| rest.split_once('`'))
        .map(|(key, _)| key)
        .filter(|key| key.contains('-'))
    else {
        return String::new();
    };
    format!(" (CORS keys are snake_case: `{}`)", key.replace('-', "_"))
}

/// The directory containing a gateway's `encore.gateway.json`, given the file's
/// path. Empty when the path has no parent (a bare filename).
fn root_dir(file_path: &str) -> String {
    std::path::Path::new(file_path)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kebab_case_cors_key_points_to_its_snake_case_name() {
        let err = parse_config(
            r#"{ "name": "api", "cors": { "allow-origins-with-credentials": [] } }"#,
            "api/encore.gateway.json",
        )
        .unwrap_err();
        assert!(
            err.contains("(CORS keys are snake_case: `allow_origins_with_credentials`)"),
            "{err}"
        );
    }

    #[test]
    fn parses_a_minimal_config() {
        let gw = parse_config(r#"{ "name": "api" }"#, "gateways/api/encore.gateway.json").unwrap();
        assert_eq!(gw.name, "api");
        assert_eq!(gw.cors, None);
        assert!(gw.expose.is_empty());
        assert_eq!(gw.root_dir, "gateways/api");
    }

    #[test]
    fn takes_a_json_schema_reference() {
        let gw = parse_config(
            r#"{ "$schema": "https://encore.dev/schemas/gateway.schema.json", "name": "api" }"#,
            "api/encore.gateway.json",
        )
        .unwrap();
        assert_eq!(gw.name, "api");
    }

    #[test]
    fn refuses_the_default_flag() {
        let err = parse_config(
            r#"{ "name": "admin", "default": true }"#,
            "admin/encore.gateway.json",
        )
        .unwrap_err();
        assert!(err.contains("no longer supported"), "{err}");
    }

    #[test]
    fn parses_its_expose_rules() {
        let gw = parse_config(
            r#"{ "name": "api", "expose": [
                { "service": "users", "path": "/users/{id}" },
                { "service": "blog", "src": "/api/{*rest}", "dst": "/{*rest}" },
                { "service": "shop", "grpc": ["shop.v1.ProductService"] }
            ] }"#,
            "api/encore.gateway.json",
        )
        .unwrap();
        assert_eq!(gw.expose.len(), 3);
        assert_eq!(gw.expose[0].service, "users");
        assert_eq!(
            gw.expose[1].route,
            crate::ir::ExposeRoute::Rewrite {
                src: "/api/{*rest}".into(),
                dst: "/{*rest}".into()
            }
        );
        let err = parse_config(
            r#"{ "name": "api", "expose": [{ "gateway": "api", "path": "/x" }] }"#,
            "api/encore.gateway.json",
        )
        .unwrap_err();
        assert!(err.contains("\"expose\"[0]"), "{err}");
    }

    #[test]
    fn parses_a_cors_policy() {
        let gw = parse_config(
            r#"{
                "name": "admin",
                "cors": {
                    "allow_origins_with_credentials": ["https://admin.example.com"],
                    "allow_origins_without_credentials": ["*"],
                    "allow_headers": ["x-tenant"],
                    "expose_headers": ["x-request-id"]
                }
            }"#,
            "admin/encore.gateway.json",
        )
        .unwrap();
        let cors = gw.cors_policy().expect("cors parsed").clone();
        assert_eq!(
            cors.allow_origins_with_credentials,
            ["https://admin.example.com"]
        );
        assert_eq!(
            cors.allow_origins_without_credentials,
            Some(vec!["*".to_string()])
        );
        assert_eq!(cors.allow_headers, vec!["x-tenant"]);
        assert_eq!(cors.expose_headers, vec!["x-request-id"]);
        assert!(cors.auto_allow_headers && cors.auto_expose_headers);
        assert_eq!(cors.local, None);
    }

    #[test]
    fn no_origin_is_allowed_every_origin_with_credentials() {
        let cors = |json: &str| {
            parse_config(
                &format!(r#"{{ "name": "api", "cors": {json} }}"#),
                "api/encore.gateway.json",
            )
            .map(|gw| gw.cors_policy().expect("cors parsed").clone())
        };
        let err = cors(r#"{ "allow_origins_with_credentials": ["*"] }"#).unwrap_err();
        assert!(err.contains("can't allow every origin"), "{err}");
        assert!(
            err.contains("list the gateway in their `gateways`"),
            "{err}"
        );
        // No origin listed is none given when deployed: it is refused.
        for empty in [
            r#"{ "allow_origins_without_credentials": [] }"#,
            r#"{ "local": { "allow_origins_without_credentials": [] } }"#,
        ] {
            let err = cors(empty).unwrap_err();
            assert!(err.contains("lists no origin"), "{err}");
        }
        // The unsafe form is gone, locally too: it says what to write.
        for unsafe_all in [
            r#"{ "allow_origins_with_credentials": { "unsafe": "*" } }"#,
            r#"{ "local": { "allow_origins_with_credentials": { "unsafe": "*" } } }"#,
            r#"{ "local": { "allow_origins_with_credentials": ["*"] } }"#,
        ] {
            let err = cors(unsafe_all).unwrap_err();
            assert!(
                err.contains("list the origins allowed with credentials; the app's frontends"),
                "{err}"
            );
        }
        // A wildcard within an origin is no wildcard for every origin.
        let some =
            cors(r#"{ "allow_origins_with_credentials": ["https://*.example.com"] }"#).unwrap();
        assert_eq!(
            some.allow_origins_with_credentials,
            ["https://*.example.com"]
        );
    }

    #[test]
    fn refuses_allow_frontends() {
        let err = parse_config(
            r#"{ "name": "api", "cors": { "allow_frontends": ["web", "admin"] } }"#,
            "api/encore.gateway.json",
        )
        .unwrap_err();
        assert!(
            err.contains("`allow_frontends` is no longer supported"),
            "{err}"
        );
        assert!(err.contains("each frontend's `gateways`"), "{err}");
    }

    #[test]
    fn cors_false_turns_it_off() {
        let gw = parse_config(
            r#"{ "name": "api", "cors": false }"#,
            "api/encore.gateway.json",
        )
        .unwrap();
        assert_eq!(gw.cors, Some(Cors::Off));
        assert!(gw.cors_off());
        assert_eq!(gw.cors_policy(), None);
        // `true` says nothing: CORS is on unless turned off.
        let err = parse_config(
            r#"{ "name": "api", "cors": true }"#,
            "api/encore.gateway.json",
        )
        .unwrap_err();
        assert!(err.contains("\"cors\": true is not a policy"), "{err}");
        for other in ["\"off\"", "[]", "0"] {
            let config = format!(r#"{{ "name": "api", "cors": {other} }}"#);
            assert!(
                parse_config(&config, "api/encore.gateway.json").is_err(),
                "{other}"
            );
        }
    }

    #[test]
    fn local_runs_and_endpoint_headers_have_their_own_keys() {
        let gw = parse_config(
            r#"{
                "name": "api",
                "cors": {
                    "auto_allow_headers": false,
                    "local": {
                        "allow_origins_with_credentials": ["http://myapp.test:*"],
                        "allow_private_network_access": true
                    }
                }
            }"#,
            "api/encore.gateway.json",
        )
        .unwrap();
        let cors = gw.cors_policy().unwrap().clone();
        assert!(!cors.auto_allow_headers && cors.auto_expose_headers);
        let local = cors.local.unwrap();
        assert!(local.allow_private_network_access);
        assert_eq!(
            local.allow_origins_with_credentials.unwrap(),
            ["http://myapp.test:*"]
        );
        // Private network access is a local setting only.
        assert!(
            parse_config(
                r#"{ "name": "api", "cors": { "allow_private_network_access": true } }"#,
                "api/encore.gateway.json",
            )
            .is_err()
        );
    }

    #[test]
    fn cors_fields_all_default_to_empty() {
        let gw = parse_config(
            r#"{ "name": "api", "cors": {} }"#,
            "api/encore.gateway.json",
        )
        .unwrap();
        assert_eq!(gw.cors, Some(Cors::On(crate::ir::GatewayCors::default())));
    }

    #[test]
    fn requires_a_non_empty_name() {
        assert!(parse_config("{}", "encore.gateway.json").is_err());
        assert!(parse_config(r#"{ "name": "" }"#, "encore.gateway.json").is_err());
    }

    #[test]
    fn requires_a_lowercase_dns_label_name() {
        // It is a hostname, as a service's name is.
        assert!(parse_config(r#"{ "name": "public-api" }"#, "encore.gateway.json").is_ok());
        for name in ["public_api", "PublicApi", "1api", "api/v2", "-api"] {
            let err = parse_config(&format!(r#"{{ "name": "{name}" }}"#), "encore.gateway.json")
                .expect_err(name);
            assert!(
                err.starts_with(&format!("invalid gateway name {name:?}")),
                "{err}"
            );
        }
        // Valid, but reserved: it shares the services' namespace.
        for name in ["all", "shared"] {
            let err = parse_config(&format!(r#"{{ "name": "{name}" }}"#), "encore.gateway.json")
                .unwrap_err();
            assert!(
                err.starts_with(&format!("gateway name {name:?} is reserved")),
                "{err}"
            );
        }
    }

    #[test]
    fn rejects_unknown_keys() {
        // A misspelled key must fail loudly: silently ignoring "cros" would
        // leave the gateway denying every origin the author meant to allow.
        let err = parse_config(
            r#"{ "name": "api", "cros": {} }"#,
            "api/encore.gateway.json",
        )
        .unwrap_err();
        assert!(err.contains("cros"), "{err}");

        let err = parse_config(
            r#"{ "name": "api", "cors": { "allow_origins": [] } }"#,
            "api/encore.gateway.json",
        )
        .unwrap_err();
        assert!(err.contains("allow_origins"), "{err}");
    }

    #[test]
    fn root_dir_is_the_containing_directory() {
        let gw = parse_config(r#"{ "name": "api" }"#, "encore.gateway.json").unwrap();
        assert_eq!(gw.root_dir, "", "a bare filename has no parent directory");
    }

    #[test]
    fn parses_paths_options_with_reject_defaults() {
        use crate::ir::PathAction;

        let default_gw = parse_config(r#"{ "name": "api" }"#, "api/encore.gateway.json").unwrap();
        assert_eq!(default_gw.paths, None);
        assert_eq!(
            default_gw.paths_policy(),
            GatewayPaths {
                encoded_slashes: PathAction::Reject,
                duplicate_slashes: PathAction::Reject,
            }
        );

        let empty_paths = parse_config(
            r#"{ "name": "api", "paths": {} }"#,
            "api/encore.gateway.json",
        )
        .unwrap();
        assert_eq!(empty_paths.paths, Some(GatewayPaths::default()));

        let normalized = parse_config(
            r#"{ "name": "api", "paths": { "encoded_slashes": "normalize", "duplicate_slashes": "normalize" } }"#,
            "api/encore.gateway.json",
        )
        .unwrap();
        assert_eq!(
            normalized.paths,
            Some(GatewayPaths {
                encoded_slashes: PathAction::Normalize,
                duplicate_slashes: PathAction::Normalize,
            })
        );

        let mixed = parse_config(
            r#"{ "name": "api", "paths": { "duplicate_slashes": "normalize" } }"#,
            "api/encore.gateway.json",
        )
        .unwrap();
        assert_eq!(
            mixed.paths,
            Some(GatewayPaths {
                encoded_slashes: PathAction::Reject,
                duplicate_slashes: PathAction::Normalize,
            })
        );
    }

    #[test]
    fn parses_csrf_off_or_what_it_trusts_and_exempts() {
        use crate::ir::CsrfSettings;

        let parse = |json: &str| parse_config(json, "api/encore.gateway.json");
        assert_eq!(parse(r#"{ "name": "api" }"#).unwrap().csrf, None);
        assert_eq!(
            parse(r#"{ "name": "api", "csrf": false }"#).unwrap().csrf,
            Some(Csrf::Off)
        );
        assert_eq!(
            parse(r#"{ "name": "api", "csrf": {} }"#).unwrap().csrf,
            Some(Csrf::On(CsrfSettings::default()))
        );
        assert_eq!(
            parse(
                r#"{ "name": "api", "csrf": {
                    "trusted_origins": ["https://www.example.com"],
                    "insecure_bypass_patterns": ["/auth/saml/acs", "/payments/return/"]
                } }"#
            )
            .unwrap()
            .csrf,
            Some(Csrf::On(CsrfSettings {
                trusted_origins: vec!["https://www.example.com".into()],
                insecure_bypass_patterns: vec!["/auth/saml/acs".into(), "/payments/return/".into()],
            }))
        );

        for (json, want) in [
            (r#"{ "name": "api", "csrf": true }"#, "says nothing"),
            (
                r#"{ "name": "api", "csrf": { "trusted_origins": ["https://X.com"] } }"#,
                "a browser sends it as \"https://x.com\"",
            ),
            (
                r#"{ "name": "api", "csrf": { "insecure_bypass_patterns": ["/users/{id}"] } }"#,
                "wildcard",
            ),
            (
                r#"{ "name": "api", "csrf": { "bypass": [] } }"#,
                "unknown field `bypass`",
            ),
        ] {
            let err = parse(json).unwrap_err();
            assert!(err.contains(want), "{json}: {err}");
        }
    }

    #[test]
    fn rejects_invalid_paths_keys_and_values() {
        let err = parse_config(
            r#"{ "name": "api", "paths": { "encoded_slashes": "allow" } }"#,
            "api/encore.gateway.json",
        )
        .unwrap_err();
        assert!(err.contains("allow"), "{err}");

        let err = parse_config(
            r#"{ "name": "api", "paths": { "merge_slashes": "normalize" } }"#,
            "api/encore.gateway.json",
        )
        .unwrap_err();
        assert!(err.contains("merge_slashes"), "{err}");
    }
}
