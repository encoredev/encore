//! Service-scoped redaction for telemetry copies, not live traffic.
//!
//! Resolve each HTTP exchange with the original request target. Record only
//! the returned URI and headers. A missing policy never permits logging the
//! original. Pass complete wire bodies with their original headers for
//! encoding detection. The gateway's recorder handles incremental capture.
//!
//! A gRPC adapter with a method descriptor can redact an unframed protobuf
//! message directly. The descriptor identifies the RPC and its streaming
//! directions; the deployed configuration supplies the sensitive field paths.
//! Streaming directions do not record individual messages.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use http::{HeaderMap, HeaderValue, Method, header, uri::PathAndQuery};
use prost_reflect::MethodDescriptor;

use encore_runtimecfg::{pb, redact::Rules};
use endpoint::{Endpoint, EndpointRoutes};
use values::{REDACTED, REDACTED_HEADERS, redact_cookies, redact_path_params, redact_query_with};
use wire::{Recorder, TrailerPolicy};

#[doc(hidden)]
pub mod endpoint;
#[doc(hidden)]
pub mod values;
#[doc(hidden)]
pub mod wire;

pub use wire::{Recorded as Payload, Withheld as WithholdReason};

const MAX_BODY: usize = 64 * 1024;
// Bound parser work independently of the recorded payload budget.
const MAX_PUBSUB_INPUT: usize = 1024 * 1024;
const PUBSUB_CHUNK: usize = 4096;

#[cfg(test)]
mod tests;

/// The compiled policies available to a service process.
pub struct Redactor {
    service: String,
    routes: EndpointRoutes,
    topics: HashMap<String, TopicPolicies>,
    record_credentials: bool,
    headers: Vec<String>,
}

impl Redactor {
    /// Bind to the runtime slice of a single service. A missing or ambiguous
    /// service leaves HTTP and gRPC without a recording policy.
    pub fn from_runtime_config(config: &pb::RuntimeConfig) -> Self {
        let deployment = config.deployment.as_ref();
        let service = deployment.and_then(|d| match d.hosted_services.as_slice() {
            [service] => Some(service),
            _ => None,
        });
        let telemetry = deployment
            .and_then(|d| d.observability.as_ref())
            .and_then(|o| o.telemetry.as_ref());
        let mut topics: HashMap<String, TopicPolicies> = HashMap::new();
        if let Some(resources) = config.infra.as_ref().and_then(|i| i.resources.as_ref()) {
            for cluster in &resources.pubsub_clusters {
                for topic in &cluster.topics {
                    topics
                        .entry(topic.encore_name.clone())
                        .or_default()
                        .publish
                        .add(topic.payload_redaction.as_ref());
                }
                for sub in &cluster.subscriptions {
                    topics
                        .entry(sub.topic_encore_name.clone())
                        .or_default()
                        .deliveries
                        .entry(sub.subscription_encore_name.clone())
                        .or_default()
                        .add(sub.payload_redaction.as_ref());
                }
            }
        }
        Self {
            service: service.map_or_else(String::new, |s| s.name.clone()),
            routes: EndpointRoutes::new(
                service
                    .into_iter()
                    .map(|s| (s.name.as_str(), s.routes.as_slice())),
            ),
            topics,
            record_credentials: telemetry.is_some_and(|t| t.record_credentials),
            headers: telemetry
                .into_iter()
                .flat_map(|t| &t.redacted_headers)
                .map(|n| n.to_ascii_lowercase())
                .collect(),
        }
    }

    pub fn http(&self, method: &Method, target: &PathAndQuery) -> HttpRedactor<'_> {
        self.exchange(method, target.path(), Some(target), false)
    }

    /// Resolve a method using the descriptor's identity, not its redaction options.
    pub fn grpc(&self, method: &MethodDescriptor) -> GrpcRedactor<'_> {
        self.grpc_method(
            method.parent_service().full_name(),
            method.name(),
            method.is_client_streaming(),
            method.is_server_streaming(),
        )
    }

    /// Descriptor projection supplied by non-Rust SDKs.
    #[doc(hidden)]
    pub fn grpc_method(
        &self,
        service: &str,
        method: &str,
        stream_in: bool,
        stream_out: bool,
    ) -> GrpcRedactor<'_> {
        let path = format!("/{service}/{method}");
        GrpcRedactor {
            http: self.exchange(&Method::POST, &path, None, true),
            stream_in,
            stream_out,
        }
    }

    pub fn topic(&self, name: &str) -> TopicRedactor<'_> {
        TopicRedactor {
            policies: self.topics.get(name),
        }
    }

    fn exchange(
        &self,
        method: &Method,
        path: &str,
        target: Option<&PathAndQuery>,
        literal: bool,
    ) -> HttpRedactor<'_> {
        let endpoint = self
            .routes
            .endpoint(&self.service, method.as_str(), path)
            .filter(|endpoint| !literal || endpoint.route == path);
        let uri = endpoint.as_ref().and_then(|ep| {
            if ep.capture.sensitive {
                return ep.route.parse().ok();
            }
            let params = &ep.capture.params;
            // A query-only target needs its implicit "/" added before length validation.
            if let Some(target) = target
                && params.path_params.is_empty()
                && target.as_str().starts_with('/')
            {
                // Keep the parsed target when neither path nor query needs rewriting.
                return match redact_query_with(target.as_str(), &params.query) {
                    Cow::Borrowed(_) => Some(target.clone()),
                    Cow::Owned(uri) => PathAndQuery::try_from(uri).ok(),
                };
            }
            let path = redact_path_params(path, &ep.route, &params.path_params);
            match target.and_then(PathAndQuery::query) {
                None => path.parse().ok(),
                Some(query) => redact_query_with(&format!("{path}?{query}"), &params.query)
                    .parse()
                    .ok(),
            }
        });
        HttpRedactor {
            owner: self,
            endpoint,
            uri,
        }
    }
}

pub struct HttpRedactor<'a> {
    owner: &'a Redactor,
    endpoint: Option<Endpoint>,
    uri: Option<PathAndQuery>,
}

impl HttpRedactor<'_> {
    /// The safe route, path, and query. Absent values must not be recorded.
    pub fn request_url(&self) -> RequestUrl {
        RequestUrl {
            route: self.endpoint.as_ref().map(|e| e.route.clone()),
            path: self.uri.as_ref().map(|uri| uri.path().to_owned()),
            query: self
                .uri
                .as_ref()
                .and_then(PathAndQuery::query)
                .map(str::to_owned),
        }
    }

    /// The policy-filtered User-Agent for a server span.
    #[doc(hidden)]
    pub fn request_user_agent(&self, headers: &HeaderMap) -> Option<String> {
        let agent = headers.get(header::USER_AGENT)?;
        let original = HeaderMap::from_iter([(header::USER_AGENT, agent.clone())]);
        self.safe_headers(false, &original)
            .get(header::USER_AGENT)
            .and_then(|v| std::str::from_utf8(v.as_bytes()).ok())
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    }

    pub fn request(&self, input: HttpInput<'_>) -> HttpOutput {
        self.exchange(false, input)
    }

    pub fn response(&self, input: HttpInput<'_>) -> HttpOutput {
        self.exchange(true, input)
    }

    fn exchange(&self, response: bool, input: HttpInput<'_>) -> HttpOutput {
        let body = input.body.map(|bytes| {
            self.body(response, input.headers)
                .map_or(Payload::Nothing, |mut recorder| {
                    recorder.push(bytes);
                    recorder.finish()
                })
        });
        HttpOutput {
            headers: self.safe_headers(response, input.headers),
            body,
        }
    }

    fn header_policy(&self, response: bool) -> Option<TrailerPolicy> {
        let capture = &self.endpoint.as_ref()?.capture;
        if capture.sensitive {
            return None;
        }
        let mut headers = if response {
            capture.params.response_headers.clone()
        } else {
            capture.params.request_headers.clone()
        };
        if !self.owner.record_credentials {
            headers.extend_from_slice(&self.owner.headers);
        }
        Some(TrailerPolicy {
            credentials: !self.owner.record_credentials,
            headers,
            cookies: capture.params.cookies.clone(),
        })
    }

    fn rules(&self, response: bool) -> Option<&Arc<Rules>> {
        let capture = &self.endpoint.as_ref()?.capture;
        if capture.sensitive {
            return None;
        }
        if response {
            capture.response.as_ref()
        } else {
            capture.request.as_ref()
        }
    }

    fn body(&self, response: bool, wire_headers: &HeaderMap) -> Option<Recorder> {
        if wire_headers.contains_key(header::UPGRADE) {
            return None;
        }
        Some(Recorder::with_trailers(
            Some(self.rules(response)?.clone()),
            wire_headers,
            MAX_BODY,
            Arc::new(self.header_policy(response)?),
        ))
    }

    fn safe_headers(&self, response: bool, original: &HeaderMap) -> HeaderMap {
        let Some(policy) = self.header_policy(response) else {
            return HeaderMap::new();
        };
        let mut safe = HeaderMap::new();
        for (name, value) in original {
            let n = name.as_str();
            let value = if policy.headers.iter().any(|h| h == n)
                || (policy.credentials
                    && (REDACTED_HEADERS.contains(&n) || n.starts_with("x-encore-meta-ctx-")))
            {
                HeaderValue::from_static(REDACTED)
            } else if (name == header::COOKIE || name == header::SET_COOKIE)
                && !policy.cookies.is_empty()
            {
                value
                    .to_str()
                    .ok()
                    .and_then(|v| {
                        HeaderValue::from_str(&redact_cookies(
                            v,
                            &policy.cookies,
                            name == header::SET_COOKIE,
                        ))
                        .ok()
                    })
                    .unwrap_or_else(|| HeaderValue::from_static(REDACTED))
            } else {
                value.clone()
            };
            safe.append(name.clone(), value);
        }
        safe
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct RequestUrl {
    pub route: Option<String>,
    pub path: Option<String>,
    pub query: Option<String>,
}

/// Original wire headers and an optional complete wire body.
pub struct HttpInput<'a> {
    pub headers: &'a HeaderMap,
    pub body: Option<&'a [u8]>,
}

pub struct HttpOutput {
    pub headers: HeaderMap,
    pub body: Option<Payload>,
}

/// Metadata is in HTTP wire form, including base64 for binary entries.
pub struct GrpcInput<'a> {
    pub metadata: &'a HeaderMap,
    pub message: Option<&'a [u8]>,
}

pub struct GrpcResponseInput<'a> {
    pub metadata: &'a HeaderMap,
    pub message: Option<&'a [u8]>,
    pub trailers: Option<&'a HeaderMap>,
}

pub struct GrpcOutput {
    pub metadata: HeaderMap,
    pub message: Option<Payload>,
}

pub struct GrpcResponse {
    pub metadata: HeaderMap,
    pub message: Option<Payload>,
    pub trailers: HeaderMap,
}

pub struct GrpcRedactor<'a> {
    http: HttpRedactor<'a>,
    stream_in: bool,
    stream_out: bool,
}

impl GrpcRedactor<'_> {
    pub fn request(&self, input: GrpcInput<'_>) -> GrpcOutput {
        GrpcOutput {
            metadata: self.http.safe_headers(false, input.metadata),
            message: input.message.map(|bytes| self.message(false, bytes)),
        }
    }

    pub fn response(&self, input: GrpcResponseInput<'_>) -> GrpcResponse {
        GrpcResponse {
            metadata: self.http.safe_headers(true, input.metadata),
            message: input.message.map(|bytes| self.message(true, bytes)),
            trailers: input
                .trailers
                .map(|headers| self.http.safe_headers(true, headers))
                .unwrap_or_default(),
        }
    }

    /// Record one unframed protobuf message in a unary direction.
    fn message(&self, response: bool, bytes: &[u8]) -> Payload {
        let Some(rules) = self.http.rules(response) else {
            return Payload::Nothing;
        };
        if if response {
            self.stream_out
        } else {
            self.stream_in
        } {
            return Payload::Withheld(WithholdReason::Streaming);
        }
        if rules.omit {
            return Payload::Withheld(WithholdReason::Unrecognized);
        }
        if bytes.len() > MAX_BODY {
            return Payload::Withheld(WithholdReason::TooLarge);
        }
        let paths = match &rules.protobuf {
            Some(paths) => paths.as_slice(),
            None if rules.is_empty() => &[],
            None => return Payload::Withheld(WithholdReason::Unrecognized),
        };
        match encore_runtimecfg::redact::protobuf::binary(bytes, paths) {
            Ok(body) if body.len() <= MAX_BODY => Payload::Content {
                body,
                truncated: false,
            },
            Ok(_) => Payload::Withheld(WithholdReason::TooLarge),
            Err(_) => Payload::Withheld(WithholdReason::Malformed),
        }
    }
}

#[derive(Default)]
struct TopicPolicies {
    publish: PolicyEntry,
    deliveries: HashMap<String, PolicyEntry>,
}

#[derive(Default)]
enum PolicyEntry {
    #[default]
    Missing,
    Configured(MessageRedactor),
}

impl PolicyEntry {
    fn add(&mut self, rule: Option<&pb::RedactionRules>) {
        let next = MessageRedactor(
            rule.and_then(|r| Rules::listed(std::slice::from_ref(r)))
                .filter(|r| !r.omit && r.json.is_some())
                .map(Arc::new),
        );
        match self {
            Self::Missing => *self = Self::Configured(next),
            Self::Configured(previous) if *previous != next => {
                *previous = MessageRedactor::default()
            }
            _ => {}
        }
    }

    fn redactor(&self) -> MessageRedactor {
        match self {
            Self::Missing => MessageRedactor::default(),
            Self::Configured(redactor) => redactor.clone(),
        }
    }
}

pub struct TopicRedactor<'a> {
    policies: Option<&'a TopicPolicies>,
}
impl TopicRedactor<'_> {
    /// Redact using only the topic's publish policy.
    pub fn publish(&self, bytes: &[u8]) -> Payload {
        self.publish_redactor().record(bytes, MAX_BODY)
    }

    /// Redact using only the named subscription's delivery policy.
    pub fn delivery(&self, subscription: &str, bytes: &[u8]) -> Payload {
        self.delivery_redactor(subscription).record(bytes, MAX_BODY)
    }

    #[doc(hidden)]
    pub fn publish_redactor(&self) -> MessageRedactor {
        self.policies
            .map(|p| p.publish.redactor())
            .unwrap_or_default()
    }

    #[doc(hidden)]
    pub fn delivery_redactor(&self, subscription: &str) -> MessageRedactor {
        self.policies
            .and_then(|p| p.deliveries.get(subscription))
            .map(PolicyEntry::redactor)
            .unwrap_or_default()
    }
}

/// A selected Pub/Sub policy, shared with automatic payload capture.
#[doc(hidden)]
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MessageRedactor(Option<Arc<Rules>>);

impl MessageRedactor {
    pub fn record(&self, bytes: &[u8], limit: usize) -> Payload {
        let Some(paths) = self.0.as_ref().and_then(|r| r.json.as_ref()) else {
            return Payload::Nothing;
        };
        if bytes.len() > MAX_PUBSUB_INPUT {
            return Payload::Withheld(WithholdReason::TooLarge);
        }
        let mut json = encore_runtimecfg::redact::json::Json::new(paths);
        let mut body = Vec::new();
        let mut truncated = false;
        for chunk in bytes.chunks(PUBSUB_CHUNK) {
            if json.push(paths, chunk, &mut body).is_err() {
                return Payload::Withheld(WithholdReason::Malformed);
            }
            // The parser only appends. Keep the prefix but validate the entire message.
            if body.len() > limit {
                truncated = true;
                body.truncate(limit);
            }
        }
        if json.finish().is_err() {
            return Payload::Withheld(WithholdReason::Malformed);
        }
        if let Err(err) = std::str::from_utf8(&body) {
            if !truncated || err.error_len().is_some() {
                return Payload::Withheld(WithholdReason::Malformed);
            }
            body.truncate(err.valid_up_to());
        }
        Payload::Content { body, truncated }
    }
}
