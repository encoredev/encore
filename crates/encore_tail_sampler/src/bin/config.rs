use crate::{files::read_bounded, jwt};
use encore_runtimecfg::pb::{
    HeaderAuth, OtlpGrpc, OtlpHttp, RequestAuth, SecretData, TelemetryDestination,
    request_auth::Method, secret_data::Source, telemetry_destination::Kind,
};
use encore_tail_sampler::{
    Admission, AdmissionResolver, ExportPolicy, Rejection, SamplerConfig, SamplingPolicy, TenantId,
};
use http::{
    HeaderMap,
    header::{AUTHORIZATION, HeaderName, HeaderValue},
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};
use subtle::ConstantTimeEq;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    #[serde(default = "listen")]
    pub listen: SocketAddr,
    metrics: Option<MetricsConfig>,
    #[serde(default)]
    auth: Inbound,
    sampling: Sampling,
    destinations: Destinations,
    #[serde(default)]
    pub sampler: SamplerConfig,
    #[serde(default = "grace", deserialize_with = "duration")]
    pub server_grace: Duration,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MetricsConfig {
    listen: SocketAddr,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Inbound {
    None {},
    Static { header: String, value: String },
    Jwt { public_key: PathBuf },
}

#[derive(Deserialize)]
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
enum Sampling {
    Config { policy: SamplingPolicy },
    Jwt {},
}

#[derive(Deserialize)]
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
enum Destinations {
    Config { targets: Vec<Target> },
    Jwt { targets: Vec<Target> },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    id: String,
    protocol: Protocol,
    endpoint: String,
    #[serde(default)]
    auth: Outbound,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Protocol {
    OtlpGrpc,
    OtlpHttp,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Outbound {
    None {},
    Headers { headers: BTreeMap<String, String> },
    Forward {},
}

impl Default for Inbound {
    fn default() -> Self {
        Self::None {}
    }
}

impl Default for Outbound {
    fn default() -> Self {
        Self::None {}
    }
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(super) enum Selection {
    Id {
        id: String,
    },
    Endpoint {
        protocol: Protocol,
        endpoint: String,
    },
}

fn listen() -> SocketAddr {
    "127.0.0.1:4317".parse().unwrap()
}
fn grace() -> Duration {
    Duration::from_secs(2)
}
fn duration<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
    humantime::parse_duration(&String::deserialize(d)?)
        .map_err(|_| serde::de::Error::custom("invalid duration"))
}

pub(super) struct Prepared {
    pub listen: SocketAddr,
    pub metrics_listen: Option<SocketAddr>,
    pub resolver: Resolver,
    pub sampler: SamplerConfig,
    pub server_grace: Duration,
    pub fixed: Option<String>,
    pub jwt: bool,
}

impl Config {
    pub(super) fn load(path: &Path) -> Result<Prepared, String> {
        let bytes = read_bounded(path)?;
        let input = std::str::from_utf8(&bytes).map_err(|_| "config is not UTF-8")?;
        let config: Self = toml::from_str(input).map_err(|err| match err.span() {
            Some(span) => format!("invalid TOML configuration at byte {}", span.start),
            None => "invalid TOML configuration".into(),
        })?;
        config.prepare(path.parent().unwrap_or_else(|| Path::new(".")))
    }

    fn prepare(self, dir: &Path) -> Result<Prepared, String> {
        self.sampler.validate().map_err(|e| e.to_string())?;
        if self.sampler.allow_host_credentials {
            return Err("sampler host credentials are disabled".into());
        }
        if !self.listen.ip().is_loopback() {
            return Err("listen: must be a loopback address".into());
        }
        let metrics_listen = self.metrics.map(|metrics| metrics.listen);
        if metrics_listen.is_some_and(|listen| !listen.ip().is_loopback()) {
            return Err("metrics.listen: must be a loopback address".into());
        }
        let jwt = matches!(self.auth, Inbound::Jwt { .. });
        let signed_targets = matches!(self.destinations, Destinations::Jwt { .. });
        if !jwt && (signed_targets || matches!(self.sampling, Sampling::Jwt {})) {
            return Err("JWT sources require JWT authentication".into());
        }
        let auth = match self.auth {
            Inbound::None {} => Verifier::None,
            Inbound::Static { header, value } => {
                let (name, value) = credential(&header, &value)?;
                Verifier::Static {
                    name,
                    expected: Sha256::digest(value.as_bytes()).into(),
                }
            }
            Inbound::Jwt { public_key } => Verifier::Jwt(jwt::Verifier::new(
                &read_bounded(&dir.join(public_key))
                    .map_err(|_| "public_key: cannot read bounded file")?,
            )?),
        };
        let targets = match self.destinations {
            Destinations::Config { targets } | Destinations::Jwt { targets } => targets,
        };
        if targets.is_empty() || targets.len() > self.sampler.max_active_destinations {
            return Err("destinations: invalid target count".into());
        }
        let mut ids = HashSet::new();
        let mut endpoints = HashSet::new();
        let mut checked = Vec::new();
        for target in &targets {
            if target.id.is_empty() || !ids.insert(&target.id) {
                return Err("destinations: duplicate or empty id".into());
            }
            let url =
                url::Url::parse(&target.endpoint).map_err(|_| "destinations: invalid endpoint")?;
            let local = match url.host() {
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                _ => false,
            };
            if url.host().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
                || url.path() != "/"
                || !(url.scheme() == "https"
                    || (url.scheme() == "http" && local && !signed_targets))
            {
                return Err("destinations: expected root HTTPS or configured numeric loopback HTTP endpoint".into());
            }
            if (local || url.host_str() == Some("localhost"))
                && url.port_or_known_default() == Some(self.listen.port())
            {
                return Err("destinations: points to listener".into());
            }
            if !endpoints.insert((target.protocol, url.clone())) {
                return Err("destinations: duplicate endpoint".into());
            }
            if matches!(target.auth, Outbound::Forward {})
                && (signed_targets || matches!(auth, Verifier::None))
            {
                return Err("forward requires inbound auth and config destinations".into());
            }
            let sample = HeaderValue::from_static("credential");
            let forward = match &auth {
                Verifier::Static { name, .. } => Some((name, &sample)),
                Verifier::Jwt(_) => Some((&AUTHORIZATION, &sample)),
                Verifier::None => None,
            };
            checked.push(target.destination(forward)?);
        }
        let policy = match &self.sampling {
            Sampling::Config { policy } => policy.clone(),
            Sampling::Jwt {} => SamplingPolicy::keep_all(),
        };
        if signed_targets {
            for target in checked {
                check_policy(policy.clone(), vec![target], &self.sampler)?;
            }
        } else {
            check_policy(policy, checked, &self.sampler)?;
        }
        let fixed = if jwt
            && !signed_targets
            && targets.len() == 1
            && targets[0].protocol == Protocol::OtlpGrpc
            && matches!(targets[0].auth, Outbound::Forward {})
        {
            Some(
                url::Url::parse(&targets[0].endpoint)
                    .expect("validated target")
                    .to_string(),
            )
        } else {
            None
        };
        Ok(Prepared {
            listen: self.listen,
            metrics_listen,
            resolver: Resolver {
                auth,
                sampling: self.sampling,
                targets,
                signed_targets,
                fixed_max_bytes: fixed
                    .as_ref()
                    .map(|_| self.sampler.max_destination_config_bytes),
            },
            sampler: self.sampler,
            server_grace: self.server_grace,
            fixed,
            jwt,
        })
    }
}

fn check_policy(
    sampling: SamplingPolicy,
    destinations: Vec<TelemetryDestination>,
    config: &SamplerConfig,
) -> Result<(), String> {
    ExportPolicy {
        revision: 0,
        sampling,
        destinations,
    }
    .validate(config)
    .map_err(|err| match err {
        Rejection::Unauthenticated(msg)
        | Rejection::PermissionDenied(msg)
        | Rejection::Unavailable(msg) => msg,
    })
}

fn credential(name: &str, value: &str) -> Result<(HeaderName, HeaderValue), String> {
    let invalid = || "invalid authentication header".to_owned();
    let name: HeaderName = name.parse().map_err(|_| invalid())?;
    if name.as_str().starts_with("grpc-")
        || name.as_str().ends_with("-bin")
        || matches!(
            name.as_str(),
            "host"
                | "connection"
                | "content-length"
                | "content-type"
                | "transfer-encoding"
                | "te"
                | "trailer"
                | "upgrade"
                | "keep-alive"
                | "proxy-connection"
                | "proxy-authorization"
        )
    {
        return Err(invalid());
    }
    if value.is_empty() || value.trim() != value {
        return Err(invalid());
    }
    let mut value: HeaderValue = value.parse().map_err(|_| invalid())?;
    value.set_sensitive(true);
    Ok((name, value))
}

impl Target {
    fn destination(
        &self,
        forward: Option<(&HeaderName, &HeaderValue)>,
    ) -> Result<TelemetryDestination, String> {
        let mut headers = HashMap::new();
        let mut insert = |name: &HeaderName, value: &HeaderValue| {
            if headers
                .insert(
                    name.as_str().to_owned(),
                    SecretData {
                        source: Some(Source::Embedded(value.as_bytes().to_vec())),
                        ..Default::default()
                    },
                )
                .is_some()
            {
                Err("duplicate authentication header".to_owned())
            } else {
                Ok(())
            }
        };
        match &self.auth {
            Outbound::None {} => (),
            Outbound::Headers { headers } => {
                if headers.is_empty() {
                    return Err("empty authentication header map".into());
                }
                for (name, value) in headers {
                    let (name, value) = credential(name, value)?;
                    insert(&name, &value)?;
                }
            }
            Outbound::Forward {} => {
                let (name, value) = forward.ok_or("missing verified authentication header")?;
                insert(name, value)?;
            }
        }
        // Explicit request auth requires HTTPS. Numeric loopback uses sensitive static metadata.
        let url = url::Url::parse(&self.endpoint).map_err(|_| "invalid endpoint")?;
        let auth = if url.scheme() == "https" && !headers.is_empty() {
            Some(RequestAuth {
                method: Some(Method::Header(HeaderAuth {
                    headers: std::mem::take(&mut headers),
                    ..Default::default()
                })),
            })
        } else {
            None
        };
        #[allow(deprecated)]
        let kind = match self.protocol {
            Protocol::OtlpGrpc => Kind::OtlpGrpc(OtlpGrpc {
                endpoint: url.to_string(),
                headers,
                auth,
                ..Default::default()
            }),
            Protocol::OtlpHttp => Kind::OtlpHttp(OtlpHttp {
                endpoint: url.to_string(),
                headers,
                auth,
                ..Default::default()
            }),
        };
        Ok(TelemetryDestination {
            rid: self.id.clone(),
            kind: Some(kind),
        })
    }
}

enum Verifier {
    None,
    Static {
        name: HeaderName,
        expected: [u8; 32],
    },
    Jwt(jwt::Verifier),
}

pub(super) struct Resolver {
    auth: Verifier,
    sampling: Sampling,
    targets: Vec<Target>,
    signed_targets: bool,
    fixed_max_bytes: Option<usize>,
}

fn denied() -> Rejection {
    Rejection::Unauthenticated("invalid telemetry credentials or policy".into())
}

impl Resolver {
    fn admit(
        &self,
        headers: &HeaderMap,
    ) -> Result<
        (
            Admission,
            Option<tonic::metadata::MetadataValue<tonic::metadata::Ascii>>,
            bool,
        ),
        Rejection,
    > {
        let mut static_value = None;
        let (tenant, claim, jwt_value) = match &self.auth {
            Verifier::None => (TenantId::default(), None, None),
            Verifier::Static { name, expected } => {
                let mut values = headers.get_all(name).iter();
                let value = values.next().ok_or_else(denied)?;
                let actual: [u8; 32] = Sha256::digest(value.as_bytes()).into();
                if values.next().is_some() || !bool::from(expected.ct_eq(&actual)) {
                    return Err(denied());
                }
                static_value = Some((name, value));
                (TenantId::default(), None, None)
            }
            Verifier::Jwt(verifier) => {
                let (tenant, claim, value) = verifier.verify(headers)?;
                (tenant, claim, Some(value))
            }
        };
        let forward = jwt_value
            .as_ref()
            .map(|v| (&AUTHORIZATION, v))
            .or(static_value);
        let (mut claim, unsupported) = match claim {
            Some(jwt::PolicyClaim::V2(policy)) => (Some(policy), false),
            Some(jwt::PolicyClaim::V1 | jwt::PolicyClaim::Unsupported) => (None, true),
            None => (None, false),
        };
        let sampling = match &self.sampling {
            Sampling::Config { policy } => policy.clone(),
            Sampling::Jwt {} if unsupported => SamplingPolicy::keep_all(),
            Sampling::Jwt {} => claim
                .as_mut()
                .and_then(|c| c.sampling.take())
                .ok_or_else(denied)?,
        };
        let chosen = if self.signed_targets {
            let selected = claim
                .as_mut()
                .and_then(|c| c.destinations.take())
                .ok_or_else(denied)?;
            if selected.is_empty() || selected.len() > self.targets.len() {
                return Err(denied());
            }
            let mut seen = HashSet::new();
            let mut chosen = Vec::new();
            for selection in selected {
                let target = self
                    .targets
                    .iter()
                    .find(|target| match &selection {
                        Selection::Id { id } => id == &target.id,
                        Selection::Endpoint { protocol, endpoint } => {
                            *protocol == target.protocol && endpoint == &target.endpoint
                        }
                    })
                    .ok_or_else(denied)?;
                if !seen.insert(&target.id) {
                    return Err(denied());
                }
                chosen.push(target);
            }
            chosen
        } else {
            self.targets.iter().collect()
        };
        let mut bearer = None;
        let destinations = if let Some(max_bytes) = self.fixed_max_bytes {
            use prost::Message;
            if self.targets[0]
                .destination(forward)
                .map_err(|_| denied())?
                .encoded_len()
                > max_bytes
            {
                return Err(denied());
            }
            let (_, value) = forward.ok_or_else(denied)?;
            let mut metadata =
                tonic::metadata::MetadataValue::try_from(value.as_bytes()).map_err(|_| denied())?;
            metadata.set_sensitive(true);
            bearer = Some(metadata);
            vec![]
        } else {
            chosen
                .into_iter()
                .map(|target| target.destination(forward).map_err(|_| denied()))
                .collect::<Result<_, _>>()?
        };
        let revision = claim.map_or(0, |claim| claim.revision);
        Ok((
            Admission {
                tenant,
                policy: ExportPolicy {
                    revision,
                    sampling,
                    destinations,
                },
            },
            bearer,
            unsupported,
        ))
    }
}

#[async_trait::async_trait]
impl AdmissionResolver for Resolver {
    async fn resolve(&self, headers: &HeaderMap) -> Result<Admission, Rejection> {
        self.admit(headers).map(|(admission, _, _)| admission)
    }

    async fn resolve_with_policy(
        &self,
        headers: &HeaderMap,
    ) -> Result<
        (
            Admission,
            Option<tonic::metadata::MetadataValue<tonic::metadata::Ascii>>,
            bool,
        ),
        Rejection,
    > {
        self.admit(headers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ingress_settings_have_defaults_and_accept_toml_overrides() {
        let defaults: SamplerConfig = toml::from_str("").unwrap();
        assert_eq!(defaults.ingest_queue, 32_768);
        assert_eq!(
            defaults.ingest_retry_delay,
            std::time::Duration::from_secs(3)
        );

        let overrides: SamplerConfig =
            toml::from_str("ingest_queue = 16384\ningest_retry_delay = '1500ms'").unwrap();
        assert_eq!(overrides.ingest_queue, 16_384);
        assert_eq!(
            overrides.ingest_retry_delay,
            std::time::Duration::from_millis(1500)
        );
    }

    #[test]
    fn static_toml_accepts_ordered_rules() {
        let sample = include_str!("../../README.md")
            .split("```toml\n")
            .find(|block| block.starts_with("[sampling]"))
            .unwrap()
            .split_once("```")
            .unwrap()
            .0;
        let dest = "\n[destinations]\nsource = 'config'\ntargets = []";
        let config: Config = toml::from_str(&format!("{sample}{dest}")).unwrap();
        let Sampling::Config { policy } = config.sampling else {
            panic!("expected static policy")
        };
        let expected = serde_json::from_str::<SamplingPolicy>(
            r#"{"rules":[
            {"rate":0,"filter":{"and":[
                {"comparison":{"field":"span.kind","op":"eq","value":2}},
                {"comparison":{"field":"span.attributes.http.route","op":"eq","value":"/health"}}
            ]}},
            {"rate":1,"filter":{"or":[
                {"comparison":{"field":"trace.is_error","op":"eq","value":true}},
                {"comparison":{"field":"trace.duration","op":"gte","value":0.5}}
            ]}},
            {"rate":0.1}
        ]}"#,
        )
        .unwrap();
        assert_eq!(policy, expected);
    }

    #[test]
    fn static_toml_rejects_v1_predicates() {
        for policy in [
            r#"{ probabilistic = { percent = 100 } }"#,
            r#"{ span_match = { span_kind = "server" } }"#,
            r#"{ rules = [{ filter = { span_match = { span_kind = "server" } }, rate = 0.0 }, { rate = 1.0 }] }"#,
        ] {
            let config = format!(
                "[sampling]\nsource = 'config'\npolicy = {policy}\n[destinations]\nsource = 'config'\ntargets = []"
            );
            assert!(toml::from_str::<Config>(&config).is_err(), "{policy}");
        }
    }
}
