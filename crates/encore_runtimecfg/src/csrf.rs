//! A gateway's `csrf` setting (gateway ADR 0010), as `encore.gateway.json`,
//! a service's `gateway` section and an infra config give it: `false`, or the
//! origins it trusts and the paths it exempts. Each origin and path is
//! checked as it is read, so that what the file says is what the gateway
//! compares.

use serde::{Deserialize, Serialize};

use crate::origins::{self, Host, Origin};

/// A gateway's `csrf`: off, or on with what it trusts and exempts. Absent,
/// it is on, trusting and exempting nothing beyond its CORS policy.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Csrf {
    /// `"csrf": false`.
    Off,
    On(CsrfSettings),
}

/// What a gateway's CSRF check trusts and exempts besides its CORS policy.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CsrfSettings {
    /// Origins that may send unsafe requests though the CORS policy does
    /// not let them read the answers, each as a browser sends `Origin`.
    #[serde(deserialize_with = "trusted_origins")]
    pub trusted_origins: Vec<String>,
    /// Paths exempt from the check, written decoded: an exact path, or every
    /// path under one ending in `/`.
    #[serde(deserialize_with = "bypass_patterns")]
    pub insecure_bypass_patterns: Vec<String>,
}

impl Csrf {
    /// As a runtime config gives it.
    pub fn to_proto(&self) -> crate::pb::gateway::Csrf {
        match self {
            Csrf::Off => crate::pb::gateway::Csrf {
                disabled: true,
                ..Default::default()
            },
            Csrf::On(settings) => crate::pb::gateway::Csrf {
                disabled: false,
                trusted_origins: settings.trusted_origins.clone(),
                insecure_bypass_patterns: settings.insecure_bypass_patterns.clone(),
            },
        }
    }
}

impl Serialize for Csrf {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Csrf::Off => serializer.serialize_bool(false),
            Csrf::On(settings) => settings.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Csrf {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Csrf;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an object of trusted_origins and insecure_bypass_patterns, or false")
            }

            fn visit_bool<E: serde::de::Error>(self, on: bool) -> Result<Csrf, E> {
                match on {
                    false => Ok(Csrf::Off),
                    true => Err(E::custom(
                        "\"csrf\": true says nothing: a gateway's CSRF check is on unless \
                         turned off, so leave `csrf` out, or give {}, for the default, or false \
                         to turn it off",
                    )),
                }
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Csrf, A::Error> {
                CsrfSettings::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(Csrf::On)
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

fn trusted_origins<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    checked(d, "trusted_origins", check_trusted_origin)
}

fn bypass_patterns<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    checked(d, "insecure_bypass_patterns", check_bypass_pattern)
}

/// A list of strings, each of which `check` accepts.
fn checked<'de, D: serde::Deserializer<'de>>(
    d: D,
    key: &str,
    check: fn(&str) -> Result<(), String>,
) -> Result<Vec<String>, D::Error> {
    let entries = Vec::<String>::deserialize(d)?;
    for entry in &entries {
        check(entry)
            .map_err(|problem| serde::de::Error::custom(format!("{key}: {entry:?} {problem}")))?;
    }
    Ok(entries)
}

/// Checks that `origin` is written exactly as a browser sends `Origin`:
/// `http` or `https`, a lowercase host, and a port only if it is not the
/// scheme's. Any other spelling would never match, so the error says the
/// one to write.
pub fn check_trusted_origin(origin: &str) -> Result<(), String> {
    if origin == "null" {
        return Err(
            "is \"null\", which an opaque page (a sandboxed frame, a file) sends: \
             trusting it would trust every such page"
                .to_string(),
        );
    }
    let (scheme, host, port) = match origins::parse(origin)? {
        Origin::CatchAll => {
            return Err("is \"*\": a trusted origin is one origin, as a browser sends it".into());
        }
        Origin::Origin {
            host: Host::Pattern(_),
            ..
        } => {
            return Err(
                "is a pattern: a trusted origin is one origin, as a browser sends it".into(),
            );
        }
        Origin::Origin {
            scheme,
            host: Host::Exact(host),
            port,
        } => (scheme, host, port),
    };
    let host = match host.contains(':') {
        true => format!("[{host}]"),
        false => host,
    };
    let port = match (scheme.as_str(), port) {
        ("https", Some(443)) | ("http", Some(80)) | (_, None) => String::new(),
        (_, Some(port)) => format!(":{port}"),
    };
    let canonical = format!("{scheme}://{host}{port}");
    if canonical != origin {
        return Err(format!(
            "would never match: a browser sends it as {canonical:?}"
        ));
    }
    Ok(())
}

/// Checks that `pattern` is a path as Go's `http.CrossOriginProtection`
/// reads one: `/a/b`, that path alone, or `/a/`, every path under it. What Go
/// would read as more than a path is refused rather than meaning something
/// else here: a method or host before the path, or a `{name}` wildcard.
pub fn check_bypass_pattern(pattern: &str) -> Result<(), String> {
    if !pattern.starts_with('/') {
        return Err(
            "does not start with \"/\": a pattern is a path alone, without a method or host"
                .to_string(),
        );
    }
    if pattern.contains(['{', '}']) {
        return Err(
            "has a wildcard: a pattern is an exact path, or one ending in \"/\" for \
                    every path under it"
                .to_string(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csrf_is_false_or_what_it_trusts_and_exempts() {
        let parse = |json: &str| serde_json::from_str::<Csrf>(json).map_err(|e| e.to_string());
        assert_eq!(parse("false"), Ok(Csrf::Off));
        assert_eq!(parse("{}"), Ok(Csrf::On(CsrfSettings::default())));
        assert_eq!(
            parse(
                r#"{"trusted_origins": ["https://www.example.com"], "insecure_bypass_patterns": ["/auth/saml/acs"]}"#
            ),
            Ok(Csrf::On(CsrfSettings {
                trusted_origins: vec!["https://www.example.com".into()],
                insecure_bypass_patterns: vec!["/auth/saml/acs".into()],
            }))
        );
        for (bad, want) in [
            ("true", "says nothing"),
            (
                r#"{"trusted_origin": []}"#,
                "unknown field `trusted_origin`",
            ),
            (
                r#"{"trusted_origins": ["https://x.com:443"]}"#,
                r#"trusted_origins: "https://x.com:443" would never match"#,
            ),
            (
                r#"{"insecure_bypass_patterns": ["POST /hook"]}"#,
                r#"insecure_bypass_patterns: "POST /hook" does not start with"#,
            ),
        ] {
            let err = parse(bad).unwrap_err();
            assert!(err.contains(want), "{bad}: {err}");
        }
        for csrf in [
            Csrf::Off,
            parse(r#"{"trusted_origins": ["https://a.com"]}"#).unwrap(),
        ] {
            let json = serde_json::to_string(&csrf).unwrap();
            assert_eq!(parse(&json), Ok(csrf));
        }
    }

    #[test]
    fn a_trusted_origin_is_spelled_as_a_browser_sends_it() {
        for ok in [
            "https://app.example.com",
            "http://localhost:3000",
            "https://example.com:8443",
            "http://[::1]:8080",
        ] {
            assert_eq!(check_trusted_origin(ok), Ok(()), "{ok}");
        }
        for (bad, want) in [
            ("https://App.example.com", "\"https://app.example.com\""),
            ("https://x.com:443", "\"https://x.com\""),
            ("http://x.com:80", "\"http://x.com\""),
            ("HTTPS://x.com", "\"https://x.com\""),
            ("https://x.com.", "\"https://x.com\""),
        ] {
            let err = check_trusted_origin(bad).unwrap_err();
            assert!(err.contains(want), "{bad}: {err}");
        }
        for (bad, want) in [
            ("null", "opaque"),
            ("*", "one origin"),
            ("https://*.example.com", "pattern"),
            ("https://x.com/", "path"),
            ("https://x.com/app", "path"),
            ("x.com", "no scheme"),
            ("ftp://x.com", "scheme"),
        ] {
            let err = check_trusted_origin(bad).unwrap_err();
            assert!(err.contains(want), "{bad}: {err}");
        }
    }

    #[test]
    fn a_bypass_pattern_is_a_path_alone() {
        for ok in ["/", "/auth/saml/acs", "/payments/return/", "/a b/c:d"] {
            assert_eq!(check_bypass_pattern(ok), Ok(()), "{ok}");
        }
        for (bad, want) in [
            ("POST /hook", "method or host"),
            ("example.com/hook", "method or host"),
            ("hook", "method or host"),
            ("", "method or host"),
            ("/users/{id}", "wildcard"),
            ("/files/{path...}", "wildcard"),
            ("/{$}", "wildcard"),
        ] {
            let err = check_bypass_pattern(bad).unwrap_err();
            assert!(err.contains(want), "{bad}: {err}");
        }
    }
}
