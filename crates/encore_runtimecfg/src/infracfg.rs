use crate::pb::infrastructure::{Credentials, Resources};
use crate::pb::{
    self as pbruntime, AppSecret, Deployment, Environment, Infrastructure, Observability,
    PubSubCluster, PubSubSubscription, PubSubTopic, RedisCluster, RedisConnectionPool,
    RedisDatabase, RedisRole, RedisServer, RuntimeConfig, SqlCluster, SqlConnectionPool,
    SqlDatabase, SqlRole, SqlServer, TlsConfig, environment, gateway, metrics_provider,
    pub_sub_cluster, pub_sub_subscription, pub_sub_topic, redis_role, secret_data, service_auth,
    service_discovery,
};
use crate::sampling::{HeadSamplingError, SamplingRuleSpec, head_from_spec};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroU32;

#[derive(Debug, Serialize, Deserialize)]
pub struct InfraConfig {
    pub metadata: Option<Metadata>,
    pub graceful_shutdown: Option<GracefulShutdown>,
    pub auth: Option<Vec<Auth>>,
    pub service_discovery: Option<HashMap<String, ServiceDiscovery>>,
    pub sql_servers: Option<Vec<SQLServer>>,
    /// The ClickHouse servers, with the app's databases on each.
    pub clickhouse_servers: Option<Vec<ClickHouseServer>>,
    pub redis: Option<HashMap<String, Redis>>,
    pub pubsub: Option<Vec<PubSub>>,
    pub secrets: Option<Secrets>,
    pub hosted_services: Option<Vec<String>>,
    /// Each hosted service's own settings, by name. A hosted service not
    /// listed here has no routes.
    pub services: Option<BTreeMap<String, ServiceConfig>>,
    pub hosted_gateways: Option<Vec<String>>,
    /// The Workers this deployment runs, each as `<service>.<worker>`. A
    /// Worker runs only where it is listed; its service need not be hosted
    /// with it.
    pub hosted_workers: Option<Vec<String>>,
    /// Each gateway's own settings, by name. A gateway named in
    /// `hosted_gateways` but not here gets the top-level `cors` and no
    /// routes, and does not load: it has no origins.
    pub gateways: Option<BTreeMap<String, GatewayConfig>>,
    /// Each frontend's settings, by name: an `encore.frontend.json`
    /// frontend's, or a service's that hosts one. A frontend not listed here
    /// has no origins, and is not served.
    pub frontends: Option<BTreeMap<String, FrontendConfig>>,
    pub cors: Option<CORS>,
    pub object_storage: Option<Vec<ObjectStorage>>,
    pub worker_threads: Option<i32>,
    pub log_config: Option<String>,
    /// Spans: where they go, and the share of traces recorded. Without
    /// destinations nothing is exported, though trace context propagates.
    pub tracing: Option<Tracing>,
    /// Log records: where the log collector sends them besides the
    /// container's output.
    pub logs: Option<Logs>,
    /// Metrics: where each process exports them. Absent: none exported.
    pub metrics: Option<Metrics>,
    /// The app configs' values. A config the app declares that is not here
    /// is read with its code defaults.
    pub app_configs: Option<Vec<AppConfigValue>>,
}

/// One app config's value. Its schema is the image's: the supervisor takes it
/// from the container spec, and refuses to start on a value for a config the
/// app does not declare.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppConfigValue {
    /// The config's name, as declared in code.
    pub name: String,
    /// The service whose own config it is. Absent: a shared or global config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    /// The value, as JSON. A field that reads a secret is absent: the runtime
    /// reads the secret.
    pub value: serde_json::Value,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tracing {
    pub sampling: Option<TraceSampling>,
    /// Where spans and payload events go, each sent all of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub destinations: Vec<TelemetryDestination>,
    /// Headers gateways record as `[REDACTED]`, besides credentials.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub redacted_headers: Vec<String>,
    /// Whether cache calls' spans record the keys they were made on. Keys
    /// often hold user data. Absent: off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub capture_cache_keys: bool,
}

/// Head sampling, validated when read.
#[derive(Debug, Serialize, Deserialize)]
#[serde(try_from = "TraceSamplingFields")]
pub struct TraceSampling {
    /// The share of new traces recorded (head sampling) that no rule
    /// matches. Absent: 1.
    pub ratio: Option<Ratio>,
    /// Ratios for the traces rooted in one service, endpoint, topic or
    /// subscription; the most specific matching a trace's root wins.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<SamplingRuleSpec>,
}

/// [`TraceSampling`] as written.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TraceSamplingFields {
    ratio: Option<Ratio>,
    #[serde(default)]
    rules: Vec<SamplingRuleSpec>,
}

impl TryFrom<TraceSamplingFields> for TraceSampling {
    type Error = String;

    fn try_from(fields: TraceSamplingFields) -> Result<Self, String> {
        let sampling = TraceSampling {
            ratio: fields.ratio,
            rules: fields.rules,
        };
        sampling
            .head()
            .map_err(|e| format!("tracing.sampling: {e}"))?;
        Ok(sampling)
    }
}

impl TraceSampling {
    /// The runtime config's head sampling.
    fn head(&self) -> Result<crate::sampling::Head, HeadSamplingError> {
        head_from_spec(self.ratio.map(f64::from), self.rules.iter().cloned())
    }
}

/// A number from 0 to 1.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "f64", into = "f64")]
pub struct Ratio(f64);

impl TryFrom<f64> for Ratio {
    type Error = String;

    fn try_from(ratio: f64) -> Result<Self, String> {
        if (0.0..=1.0).contains(&ratio) {
            Ok(Ratio(ratio))
        } else {
            Err(format!("sampling ratio {ratio} is not from 0 to 1"))
        }
    }
}

impl From<Ratio> for f64 {
    fn from(ratio: Ratio) -> f64 {
        ratio.0
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Logs {
    /// Where log records go, each sent all of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub destinations: Vec<TelemetryDestination>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Metrics {
    /// Where metrics go, each sent all of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub destinations: Vec<MetricsDestination>,
}

/// A telemetry destination and the temporality it is sent metrics in.
#[derive(Debug, Serialize, Deserialize)]
pub struct MetricsDestination {
    #[serde(flatten)]
    pub destination: TelemetryDestination,
    /// Absent: cumulative.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temporality: Option<Temporality>,
    /// Seconds between exports. Absent: 60.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export_interval: Option<NonZeroU32>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Temporality {
    Cumulative,
    Delta,
}

/// An OTLP endpoint. `otlp_http` without a path gets `/v1/traces`,
/// `/v1/logs` or `/v1/metrics` appended.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum TelemetryDestination {
    #[serde(rename = "otlp_grpc")]
    OtlpGrpc(OtlpEndpoint),
    #[serde(rename = "otlp_http")]
    OtlpHttp(OtlpEndpoint),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OtlpEndpoint {
    pub endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<RequestAuth>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, EnvString>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub public_headers: BTreeMap<String, String>,
}

/// Explicit request auth; header values include the complete scheme.
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", try_from = "RawRequestAuth")]
pub enum RequestAuth {
    Header {
        name: String,
        value: EnvString,
    },
    #[serde(rename = "header")]
    Headers {
        headers: BTreeMap<String, EnvString>,
    },
    #[serde(rename = "aws_sigv4")]
    AwsSigV4 {
        region: String,
        service: String,
    },
    GoogleAccessToken {},
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum RawRequestAuth {
    Header {
        name: Option<String>,
        value: Option<EnvString>,
        headers: Option<BTreeMap<String, EnvString>>,
    },
    #[serde(rename = "aws_sigv4")]
    AwsSigV4 {
        region: String,
        service: String,
    },
    GoogleAccessToken {},
}

impl TryFrom<RawRequestAuth> for RequestAuth {
    type Error = &'static str;
    fn try_from(raw: RawRequestAuth) -> Result<Self, Self::Error> {
        Ok(match raw {
            RawRequestAuth::Header {
                name: Some(name),
                value: Some(value),
                headers: None,
            } => Self::Header { name, value },
            RawRequestAuth::Header {
                name: None,
                value: None,
                headers: Some(headers),
            } => Self::Headers { headers },
            RawRequestAuth::Header { .. } => return Err("missing or ambiguous header auth"),
            RawRequestAuth::AwsSigV4 { region, service } => Self::AwsSigV4 { region, service },
            RawRequestAuth::GoogleAccessToken {} => Self::GoogleAccessToken {},
        })
    }
}

impl std::fmt::Debug for OtlpEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OtlpEndpoint")
            .field("endpoint", &self.endpoint)
            .field("headers", &"[redacted]")
            .field("public_headers", &self.public_headers)
            .field("auth", &self.auth)
            .finish()
    }
}

impl std::fmt::Debug for RequestAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Header { .. } | Self::Headers { .. } => f
                .debug_struct("Header")
                .field("headers", &"[redacted]")
                .finish(),
            Self::AwsSigV4 { region, service } => f
                .debug_struct("AwsSigV4")
                .field("region", region)
                .field("service", service)
                .finish(),
            Self::GoogleAccessToken {} => f.write_str("GoogleAccessToken"),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ObjectStorage {
    #[serde(rename = "gcs")]
    GCS(GCS),
    #[serde(rename = "s3")]
    S3(S3),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct GCS {
    pub endpoint: Option<String>,
    #[serde(default)]
    pub buckets: HashMap<String, Bucket>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct S3 {
    pub region: String,
    pub endpoint: Option<String>,
    pub access_key_id: Option<String>,
    pub secret_access_key: Option<EnvString>,
    /// Address buckets by path rather than by host name, as MinIO and other
    /// S3-compatible servers behind a host-name endpoint need.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub force_path_style: bool,
    #[serde(default)]
    pub buckets: HashMap<String, Bucket>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Bucket {
    pub name: String,
    pub key_prefix: Option<String>,
    pub public_base_url: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct Metadata {
    pub app_id: Option<String>,
    pub env_name: Option<String>,
    pub env_type: Option<String>,
    pub cloud: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CORS {
    pub allow_headers: Option<Vec<String>>,
    pub expose_headers: Option<Vec<String>>,
    pub allow_origins_without_credentials: Option<Vec<String>>,
    pub allow_origins_with_credentials: Option<CredentialedOrigins>,
}

/// The origins allowed to make requests with credentials, listed, where
/// `"*"` is refused, as every site a user visits could then make requests
/// with their cookies and read the answers. `{"unsafe": "*"}`, which once
/// allowed every origin, is read only to be refused with a message saying
/// what to write instead (gateway ADR 0006).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CredentialedOrigins {
    Origins(Vec<String>),
    Unsafe {
        #[serde(rename = "unsafe")]
        origins: serde_json::Value,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct GracefulShutdown {
    pub total: Option<i32>,

    pub shutdown_hooks: Option<i32>,

    pub handlers: Option<i32>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Auth {
    #[serde(rename = "key")]
    Key(KeyAuth),
    /// Calls are not signed, and accepted unsigned: for a private network.
    #[serde(rename = "noop")]
    Noop,
}

/// One gateway's settings.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct GatewayConfig {
    /// Where it is reached (gateway ADR 0005): origins,
    /// `https://api.example.com`, the first its URL, the rest possibly
    /// patterns of one, `https://*.example.com`. `"*"`, after the first,
    /// makes it the catch-all, which serves the requests no gateway's
    /// origins match. See [`crate::check_origins`].
    pub origins: Option<Vec<String>>,
    /// Its CORS policy. Defaults to the top-level `cors`.
    pub cors: Option<CORS>,
    /// How it handles non-canonical public request paths (gateway ADR 0009).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<GatewayPaths>,
    /// Its check of where a browser's unsafe request comes from (gateway ADR
    /// 0010). Defaults to the one the app declares for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub csrf: Option<crate::csrf::Csrf>,
    /// The routes it serves, as `encore build infracfg` writes them
    /// from the images' build manifests.
    pub routes: Option<Vec<GatewayRoute>>,
}

/// How a gateway handles a non-canonical path construct (gateway ADR 0009).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathAction {
    /// Refuse the request with `400 invalid_argument`.
    #[default]
    Reject,
    /// Rewrite to the canonical form before routing, Middleware, and forwarding.
    Normalize,
}

/// A gateway's `paths` policy in an infra config (gateway ADR 0009).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GatewayPaths {
    /// How `%2F` / `%2f` is handled. Defaults to `reject`.
    pub encoded_slashes: PathAction,
    /// How consecutive slashes (`//`) are handled. Defaults to `reject`.
    pub duplicate_slashes: PathAction,
}

/// One frontend's settings.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct FrontendConfig {
    /// Where it is reached, as a gateway's origins are, but never `"*"`:
    /// its URL first, and what the gateways it calls allow for CORS. They
    /// route nothing, so a host may be a gateway's or another frontend's
    /// (see [`crate::check_origins`]). One a service hosts is reached
    /// through the gateways that route its service, and is listed at their
    /// origins (gateway ADR 0008); a static one is served from elsewhere.
    pub origins: Option<Vec<String>>,
}

/// A hosted service's own settings.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ServiceConfig {
    /// The routes of every endpoint it declares, as `encore build infracfg`
    /// writes them from the image's metadata: what a gateway names,
    /// and captures, the requests it hands the service by.
    #[serde(default)]
    pub routes: Vec<ServiceRoute>,
    /// The environment variables of its processes — its main process, its
    /// gateway program and its Workers — by name, as `encore build infracfg`
    /// writes them from what the app's `.env` files set for it. The
    /// supervisor sets them over the container's own (see
    /// [`crate::env_vars`]).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, EnvString>,
}

/// A route of an endpoint a service declares.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServiceRoute {
    /// The path template: `/users/{id}`, `/assets/{*rest}`, or
    /// `/pkg.Service/Method`.
    pub path: String,
    /// The uppercase methods it answers; none answers all of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub methods: Vec<String>,
    /// The endpoint it belongs to. Absent: unknown; nothing of its requests
    /// beyond the route is recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<Endpoint>,
}

/// An endpoint a service declares, as telemetry records its requests.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Endpoint {
    /// The Endpoint Name.
    pub name: String,
    /// How its requests are recorded. Absent: headers and URLs as for any
    /// request, no bodies.
    #[serde(default, flatten, skip_serializing_if = "Option::is_none")]
    pub recording: Option<Recording>,
    /// For an endpoint written with Encore's API framework, the code that
    /// serves it, which the service's program binds its handlers by.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub handler: String,
    /// For an endpoint written with Encore's API framework, the most bytes a
    /// request's body may hold, which its program enforces. Absent: no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_limit: Option<u64>,
    /// Effective key/value tags (domain -> service -> group -> route).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tags: BTreeMap<String, String>,
    /// Gateways exposing this endpoint, sorted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exposed_on: Vec<String>,
    /// Whether the endpoint handles the raw HTTP request directly.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub raw: bool,
    /// Whether the endpoint is a streaming (WebSocket) endpoint.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stream: bool,
}

/// How an endpoint's requests are recorded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Recording {
    /// A Sensitive Endpoint: none of its bodies, headers, query string, or
    /// path parameter values.
    Sensitive {},
    /// Recorded, with what is sensitive in it redacted.
    Redaction(Redaction),
}

/// What is redacted of an endpoint's requests.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Redaction {
    /// Its request's body, by format: one in a format listed is redacted by
    /// its rules, one in another withheld. Empty or absent: recorded as
    /// sent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub request: Vec<RedactionRules>,
    /// Its response's body, as `request` says of its request's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub response: Vec<RedactionRules>,
    /// The request headers holding Sensitive Values, lowercase.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub request_headers: Vec<String>,
    /// The response headers holding Sensitive Values, lowercase.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub response_headers: Vec<String>,
    /// The query parameters holding Sensitive Values.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub query: Vec<String>,
    /// The path parameters holding Sensitive Values, named as in the path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path_params: Vec<String>,
    /// The cookies holding Sensitive Values.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cookies: Vec<String>,
}

/// A body recording rule: redaction by format, or withholding.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedactionRules {
    /// Omit the body, taking precedence over format rules.
    Omit {},
    /// Paths into a protobuf message, each the fields stepped through.
    Protobuf { paths: Vec<Vec<FieldPathElement>> },
    /// Typed paths into a JSON document.
    Json { paths: Vec<pbruntime::ScrubPath> },
    /// The fields of a form whose values are redacted.
    Form {
        fields: Vec<String>,
        /// Redact the entire form, including field names.
        #[serde(default)]
        whole: bool,
    },
}

/// One field of a path to a Sensitive Value in a protobuf message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FieldPathElement {
    /// Its tag.
    pub field_number: i32,
    /// Its type, as far as redacting it needs. Absent: neither.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field_type: Option<TextType>,
    /// For a map field, the type of its values, as far as redacting them
    /// needs. Absent: neither, or no map.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_type: Option<ValueType>,
}

/// A text type: string or bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextType {
    String,
    Bytes,
}

/// A map's values' type: text, or another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValueType {
    String,
    Bytes,
    Other,
}

impl From<&pbruntime::hosted_service::Route> for ServiceRoute {
    fn from(route: &pbruntime::hosted_service::Route) -> Self {
        use pbruntime::endpoint::Recording as Pb;
        let rules =
            |listed: &[pbruntime::RedactionRules]| listed.iter().filter_map(rules_of).collect();
        let endpoint = route.endpoint.as_ref().map(|e| Endpoint {
            name: e.name.clone(),
            recording: e.recording.as_ref().map(|r| match r {
                Pb::Sensitive(_) => Recording::Sensitive {},
                Pb::Redaction(r) => Recording::Redaction(Redaction {
                    request: rules(&r.request),
                    response: rules(&r.response),
                    request_headers: r.request_headers.clone(),
                    response_headers: r.response_headers.clone(),
                    query: r.query.clone(),
                    path_params: r.path_params.clone(),
                    cookies: r.cookies.clone(),
                }),
            }),
            handler: e.handler.clone(),
            body_limit: e.body_limit,
            tags: e.tags.clone(),
            exposed_on: e.exposed_on.clone(),
            raw: e.raw,
            stream: e.stream,
        });
        ServiceRoute {
            path: route.path.clone(),
            methods: route.methods.clone(),
            endpoint,
        }
    }
}

impl From<&ServiceRoute> for pbruntime::hosted_service::Route {
    fn from(route: &ServiceRoute) -> Self {
        use pbruntime::endpoint::Recording as Pb;
        let rules = |listed: &[RedactionRules]| listed.iter().map(Into::into).collect();
        let endpoint = route.endpoint.as_ref().map(|e| pbruntime::Endpoint {
            name: e.name.clone(),
            recording: e.recording.as_ref().map(|r| match r {
                Recording::Sensitive {} => Pb::Sensitive(pbruntime::Sensitive {}),
                Recording::Redaction(r) => Pb::Redaction(pbruntime::Redaction {
                    request: rules(&r.request),
                    response: rules(&r.response),
                    request_headers: r.request_headers.clone(),
                    response_headers: r.response_headers.clone(),
                    query: r.query.clone(),
                    path_params: r.path_params.clone(),
                    cookies: r.cookies.clone(),
                }),
            }),
            handler: e.handler.clone(),
            body_limit: e.body_limit,
            tags: e.tags.clone(),
            exposed_on: e.exposed_on.clone(),
            raw: e.raw,
            stream: e.stream,
        });
        pbruntime::hosted_service::Route {
            path: route.path.clone(),
            methods: route.methods.clone(),
            endpoint,
        }
    }
}

/// `rules` in an infra config; none for an entry naming no rule.
fn rules_of(rules: &pbruntime::RedactionRules) -> Option<RedactionRules> {
    use pbruntime::redaction_rules::Rules;
    let text = |t: pbruntime::FieldType| match t {
        pbruntime::FieldType::String => Some(TextType::String),
        pbruntime::FieldType::Bytes => Some(TextType::Bytes),
        pbruntime::FieldType::Unspecified => None,
    };
    Some(match rules.rules.as_ref()? {
        Rules::Omit(_) => RedactionRules::Omit {},
        Rules::Protobuf(p) => RedactionRules::Protobuf {
            paths: p
                .paths
                .iter()
                .map(|path| {
                    path.elements
                        .iter()
                        .map(|e| FieldPathElement {
                            field_number: e.field_number,
                            field_type: text(e.field_type()),
                            value_type: e.value_type.map(|_| match text(e.value_type()) {
                                Some(TextType::String) => ValueType::String,
                                Some(TextType::Bytes) => ValueType::Bytes,
                                None => ValueType::Other,
                            }),
                        })
                        .collect()
                })
                .collect(),
        },
        Rules::Json(j) => RedactionRules::Json {
            paths: j.paths.clone(),
        },
        Rules::Form(f) => RedactionRules::Form {
            fields: f.fields.clone(),
            whole: f.whole,
        },
    })
}

impl From<&RedactionRules> for pbruntime::RedactionRules {
    fn from(rules: &RedactionRules) -> Self {
        use pbruntime::redaction_rules::Rules;
        let text = |t: Option<TextType>| match t {
            Some(TextType::String) => pbruntime::FieldType::String,
            Some(TextType::Bytes) => pbruntime::FieldType::Bytes,
            None => pbruntime::FieldType::Unspecified,
        };
        let rules = match rules {
            RedactionRules::Omit {} => Rules::Omit(pbruntime::Omit {}),
            RedactionRules::Protobuf { paths } => Rules::Protobuf(pbruntime::ProtobufRules {
                paths: paths
                    .iter()
                    .map(|path| pbruntime::FieldPath {
                        elements: path
                            .iter()
                            .map(|e| pbruntime::FieldPathElement {
                                field_number: e.field_number,
                                field_type: text(e.field_type).into(),
                                value_type: e.value_type.map(|v| {
                                    text(match v {
                                        ValueType::String => Some(TextType::String),
                                        ValueType::Bytes => Some(TextType::Bytes),
                                        ValueType::Other => None,
                                    })
                                    .into()
                                }),
                            })
                            .collect(),
                    })
                    .collect(),
            }),
            RedactionRules::Json { paths } => Rules::Json(pbruntime::JsonRules {
                paths: paths.clone(),
            }),
            RedactionRules::Form { fields, whole } => Rules::Form(pbruntime::FormRules {
                fields: fields.clone(),
                whole: *whole,
            }),
        };
        pbruntime::RedactionRules { rules: Some(rules) }
    }
}

/// A route a gateway serves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayRoute {
    /// The path template: `/users/{id}`, or `/assets/{*rest}`.
    pub path: String,
    /// The uppercase methods it answers; none answers all of them.
    #[serde(default)]
    pub methods: Vec<String>,
    /// The service that serves it.
    pub service: String,
    /// Where on the service a request matching `path` is sent: a template
    /// filled from the parameters `path` binds. Omitted: at its own path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_path: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct KeyAuth {
    pub id: i32,
    pub key: EnvString,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ServiceDiscovery {
    pub base_url: String,

    pub auth: Option<Vec<Auth>>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Secrets {
    Map(HashMap<String, EnvString>),
    EnvRef(EnvRef),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnvRef {
    #[serde(rename = "$env")]
    pub env: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EnvString {
    String(String),
    EnvRef(EnvRef),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SQLServer {
    pub host: String,
    pub tls_config: Option<TLSConfig>,
    pub databases: HashMap<String, SQLDatabase>,
}

/// A ClickHouse server, reached over its HTTP interface.
#[derive(Debug, Serialize, Deserialize)]
pub struct ClickHouseServer {
    /// "http://host:8123" or "https://host:8443".
    pub url: String,
    pub tls_config: Option<TLSConfig>,
    /// By the database's Encore name.
    pub databases: HashMap<String, ClickHouseDatabase>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ClickHouseDatabase {
    /// Its name on the server; the Encore name when unset.
    pub name: Option<String>,
    /// The user of each access level. A level without one uses the next one
    /// up (read, then write, then admin).
    pub read_user: Option<ClickHouseUser>,
    pub write_user: Option<ClickHouseUser>,
    pub admin_user: Option<ClickHouseUser>,
    pub max_connections: Option<i32>,
    /// The ClickHouse role each service's requests act as, by service name.
    pub service_roles: Option<HashMap<String, String>>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ClickHouseUser {
    pub username: String,
    pub password: EnvString,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TLSConfig {
    #[serde(default)]
    pub disabled: bool,
    pub ca: Option<String>,
    pub client_cert: Option<ClientCert>,
    #[serde(default)]
    pub disable_tls_hostname_verification: bool,
    #[serde(default)]
    pub disable_ca_validation: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SQLDatabase {
    pub name: Option<String>,
    pub max_connections: Option<i32>,
    pub min_connections: Option<i32>,
    pub username: String,
    /// Required unless `auth_method` is `gcp_iam`, which has none.
    #[serde(default)]
    pub password: Option<EnvString>,
    pub client_cert: Option<ClientCert>,
    #[serde(default)]
    pub auth_method: SQLAuthMethod,
}

/// How a database user authenticates to its server.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SQLAuthMethod {
    /// With `password`.
    #[default]
    Password,
    /// With an access token of the Google Cloud identity the process runs as,
    /// through Cloud SQL's IAM database authentication. `username` is that
    /// identity's IAM database user (for a service account, its email without
    /// ".gserviceaccount.com"). The server needs TLS, and is verified: against
    /// its `tls_config`'s `ca`, or the system's roots without one.
    GcpIam,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Redis {
    pub host: String,
    pub database_index: i32,

    pub auth: Option<RedisAuth>,

    pub key_prefix: Option<String>,

    pub tls_config: Option<TLSConfig>,

    pub max_connections: Option<i32>,

    pub min_connections: Option<i32>,

    #[serde(default)]
    pub in_memory: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RedisAuth {
    pub r#type: String,

    pub username: Option<String>,

    pub password: Option<EnvString>,

    pub auth_string: Option<EnvString>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ClientCert {
    pub cert: String,
    pub key: EnvString,
}

// PubSub-related structures

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum PubSub {
    #[serde(rename = "gcp_pubsub")]
    GCPPubsub(GCPPubsub),
    #[serde(rename = "aws_sns_sqs")]
    AWSSnsSqs(AWSSnsSqs),
    #[serde(rename = "nsq")]
    NSQ(NSQPubsub),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct GCPPubsub {
    pub project_id: Option<String>,
    pub topics: HashMap<String, GCPTopic>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct GCPTopic {
    pub name: String,
    pub project_id: Option<String>,
    #[serde(skip_serializing_if = "HashMap::is_empty", default)]
    pub subscriptions: HashMap<String, GCPSub>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct GCPSub {
    pub name: String,

    pub project_id: Option<String>,

    pub push_config: Option<PushConfig>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PushConfig {
    pub service_account: String,
    pub jwt_audience: String,
    pub id: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AWSSnsSqs {
    pub topics: HashMap<String, AWSTopic>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AWSTopic {
    pub arn: String,
    #[serde(skip_serializing_if = "HashMap::is_empty", default)]
    pub subscriptions: HashMap<String, AWSSub>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AWSSub {
    pub url: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct NSQPubsub {
    pub hosts: NSQHosts,
    pub topics: HashMap<String, NSQTopic>,
}

/// Where the nsqd hosts are: one address, or several. An address is an
/// nsqd's TCP address, `host:port`, or an nsqlookupd's HTTP address,
/// `http://host:port`, which stands for every nsqd it knows of. A topic
/// publishes to any of the nsqds, and a subscription receives from all of them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum NSQHosts {
    One(String),
    Many(Vec<String>),
}

impl NSQHosts {
    pub fn to_vec(&self) -> Vec<String> {
        match self {
            NSQHosts::One(host) => vec![host.clone()],
            NSQHosts::Many(hosts) => hosts.clone(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct NSQTopic {
    pub name: String,
    #[serde(skip_serializing_if = "HashMap::is_empty", default)]
    pub subscriptions: HashMap<String, NSQSub>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct NSQSub {
    pub name: String,
}

/// The runtime form of a CORS policy.
fn map_cors(cors: &CORS) -> Result<gateway::Cors, MapError> {
    let with = match &cors.allow_origins_with_credentials {
        None => Vec::new(),
        Some(CredentialedOrigins::Origins(origins)) => {
            if origins.iter().any(|o| o == "*") {
                return Err(MapError::CredentialedWildcard);
            }
            origins.clone()
        }
        Some(CredentialedOrigins::Unsafe { .. }) => return Err(MapError::UnsafeOrigins),
    };
    let mut mapped = gateway::Cors {
        disabled: false,
        debug: false,
        disable_credentials: false,
        allowed_origins_without_credentials: cors
            .allow_origins_without_credentials
            .clone()
            .map(|allowed_origins| gateway::CorsAllowedOrigins { allowed_origins }),
        allowed_origins_with_credentials: None,
        extra_allowed_headers: cors.allow_headers.clone().unwrap_or_default(),
        extra_exposed_headers: cors.expose_headers.clone().unwrap_or_default(),
        // A local run's alone: what keeps a public page from reaching a
        // gateway on a private network.
        allow_private_network_access: false,
    };
    mapped.set_credentialed_origins(with);
    Ok(mapped)
}

/// Why an [`InfraConfig`] does not map to a runtime config: values a
/// config read from JSON is validated for, set in code.
#[derive(Debug, thiserror::Error)]
pub enum MapError {
    #[error("tracing.sampling: {0}")]
    Sampling(#[from] HeadSamplingError),
    #[error("telemetry auth: {0}")]
    TelemetryAuth(&'static str),
    #[error(
        "cors.allow_origins_with_credentials: \"*\" would let every site a user visits make \
         requests with their credentials and read the answers: list the origins allowed"
    )]
    CredentialedWildcard,
    #[error(
        "cors.allow_origins_with_credentials: {{\"unsafe\": \"*\"}} is no longer supported: \
         credentials are allowed only from the origins listed, and those of the frontends the app's \
         gateway allows; list the origins allowed"
    )]
    UnsafeOrigins,
    #[error(
        "sql_servers: database {database:?} has no password: one is required unless its \
         auth_method is \"gcp_iam\""
    )]
    SqlPassword { database: String },
    #[error("services.{service}.env.{name}: {message}")]
    EnvTemplate {
        service: String,
        name: String,
        message: String,
    },
}

pub fn map_infra_to_runtime(infra: InfraConfig) -> Result<RuntimeConfig, MapError> {
    let mut next_rid = 0;
    let mut get_next_rid = || {
        let rid = next_rid;
        next_rid += 1;
        rid.to_string()
    };

    // Every service the config names: hosted, given settings, or found
    // through service discovery.
    let config_services: std::collections::BTreeSet<String> = infra
        .hosted_services
        .iter()
        .flatten()
        .cloned()
        .chain(infra.services.iter().flat_map(|s| s.keys().cloned()))
        .chain(
            infra
                .service_discovery
                .iter()
                .flat_map(|s| s.keys().cloned()),
        )
        .collect();

    let metadata = infra.metadata.unwrap_or_default();
    // Map the Environment
    let environment = Some(Environment {
        app_id: "".to_string(),
        app_slug: metadata.app_id.unwrap_or_default(),
        env_id: "".to_string(),
        env_name: metadata.env_name.unwrap_or_default(),
        env_type: metadata
            .env_type
            .as_ref()
            .map(|t| match t.as_str() {
                "development" => environment::Type::Development as i32,
                "production" => environment::Type::Production as i32,
                "ephemeral" => environment::Type::Ephemeral as i32,
                "test" => environment::Type::Test as i32,
                _ => environment::Type::Unspecified as i32,
            })
            .unwrap_or(environment::Type::Unspecified as i32),
        cloud: metadata
            .cloud
            .as_ref()
            .map(|c| match c.as_str() {
                "local" => environment::Cloud::Local as i32,
                "encore" => environment::Cloud::Encore as i32,
                "aws" => environment::Cloud::Aws as i32,
                "gcp" => environment::Cloud::Gcp as i32,
                "azure" => environment::Cloud::Azure as i32,
                _ => environment::Cloud::Unspecified as i32,
            })
            .unwrap_or(environment::Cloud::Unspecified as i32),
    });

    // Map GracefulShutdown
    let graceful_shutdown =
        infra
            .graceful_shutdown
            .as_ref()
            .map(|gs| pbruntime::GracefulShutdown {
                total: gs.total.map(|t| prost_types::Duration {
                    seconds: t as i64,
                    nanos: 0,
                }),
                shutdown_hooks: gs.shutdown_hooks.map(|t| prost_types::Duration {
                    seconds: t as i64,
                    nanos: 0,
                }),
                handlers: gs.handlers.map(|t| prost_types::Duration {
                    seconds: t as i64,
                    nanos: 0,
                }),
            });

    // Map Auth methods
    let auth_methods = infra
        .auth
        .as_ref()
        .map(|auths| {
            auths
                .iter()
                .map(|auth| {
                    let auth_method = match auth {
                        Auth::Key(k) => {
                            service_auth::AuthMethod::EncoreAuth(service_auth::EncoreAuth {
                                auth_keys: vec![pbruntime::EncoreAuthKey {
                                    id: k.id as u32,
                                    data: Some(map_env_string_to_secret_data(&k.key)),
                                }],
                            })
                        }
                        Auth::Noop => service_auth::AuthMethod::Noop(service_auth::NoopAuth {}),
                    };
                    pbruntime::ServiceAuth {
                        auth_method: Some(auth_method),
                    }
                })
                .collect()
        })
        .unwrap_or_else(|| {
            vec![pbruntime::ServiceAuth {
                auth_method: Some(service_auth::AuthMethod::Noop(service_auth::NoopAuth {})),
            }]
        });

    // Map ServiceDiscovery
    let service_discovery = infra.service_discovery.map(|services| {
        let services_mapped = services
            .into_iter()
            .map(|(name, sd)| {
                let svc_auth_methods = sd
                    .auth
                    .map(|auths| {
                        auths
                            .into_iter()
                            .map(|auth| match auth {
                                Auth::Key(k) => pbruntime::ServiceAuth {
                                    auth_method: Some(service_auth::AuthMethod::EncoreAuth(
                                        service_auth::EncoreAuth {
                                            auth_keys: vec![pbruntime::EncoreAuthKey {
                                                id: k.id as u32,
                                                data: Some(map_env_string_to_secret_data(&k.key)),
                                            }],
                                        },
                                    )),
                                },
                                Auth::Noop => pbruntime::ServiceAuth {
                                    auth_method: Some(service_auth::AuthMethod::Noop(
                                        service_auth::NoopAuth {},
                                    )),
                                },
                            })
                            .collect()
                    })
                    .unwrap_or(auth_methods.clone());
                (
                    name,
                    service_discovery::Location {
                        base_url: sd.base_url,
                        auth_methods: svc_auth_methods,
                    },
                )
            })
            .collect();

        // A self-hosted infra config places every gateway in every container
        // (`encore build infracfg`), so none is served elsewhere.
        pbruntime::ServiceDiscovery {
            services: services_mapped,
            gateways: Default::default(),
        }
    });

    // Map Buckets
    let buckets = infra.object_storage.map(|object_storages| {
        object_storages
            .into_iter()
            .map(|os| match os {
                ObjectStorage::GCS(gcs) => pbruntime::BucketCluster {
                    rid: get_next_rid(),
                    provider: Some(pbruntime::bucket_cluster::Provider::Gcs(
                        pbruntime::bucket_cluster::Gcs {
                            endpoint: gcs.endpoint,
                            anonymous: false,
                            local_sign: None,
                        },
                    )),
                    buckets: gcs
                        .buckets
                        .into_iter()
                        .map(|(name, bucket)| pbruntime::Bucket {
                            encore_name: name,
                            cloud_name: bucket.name,
                            key_prefix: bucket.key_prefix,
                            public_base_url: bucket.public_base_url,
                            rid: get_next_rid(),
                            ..Default::default()
                        })
                        .collect(),
                },
                ObjectStorage::S3(s3) => pbruntime::BucketCluster {
                    rid: get_next_rid(),
                    provider: Some(pbruntime::bucket_cluster::Provider::S3(
                        pbruntime::bucket_cluster::S3 {
                            region: s3.region,
                            endpoint: s3.endpoint,
                            access_key_id: s3.access_key_id,
                            access_key_id_data: None,
                            secret_access_key: s3
                                .secret_access_key
                                .as_ref()
                                .map(map_env_string_to_secret_data),
                            force_path_style: s3.force_path_style,
                        },
                    )),
                    buckets: s3
                        .buckets
                        .into_iter()
                        .map(|(name, bucket)| pbruntime::Bucket {
                            encore_name: name,
                            cloud_name: bucket.name,
                            key_prefix: bucket.key_prefix,
                            public_base_url: bucket.public_base_url,
                            rid: get_next_rid(),
                            ..Default::default()
                        })
                        .collect(),
                },
            })
            .collect()
    });

    let mut destination = |d: TelemetryDestination| map_destination(d, get_next_rid());
    let mut obs = Observability::default();
    if let Some(tracing) = infra.tracing {
        obs.tracing = tracing
            .destinations
            .into_iter()
            .map(&mut destination)
            .map(|d| d.map(pbruntime::TracingProvider::from))
            .collect::<Result<_, _>>()?;
        if let Some(sampling) = tracing
            .sampling
            .filter(|s| s.ratio.is_some() || !s.rules.is_empty())
        {
            let rules = sampling.head()?.to_rules();
            if obs.tracing.is_empty() {
                obs.tracing.push(Default::default());
            }
            for provider in &mut obs.tracing {
                provider.sampling_config = rules.clone();
            }
        }
        obs.telemetry = Some(pbruntime::Telemetry {
            redacted_headers: tracing.redacted_headers,
            capture_cache_keys: tracing.capture_cache_keys,
            ..Default::default()
        });
    }
    obs.logs = infra
        .logs
        .into_iter()
        .flat_map(|l| l.destinations)
        .map(&mut destination)
        .map(|d| d.map(pbruntime::LogsProvider::from))
        .collect::<Result<_, _>>()?;
    obs.metrics = infra
        .metrics
        .into_iter()
        .flat_map(|m| m.destinations)
        .map(|d| {
            Ok(pbruntime::MetricsProvider {
                collection_interval: d.export_interval.map(|s| prost_types::Duration {
                    seconds: s.get().into(),
                    nanos: 0,
                }),
                temporality: match d.temporality {
                    None => metrics_provider::Temporality::Unspecified,
                    Some(Temporality::Cumulative) => metrics_provider::Temporality::Cumulative,
                    Some(Temporality::Delta) => metrics_provider::Temporality::Delta,
                }
                .into(),
                ..pbruntime::MetricsProvider::from(destination(d.destination)?)
            })
        })
        .collect::<Result<_, MapError>>()?;
    let observability = Some(obs);

    // Every gateway the config names: the hosted ones first, in their order,
    // then the others with settings.
    let mut gateway_settings = infra.gateways.unwrap_or_default();
    let hosted_gateways = infra.hosted_gateways.unwrap_or_default();
    let mut gateway_names = hosted_gateways.clone();
    gateway_names.extend(
        gateway_settings
            .keys()
            .filter(|name| !hosted_gateways.contains(name))
            .cloned()
            .collect::<Vec<_>>(),
    );
    let gateways = gateway_names
        .into_iter()
        .map(|name| {
            let settings = gateway_settings.remove(&name).unwrap_or_default();
            let cors = settings
                .cors
                .as_ref()
                .or(infra.cors.as_ref())
                .map(map_cors)
                .transpose()?;
            let paths = settings.paths.map(|p| {
                let action = |a| match a {
                    PathAction::Reject => gateway::paths::Action::Reject as i32,
                    PathAction::Normalize => gateway::paths::Action::Normalize as i32,
                };
                gateway::Paths {
                    encoded_slashes: action(p.encoded_slashes),
                    duplicate_slashes: action(p.duplicate_slashes),
                }
            });
            Ok(pbruntime::Gateway {
                rid: get_next_rid(),
                origins: settings.origins.unwrap_or_default(),
                cors,
                paths,
                csrf: settings.csrf.as_ref().map(crate::csrf::Csrf::to_proto),
                routes: settings
                    .routes
                    .unwrap_or_default()
                    .into_iter()
                    .map(|route| gateway::Route {
                        path: route.path,
                        methods: route.methods,
                        service: route.service,
                        service_path: route.service_path.unwrap_or_default(),
                    })
                    .collect(),
                encore_name: name,

                ..Default::default()
            })
        })
        .collect::<Result<Vec<_>, MapError>>()?;

    // Each service's environment variables, given to that service alone. A
    // text value reading a secret (`${secret:<name>}`) is a template, which
    // the supervisor resolves from the secrets given to the service.
    let mut env_vars: Vec<pbruntime::EnvVar> = Vec::new();
    for (service, settings) in infra.services.iter().flatten() {
        for (name, value) in &settings.env {
            let template = match value {
                EnvString::String(text) => {
                    crate::env_vars::parse_template_text(text).map_err(|message| {
                        MapError::EnvTemplate {
                            service: service.clone(),
                            name: name.clone(),
                            message,
                        }
                    })?
                }
                EnvString::EnvRef(_) => None,
            };
            env_vars.push(pbruntime::EnvVar {
                name: name.clone(),
                services: vec![service.clone()],
                value: template
                    .is_none()
                    .then(|| map_env_string_to_secret_data(value)),
                template,
            });
        }
    }

    // Map Deployment
    let deployment = Some(Deployment {
        deploy_id: String::new(),
        revision: String::new(),
        deployed_at: None,
        dynamic_experiments: Vec::new(),
        hosted_gateways: gateways
            .iter()
            .filter(|g| hosted_gateways.contains(&g.encore_name))
            .map(|g| g.rid.clone())
            .collect(),
        hosted_workers: infra.hosted_workers.clone().unwrap_or_default(),
        hosted_services: infra
            .hosted_services
            .map(|services| {
                let settings = infra.services.unwrap_or_default();
                services
                    .iter()
                    .map(|service| pbruntime::HostedService {
                        name: service.clone(),
                        worker_threads: infra.worker_threads,
                        log_config: infra.log_config.clone(),
                        routes: settings
                            .get(service)
                            .map(|s| s.routes.iter().map(Into::into).collect())
                            .unwrap_or_default(),
                        // The supervisor's to give.
                        push_socket: None,
                        // A process's own slice names its Worker.
                        worker: None,
                    })
                    .collect()
            })
            .unwrap_or_default(),
        auth_methods,
        observability,
        service_discovery,
        // The supervisor's to give, to a gateway program.
        gateway_program: None,
        graceful_shutdown,
        // The image's: the supervisor reads them from its container spec.
        metrics: Vec::new(),
        reqctx_fields: Vec::new(),
    });

    let mut credentials = Credentials {
        client_certs: Vec::new(),
        sql_roles: Vec::new(),
        redis_roles: Vec::new(),
        clickhouse_users: Vec::new(),
    };

    // Map ClickHouse servers.
    let clickhouse_clusters: Vec<pbruntime::ClickHouseCluster> = infra
        .clickhouse_servers
        .unwrap_or_default()
        .into_iter()
        .map(|server| {
            let client_cert = server
                .tls_config
                .as_ref()
                .and_then(|tls| tls.client_cert.as_ref())
                .map(|f| {
                    let rid = get_next_rid();
                    credentials.client_certs.push(pbruntime::ClientCert {
                        rid: rid.clone(),
                        cert: f.cert.clone(),
                        key: Some(map_env_string_to_secret_data(&f.key)),
                    });
                    rid
                });
            let mut databases: Vec<_> = server.databases.into_iter().collect();
            databases.sort_by(|a, b| a.0.cmp(&b.0));
            let databases = databases
                .into_iter()
                .map(|(name, db)| {
                    let mut user_rids = Vec::new();
                    for u in [db.read_user, db.write_user, db.admin_user] {
                        let Some(u) = u else {
                            user_rids.push(String::new());
                            continue;
                        };
                        let rid = get_next_rid();
                        credentials
                            .clickhouse_users
                            .push(pbruntime::ClickHouseUser {
                                rid: rid.clone(),
                                username: u.username,
                                password: Some(map_env_string_to_secret_data(&u.password)),
                                client_cert_rid: client_cert.clone(),
                            });
                        user_rids.push(rid);
                    }
                    let [read, write, admin]: [String; 3] = user_rids.try_into().unwrap();
                    pbruntime::ClickHouseDatabase {
                        rid: get_next_rid(),
                        cloud_name: db.name.unwrap_or_else(|| name.clone()),
                        encore_name: name,
                        read_user_rid: read,
                        write_user_rid: write,
                        admin_user_rid: admin,
                        max_connections: db.max_connections.unwrap_or(0),
                        service_roles: db.service_roles.unwrap_or_default(),
                    }
                })
                .collect();
            pbruntime::ClickHouseCluster {
                rid: get_next_rid(),
                servers: vec![pbruntime::ClickHouseServer {
                    rid: get_next_rid(),
                    url: server.url,
                    kind: pbruntime::ServerKind::Primary as i32,
                    tls_config: server.tls_config.and_then(|tls| {
                        (!tls.disabled).then_some(TlsConfig {
                            server_ca_cert: tls.ca,
                            disable_tls_hostname_verification: tls
                                .disable_tls_hostname_verification,
                            disable_ca_validation: tls.disable_ca_validation,
                            require_tls: false,
                        })
                    }),
                }],
                databases,
            }
        })
        .collect();

    // A password was a required field before a database could log in
    // without one, and a config that leaves it out by mistake is still told.
    for server in infra.sql_servers.iter().flatten() {
        for (name, db) in &server.databases {
            if db.auth_method == SQLAuthMethod::Password && db.password.is_none() {
                return Err(MapError::SqlPassword {
                    database: name.clone(),
                });
            }
        }
    }

    // Map SQL Servers
    let sql_clusters = infra.sql_servers.map(|servers| {
        servers
            .into_iter()
            .map(|server| {
                let default_client_cert = server
                    .tls_config
                    .as_ref()
                    .and_then(|tls| tls.client_cert.as_ref())
                    .map(|f| {
                        let rid = get_next_rid();
                        let client_cert = pbruntime::ClientCert {
                            rid: rid.clone(),
                            cert: f.cert.clone(),
                            key: Some(map_env_string_to_secret_data(&f.key)),
                        };
                        credentials.client_certs.push(client_cert);
                        rid
                    });

                let databases = server
                    .databases
                    .into_iter()
                    .map(|(name, db)| {
                        let client_cert = db
                            .client_cert
                            .map(|f| {
                                let rid = get_next_rid();
                                let client_cert = pbruntime::ClientCert {
                                    rid: rid.clone(),
                                    cert: f.cert,
                                    key: Some(map_env_string_to_secret_data(&f.key)),
                                };
                                credentials.client_certs.push(client_cert);
                                rid
                            })
                            .or_else(|| default_client_cert.clone());
                        let role_rid = get_next_rid();
                        let (password, auth_method) = match db.auth_method {
                            SQLAuthMethod::Password => (
                                db.password.as_ref().map(map_env_string_to_secret_data),
                                pbruntime::SqlAuthMethod::Password,
                            ),
                            // A token is the password, so one set is not used.
                            SQLAuthMethod::GcpIam => (None, pbruntime::SqlAuthMethod::GcpIam),
                        };
                        let role = SqlRole {
                            rid: role_rid.clone(),
                            client_cert_rid: client_cert,
                            username: db.username,
                            password,
                            auth_method: auth_method as i32,
                        };
                        credentials.sql_roles.push(role);
                        SqlDatabase {
                            rid: get_next_rid(),
                            encore_name: name.clone(),
                            cloud_name: db.name.unwrap_or(name),
                            conn_pools: vec![SqlConnectionPool {
                                is_readonly: false,
                                role_rid,
                                min_connections: db.min_connections.unwrap_or(0),
                                max_connections: db.max_connections.unwrap_or(100),
                                service_roles: Default::default(),
                            }],
                        }
                    })
                    .collect();

                SqlCluster {
                    rid: get_next_rid(),
                    servers: vec![SqlServer {
                        rid: get_next_rid(),
                        host: server.host,
                        kind: pbruntime::ServerKind::Primary as i32,
                        tls_config: server.tls_config.map_or_else(
                            || Some(TlsConfig::default()),
                            |tls| match tls.disabled {
                                true => None,
                                false => Some(TlsConfig {
                                    server_ca_cert: tls.ca,
                                    disable_tls_hostname_verification: tls
                                        .disable_tls_hostname_verification,
                                    disable_ca_validation: tls.disable_ca_validation,
                                    require_tls: false,
                                }),
                            },
                        ),
                    }],
                    databases,
                }
            })
            .collect()
    });

    // Map Redis
    let redis_clusters = infra.redis.map(|redis_map| {
        redis_map
            .into_iter()
            .map(|(name, redis)| {
                let client_cert = redis
                    .tls_config
                    .as_ref()
                    .and_then(|tls| tls.client_cert.as_ref())
                    .map(|f| {
                        let rid = get_next_rid();
                        let client_cert = pbruntime::ClientCert {
                            rid: rid.clone(),
                            cert: f.cert.clone(),
                            key: Some(map_env_string_to_secret_data(&f.key)),
                        };
                        credentials.client_certs.push(client_cert);
                        rid
                    });
                let auth = redis.auth.map(|ra| match ra.r#type.as_str() {
                    "auth_string" => redis_role::Auth::AuthString(map_env_string_to_secret_data(
                        ra.auth_string.as_ref().unwrap(),
                    )),
                    "acl" => redis_role::Auth::Acl(redis_role::AuthAcl {
                        username: ra.username.unwrap(),
                        password: Some(map_env_string_to_secret_data(
                            ra.password.as_ref().unwrap(),
                        )),
                    }),
                    _ => redis_role::Auth::AuthString(map_env_string_to_secret_data(
                        ra.auth_string.as_ref().unwrap(),
                    )),
                });

                let role_rid = get_next_rid();
                let role = RedisRole {
                    rid: role_rid.clone(),
                    client_cert_rid: client_cert,
                    auth,
                };
                credentials.redis_roles.push(role);
                let database = RedisDatabase {
                    rid: get_next_rid(),
                    encore_name: name, // Use the key as the name
                    database_idx: redis.database_index,
                    key_prefix: redis.key_prefix,
                    conn_pools: vec![RedisConnectionPool {
                        is_readonly: false,
                        role_rid,
                        min_connections: redis.min_connections.unwrap_or(0),
                        max_connections: redis.max_connections.unwrap_or(100),
                    }],
                };

                RedisCluster {
                    rid: String::new(), // Assign a unique RID
                    servers: vec![RedisServer {
                        rid: String::new(), // Assign a unique RID
                        host: redis.host,
                        kind: pbruntime::ServerKind::Primary as i32,
                        tls_config: redis.tls_config.map_or_else(
                            || Some(TlsConfig::default()),
                            |tls| match tls.disabled {
                                true => None,
                                false => Some(TlsConfig {
                                    server_ca_cert: tls.ca,
                                    disable_tls_hostname_verification: tls
                                        .disable_tls_hostname_verification,
                                    disable_ca_validation: tls.disable_ca_validation,
                                    require_tls: false,
                                }),
                            },
                        ),
                    }],
                    databases: vec![database],
                    in_memory: redis.in_memory,
                }
            })
            .collect()
    });

    // Map PubSub
    let pubsub_clusters = infra.pubsub.map(|pubsubs| {
        pubsubs
            .into_iter()
            .map(|pubsub| {
                // Handle different PubSub types
                let (provider, topics, subscriptions) = match pubsub {
                    PubSub::GCPPubsub(gcp) => {
                        let topics = gcp
                            .topics
                            .iter()
                            .map(|(name, topic)| PubSubTopic {
                                rid: String::new(),
                                encore_name: name.clone(),
                                cloud_name: topic.name.clone(),
                                delivery_guarantee: pub_sub_topic::DeliveryGuarantee::AtLeastOnce
                                    as i32,
                                ordered: false,
                                payload_redaction: None,
                                provider_config: Some(pub_sub_topic::ProviderConfig::GcpConfig(
                                    pub_sub_topic::GcpConfig {
                                        project_id: topic
                                            .project_id
                                            .clone()
                                            .or_else(|| gcp.project_id.clone())
                                            .unwrap_or_default(),
                                    },
                                )),
                            })
                            .collect();
                        let subscriptions = gcp
                            .topics
                            .iter()
                            .flat_map(|(topic_name, topic)| {
                                topic.subscriptions.iter().map(|(sub_name, sub)| {
                                    PubSubSubscription {
                                        rid: String::new(),
                                        topic_encore_name: topic_name.clone(),
                                        subscription_encore_name: sub_name.clone(),
                                        topic_cloud_name: topic.name.clone(),
                                        subscription_cloud_name: sub.name.clone(),
                                        push_only: sub.push_config.is_some(),
                                        service_name: String::new(),
                                        ack_deadline: None,
                                        max_lease_duration: None,
                                        retry_policy: None,
                                        max_concurrency: None,
                                        // The image's to say: its container
                                        // spec assigns subscriptions to
                                        // Workers.
                                        worker: None,
                                        payload_redaction: None,
                                        provider_config: Some(
                                            pub_sub_subscription::ProviderConfig::GcpConfig(
                                                pub_sub_subscription::GcpConfig {
                                                    project_id: sub
                                                        .project_id
                                                        .clone()
                                                        .or_else(|| gcp.project_id.clone())
                                                        .unwrap_or_default(),
                                                    push_service_account: sub
                                                        .push_config
                                                        .as_ref()
                                                        .map(|pc| pc.service_account.clone()),
                                                    push_jwt_audience: sub
                                                        .push_config
                                                        .as_ref()
                                                        .map(|pc| pc.jwt_audience.clone()),
                                                },
                                            ),
                                        ),
                                    }
                                })
                            })
                            .collect();

                        let provider =
                            pub_sub_cluster::Provider::Gcp(pub_sub_cluster::GcpPubSub {});
                        (Some(provider), topics, subscriptions)
                    }
                    PubSub::AWSSnsSqs(aws) => {
                        let topics = aws
                            .topics
                            .iter()
                            .map(|(name, topic)| PubSubTopic {
                                rid: String::new(),
                                encore_name: name.clone(),
                                cloud_name: topic.arn.clone(),
                                delivery_guarantee: pub_sub_topic::DeliveryGuarantee::AtLeastOnce
                                    as i32, // AWS typically provides at-least-once delivery
                                payload_redaction: None,
                                ordered: false,        // Add ordering if necessary
                                provider_config: None, // AWS doesn't need additional provider config here
                            })
                            .collect();

                        let subscriptions = aws
                            .topics
                            .iter()
                            .flat_map(|(topic_name, topic)| {
                                topic.subscriptions.iter().map(|(sub_name, sub)| {
                                    PubSubSubscription {
                                        rid: String::new(),
                                        topic_encore_name: topic_name.clone(),
                                        subscription_encore_name: sub_name.clone(),
                                        topic_cloud_name: topic.arn.clone(),
                                        subscription_cloud_name: sub.url.clone(),
                                        push_only: false, // AWS SQS doesn't typically use push config
                                        service_name: String::new(),
                                        ack_deadline: None,
                                        max_lease_duration: None,
                                        retry_policy: None,
                                        max_concurrency: None,
                                        // The image's to say: its container
                                        // spec assigns subscriptions to
                                        // Workers.
                                        worker: None,
                                        payload_redaction: None,
                                        provider_config: None, // AWS doesn't need additional provider config
                                    }
                                })
                            })
                            .collect();

                        let provider =
                            pub_sub_cluster::Provider::Aws(pub_sub_cluster::AwsSqsSns {});

                        (Some(provider), topics, subscriptions)
                    }
                    PubSub::NSQ(nsq) => {
                        let topics = nsq
                            .topics
                            .iter()
                            .map(|(name, topic)| PubSubTopic {
                                rid: String::new(),
                                encore_name: name.clone(),
                                cloud_name: topic.name.clone(), // NSQ doesn't have cloud-specific names, using the topic name
                                delivery_guarantee: pub_sub_topic::DeliveryGuarantee::AtLeastOnce
                                    as i32, // NSQ typically guarantees at-least-once delivery
                                payload_redaction: None,
                                ordered: false, // NSQ doesn't handle message ordering natively
                                provider_config: None, // No additional provider config for NSQ
                            })
                            .collect();

                        let subscriptions = nsq
                            .topics
                            .iter()
                            .flat_map(|(topic_name, topic)| {
                                topic.subscriptions.iter().map(|(sub_name, sub)| {
                                    PubSubSubscription {
                                        rid: String::new(),
                                        topic_encore_name: topic_name.clone(),
                                        subscription_encore_name: sub_name.clone(),
                                        topic_cloud_name: topic.name.clone(), // Using topic name for simplicity
                                        subscription_cloud_name: sub.name.clone(),
                                        push_only: false, // NSQ is pull-based, no push config
                                        service_name: String::new(),
                                        ack_deadline: None,
                                        max_lease_duration: None,
                                        retry_policy: None,
                                        max_concurrency: None,
                                        // The image's to say: its container
                                        // spec assigns subscriptions to
                                        // Workers.
                                        worker: None,
                                        payload_redaction: None,
                                        provider_config: None, // No additional provider config for NSQ
                                    }
                                })
                            })
                            .collect();

                        let provider = pub_sub_cluster::Provider::Nsq(pub_sub_cluster::Nsq {
                            hosts: nsq.hosts.to_vec(),
                        });

                        (Some(provider), topics, subscriptions)
                    }
                };

                PubSubCluster {
                    rid: get_next_rid(),
                    topics,
                    subscriptions,
                    provider,
                }
            })
            .collect()
    });

    // Map Secrets
    let app_secrets: Vec<AppSecret> = match infra.secrets {
        Some(Secrets::Map(secrets_map)) => secrets_map
            .into_iter()
            .map(|(name, value)| AppSecret {
                rid: get_next_rid(),
                encore_name: name.clone(),
                data: Some(map_env_string_to_secret_data(&value)),
                // The infra config's secret map is flat, so its entries are
                // given to every service. Setting a service-scoped secret from
                // this file needs a service dimension in the schema, which it
                // does not have yet.
                services: vec![crate::EVERY_SERVICE.to_string()],
            })
            .collect(),
        Some(Secrets::EnvRef(env_ref)) => {
            // Fetch the environment variable
            match std::env::var(env_ref.env) {
                Ok(secrets_json) => {
                    // Parse the JSON string into a HashMap
                    match serde_json::from_str::<HashMap<String, String>>(&secrets_json) {
                        Ok(secrets_map) => secrets_map
                            .into_iter()
                            .map(|(name, value)| AppSecret {
                                rid: get_next_rid(),
                                encore_name: name,
                                data: Some(pbruntime::SecretData {
                                    encoding: secret_data::Encoding::None as i32,
                                    source: Some(secret_data::Source::Embedded(value.into_bytes())),
                                    sub_path: None,
                                }),
                                // Flat JSON map, so given to every service —
                                // same as the inline form above.
                                services: vec![crate::EVERY_SERVICE.to_string()],
                            })
                            .collect(),
                        Err(_) => {
                            ::log::error!(
                                "Failed to parse secrets JSON from secret environment variable"
                            );
                            Vec::new()
                        }
                    }
                }
                Err(_) => {
                    ::log::error!("Failed to read secrets from environment variable");
                    Vec::new()
                }
            }
        }
        None => Vec::new(),
    };

    // Map the app configs' values. A service's own config is given to its
    // service; a shared or global one to the services the image's container
    // spec declares it for, which the supervisor gives it with the spec's
    // schema.
    let app_configs = infra
        .app_configs
        .unwrap_or_default()
        .into_iter()
        .map(|c| pbruntime::AppConfig {
            rid: get_next_rid(),
            encore_name: c.name,
            services: c.service.into_iter().collect(),
            json_schema: String::new(),
            value: serde_json::to_vec(&c.value).expect("a JSON value serializes"),
        })
        .collect();

    let frontends = infra
        .frontends
        .unwrap_or_default()
        .into_iter()
        .map(|(name, settings)| pbruntime::Frontend {
            rid: get_next_rid(),
            // A frontend named after a service is that service's: a file-
            // declared frontend may not be named after one.
            service: if config_services.contains(&name) {
                name.clone()
            } else {
                String::new()
            },
            encore_name: name,
            origins: settings.origins.unwrap_or_default(),
        })
        .collect();

    // Map Infrastructure Resources
    let resources = Some(Resources {
        gateways,
        frontends,
        sql_clusters: sql_clusters.unwrap_or_default(),
        clickhouse_clusters,
        pubsub_clusters: pubsub_clusters.unwrap_or_default(),
        redis_clusters: redis_clusters.unwrap_or_default(),
        app_secrets,
        bucket_clusters: buckets.unwrap_or_default(),
        // External secret providers are not configurable via the infra-config
        // JSON format; secrets come from `app_secrets` above.
        secret_providers: Vec::new(),
        app_configs,
        // Values change only with a new infra config.
        config_source: None,
        env_vars,
    });

    let infra_struct = Some(Infrastructure {
        resources,
        credentials: Some(credentials),
    });

    // Construct the final RuntimeConfig
    Ok(RuntimeConfig {
        environment,
        infra: infra_struct,
        deployment,
        encore_platform: None,
    })
}

/// `d` as a destination with id `rid`. Auth secrets resolve in the exporting process.
#[allow(deprecated)]
fn map_destination(
    d: TelemetryDestination,
    rid: String,
) -> Result<pbruntime::TelemetryDestination, MapError> {
    use pbruntime::telemetry_destination::Kind;
    use pbruntime::{OtlpGrpc, OtlpHttp};
    let (grpc, otlp) = match d {
        TelemetryDestination::OtlpGrpc(e) => (true, e),
        TelemetryDestination::OtlpHttp(e) => (false, e),
    };
    if otlp.auth.is_some() {
        let scheme = otlp.endpoint.split_once("://").map(|(s, _)| s);
        if scheme.is_some_and(|s| !s.eq_ignore_ascii_case("https")) || !grpc && scheme.is_none() {
            return Err(MapError::TelemetryAuth("requires HTTPS"));
        }
        if grpc && matches!(otlp.auth, Some(RequestAuth::AwsSigV4 { .. })) {
            return Err(MapError::TelemetryAuth("SigV4 requires HTTP"));
        }
    }
    use pbruntime::request_auth::Method;
    let auth = otlp.auth.map(|auth| pbruntime::RequestAuth {
        method: Some(match auth {
            RequestAuth::Header { name, value } => Method::Header(pbruntime::HeaderAuth {
                name,
                value: Some(map_env_string_to_secret_data(&value)),
                ..Default::default()
            }),
            RequestAuth::Headers { headers } => Method::Header(pbruntime::HeaderAuth {
                headers: headers
                    .iter()
                    .map(|(name, value)| (name.clone(), map_env_string_to_secret_data(value)))
                    .collect(),
                ..Default::default()
            }),
            RequestAuth::AwsSigV4 { region, service } => {
                Method::AwsSigv4(pbruntime::AwsSigV4Auth { region, service })
            }
            RequestAuth::GoogleAccessToken {} => {
                Method::GoogleAccessToken(pbruntime::GoogleAccessTokenAuth {})
            }
        }),
    });
    let headers = otlp
        .headers
        .iter()
        .map(|(k, v)| (k.clone(), map_env_string_to_secret_data(v)))
        .collect();
    let public_headers = otlp.public_headers.into_iter().collect();
    let endpoint = otlp.endpoint;
    Ok(pbruntime::TelemetryDestination {
        rid,
        kind: Some(if grpc {
            Kind::OtlpGrpc(OtlpGrpc {
                endpoint,
                headers,
                public_headers,
                auth,
            })
        } else {
            Kind::OtlpHttp(OtlpHttp {
                endpoint,
                headers,
                public_headers,
                auth,
            })
        }),
    })
}

// Helper function to map EnvString to SecretData
fn map_env_string_to_secret_data(env_string: &EnvString) -> pbruntime::SecretData {
    match env_string {
        EnvString::String(s) => pbruntime::SecretData {
            encoding: secret_data::Encoding::None as i32,
            source: Some(secret_data::Source::Embedded(s.clone().into_bytes())),
            sub_path: None,
        },
        EnvString::EnvRef(env_ref) => pbruntime::SecretData {
            encoding: secret_data::Encoding::None as i32,
            source: Some(secret_data::Source::Env(env_ref.env.clone())),
            sub_path: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::OtlpConfig;
    use prost::Message;
    use serde_json;
    use std::fs;

    #[test]
    fn typed_scrub_paths_round_trip_infra_json_and_protobuf() {
        use crate::scrub::{Path, field, fields, map_key, map_value};
        let rule = RedactionRules::Json {
            paths: vec![
                fields(&[]),
                fields(&["a.b", ""]),
                Path {
                    entries: vec![field("labels"), map_key()],
                },
                Path {
                    entries: vec![field("cards"), map_value(), field("number")],
                },
            ],
        };
        let value = serde_json::to_value(&rule).unwrap();
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../resources/infra.schema.json")).unwrap();
        assert_eq!(
            undescribed(&schema, &schema["$defs"]["redaction_rules"], &value, "rule"),
            None
        );
        assert_eq!(
            serde_json::from_value::<RedactionRules>(value).unwrap(),
            rule
        );
        let proto = pbruntime::RedactionRules::from(&rule);
        let decoded = <pbruntime::RedactionRules as prost::Message>::decode(
            prost::Message::encode_to_vec(&proto).as_slice(),
        )
        .unwrap();
        assert_eq!(rules_of(&decoded), Some(rule));
    }

    #[test]
    fn omit_is_a_redaction_rule() {
        let rule: RedactionRules = serde_json::from_str(r#"{"omit":{}}"#).unwrap();
        let proto = pbruntime::RedactionRules::from(&rule);
        assert_eq!(rules_of(&proto), Some(rule));
    }

    #[test]
    fn withheld_body_rules_survive_json_and_proto_round_trips() {
        let route = pbruntime::hosted_service::Route {
            path: "/secret".into(),
            endpoint: Some(pbruntime::Endpoint {
                name: "Secret".into(),
                recording: Some(pbruntime::endpoint::Recording::Redaction(
                    pbruntime::Redaction {
                        request: vec![pbruntime::RedactionRules {
                            rules: Some(pbruntime::redaction_rules::Rules::Omit(
                                pbruntime::Omit {},
                            )),
                        }],
                        response: vec![pbruntime::RedactionRules {
                            rules: Some(pbruntime::redaction_rules::Rules::Omit(
                                pbruntime::Omit {},
                            )),
                        }],
                        ..Default::default()
                    },
                )),
                // A framework endpoint's handler travels too.
                handler: "example.com/app/vault.Service.Secret".into(),
                body_limit: Some(2 << 20),
                tags: BTreeMap::from([("data".into(), "pci".into())]),
                exposed_on: vec!["api".into()],
                raw: false,
                stream: false,
            }),
            ..Default::default()
        };
        let infra = ServiceRoute::from(&route);
        let json = serde_json::to_string(&infra).unwrap();
        let read: ServiceRoute = serde_json::from_str(&json).unwrap();
        assert_eq!(pbruntime::hosted_service::Route::from(&read), route);
        let legacy: Redaction = serde_json::from_str("{}").unwrap();
        assert!(legacy.request.is_empty() && legacy.response.is_empty());
    }

    #[test]
    fn whole_form_rules_round_trip_and_default_to_field_rules() {
        let rules: RedactionRules = serde_json::from_value(serde_json::json!({
            "form": {"fields": [], "whole": true}
        }))
        .unwrap();
        let proto = pbruntime::RedactionRules::from(&rules);
        assert_eq!(rules_of(&proto), Some(rules));
        let legacy: RedactionRules = serde_json::from_value(serde_json::json!({
            "form": {"fields": ["card"]}
        }))
        .unwrap();
        assert!(matches!(legacy, RedactionRules::Form { whole: false, .. }));
    }

    #[test]
    fn test_map_infra_to_runtime() {
        // Load and parse the infra.config.json fixture
        let infra_json = fs::read_to_string(format!(
            "{}/resources/test/infra.config.json",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("Failed to read infra.config.json");
        let infra_config: InfraConfig =
            serde_json::from_str(&infra_json).expect("Failed to parse infra.config.json");

        // Convert InfraConfig to Runtime
        let runtime: RuntimeConfig = map_infra_to_runtime(infra_config).unwrap();

        // Load and parse the runtime.json fixture
        let runtime_data = fs::read(format!(
            "{}/resources/test/runtime.pb",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("Failed to read runtime.json");
        let expected_runtime =
            RuntimeConfig::decode(runtime_data.as_slice()).expect("Failed to parse runtime.json");

        // Compare the converted runtime with the expected runtime
        assert_eq!(
            runtime, expected_runtime,
            "Converted runtime does not match expected runtime"
        );
    }

    #[test]
    fn maps_clickhouse_servers() {
        let infra: InfraConfig = serde_json::from_value(serde_json::json!({
            "clickhouse_servers": [{
                "url": "https://ch.example.com:8443",
                "databases": {
                    "events": {
                        "name": "prod_events",
                        "read_user": {"username": "reader", "password": "r"},
                        "admin_user": {"username": "admin", "password": {"$env": "CH_ADMIN"}},
                        "max_connections": 20
                    }
                }
            }]
        }))
        .unwrap();
        let rt = map_infra_to_runtime(infra).unwrap();
        let infra = rt.infra.unwrap();
        let resources = infra.resources.unwrap();
        let creds = infra.credentials.unwrap();
        let cluster = &resources.clickhouse_clusters[0];
        assert_eq!(cluster.servers[0].url, "https://ch.example.com:8443");
        assert!(cluster.servers[0].tls_config.is_none());
        let db = &cluster.databases[0];
        assert_eq!(
            (db.encore_name.as_str(), db.cloud_name.as_str()),
            ("events", "prod_events")
        );
        assert_eq!(db.max_connections, 20);
        assert!(db.write_user_rid.is_empty());
        let user = |rid: &str| {
            creds
                .clickhouse_users
                .iter()
                .find(|u| u.rid == rid)
                .unwrap()
                .username
                .clone()
        };
        assert_eq!(user(&db.read_user_rid), "reader");
        assert_eq!(user(&db.admin_user_rid), "admin");
    }

    /// Credentials only from the origins listed: `"*"` in the list is
    /// refused, as `encore.gateway.json` refuses it, and so is the unsafe
    /// form that once allowed every origin.
    #[test]
    fn credentials_are_allowed_only_from_listed_origins() {
        let cors = |with: serde_json::Value| -> CORS {
            serde_json::from_value(serde_json::json!({ "allow_origins_with_credentials": with }))
                .unwrap()
        };
        let listed = map_cors(&cors(serde_json::json!(["https://app.example.com"]))).unwrap();
        assert_eq!(listed.credentialed_origins(), ["https://app.example.com"]);
        let err = map_cors(&cors(serde_json::json!(["https://a.com", "*"]))).unwrap_err();
        assert!(matches!(err, MapError::CredentialedWildcard), "{err}");
        for unsafe_all in [
            serde_json::json!({"unsafe": "*"}),
            serde_json::json!({"unsafe": "https://a.com"}),
        ] {
            let err = map_cors(&cors(unsafe_all)).unwrap_err();
            assert!(matches!(err, MapError::UnsafeOrigins), "{err}");
            assert!(err.to_string().contains("no longer supported"), "{err}");
        }
    }

    #[test]
    fn nsq_hosts_are_one_or_a_list() {
        let hosts = |hosts: serde_json::Value| {
            let cfg = map(serde_json::json!({
                "pubsub": [{"type": "nsq", "hosts": hosts, "topics": {}}],
            }));
            let cluster = &cfg.infra.unwrap().resources.unwrap().pubsub_clusters[0];
            match &cluster.provider {
                Some(pub_sub_cluster::Provider::Nsq(nsq)) => nsq.hosts.clone(),
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(hosts(serde_json::json!("nsq:4150")), vec!["nsq:4150"]);
        assert_eq!(
            hosts(serde_json::json!(["nsq-1:4150", "nsq-2:4150"])),
            vec!["nsq-1:4150", "nsq-2:4150"]
        );
        assert_eq!(
            hosts(serde_json::json!(["nsq-1:4150", "http://nsqlookupd:4161"])),
            vec!["nsq-1:4150", "http://nsqlookupd:4161"]
        );
    }

    /// The schema at `resources/infra.schema.json` describes every field the
    /// config reads, at every depth, and every kind of service auth.
    #[test]
    fn the_schema_covers_the_config() {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../resources/infra.schema.json"))
                .expect("the schema is json");

        // Configs as the config reads them back, so a field the schema calls
        // something else, or lacks, shows up. The fixture covers most of it;
        // the rest covers what it leaves out.
        let configs = [
            serde_json::from_str::<serde_json::Value>(include_str!(
                "../resources/test/infra.config.json"
            ))
            .expect("the fixture is json"),
            serde_json::json!({
                "pubsub": [{
                    "type": "aws_sns_sqs",
                    "topics": {
                        "t": {"arn": "arn:t", "subscriptions": {"s": {"url": "https://q"}}},
                    },
                }],
            }),
            serde_json::json!({
                "pubsub": [
                    {"type": "nsq", "hosts": "nsq:4150", "topics": {}},
                    {
                        "type": "nsq",
                        "hosts": ["nsq-1:4150", "http://nsqlookupd:4161"],
                        "topics": {"t": {"name": "t", "subscriptions": {"s": {"name": "s"}}}},
                    },
                ],
            }),
            serde_json::json!({
                "gateways": {"api": {
                    "origins": ["https://api.example.com", "*"],
                    "routes": [
                        {"path": "/users/{id}", "methods": ["GET"], "service": "users"},
                    ],
                    "cors": {"allow_origins_with_credentials": ["https://app.example.com"]},
                    "paths": {"encoded_slashes": "normalize", "duplicate_slashes": "reject"},
                    "csrf": {
                        "trusted_origins": ["https://www.example.com"],
                        "insecure_bypass_patterns": ["/auth/saml/acs"],
                    },
                }},
                "frontends": {"web": {"origins": ["https://example.com"]}},
                "tracing": {
                    "sampling": {"ratio": 0.5, "rules": [
                        {"ratio": 1, "service": "users"},
                        {"ratio": 0, "service": "users", "endpoint": "Get"},
                        {"ratio": 0.5, "topic": "signups"},
                        {"ratio": 0.25, "topic": "signups", "subscription": "welcome"},
                    ]},
                    "capture_cache_keys": true,
                    "destinations": [{
                        "type": "otlp_grpc",
                        "endpoint": "https://otel:4317",
                        "auth": {"type": "header", "headers": {"x-api-key": {"$env": "KEY"}, "x-team": "t"}},
                    }],
                },
                "logs": {"destinations": [{"type": "otlp_http", "endpoint": "https://otel"}]},
            }),
            serde_json::json!({
                "services": {
                    "users": {"routes": [
                        {
                            "path": "/users.Users/Login",
                            "methods": ["POST"],
                            "endpoint": {"name": "Login", "redaction": {
                                "request": [
                                    {"protobuf": {"paths": [[
                                        {"field_number": 3, "value_type": "other"},
                                        {"field_number": 1, "field_type": "string"},
                                    ]]}},
                                    {"json": {"paths": [{"entries": [{"kind": {"object_field": {"field_name": "creds"}}}, {"kind": {"map_value": {}}}, {"kind": {"object_field": {"field_name": "secret"}}}]}]}},
                                    {"form": {"fields": ["card"]}},
                                ],
                                "request_headers": ["x-api-key"],
                                "response_headers": ["set-token"],
                                "query": ["otp"],
                                "path_params": ["account"],
                                "cookies": ["session"],
                            }},
                        },
                        {"path": "/hooks/{*rest}", "endpoint": {"name": "Hooks", "sensitive": {}}},
                        {"path": "/echo", "endpoint": {"name": "Echo", "redaction": {}}},
                        {"path": "/graphql", "endpoint": {"name": "Graph"}},
                        {"path": "/unknown"},
                    ]},
                    "jobs": {"env": {"LOG_LEVEL": "info", "TOKEN": {"$env": "JOBS_TOKEN"}}},
                },
            }),
            serde_json::json!({
                "app_configs": [
                    {"name": "checkout", "service": "orders", "value": {"max_items": 5, "nested": {"on": true}}},
                    {"name": "flags", "value": "plain"},
                ],
            }),
            serde_json::json!({
                "object_storage": [{
                    "type": "s3",
                    "region": "us-east-1",
                    "endpoint": "http://minio:9000",
                    "access_key_id": "minio",
                    "secret_access_key": {"$env": "MINIO_SECRET"},
                    "force_path_style": true,
                    "buckets": {"files": {"name": "files"}},
                }],
            }),
            serde_json::json!({}),
        ];
        for config in configs {
            let read: InfraConfig =
                serde_json::from_value(config).expect("the config reads the config");
            let read = serde_json::to_value(&read).expect("serializes");
            if let Some(path) = undescribed(&schema, &schema, &read, "") {
                panic!("the schema does not describe {path}");
            }
        }

        let kinds: Vec<_> = schema["$defs"]["service_auth"]["oneOf"]
            .as_array()
            .expect("service_auth is a oneOf")
            .iter()
            .map(|kind| {
                kind["properties"]["type"]["const"]
                    .as_str()
                    .expect("a kind")
            })
            .collect();
        for kind in &kinds {
            serde_json::from_value::<Auth>(serde_json::json!({
                "type": kind, "id": 1, "key": "k",
            }))
            .unwrap_or_else(|e| panic!("the schema's {kind} auth does not parse: {e}"));
        }
        assert_eq!(kinds, ["key", "noop"]);
    }

    /// The first path in `value` that `schema` has no property for.
    fn undescribed(
        root: &serde_json::Value,
        schema: &serde_json::Value,
        value: &serde_json::Value,
        path: &str,
    ) -> Option<String> {
        use serde_json::Value;

        let schema = resolve(root, schema);
        // A schema that says nothing of the value's shape admits any value.
        if schema
            .as_object()
            .is_some_and(|s| s.keys().all(|k| k == "description"))
        {
            return None;
        }
        if let Some(parts) = schema.get("allOf").and_then(Value::as_array) {
            // An extension of one schema: its fields, plus the extension's own.
            let [base] = parts.as_slice() else {
                panic!("{path}: `allOf` extends one schema");
            };
            let extended = with_shared_properties(schema, resolve(root, base));
            return undescribed(root, &extended, value, path);
        }
        for key in ["oneOf", "anyOf"] {
            if let Some(alternatives) = schema.get(key).and_then(Value::as_array) {
                let misses: Vec<String> = alternatives
                    .iter()
                    .map(|alternative| with_shared_properties(schema, resolve(root, alternative)))
                    .filter(|alternative| discriminates(alternative, value))
                    .map(|alternative| undescribed(root, &alternative, value, path))
                    .collect::<Option<Vec<_>>>()?;
                return Some(match misses.as_slice() {
                    [] => format!("{path} (no alternative matches its type)"),
                    _ => misses.join(", or "),
                });
            }
        }
        match value {
            // A null is a field the config left unset.
            Value::Object(fields) => {
                fields
                    .iter()
                    .filter(|(_, f)| !f.is_null())
                    .find_map(|(key, field)| {
                        let path = format!("{path}/{key}");
                        let field_schema = schema
                            .get("properties")
                            .and_then(|properties| properties.get(key))
                            .or_else(|| {
                                schema.get("additionalProperties").filter(|a| a.is_object())
                            });
                        match field_schema {
                            Some(field_schema) => undescribed(root, field_schema, field, &path),
                            None => Some(path),
                        }
                    })
            }
            Value::Array(items) => items.iter().find_map(|item| {
                let item_schema = schema.get("items")?;
                undescribed(root, item_schema, item, &format!("{path}[]"))
            }),
            _ => None,
        }
    }

    /// `alternative`, plus the properties the schema it is an alternative of
    /// gives every alternative.
    fn with_shared_properties(
        schema: &serde_json::Value,
        alternative: &serde_json::Value,
    ) -> serde_json::Value {
        let mut merged = alternative.clone();
        if let Some(shared) = schema.get("properties").and_then(|p| p.as_object()) {
            let properties = merged
                .as_object_mut()
                .expect("an alternative is an object")
                .entry("properties")
                .or_insert_with(|| serde_json::json!({}));
            for (key, property) in shared {
                properties
                    .as_object_mut()
                    .expect("properties is an object")
                    .entry(key.clone())
                    .or_insert_with(|| property.clone());
            }
        }
        merged
    }

    /// Whether an alternative's `type` discriminator, if it has one, admits
    /// `value`.
    fn discriminates(alternative: &serde_json::Value, value: &serde_json::Value) -> bool {
        let Some(kind) = value.get("type").and_then(|kind| kind.as_str()) else {
            return true;
        };
        let Some(discriminator) = alternative.pointer("/properties/type") else {
            return true;
        };
        match (discriminator.get("const"), discriminator.get("enum")) {
            (Some(constant), _) => constant == kind,
            (_, Some(values)) => values
                .as_array()
                .is_some_and(|values| values.iter().any(|v| v == kind)),
            _ => true,
        }
    }

    fn resolve<'a>(
        root: &'a serde_json::Value,
        schema: &'a serde_json::Value,
    ) -> &'a serde_json::Value {
        match schema.get("$ref").and_then(|r| r.as_str()) {
            Some(reference) => {
                let pointer = reference.strip_prefix('#').expect("a local reference");
                resolve(root, root.pointer(pointer).expect("the reference resolves"))
            }
            None => schema,
        }
    }

    fn map(json: serde_json::Value) -> RuntimeConfig {
        map_infra_to_runtime(serde_json::from_value(json).expect("valid infra config"))
            .expect("maps")
    }

    #[test]
    fn a_gcp_iam_database_has_a_role_without_a_password() {
        let runtime = map(serde_json::json!({
            "sql_servers": [{
                "host": "10.0.0.3:5432",
                "tls_config": {"ca": "test"},
                "databases": {
                    "mydb": {
                        "username": "my-sa@my-project.iam",
                        "auth_method": "gcp_iam",
                    },
                    "otherdb": {
                        "username": "owner",
                        "password": "secret",
                    },
                    // One a config moved from a password still carries.
                    "moved": {
                        "username": "moved@my-project.iam",
                        "password": "unused",
                        "auth_method": "gcp_iam",
                    },
                },
            }],
        }));
        let creds = runtime
            .infra
            .expect("infra")
            .credentials
            .expect("credentials");
        let role = |user: &str| {
            creds
                .sql_roles
                .iter()
                .find(|r| r.username == user)
                .unwrap_or_else(|| panic!("no role for {user}"))
        };

        let iam = role("my-sa@my-project.iam");
        assert_eq!(iam.auth_method(), pbruntime::SqlAuthMethod::GcpIam);
        assert_eq!(iam.password, None);

        let owner = role("owner");
        assert_eq!(owner.auth_method(), pbruntime::SqlAuthMethod::Password);
        assert!(owner.password.is_some());

        let moved = role("moved@my-project.iam");
        assert_eq!(moved.auth_method(), pbruntime::SqlAuthMethod::GcpIam);
        assert_eq!(moved.password, None);
    }

    #[test]
    fn an_s3_cluster_keeps_force_path_style() {
        let path_style = |storage: serde_json::Value| {
            let runtime = map(serde_json::json!({"object_storage": [storage]}));
            let clusters = runtime
                .infra
                .expect("infra")
                .resources
                .expect("resources")
                .bucket_clusters;
            match &clusters[..] {
                [
                    pbruntime::BucketCluster {
                        provider: Some(pbruntime::bucket_cluster::Provider::S3(s3)),
                        ..
                    },
                ] => s3.force_path_style,
                other => panic!("expected one S3 cluster, got {other:?}"),
            }
        };
        let minio = serde_json::json!({
            "type": "s3",
            "region": "us-east-1",
            "endpoint": "http://minio:9000",
            "force_path_style": true,
            "buckets": {"files": {"name": "files"}},
        });
        assert!(path_style(minio));
        let aws = serde_json::json!({
            "type": "s3",
            "region": "us-east-1",
            "buckets": {"files": {"name": "files"}},
        });
        assert!(!path_style(aws));
    }

    #[test]
    fn a_database_that_logs_in_with_a_password_needs_one() {
        for database in [
            serde_json::json!({"username": "owner"}),
            serde_json::json!({"username": "owner", "auth_method": "password"}),
        ] {
            let infra: InfraConfig = serde_json::from_value(serde_json::json!({
                "sql_servers": [{"host": "db:5432", "databases": {"mydb": database}}],
            }))
            .expect("valid infra config");
            let err = map_infra_to_runtime(infra).expect_err("no password");
            assert!(
                matches!(&err, MapError::SqlPassword { database } if database == "mydb"),
                "{err}"
            );
        }
    }

    #[test]
    fn app_configs_are_values_whose_schemas_are_the_images() {
        let runtime = map(serde_json::json!({
            "app_configs": [
                {"name": "checkout", "service": "orders", "value": {"max_items": 5}},
                {"name": "flags", "value": {"on": true}},
            ],
        }));
        let resources = runtime
            .infra
            .as_ref()
            .and_then(|i| i.resources.as_ref())
            .expect("resources");
        let configs: Vec<_> = resources
            .app_configs
            .iter()
            .map(|c| {
                let value: serde_json::Value = serde_json::from_slice(&c.value).expect("json");
                (c.encore_name.as_str(), c.services.clone(), value)
            })
            .collect();
        // A service's own config is given to its service; a shared one names
        // none, and the supervisor gives it to those the image declares.
        assert_eq!(
            configs,
            [
                (
                    "checkout",
                    vec!["orders".to_string()],
                    serde_json::json!({"max_items": 5})
                ),
                ("flags", vec![], serde_json::json!({"on": true})),
            ]
        );
        assert!(
            resources
                .app_configs
                .iter()
                .all(|c| c.json_schema.is_empty()),
            "the supervisor gives the schemas"
        );
        assert_ne!(resources.app_configs[0].rid, resources.app_configs[1].rid);
        assert_eq!(resources.config_source, None);
    }

    #[test]
    fn an_app_config_needs_a_name_and_a_value() {
        for config in [
            serde_json::json!({"value": {}}),
            serde_json::json!({"name": "flags"}),
        ] {
            let parsed =
                serde_json::from_value::<InfraConfig>(serde_json::json!({"app_configs": [config]}));
            assert!(parsed.is_err(), "{config} parsed");
        }
    }

    fn gateways(runtime: &RuntimeConfig) -> &[pbruntime::Gateway] {
        &runtime
            .infra
            .as_ref()
            .and_then(|i| i.resources.as_ref())
            .expect("resources")
            .gateways
    }

    #[test]
    fn each_frontend_gets_its_origins_and_its_service() {
        let runtime = map(serde_json::json!({
            "hosted_services": ["shop"],
            "frontends": {
                "web": {"origins": ["https://example.com", "https://www.example.com"]},
                "docs": {},
                "shop": {"origins": ["https://shop.example.com"]},
            },
        }));
        let frontends = &runtime
            .infra
            .as_ref()
            .and_then(|i| i.resources.as_ref())
            .expect("resources")
            .frontends;
        let named: Vec<_> = frontends
            .iter()
            .map(|f| {
                (
                    f.encore_name.as_str(),
                    f.origins.clone(),
                    f.service.as_str(),
                )
            })
            .collect();
        assert_eq!(
            named,
            [
                ("docs", vec![], ""),
                ("shop", vec!["https://shop.example.com".into()], "shop"),
                (
                    "web",
                    vec![
                        "https://example.com".into(),
                        "https://www.example.com".into()
                    ],
                    ""
                ),
            ]
        );
        assert!(frontends.iter().all(|f| !f.rid.is_empty()));
    }

    fn deployment(runtime: &RuntimeConfig) -> &Deployment {
        runtime.deployment.as_ref().expect("deployment")
    }

    #[test]
    fn each_gateway_gets_its_own_origins_cors_and_routes() {
        let runtime = map(serde_json::json!({
            "hosted_gateways": ["api-gateway"],
            "cors": {"allow_headers": ["x-top"]},
            "gateways": {
                "api-gateway": {
                    "origins": ["https://api.example.com", "https://*.example.com", "*"],
                    "routes": [
                        {"path": "/users/{id}", "methods": ["GET"], "service": "users"},
                        {"path": "/orders", "service": "orders", "service_path": "/v1/orders"},
                    ],
                },
                "admin": {
                    "origins": ["https://admin.example.com"],
                    "cors": {"allow_headers": ["x-admin"]},
                },
            },
        }));

        let gateways = gateways(&runtime);
        let names: Vec<_> = gateways.iter().map(|g| g.encore_name.as_str()).collect();
        assert_eq!(
            names,
            ["api-gateway", "admin"],
            "hosted gateways come first"
        );

        let api = &gateways[0];
        assert_eq!(
            api.origins,
            ["https://api.example.com", "https://*.example.com", "*"]
        );
        assert_eq!(
            api.cors.as_ref().map(|c| c.extra_allowed_headers.clone()),
            Some(vec!["x-top".to_string()]),
            "a gateway without its own cors takes the top-level one"
        );
        assert_eq!(
            api.routes,
            [
                gateway::Route {
                    path: "/users/{id}".into(),
                    methods: vec!["GET".into()],
                    service: "users".into(),
                    service_path: String::new(),
                },
                gateway::Route {
                    path: "/orders".into(),
                    methods: vec![],
                    service: "orders".into(),
                    service_path: "/v1/orders".into(),
                },
            ]
        );

        let admin = &gateways[1];
        assert_eq!(admin.origins, ["https://admin.example.com"]);
        assert!(admin.routes.is_empty());
        assert_eq!(
            admin.cors.as_ref().map(|c| c.extra_allowed_headers.clone()),
            Some(vec!["x-admin".to_string()])
        );

        assert_eq!(
            deployment(&runtime).hosted_gateways,
            std::slice::from_ref(&api.rid),
            "only the hosted gateway is hosted"
        );
    }

    #[test]
    fn gateway_csrf_config_maps_to_runtime_proto() {
        let runtime = map(serde_json::json!({
            "hosted_gateways": ["api", "admin", "web"],
            "gateways": {
                "api": {
                    "csrf": {
                        "trusted_origins": ["https://www.example.com"],
                        "insecure_bypass_patterns": ["/auth/saml/acs"]
                    }
                },
                "admin": { "csrf": false },
                "web": {}
            }
        }));
        let gws = gateways(&runtime);
        assert_eq!(
            gws[0].csrf,
            Some(gateway::Csrf {
                disabled: false,
                trusted_origins: vec!["https://www.example.com".into()],
                insecure_bypass_patterns: vec!["/auth/saml/acs".into()],
            })
        );
        assert_eq!(
            gws[1].csrf,
            Some(gateway::Csrf {
                disabled: true,
                ..Default::default()
            })
        );
        assert_eq!(gws[2].csrf, None);
    }

    #[test]
    fn gateway_paths_config_maps_to_runtime_proto() {
        let runtime = map(serde_json::json!({
            "hosted_gateways": ["api", "admin"],
            "gateways": {
                "api": {
                    "paths": {
                        "encoded_slashes": "normalize",
                        "duplicate_slashes": "reject"
                    }
                },
                "admin": {}
            }
        }));
        let gws = gateways(&runtime);
        assert_eq!(
            gws[0].paths,
            Some(gateway::Paths {
                encoded_slashes: gateway::paths::Action::Normalize as i32,
                duplicate_slashes: gateway::paths::Action::Reject as i32,
            })
        );
        assert_eq!(gws[1].paths, None);
    }

    #[test]
    fn each_hosted_service_gets_its_routes() {
        use pbruntime::endpoint::Recording;
        use pbruntime::redaction_rules::Rules;
        let entry = |rules: Rules| pbruntime::RedactionRules { rules: Some(rules) };
        let endpoint = |name: &str, recording| {
            Some(pbruntime::Endpoint {
                name: name.into(),
                recording,
                handler: String::new(),
                body_limit: None,
                ..Default::default()
            })
        };
        let protobuf = pbruntime::ProtobufRules {
            paths: vec![pbruntime::FieldPath {
                elements: vec![
                    pbruntime::FieldPathElement {
                        field_number: 2,
                        field_type: pbruntime::FieldType::Unspecified.into(),
                        value_type: Some(pbruntime::FieldType::Unspecified.into()),
                    },
                    pbruntime::FieldPathElement {
                        field_number: 1,
                        field_type: pbruntime::FieldType::String.into(),
                        value_type: None,
                    },
                ],
            }],
        };
        let json = pbruntime::JsonRules {
            paths: vec![
                crate::scrub::Path {
                    entries: vec![crate::scrub::field("byName"), crate::scrub::map_value()],
                },
                crate::scrub::Path {
                    entries: vec![crate::scrub::field("by_name"), crate::scrub::map_value()],
                },
            ],
        };
        let routes = vec![
            pbruntime::hosted_service::Route {
                path: "/users.Users/Login".into(),
                methods: vec!["POST".into()],
                endpoint: endpoint(
                    "Login",
                    Some(Recording::Redaction(pbruntime::Redaction {
                        request: vec![entry(Rules::Protobuf(protobuf)), entry(Rules::Json(json))],
                        request_headers: vec!["x-api-key".into()],
                        response_headers: vec!["set-token".into()],
                        query: vec!["otp".into()],
                        path_params: vec!["account".into()],
                        cookies: vec!["session".into()],
                        ..Default::default()
                    })),
                ),
            },
            pbruntime::hosted_service::Route {
                path: "/hooks/{*rest}".into(),
                endpoint: endpoint("Hooks", Some(Recording::Sensitive(pbruntime::Sensitive {}))),
                ..Default::default()
            },
            pbruntime::hosted_service::Route {
                path: "/echo".into(),
                endpoint: endpoint("Echo", Some(Recording::Redaction(Default::default()))),
                ..Default::default()
            },
            pbruntime::hosted_service::Route {
                path: "/graphql".into(),
                endpoint: endpoint("Graph", None),
                ..Default::default()
            },
            pbruntime::hosted_service::Route {
                path: "/unknown".into(),
                ..Default::default()
            },
        ];
        let settings = ServiceConfig {
            routes: routes.iter().map(Into::into).collect(),
            ..Default::default()
        };
        let runtime = map(serde_json::json!({
            "hosted_services": ["users", "jobs"],
            "services": {"users": settings},
        }));

        let hosted = &deployment(&runtime).hosted_services;
        assert_eq!(hosted[0].routes, routes);
        assert!(hosted[1].routes.is_empty());

        // An endpoint with no recording records no bodies.
        let runtime = map(serde_json::json!({
            "hosted_services": ["users"],
            "services": {"users": {"routes": [{"path": "/a", "endpoint": {"name": "A"}}]}},
        }));
        let route = &deployment(&runtime).hosted_services[0].routes[0];
        assert_eq!(route.endpoint, endpoint("A", None));
    }

    #[test]
    fn a_services_env_is_given_to_that_service_alone() {
        let runtime = map(serde_json::json!({
            "hosted_services": ["users", "jobs"],
            "services": {
                "users": {"env": {"LOG_LEVEL": "debug", "API_TOKEN": {"$env": "USERS_TOKEN"}}},
                "jobs": {"env": {"LOG_LEVEL": "info"}},
            },
        }));
        let vars = &runtime
            .infra
            .as_ref()
            .unwrap()
            .resources
            .as_ref()
            .unwrap()
            .env_vars;
        let given: Vec<(&str, &[String], &secret_data::Source)> = vars
            .iter()
            .map(|v| {
                let source = v.value.as_ref().unwrap().source.as_ref().unwrap();
                (v.name.as_str(), v.services.as_slice(), source)
            })
            .collect();
        let embedded = |s: &str| secret_data::Source::Embedded(s.as_bytes().to_vec());
        let users = ["users".to_string()];
        let jobs = ["jobs".to_string()];
        assert_eq!(
            given,
            [
                ("LOG_LEVEL", &jobs[..], &embedded("info")),
                (
                    "API_TOKEN",
                    &users[..],
                    &secret_data::Source::Env("USERS_TOKEN".into())
                ),
                ("LOG_LEVEL", &users[..], &embedded("debug")),
            ]
        );
        assert_eq!(crate::env_vars::check(&runtime, []), Ok(()));

        // Without any, a service's settings serialize as they did.
        let routes_only = serde_json::to_value(ServiceConfig::default()).unwrap();
        assert_eq!(routes_only, serde_json::json!({"routes": []}));
    }

    #[test]
    fn a_services_env_reads_a_secret_where_its_text_writes_one() {
        let runtime = map(serde_json::json!({
            "hosted_services": ["users"],
            "secrets": {"DbPassword": "pw"},
            "services": {"users": {"env": {
                "DATABASE_URL": "postgres://app:${secret:DbPassword}@db",
                "LITERAL": "\\${secret:DbPassword}",
            }}},
        }));
        let resolved = |name: &str| {
            let var = crate::env_vars::given_to(&runtime, "users")
                .find(|v| v.name == name)
                .unwrap();
            crate::env_vars::resolve(&runtime, var, "users", |_| None).unwrap()
        };
        assert_eq!(resolved("DATABASE_URL"), "postgres://app:pw@db");
        assert_eq!(resolved("LITERAL"), "${secret:DbPassword}");

        let infra: InfraConfig = serde_json::from_value(serde_json::json!({
            "services": {"users": {"env": {"BAD": "${secret:not a name}"}}},
        }))
        .unwrap();
        let err = map_infra_to_runtime(infra).unwrap_err();
        assert!(
            err.to_string().starts_with("services.users.env.BAD: "),
            "{err}"
        );
    }

    #[test]
    fn a_hosted_gateway_without_settings_still_exists() {
        let runtime = map(serde_json::json!({
            "hosted_gateways": ["api-gateway"],
        }));
        let gateways = gateways(&runtime);
        assert_eq!(gateways.len(), 1);
        assert_eq!(gateways[0].encore_name, "api-gateway");
        assert!(gateways[0].routes.is_empty() && gateways[0].cors.is_none());
        assert_eq!(
            deployment(&runtime).hosted_gateways,
            [gateways[0].rid.clone()]
        );
    }

    #[test]
    fn noop_auth_leaves_calls_unsigned() {
        let runtime = map(serde_json::json!({
            "auth": [{"type": "noop"}],
            "service_discovery": {
                "users": {"base_url": "http://users:8080", "auth": [{"type": "noop"}]},
            },
        }));
        let noop = Some(service_auth::AuthMethod::Noop(service_auth::NoopAuth {}));

        let methods: Vec<_> = deployment(&runtime)
            .auth_methods
            .iter()
            .map(|a| a.auth_method.clone())
            .collect();
        assert_eq!(methods, std::slice::from_ref(&noop));

        let users = &deployment(&runtime)
            .service_discovery
            .as_ref()
            .expect("service discovery")
            .services["users"];
        assert_eq!(users.base_url, "http://users:8080");
        let methods: Vec<_> = users
            .auth_methods
            .iter()
            .map(|a| a.auth_method.clone())
            .collect();
        assert_eq!(methods, [noop]);
    }

    fn observability_of(runtime: &RuntimeConfig) -> &Observability {
        deployment(runtime)
            .observability
            .as_ref()
            .expect("observability")
    }

    fn telemetry_of(runtime: &RuntimeConfig) -> Option<&pbruntime::Telemetry> {
        deployment(runtime)
            .observability
            .as_ref()?
            .telemetry
            .as_ref()
    }

    #[test]
    fn tracing_and_logs_go_to_their_destinations() {
        use pbruntime::telemetry_destination::Kind;
        use pbruntime::{OtlpGrpc, OtlpHttp};
        let runtime = map(serde_json::json!({
            "tracing": {
                "sampling": {"ratio": 0.1},
                "capture_cache_keys": true,
                "redacted_headers": ["x-api-key"],
                "destinations": [
                    {
                        "type": "otlp_grpc",
                        "endpoint": "https://otel:4317",
                        "auth": {"type": "header", "headers": {"x-api-key": {"$env": "KEY"}, "x-team": "t"}},
                    },
                    {"type": "otlp_http", "endpoint": "https://vendor"},
                ],
            },
            "logs": {"destinations": [
                {"type": "otlp_http", "endpoint": "https://otel"},
                {"type": "otlp_grpc", "endpoint": "http://vendor:4317"},
            ]},
        }));

        let observability = observability_of(&runtime);
        let telemetry = observability.telemetry.clone().unwrap_or_default();
        let [traces, vendor] = observability.tracing.as_slice() else {
            panic!("want two traces destinations: {:?}", observability.tracing);
        };
        assert_eq!(
            vendor.otlp_destination().kind,
            Some(Kind::OtlpHttp(OtlpHttp {
                auth: None,
                endpoint: "https://vendor".into(),
                ..Default::default()
            }))
        );
        assert_eq!(
            traces.otlp_destination().kind,
            Some(Kind::OtlpGrpc(OtlpGrpc {
                auth: Some(pbruntime::RequestAuth {
                    method: Some(pbruntime::request_auth::Method::Header(
                        pbruntime::HeaderAuth {
                            headers: [
                                (
                                    "x-api-key".to_string(),
                                    pbruntime::SecretData {
                                        source: Some(secret_data::Source::Env("KEY".into())),
                                        ..Default::default()
                                    },
                                ),
                                (
                                    "x-team".to_string(),
                                    pbruntime::SecretData {
                                        source: Some(secret_data::Source::Embedded(b"t".to_vec())),
                                        ..Default::default()
                                    },
                                ),
                            ]
                            .into(),
                            ..Default::default()
                        }
                    ))
                }),
                endpoint: "https://otel:4317".into(),
                ..Default::default()
            }))
        );
        assert_eq!(
            crate::sampling::head_for_observability(observability).default_ratio(),
            0.1
        );
        assert!(telemetry.capture_cache_keys);
        assert_eq!(telemetry.redacted_headers, ["x-api-key"]);

        let kinds: Vec<_> = observability
            .logs
            .iter()
            .map(|d| d.otlp_destination().kind)
            .collect();
        assert_eq!(
            kinds,
            [
                Some(Kind::OtlpHttp(OtlpHttp {
                    auth: None,
                    endpoint: "https://otel".into(),
                    ..Default::default()
                })),
                Some(Kind::OtlpGrpc(OtlpGrpc {
                    auth: None,
                    endpoint: "http://vendor:4317".into(),
                    ..Default::default()
                })),
            ]
        );
        let mut rids: Vec<_> = observability
            .tracing
            .iter()
            .map(|d| &d.rid)
            .chain(observability.logs.iter().map(|d| &d.rid))
            .collect();
        rids.sort();
        rids.dedup();
        assert_eq!(rids.len(), 4, "each destination its own rid");
    }

    #[test]
    fn sampling_rules_map_to_head_sampling() {
        use crate::sampling::SamplingRule;
        use crate::sampling::sampling_rule::{Endpoint, PubSubSubscription, Scope};
        let runtime = map(serde_json::json!({
            "tracing": {"sampling": {"rules": [
                {"ratio": 1, "service": "users"},
                {"ratio": 0, "service": "users", "endpoint": "Get"},
                {"ratio": 0.5, "topic": "signups"},
                {"ratio": 0.25, "topic": "signups", "subscription": "welcome"},
            ]}},
        }));
        let head = crate::sampling::head_for_observability(observability_of(&runtime));
        let rule = |ratio, scope| SamplingRule {
            rate: ratio,

            scope: Some(scope),
        };
        assert_eq!(
            head,
            crate::sampling::Head {
                ratio: None,
                rules: vec![
                    rule(1.0, Scope::Service("users".into())),
                    rule(
                        0.0,
                        Scope::Endpoint(Endpoint {
                            service: "users".into(),
                            endpoint: "Get".into(),
                        })
                    ),
                    rule(0.5, Scope::Topic("signups".into())),
                    rule(
                        0.25,
                        Scope::PubsubSubscription(PubSubSubscription {
                            topic: "signups".into(),
                            subscription: "welcome".into(),
                        })
                    ),
                ],
            }
        );
    }

    #[test]
    fn logs_alone_make_telemetry_without_traces() {
        let runtime = map(serde_json::json!({
            "logs": {"destinations": [{"type": "otlp_http", "endpoint": "https://otel"}]},
        }));
        let observability = observability_of(&runtime);
        assert!(observability.tracing.is_empty());
        assert_eq!(observability.logs.len(), 1);
        assert_eq!(
            crate::sampling::head_for_observability(observability).default_ratio(),
            1.0
        );
    }

    #[test]
    fn tracing_is_off_without_a_destination() {
        let runtime = map(serde_json::json!({}));
        assert_eq!(telemetry_of(&runtime), None);

        // Nothing exported, the ratio still deciding the sampled flag.
        let runtime = map(serde_json::json!({"tracing": {"sampling": {"ratio": 0}}}));
        let observability = observability_of(&runtime);
        assert!(observability.tracing.iter().all(|p| p.provider.is_none()));
        assert!(observability.logs.is_empty());
        assert_eq!(
            crate::sampling::head_for_observability(observability).default_ratio(),
            0.0
        );

        // Recorded at the default ratio, 1.
        let runtime = map(serde_json::json!({
            "tracing": {"destinations": [{"type": "otlp_http", "endpoint": "http://otel:4318"}]},
        }));
        let observability = observability_of(&runtime);
        let telemetry = observability.telemetry.clone().unwrap_or_default();
        assert_eq!(observability.tracing.len(), 1);
        assert_eq!(
            crate::sampling::head_for_observability(observability).default_ratio(),
            1.0
        );
        assert!(!telemetry.capture_cache_keys, "off unless set");
    }

    #[test]
    fn bad_sampling_built_in_code_is_an_error() {
        let mut infra: InfraConfig =
            serde_json::from_value(serde_json::json!({"tracing": {}})).unwrap();
        infra.tracing.as_mut().unwrap().sampling = Some(TraceSampling {
            ratio: None,
            rules: vec![SamplingRuleSpec {
                ratio: 1.5,
                service: Some("a".into()),
                endpoint: None,
                topic: None,
                subscription: None,
            }],
        });
        let err = map_infra_to_runtime(infra).unwrap_err();
        assert_eq!(
            err.to_string(),
            "tracing.sampling: rule 0: ratio 1.5 is not from 0 to 1"
        );
    }

    #[test]
    fn rejects_bad_tracing_and_logs() {
        for (json, want) in [
            (
                serde_json::json!({"tracing": {"sampling": {"ratio": 1.5}}}),
                "sampling ratio 1.5 is not from 0 to 1",
            ),
            (
                serde_json::json!({"tracing": {"sampling": {"ratio": -0.1}}}),
                "is not from 0 to 1",
            ),
            (
                serde_json::json!({"tracing": {"sampling": {"rules": [
                    {"ratio": 1, "service": "a", "topic": "t"},
                ]}}}),
                "tracing.sampling: rule 0: names both a service and a topic",
            ),
            (
                serde_json::json!({"tracing": {"sampling": {"rules": [
                    {"ratio": 1.5, "service": "a"},
                ]}}}),
                "tracing.sampling: rule 0: ratio 1.5 is not from 0 to 1",
            ),
            (
                serde_json::json!({"tracing": {"sampling": {"rules": [
                    {"ratio": 1, "topic": "t", "subscription": "s"},
                    {"ratio": 0, "topic": "t", "subscription": "s"},
                ]}}}),
                "rules 0 and 1 have the same scope: subscription s of topic t",
            ),
            (
                serde_json::json!({"tracing": {"sampling": {"rules": [{"ratio": 1}]}}}),
                "rule 0: no scope",
            ),
            (
                serde_json::json!({"tracing": {"sampling": {"rules": [
                    {"ratio": 1, "service": "a", "method": "GET"},
                ]}}}),
                "unknown field `method`",
            ),
            (
                serde_json::json!({"tracing": {"sampling": {"rule": []}}}),
                "unknown field `rule`",
            ),
            (
                serde_json::json!({"logs": {"destinations": [{"type": "zipkin", "endpoint": "x"}]}}),
                "unknown variant `zipkin`",
            ),
            (
                serde_json::json!({"logs": {"destinations": [{"type": "otlp_grpc"}]}}),
                "missing field `endpoint`",
            ),
            (
                serde_json::json!({"tracing": {"destinations": {"type": "otlp_grpc", "endpoint": "x"}}}),
                "expected a sequence",
            ),
            (
                serde_json::json!({"tracing": {"destination": {"type": "otlp_grpc", "endpoint": "x"}}}),
                "unknown field `destination`",
            ),
            (
                serde_json::json!({"logs": {"destination": {"type": "otlp_grpc", "endpoint": "x"}}}),
                "unknown field `destination`",
            ),
        ] {
            let err = serde_json::from_value::<InfraConfig>(json.clone()).unwrap_err();
            assert!(err.to_string().contains(want), "{json}: {err}");
        }
    }

    fn metrics_of(runtime: &RuntimeConfig) -> &[pbruntime::MetricsProvider] {
        deployment(runtime)
            .observability
            .as_ref()
            .map_or(&[], |o| o.metrics.as_slice())
    }

    #[test]
    fn metrics_go_to_their_destinations() {
        use pbruntime::telemetry_destination::Kind;
        use pbruntime::{OtlpGrpc, OtlpHttp};
        let runtime = map(serde_json::json!({
            "tracing": {"destinations": [{"type": "otlp_http", "endpoint": "http://otel:4318"}]},
            "metrics": {
                "destinations": [
                    {
                        "type": "otlp_grpc",
                        "endpoint": "https://otel:4317",
                        "auth": {"type": "header", "headers": {"x-api-key": {"$env": "KEY"}, "x-team": "t"}},
                        "temporality": "delta",
                        "export_interval": 15,
                    },
                    {"type": "otlp_http", "endpoint": "https://vendor"},
                    {"type": "otlp_http", "endpoint": "https://other", "temporality": "cumulative"},
                ],
            },
        }));

        let metrics = metrics_of(&runtime);
        let kinds: Vec<_> = (metrics.iter())
            .map(|d| d.otlp_destination().kind)
            .collect();
        assert_eq!(
            kinds,
            [
                Some(Kind::OtlpGrpc(OtlpGrpc {
                    auth: Some(pbruntime::RequestAuth {
                        method: Some(pbruntime::request_auth::Method::Header(
                            pbruntime::HeaderAuth {
                                headers: [
                                    (
                                        "x-api-key".to_string(),
                                        pbruntime::SecretData {
                                            source: Some(secret_data::Source::Env("KEY".into())),
                                            ..Default::default()
                                        },
                                    ),
                                    (
                                        "x-team".to_string(),
                                        pbruntime::SecretData {
                                            source: Some(secret_data::Source::Embedded(
                                                b"t".to_vec()
                                            )),
                                            ..Default::default()
                                        },
                                    ),
                                ]
                                .into(),
                                ..Default::default()
                            }
                        ))
                    }),
                    endpoint: "https://otel:4317".into(),
                    ..Default::default()
                })),
                Some(Kind::OtlpHttp(OtlpHttp {
                    auth: None,
                    endpoint: "https://vendor".into(),
                    ..Default::default()
                })),
                Some(Kind::OtlpHttp(OtlpHttp {
                    auth: None,
                    endpoint: "https://other".into(),
                    ..Default::default()
                })),
            ]
        );
        use metrics_provider::Temporality as T;
        let temporalities: Vec<_> = (metrics.iter()).map(|d| d.temporality()).collect();
        assert_eq!(temporalities, [T::Delta, T::Unspecified, T::Cumulative]);
        assert_eq!(
            metrics[0].collection_interval,
            Some(prost_types::Duration {
                seconds: 15,
                nanos: 0
            })
        );
        let obs = observability_of(&runtime);
        let mut rids: Vec<_> = obs
            .tracing
            .iter()
            .map(|d| &d.rid)
            .chain(metrics.iter().map(|d| &d.rid))
            .collect();
        rids.sort();
        rids.dedup();
        assert_eq!(rids.len(), 4, "each destination its own rid");

        assert!(deployment(&runtime).metrics.is_empty());
    }

    #[test]
    fn metrics_take_defaults_and_are_off_without_the_section() {
        let runtime = map(serde_json::json!({
            "metrics": {"destinations": [{"type": "otlp_http", "endpoint": "https://otel"}]},
        }));
        let observability = observability_of(&runtime);
        assert!(observability.tracing.is_empty(), "no spans exported");
        let metrics = &observability.metrics;
        assert_eq!(metrics.len(), 1);
        assert_eq!(
            metrics[0].temporality(),
            metrics_provider::Temporality::Unspecified
        );
        assert_eq!(metrics[0].collection_interval, None);

        let runtime = map(serde_json::json!({
            "tracing": {"destinations": [{"type": "otlp_http", "endpoint": "http://otel:4318"}]},
        }));
        assert!(metrics_of(&runtime).is_empty());
    }

    #[test]
    fn rejects_bad_metrics() {
        for (json, want) in [
            (
                serde_json::json!({"metrics": {"type": "prometheus", "remote_write_url": "x"}}),
                "unknown field",
            ),
            (
                serde_json::json!({"metrics": {"destinations": [{"type": "datadog", "endpoint": "x"}]}}),
                "unknown variant `datadog`",
            ),
            (
                serde_json::json!({"metrics": {
                    "destinations": [{"type": "otlp_grpc", "endpoint": "x", "temporality": "lowmemory"}],
                }}),
                "unknown variant `lowmemory`",
            ),
            (
                serde_json::json!({"metrics": {"temporality": "delta"}}),
                "unknown field `temporality`",
            ),
            (
                serde_json::json!({"metrics": {
                    "destinations": [{"type": "otlp_grpc", "endpoint": "x", "interval": 5}],
                }}),
                "unknown field `interval`",
            ),
            (
                serde_json::json!({"metrics": {
                    "destination": {"type": "otlp_grpc", "endpoint": "x"},
                }}),
                "unknown field `destination`",
            ),
            (
                serde_json::json!({"metrics": {
                    "destinations": {"type": "otlp_grpc", "endpoint": "x"},
                }}),
                "expected a sequence",
            ),
            (
                serde_json::json!({"metrics": {"destinations": [{"type": "otlp_http", "endpoint": "https://otel", "export_interval": 0}]}}),
                "expected a nonzero u32",
            ),
        ] {
            let err = serde_json::from_value::<InfraConfig>(json.clone()).unwrap_err();
            assert!(err.to_string().contains(want), "{json}: {err}");
        }
    }
    #[test]
    fn review_rejects_insecure_auth_and_aws_grpc_at_mapping() {
        for signal in ["tracing", "logs", "metrics"] {
            for (transport, endpoint, auth) in [
                (
                    "otlp_http",
                    "http://collector",
                    serde_json::json!({"type":"header", "headers":{"authorization":"secret"}}),
                ),
                (
                    "otlp_grpc",
                    "http://collector",
                    serde_json::json!({"type":"google_access_token"}),
                ),
                (
                    "otlp_grpc",
                    "https://otlp.us-east-1.amazonaws.com",
                    serde_json::json!({"type":"aws_sigv4", "region":"us-east-1", "service":"xray"}),
                ),
            ] {
                let infra = serde_json::from_value(serde_json::json!({signal:{"destinations":[{"type":transport,"endpoint":endpoint,"auth":auth}]}})).unwrap();
                assert!(
                    map_infra_to_runtime(infra).is_err(),
                    "{signal} {transport} {endpoint}"
                );
            }
            let infra = serde_json::from_value(serde_json::json!({signal:{"destinations":[{"type":"otlp_http","endpoint":"http://collector"}]}})).unwrap();
            assert!(map_infra_to_runtime(infra).is_ok());
        }
    }

    #[test]
    fn request_auth_roundtrips_infra_proto_and_provider_adapters() {
        use pbruntime::request_auth::Method;
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../resources/infra.schema.json")).unwrap();
        let auths = [
            serde_json::json!({"type": "header", "headers": {"authorization": {"$env": "OTLP_TOKEN"}}}),
            serde_json::json!({"type": "aws_sigv4", "region": "us-east-1", "service": "xray"}),
            serde_json::json!({"type": "google_access_token"}),
        ];
        for (index, auth) in auths.into_iter().enumerate() {
            for transport in ["otlp_http", "otlp_grpc"] {
                if index == 1 && transport == "otlp_grpc" {
                    continue;
                }
                let endpoint = match index {
                    1 => "https://otlp.us-east-1.amazonaws.com",
                    2 => "https://telemetry.googleapis.com",
                    _ => "https://telemetry.example",
                };
                let dest = serde_json::json!({"type": transport, "endpoint": endpoint, "headers": {"x-team": "routing"}, "auth": auth});
                let config = serde_json::json!({"tracing": {"destinations": [dest]}, "logs": {"destinations": [dest]}, "metrics": {"destinations": [dest]}});
                let read: InfraConfig = serde_json::from_value(config).unwrap();
                let encoded = serde_json::to_value(&read).unwrap();
                assert_eq!(encoded["tracing"]["destinations"][0]["auth"], auth);
                assert!(
                    undescribed(&schema, &schema, &encoded, "").is_none(),
                    "schema omits auth"
                );
                let runtime = map_infra_to_runtime(read).unwrap();
                let decoded = RuntimeConfig::decode(runtime.encode_to_vec().as_slice()).unwrap();
                assert_eq!(runtime, decoded);
                let obs = observability_of(&runtime);
                let destinations = [
                    obs.tracing[0].otlp_destination(),
                    obs.logs[0].otlp_destination(),
                    obs.metrics[0].otlp_destination(),
                ];
                for dest in destinations {
                    let auth = match dest.kind.unwrap() {
                        pbruntime::telemetry_destination::Kind::OtlpHttp(h) => h.auth,
                        pbruntime::telemetry_destination::Kind::OtlpGrpc(g) => g.auth,
                    }
                    .unwrap();
                    match (index, auth.method.unwrap()) {
                        (0, Method::Header(h)) => assert_eq!(
                            h.headers["authorization"].source,
                            Some(secret_data::Source::Env("OTLP_TOKEN".into()))
                        ),
                        (1, Method::AwsSigv4(a)) => {
                            assert_eq!(a.region, "us-east-1");
                            assert_eq!(a.service, "xray");
                        }
                        (2, Method::GoogleAccessToken(_)) => {}
                        _ => panic!("auth changed"),
                    }
                }
            }
        }
    }

    #[test]
    fn secret_header_tls_schema_matches_infra_mapping() {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../resources/infra.schema.json")).unwrap();
        let authenticated = serde_json::json!({"required": ["auth"]});
        let receiver = &schema["$defs"]["otlp_receiver"];
        assert_eq!(receiver["if"]["required"], authenticated["required"]);
        assert_eq!(receiver["oneOf"][1]["if"], authenticated);
        assert!(receiver.get("not").is_none());
        for transport in ["otlp_http", "otlp_grpc"] {
            for endpoint in [
                "http://collector.example",
                "https://collector.example",
                "collector.example:4317",
            ] {
                for secret in [false, true] {
                    let infra: InfraConfig = serde_json::from_value(serde_json::json!({"logs": {"destinations": [{
                        "type": transport, "endpoint": endpoint,
                        "headers": {"x-team": "$literal"},
                        "auth": if secret { serde_json::json!({"type": "header", "headers": {"x-key": {"$env": "OTLP_KEY"}}}) } else { serde_json::Value::Null },
                    }]}})).unwrap();
                    let valid = !secret
                        || endpoint.starts_with("https://")
                        || transport == "otlp_grpc" && !endpoint.contains("://");
                    assert_eq!(
                        map_infra_to_runtime(infra).is_ok(),
                        valid,
                        "{transport} {endpoint} secret={secret}"
                    );
                }
            }
        }
    }

    #[test]
    #[allow(deprecated)]
    fn container_telemetry_filter_preserves_env_run_marker() {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let script = fs::read_to_string(root.join("tests/containers/run.sh")).unwrap();
        let filter = script
            .split_once("telemetry() {")
            .unwrap()
            .1
            .split('\'')
            .nth(1)
            .unwrap();
        let mut jq = Command::new("jq")
            .args([
                "--argjson",
                "ratio",
                "0.5",
                "--arg",
                "run_id",
                "literal-run-id",
                filter,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        jq.stdin.take().unwrap().write_all(b"{}").unwrap();
        let output = jq.wait_with_output().unwrap();
        assert!(output.status.success());
        let infra: InfraConfig = serde_json::from_slice(&output.stdout).unwrap();
        let mapped = map_infra_to_runtime(infra).unwrap();
        let runtime = RuntimeConfig::decode(mapped.encode_to_vec().as_slice()).unwrap();
        let obs = observability_of(&runtime);
        let Some(pbruntime::tracing_provider::Provider::OtlpGrpc(g)) = &obs.tracing[0].provider
        else {
            panic!("missing traces")
        };
        assert_eq!(g.endpoint, "http://otelcol:4317");
        assert_eq!(
            g.headers["x-e2e-run"].source,
            Some(secret_data::Source::Env("E2E_RUN".into()))
        );
        assert!(g.auth.is_none());
        assert!(
            matches!(&obs.logs[0].provider, Some(pbruntime::logs_provider::Provider::OtlpHttp(h)) if h.endpoint == "http://otelcol:4318" && h.auth.is_none())
        );
        assert!(script.contains("otlp_grpc.headers.key"));
        assert!(script.contains("otlp_grpc.headers.value.env"));
    }

    #[test]
    fn infra_plaintext_and_secret_maps_remain_separate() {
        use pbruntime::request_auth::Method;
        for signal in ["tracing", "logs", "metrics"] {
            for transport in ["otlp_http", "otlp_grpc"] {
                let runtime = map(serde_json::json!({signal: {"destinations": [{
                    "type": transport,
                    "endpoint": "https://collector.example",
                    "auth": {"type": "header", "headers": {
                        "authorization": "Bearer private-token",
                        "x-api-key": {"$env": "PRIVATE_KEY"}
                    }},
                    "public_headers": {"x-dataset": "public-dataset", "x-literal": "$env-is-text"}
                }]}}));
                let obs = observability_of(&runtime);
                let destination = match signal {
                    "tracing" => obs.tracing[0].otlp_destination(),
                    "logs" => obs.logs[0].otlp_destination(),
                    _ => obs.metrics[0].otlp_destination(),
                };
                let (public, auth) = match destination.kind.unwrap() {
                    pbruntime::telemetry_destination::Kind::OtlpHttp(h) => {
                        (h.public_headers, h.auth)
                    }
                    pbruntime::telemetry_destination::Kind::OtlpGrpc(g) => {
                        (g.public_headers, g.auth)
                    }
                };
                assert_eq!(public.len(), 2);
                assert_eq!(public["x-dataset"], "public-dataset");
                assert_eq!(public["x-literal"], "$env-is-text");
                let Some(Method::Header(h)) = auth.unwrap().method else {
                    panic!("missing secret map")
                };
                assert_eq!(h.headers.len(), 2);
                assert_eq!(
                    h.headers["x-api-key"].source,
                    Some(secret_data::Source::Env("PRIVATE_KEY".into()))
                );
                assert_eq!(
                    h.headers["authorization"].source,
                    Some(secret_data::Source::Embedded(
                        b"Bearer private-token".to_vec()
                    ))
                );
            }
        }
    }

    #[test]
    fn infra_accepts_legacy_and_additive_header_shapes() {
        for signal in ["tracing", "logs", "metrics"] {
            for transport in ["otlp_http", "otlp_grpc"] {
                for fields in [
                    serde_json::json!({"headers": {"x-key": {"$env": "PRIVATE_KEY"}}}),
                    serde_json::json!({"public_headers": {"x-team": "routing"}}),
                    serde_json::json!({"auth": {"type": "header", "name": "authorization", "value": "Bearer secret"}}),
                ] {
                    let mut destination = serde_json::json!({"type": transport, "endpoint": "https://collector.example"});
                    destination
                        .as_object_mut()
                        .unwrap()
                        .extend(fields.as_object().unwrap().clone());
                    assert!(
                        serde_json::from_value::<InfraConfig>(
                            serde_json::json!({signal: {"destinations": [destination]}})
                        )
                        .is_ok()
                    );
                }
            }
        }
    }

    #[test]
    fn malformed_header_auth_values_have_redacted_errors() {
        for value in [
            serde_json::json!({"private-secret": "private-secret"}),
            serde_json::json!({"$env": {"private-secret": "private-secret"}}),
            serde_json::json!(["private-secret", "private-secret"]),
        ] {
            for auth in [
                serde_json::json!({"type": "header", "name": "authorization", "value": value}),
                serde_json::json!({"type": "header", "headers": {"authorization": value}}),
            ] {
                let error = serde_json::from_value::<RequestAuth>(auth).unwrap_err();
                assert!(!format!("{error:?}: {error}").contains("private-secret"));
            }
        }
    }

    #[test]
    fn request_auth_rejects_invalid_infra_shapes_and_redacts_debug() {
        for auth in [
            serde_json::json!({}),
            serde_json::json!({"type": "header", "name": "authorization"}),
            serde_json::json!({"type": "aws_sigv4", "region": "us-east-1"}),
            serde_json::json!({"type": "google_access_token", "token": "deployment-token"}),
        ] {
            assert!(serde_json::from_value::<RequestAuth>(auth).is_err());
        }
        let auth: RequestAuth = serde_json::from_value(serde_json::json!({"type": "header", "headers": {"authorization": "private-header-secret"}})).unwrap();
        assert!(!format!("{auth:?}").contains("private-header-secret"));
    }
}
