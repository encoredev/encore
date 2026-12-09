//! Head sampling: whether a new trace is recorded, decided once where the
//! trace starts, at the ratio of the most specific rule matching its root,
//! and carried in its sampled flag. Spans continuing a trace
//! follow the flag (parent-based).

use std::collections::HashMap;
use std::hash::{BuildHasher as _, RandomState};
use std::sync::{Arc, LazyLock};

use encore_runtimecfg::sampling::HeadSamplingError;
use encore_runtimecfg::sampling::{sampling_rule::Scope, Head};
use opentelemetry::trace::{TraceFlags, TraceId};

/// Whether the trace `trace_id` is recorded when a share `ratio` of new
/// traces is: OpenTelemetry's ratio-based rule over the trace id's 56
/// least significant bits `R` (W3C Trace Context Level 2 randomness),
/// sampled iff `R >= (1 - ratio) * 2^56`. Deterministic, and consistent
/// across ratios: a trace recorded at one ratio is recorded at every higher
/// one. `ratio` clamps to 0..=1; NaN records every trace.
pub fn sampled(trace_id: TraceId, ratio: f64) -> bool {
    const RANDOM_BITS: u32 = 56;
    if ratio.is_nan() || ratio >= 1.0 {
        return true;
    }
    if ratio <= 0.0 {
        return false;
    }
    let bytes = trace_id.to_bytes();
    let low = u64::from_be_bytes(bytes[8..].try_into().expect("8 bytes"));
    let randomness = low & ((1 << RANDOM_BITS) - 1);
    let threshold = ((1.0 - ratio) * (1u64 << RANDOM_BITS) as f64) as u64;
    randomness >= threshold
}

/// The flags of a new trace `trace_id` at `ratio`.
pub fn root_flags(trace_id: TraceId, ratio: f64) -> TraceFlags {
    if sampled(trace_id, ratio) {
        TraceFlags::SAMPLED
    } else {
        TraceFlags::NOT_SAMPLED
    }
}

/// What a new trace starts at, for picking its sampling rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraceRoot<'a> {
    /// Nothing known: the default ratio.
    Unknown,
    /// A request for `service`, at `endpoint` when known.
    Endpoint {
        service: &'a str,
        endpoint: Option<&'a str>,
    },
    /// A delivery to `subscription` of `topic`.
    Subscription {
        topic: &'a str,
        subscription: &'a str,
    },
}

/// Head sampling's ratios: a default, and the rules that override it for
/// the traces rooted in their scope. Cheap to clone.
#[derive(Debug, Clone, PartialEq)]
pub struct HeadSampler {
    ratio: f64,
    rules: Arc<Rules>,
    /// The service this process hosts.
    service: Option<Arc<str>>,
}

/// Ratios by scope: an endpoint's under its service's name.
#[derive(Debug, Default, PartialEq)]
struct Rules {
    services: HashMap<String, f64>,
    endpoints: HashMap<String, HashMap<String, f64>>,
    topics: HashMap<String, f64>,
    subscriptions: HashMap<String, HashMap<String, f64>>,
}

impl HeadSampler {
    /// Every trace at `ratio`, with no rules.
    pub fn new(ratio: f64) -> Self {
        HeadSampler {
            ratio,
            rules: Arc::default(),
            service: None,
        }
    }

    /// The sampler `head` configures; an error when its default ratio is
    /// invalid. Each invalid rule is skipped, and `skipped` told why.
    pub fn from_proto(
        head: &Head,
        mut skipped: impl FnMut(HeadSamplingError),
    ) -> Result<Self, HeadSamplingError> {
        head.validate_ratio()?;
        let mut rules = Rules::default();
        for rule in head.checked_rules() {
            let rule = match rule {
                Ok(rule) => rule,
                Err(err) => {
                    skipped(err);
                    continue;
                }
            };
            let ratio = rule.rate;
            match rule.scope.as_ref().expect("checked") {
                Scope::Default(_) => {}
                Scope::Service(s) => {
                    rules.services.insert(s.clone(), ratio);
                }
                Scope::Endpoint(e) => {
                    (rules.endpoints.entry(e.service.clone()).or_default())
                        .insert(e.endpoint.clone(), ratio);
                }
                Scope::Topic(t) => {
                    rules.topics.insert(t.clone(), ratio);
                }
                Scope::PubsubSubscription(s) => {
                    (rules.subscriptions.entry(s.topic.clone()).or_default())
                        .insert(s.subscription.clone(), ratio);
                }
            }
        }
        Ok(HeadSampler {
            ratio: head.default_ratio(),
            rules: Arc::new(rules),
            service: None,
        })
    }

    /// The same rules, with `ratio` the default.
    pub fn with_default_ratio(mut self, ratio: f64) -> Self {
        self.ratio = ratio;
        self
    }

    /// The same, for a process hosting `service`: a trace a span of the OTel
    /// API roots is that service's.
    pub fn with_service(mut self, service: impl Into<Arc<str>>) -> Self {
        self.service = Some(service.into());
        self
    }

    /// The service this process hosts, when it hosts one.
    pub fn service(&self) -> Option<&str> {
        self.service.as_deref()
    }

    /// The ratio of traces no rule matches.
    pub fn default_ratio(&self) -> f64 {
        self.ratio
    }

    /// The ratio of traces starting at `root`: the most specific rule's
    /// matching it (an endpoint's over its service's, a subscription's over
    /// its topic's), else the default.
    pub fn ratio(&self, root: TraceRoot<'_>) -> f64 {
        let rules = &self.rules;
        let found = match root {
            TraceRoot::Unknown => None,
            TraceRoot::Endpoint { service, endpoint } => endpoint
                .and_then(|e| rules.endpoints.get(service)?.get(e))
                .or_else(|| rules.services.get(service)),
            TraceRoot::Subscription {
                topic,
                subscription,
            } => (rules.subscriptions.get(topic))
                .and_then(|s| s.get(subscription))
                .or_else(|| rules.topics.get(topic)),
        };
        found.copied().unwrap_or(self.ratio)
    }

    /// The flags of a new trace `trace_id` starting at `root`.
    pub fn flags(&self, trace_id: TraceId, root: TraceRoot<'_>) -> TraceFlags {
        root_flags(trace_id, self.ratio(root))
    }

    /// The flags of a client's trace `trace_id` continued at `root`: decided
    /// on the trace id hashed with a random key of this process, so a client
    /// choosing its trace id cannot choose the outcome. The decision is made
    /// once, at the edge, so processes need not agree on it.
    pub fn client_flags(&self, trace_id: TraceId, root: TraceRoot<'_>) -> TraceFlags {
        self.flags(keyed(trace_id), root)
    }
}

impl From<f64> for HeadSampler {
    fn from(ratio: f64) -> Self {
        HeadSampler::new(ratio)
    }
}

/// `trace_id` hashed with this process's random key.
fn keyed(trace_id: TraceId) -> TraceId {
    static KEY: LazyLock<RandomState> = LazyLock::new(RandomState::new);
    let hash = KEY.hash_one(trace_id.to_bytes());
    let mut bytes = [0; 16];
    bytes[8..].copy_from_slice(&hash.to_be_bytes());
    TraceId::from_bytes(bytes)
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SamplerEnvError {
    #[error(
        "OTEL_TRACES_SAMPLER={0:?} is not supported: use parentbased_traceidratio or parentbased_always_on"
    )]
    Unsupported(String),
    #[error("OTEL_TRACES_SAMPLER_ARG={0:?} is not a ratio from 0 to 1")]
    BadArg(String),
}

/// `configured`, the default ratio, with the sampler variables read through
/// `get` applied; rules are unaffected:
/// `OTEL_TRACES_SAMPLER=parentbased_traceidratio` takes the ratio from
/// `OTEL_TRACES_SAMPLER_ARG` (1 when unset), `parentbased_always_on` is 1.
/// Other samplers are rejected: the runtime is always parent-based.
pub fn head_ratio_with_env(
    configured: f64,
    get: impl Fn(&str) -> Option<String>,
) -> Result<f64, SamplerEnvError> {
    let Some(sampler) = get("OTEL_TRACES_SAMPLER") else {
        return Ok(configured);
    };
    match sampler.trim() {
        "parentbased_always_on" => Ok(1.0),
        "parentbased_traceidratio" => match get("OTEL_TRACES_SAMPLER_ARG") {
            None => Ok(1.0),
            Some(arg) => arg
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|r| (0.0..=1.0).contains(r))
                .ok_or(SamplerEnvError::BadArg(arg)),
        },
        _ => Err(SamplerEnvError::Unsupported(sampler)),
    }
}
