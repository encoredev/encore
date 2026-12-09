//! Request authorization, shared by the HTTP and gRPC adapters.

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

use super::{DestinationConfigError, ExportError};
#[cfg(feature = "cloud-auth")]
#[path = "auth/cloud.rs"]
mod cloud;
#[cfg(all(test, feature = "cloud-auth"))]
pub(super) use cloud::fake_authorizer;

/// Explicit request authentication. Header values include any scheme prefix.
/// Workload credentials are acquired lazily and never stored in config.
pub enum RequestAuth {
    Header {
        name: String,
        value: String,
    },
    Headers(Vec<(String, String)>),
    #[cfg(feature = "cloud-auth")]
    AwsSigV4 {
        region: String,
        service: String,
    },
    #[cfg(feature = "cloud-auth")]
    GoogleAccessToken,
}

#[cfg_attr(not(feature = "cloud-auth"), allow(dead_code))]
pub(super) struct RequestContext<'a> {
    pub method: &'a str,
    pub url: &'a reqwest::Url,
    pub headers: &'a HeaderMap,
    pub body: &'a [u8],
}

pub(super) enum Authorizer {
    None,
    Headers(HeaderMap),
    #[cfg(feature = "cloud-auth")]
    Cloud(cloud::CloudAuth),
}

fn invalid(reason: &'static str) -> DestinationConfigError {
    DestinationConfigError::Auth(reason)
}

/// Parses authenticated endpoints without echoing userinfo in errors.
pub(super) fn endpoint_url(
    endpoint: &str,
    authenticated: bool,
) -> Result<reqwest::Url, DestinationConfigError> {
    if authenticated
        && endpoint.split_once("://").is_some_and(|(_, rest)| {
            rest.split(['/', '?', '#'])
                .next()
                .unwrap_or_default()
                .contains('@')
        })
    {
        return Err(invalid("auth forbids endpoint userinfo"));
    }
    reqwest::Url::parse(endpoint).map_err(|error| {
        if authenticated {
            invalid("invalid authenticated endpoint")
        } else {
            DestinationConfigError::Endpoint {
                endpoint: endpoint.into(),
                reason: error.to_string(),
            }
        }
    })
}

fn legacy_transport_header(name: &str) -> bool {
    matches!(
        name,
        "host" | "content-type" | "content-length" | "transfer-encoding" | "connection" | "te"
    ) || name.starts_with("grpc-")
        || name.ends_with("-bin")
}

fn transport_header(name: &str) -> bool {
    legacy_transport_header(name)
        || matches!(
            name,
            "trailer" | "upgrade" | "keep-alive" | "proxy-connection" | "proxy-authorization"
        )
        || name.starts_with("x-encore")
}

impl Authorizer {
    pub fn new(
        auth: Option<RequestAuth>,
        url: &reqwest::Url,
        headers: &HeaderMap,
        grpc: bool,
    ) -> Result<Self, DestinationConfigError> {
        let Some(auth) = auth else {
            return Ok(Self::None);
        };
        if url.scheme() != "https"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || url.host_str().is_none()
        {
            return Err(invalid(
                "auth requires an HTTPS endpoint without userinfo or fragment",
            ));
        }
        if headers
            .keys()
            .any(|name| legacy_transport_header(name.as_str()))
        {
            return Err(invalid("auth forbids static transport-header overrides"));
        }
        match auth {
            RequestAuth::Header { name, value } => {
                Self::header_map(vec![(name, value)], headers, grpc, legacy_transport_header)
            }
            RequestAuth::Headers(values) => {
                Self::header_map(values, headers, grpc, transport_header)
            }
            #[cfg(feature = "cloud-auth")]
            other => {
                if url.port_or_known_default() != Some(443) || url.query().is_some() {
                    return Err(invalid("workload auth forbids port and query overrides"));
                }
                cloud::CloudAuth::new(other, url, headers, grpc).map(Self::Cloud)
            }
        }
    }

    fn header_map(
        values: Vec<(String, String)>,
        public: &HeaderMap,
        grpc: bool,
        reserved: fn(&str) -> bool,
    ) -> Result<Self, DestinationConfigError> {
        if values.is_empty() {
            return Err(invalid("empty auth headers"));
        }
        let mut headers = HeaderMap::new();
        for (name, value) in values {
            let name =
                HeaderName::try_from(name).map_err(|_| invalid("invalid auth header name"))?;
            if reserved(name.as_str()) || public.contains_key(&name) || headers.contains_key(&name)
            {
                return Err(invalid(
                    "auth header collides with a public, auth or transport header",
                ));
            }
            if value.trim().is_empty() {
                return Err(invalid("empty auth header value"));
            }
            let mut value =
                HeaderValue::try_from(value).map_err(|_| invalid("invalid auth header value"))?;
            if grpc && value.to_str().is_err() {
                return Err(invalid("invalid auth metadata value"));
            }
            value.set_sensitive(true);
            headers.insert(name, value);
        }
        Ok(Self::Headers(headers))
    }

    pub fn authenticated(&self) -> bool {
        !matches!(self, Self::None)
    }

    pub async fn authorize(&self, _context: RequestContext<'_>) -> Result<HeaderMap, ExportError> {
        match self {
            Self::None => Ok(HeaderMap::new()),
            Self::Headers(headers) => Ok(headers.clone()),
            #[cfg(feature = "cloud-auth")]
            Self::Cloud(auth) => auth.authorize(_context).await.map_err(ExportError::Auth),
        }
    }
}

/// Validates static headers before auth collision checks. Values are sensitive.
pub(super) fn static_headers(
    headers: impl IntoIterator<Item = (String, String)>,
) -> Result<HeaderMap, DestinationConfigError> {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let key = HeaderName::try_from(name.as_str())
            .map_err(|_| DestinationConfigError::Header(name.clone()))?;
        let mut value = HeaderValue::try_from(value)
            .map_err(|_| DestinationConfigError::Header(name.clone()))?;
        value.set_sensitive(true);
        map.insert(key, value);
    }
    Ok(map)
}

/// Checks additive public headers without changing legacy static-header policy.
#[cfg(feature = "runtime-config")]
pub(super) fn public_headers(
    headers: &std::collections::HashMap<String, String>,
) -> Result<HeaderMap, DestinationConfigError> {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let key = HeaderName::try_from(name.as_str())
            .map_err(|_| DestinationConfigError::Header(name.clone()))?;
        if transport_header(key.as_str()) || map.contains_key(&key) {
            return Err(DestinationConfigError::Header(name.clone()));
        }
        let value = HeaderValue::try_from(value.as_str())
            .map_err(|_| DestinationConfigError::Header(name.clone()))?;
        map.insert(key, value);
    }
    Ok(map)
}

/// Redacted credential failures; provider errors may contain secrets.
#[derive(Debug, Clone, Copy, thiserror::Error)]
pub enum AuthError {
    #[error("temporary credential acquisition failure")]
    Transient,
    #[error("invalid or unavailable credentials")]
    Permanent,
    #[error("request signing failed")]
    Signing,
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderMap;

    #[tokio::test]
    async fn header_is_sensitive_and_preserves_complete_value() {
        let auth = Authorizer::new(
            Some(RequestAuth::Headers(vec![(
                "authorization".into(),
                "Basic complete-value".into(),
            )])),
            &reqwest::Url::parse("https://customer.example").unwrap(),
            &HeaderMap::new(),
            false,
        )
        .unwrap();
        let url = reqwest::Url::parse("https://customer.example/v1/logs").unwrap();
        let headers = auth
            .authorize(RequestContext {
                method: "POST",
                url: &url,
                headers: &HeaderMap::new(),
                body: b"bytes",
            })
            .await
            .unwrap();
        assert_eq!(headers["authorization"], "Basic complete-value");
        assert!(headers["authorization"].is_sensitive());
        assert!(!format!("{headers:?}").contains("complete-value"));
    }

    #[test]
    fn explicit_auth_rejects_insecure_endpoints_and_header_collisions() {
        for endpoint in [
            "http://customer.example",
            "https://user:pass@customer.example",
            "https://customer.example/#fragment",
        ] {
            assert!(
                Authorizer::new(
                    Some(RequestAuth::Headers(vec![(
                        "x-key".into(),
                        "secret".into()
                    )])),
                    &reqwest::Url::parse(endpoint).unwrap(),
                    &HeaderMap::new(),
                    false
                )
                .is_err()
            );
        }
        let mut headers = HeaderMap::new();
        headers.insert("X-KEY", "routing".parse().unwrap());
        assert!(
            Authorizer::new(
                Some(RequestAuth::Headers(vec![(
                    "x-key".into(),
                    "secret".into()
                )])),
                &reqwest::Url::parse("https://customer.example").unwrap(),
                &headers,
                false
            )
            .is_err()
        );
    }

    #[test]
    #[cfg(feature = "runtime-config")]
    fn public_headers_reject_transport_overrides_and_case_collisions() {
        for key in [
            "Host",
            "content-type",
            "content-length",
            "transfer-encoding",
            "connection",
            "te",
            "grpc-timeout",
            "x-data-bin",
        ] {
            assert!(
                public_headers(&[(key.into(), "value".into())].into()).is_err(),
                "{key}"
            );
        }
        assert!(
            public_headers(
                &[
                    ("X-Team".into(), "one".into()),
                    ("x-team".into(), "two".into())
                ]
                .into()
            )
            .is_err()
        );
    }

    #[test]
    fn legacy_header_policy_is_not_modern_map_policy() {
        let url = reqwest::Url::parse("https://customer.example").unwrap();
        for name in [
            "trailer",
            "upgrade",
            "keep-alive",
            "proxy-connection",
            "proxy-authorization",
            "x-encore",
            "x-encore-test",
        ] {
            assert!(
                Authorizer::new(
                    Some(RequestAuth::Header {
                        name: name.into(),
                        value: "private-secret".into()
                    }),
                    &url,
                    &HeaderMap::new(),
                    false
                )
                .is_ok(),
                "{name}"
            );
            assert!(
                Authorizer::new(
                    Some(RequestAuth::Headers(vec![(
                        name.into(),
                        "private-secret".into()
                    )])),
                    &url,
                    &HeaderMap::new(),
                    false
                )
                .is_err(),
                "{name}"
            );
            assert!(
                static_headers([(name.into(), "private-secret".into())]).is_ok(),
                "{name}"
            );
        }
    }

    #[test]
    fn workload_credentials_have_bound_destinations() {
        for endpoint in [
            "https://evil.example",
            "https://telemetry.googleapis.com.evil.example",
            "http://telemetry.googleapis.com",
            "https://telemetry.googleapis.com:8443",
            "https://telemetry.googleapis.com?target=evil",
        ] {
            assert!(
                Authorizer::new(
                    Some(RequestAuth::GoogleAccessToken),
                    &reqwest::Url::parse(endpoint).unwrap(),
                    &HeaderMap::new(),
                    false
                )
                .is_err(),
                "{endpoint}"
            );
        }
        assert!(
            Authorizer::new(
                Some(RequestAuth::GoogleAccessToken),
                &reqwest::Url::parse("https://telemetry.googleapis.com").unwrap(),
                &HeaderMap::new(),
                true
            )
            .is_ok()
        );
        let aws = || {
            Some(RequestAuth::AwsSigV4 {
                region: "us-east-1".into(),
                service: "xray".into(),
            })
        };
        for endpoint in [
            "https://evil.amazonaws.com",
            "https://otlp.eu-west-1.amazonaws.com",
            "https://otlp.us-east-1.amazonaws.com.evil.example",
        ] {
            assert!(
                Authorizer::new(
                    aws(),
                    &reqwest::Url::parse(endpoint).unwrap(),
                    &HeaderMap::new(),
                    false
                )
                .is_err(),
                "{endpoint}"
            );
        }
        let url = reqwest::Url::parse("https://otlp.us-east-1.amazonaws.com").unwrap();
        assert!(Authorizer::new(aws(), &url, &HeaderMap::new(), false).is_ok());
        assert!(Authorizer::new(aws(), &url, &HeaderMap::new(), true).is_err());
        for key in [
            "authorization",
            "host",
            "x-amz-date",
            "x-amz-security-token",
            "x-amz-content-sha256",
        ] {
            assert!(
                super::super::OtlpHttpDestination::new_with_auth(
                    url.as_str(),
                    [(key.into(), "override".into())],
                    super::super::Signal::Logs,
                    aws(),
                )
                .is_err(),
                "{key}"
            );
        }
    }
    #[test]
    fn explicit_header_auth_rejects_static_host_overrides() {
        assert!(
            super::super::OtlpHttpDestination::new_with_auth(
                "https://customer.example",
                [("host".into(), "other-customer.example".into())],
                super::super::Signal::Logs,
                Some(RequestAuth::Headers(vec![(
                    "authorization".into(),
                    "secret".into()
                )])),
            )
            .is_err()
        );
    }
    #[test]
    fn workload_auth_preserves_unowned_routing_headers() {
        for (auth, endpoint, key) in [
            (
                RequestAuth::GoogleAccessToken,
                "https://telemetry.googleapis.com",
                "x-goog-user-project",
            ),
            (
                RequestAuth::AwsSigV4 {
                    region: "us-east-1".into(),
                    service: "logs".into(),
                },
                "https://logs.us-east-1.amazonaws.com",
                "x-team",
            ),
        ] {
            let headers = [(key.parse().unwrap(), "routing".parse().unwrap())]
                .into_iter()
                .collect();
            assert!(
                Authorizer::new(
                    Some(auth),
                    &reqwest::Url::parse(endpoint).unwrap(),
                    &headers,
                    false
                )
                .is_ok()
            );
        }
    }
}
