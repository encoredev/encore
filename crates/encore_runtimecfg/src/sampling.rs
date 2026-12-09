//! Head-sampling rules: their validation, and the form settings and infra
//! configs write them in.

use serde::{Deserialize, Serialize};

use crate::pb;
pub use crate::pb::tracing_provider::{
    SamplingConfig as SamplingRule, sampling_config as sampling_rule,
};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Head {
    pub ratio: Option<f64>,
    pub rules: Vec<SamplingRule>,
}

impl Head {
    pub const RECORD_ALL: Self = Self {
        ratio: None,
        rules: Vec::new(),
    };

    pub fn default_ratio(&self) -> f64 {
        self.ratio
            .or_else(|| {
                self.rules.iter().find_map(|rule| {
                    matches!(rule.scope, Some(sampling_rule::Scope::Default(_)))
                        .then_some(rule.rate)
                })
            })
            .unwrap_or(1.0)
    }

    pub fn to_rules(&self) -> Vec<SamplingRule> {
        let mut rules = self.rules.clone();
        if let Some(rate) = self.ratio {
            rules.retain(|r| !matches!(r.scope, Some(sampling_rule::Scope::Default(_))));
            rules.insert(
                0,
                SamplingRule {
                    rate,
                    scope: Some(sampling_rule::Scope::Default(())),
                },
            );
        }
        rules
    }
}

pub fn head_for_observability(observability: &pb::Observability) -> Head {
    for provider in &observability.tracing {
        if !provider.sampling_config.is_empty() {
            return Head {
                ratio: None,
                rules: provider.sampling_config.clone(),
            };
        }
        if let Some(pb::tracing_provider::Provider::Encore(legacy)) = &provider.provider {
            if !legacy.sampling_config.is_empty() {
                return Head {
                    ratio: None,
                    rules: legacy.sampling_config.clone(),
                };
            }
            #[allow(deprecated)]
            if let Some(ratio) = legacy.sampling_rate {
                return Head {
                    ratio: Some(ratio),
                    rules: Vec::new(),
                };
            }
        }
    }
    Head::RECORD_ALL
}

/// Why a head-sampling config is invalid. Rules are numbered from 0.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum HeadSamplingError {
    #[error("ratio {0} is not from 0 to 1")]
    BadRatio(f64),
    #[error("rule {index}: ratio {ratio} is not from 0 to 1")]
    BadRuleRatio { index: usize, ratio: f64 },
    #[error(
        "rule {index}: no scope; expected a service (and endpoint) or a topic (and subscription)"
    )]
    NoScope { index: usize },
    #[error("rule {index}: names both a service and a topic")]
    TwoScopes { index: usize },
    #[error("rule {index}: an endpoint needs its service")]
    EndpointWithoutService { index: usize },
    #[error("rule {index}: a subscription needs its topic")]
    SubscriptionWithoutTopic { index: usize },
    #[error("rule {index}: empty name")]
    EmptyName { index: usize },
    #[error("rules {first} and {index} have the same scope: {scope}")]
    Duplicate {
        first: usize,
        index: usize,
        scope: String,
    },
}

impl Head {
    /// Checks every ratio is from 0 to 1, every rule has a scope with
    /// non-empty names, and no two rules share a scope.
    pub fn validate(&self) -> Result<(), HeadSamplingError> {
        self.validate_ratio()?;
        match self.checked_rules().into_iter().find_map(Result::err) {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// Checks the default ratio is from 0 to 1.
    pub fn validate_ratio(&self) -> Result<(), HeadSamplingError> {
        let ratio = self.default_ratio();
        if !(0.0..=1.0).contains(&ratio) {
            return Err(HeadSamplingError::BadRatio(ratio));
        }
        Ok(())
    }

    /// Each rule, or why it is invalid: a ratio not from 0 to 1, no scope,
    /// an empty name, or the scope of a valid rule before it.
    pub fn checked_rules(&self) -> Vec<Result<&SamplingRule, HeadSamplingError>> {
        let mut valid: Vec<(usize, &sampling_rule::Scope)> = Vec::new();
        let mut checked = Vec::with_capacity(self.rules.len());
        for (index, rule) in self.rules.iter().enumerate() {
            let scope = match check_rule(index, rule) {
                Ok(scope) => scope,
                Err(err) => {
                    checked.push(Err(err));
                    continue;
                }
            };
            match valid.iter().find(|(_, s)| *s == scope) {
                Some(&(first, _)) => checked.push(Err(HeadSamplingError::Duplicate {
                    first,
                    index,
                    scope: describe(scope),
                })),
                None => {
                    valid.push((index, scope));
                    checked.push(Ok(rule));
                }
            }
        }
        checked
    }
}

/// `rule`'s scope, once its ratio and names are checked.
fn check_rule(
    index: usize,
    rule: &SamplingRule,
) -> Result<&sampling_rule::Scope, HeadSamplingError> {
    if !(0.0..=1.0).contains(&rule.rate) {
        return Err(HeadSamplingError::BadRuleRatio {
            index,
            ratio: rule.rate,
        });
    }
    let scope = rule
        .scope
        .as_ref()
        .ok_or(HeadSamplingError::NoScope { index })?;
    if scope_names(scope).iter().any(|n| n.is_empty()) {
        return Err(HeadSamplingError::EmptyName { index });
    }
    Ok(scope)
}

fn scope_names(scope: &sampling_rule::Scope) -> Vec<&str> {
    use sampling_rule::Scope;
    match scope {
        Scope::Default(_) => Vec::new(),
        Scope::Service(s) | Scope::Topic(s) => vec![s.as_str()],
        Scope::Endpoint(e) => vec![e.service.as_str(), e.endpoint.as_str()],
        Scope::PubsubSubscription(s) => vec![s.topic.as_str(), s.subscription.as_str()],
    }
}

/// How errors name `scope`.
fn describe(scope: &sampling_rule::Scope) -> String {
    use sampling_rule::Scope;
    match scope {
        Scope::Default(_) => "default".to_string(),
        Scope::Service(s) => format!("service {s}"),
        Scope::Endpoint(e) => format!("endpoint {}.{}", e.service, e.endpoint),
        Scope::Topic(t) => format!("topic {t}"),
        Scope::PubsubSubscription(s) => {
            format!("subscription {} of topic {}", s.subscription, s.topic)
        }
    }
}

/// A rule as settings and infra configs write it: its ratio and its scope's
/// names. `service` alone scopes a service, with `endpoint` one of its
/// endpoints; `topic` alone a topic, with `subscription` one of its
/// subscriptions.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SamplingRuleSpec {
    pub ratio: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription: Option<String>,
}

impl SamplingRuleSpec {
    /// The rule, numbered `index` in errors; its ratio is not checked.
    fn into_proto(self, index: usize) -> Result<SamplingRule, HeadSamplingError> {
        use sampling_rule::{Endpoint, PubSubSubscription, Scope};
        let scope = match (self.service, self.endpoint, self.topic, self.subscription) {
            (Some(_), _, Some(_), _) | (Some(_), _, _, Some(_)) => {
                return Err(HeadSamplingError::TwoScopes { index });
            }
            (Some(service), None, None, None) => Scope::Service(service),
            (Some(service), Some(endpoint), None, None) => {
                Scope::Endpoint(Endpoint { service, endpoint })
            }
            (None, None, Some(topic), None) => Scope::Topic(topic),
            (None, None, Some(topic), Some(subscription)) => {
                Scope::PubsubSubscription(PubSubSubscription {
                    topic,
                    subscription,
                })
            }
            (None, Some(_), _, _) => {
                return Err(HeadSamplingError::EndpointWithoutService { index });
            }
            (None, None, None, Some(_)) => {
                return Err(HeadSamplingError::SubscriptionWithoutTopic { index });
            }
            (None, None, None, None) => return Err(HeadSamplingError::NoScope { index }),
        };
        Ok(SamplingRule {
            rate: self.ratio,
            scope: Some(scope),
        })
    }
}

/// Head sampling at `ratio` (unset: 1) with `rules`, validated.
pub fn head_from_spec(
    ratio: Option<f64>,
    rules: impl IntoIterator<Item = SamplingRuleSpec>,
) -> Result<Head, HeadSamplingError> {
    let rules = rules
        .into_iter()
        .enumerate()
        .map(|(i, r)| r.into_proto(i))
        .collect::<Result<Vec<_>, _>>()?;
    let head = Head { ratio, rules };
    head.validate()?;
    Ok(head)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(ratio: f64, names: [Option<&str>; 4]) -> SamplingRuleSpec {
        let [service, endpoint, topic, subscription] = names.map(|n| n.map(str::to_string));
        SamplingRuleSpec {
            ratio,
            service,
            endpoint,
            topic,
            subscription,
        }
    }

    #[test]
    fn each_scope_reads_from_its_names() {
        use sampling_rule::{Endpoint, PubSubSubscription, Scope};
        let head = head_from_spec(
            Some(0.5),
            [
                spec(1.0, [Some("users"), None, None, None]),
                spec(0.0, [Some("users"), Some("Get"), None, None]),
                spec(0.2, [None, None, Some("signups"), None]),
                spec(0.3, [None, None, Some("signups"), Some("welcome")]),
            ],
        )
        .unwrap();
        let scopes: Vec<_> = head
            .rules
            .iter()
            .map(|r| r.scope.clone().unwrap())
            .collect();
        assert_eq!(
            scopes,
            [
                Scope::Service("users".into()),
                Scope::Endpoint(Endpoint {
                    service: "users".into(),
                    endpoint: "Get".into()
                }),
                Scope::Topic("signups".into()),
                Scope::PubsubSubscription(PubSubSubscription {
                    topic: "signups".into(),
                    subscription: "welcome".into()
                }),
            ]
        );
        assert_eq!(head.ratio, Some(0.5));
        assert_eq!(head.rules[1].rate, 0.0);
    }

    #[test]
    fn rejects_invalid_rules() {
        use HeadSamplingError::*;
        let s = Some;
        for (ratio, rules, want) in [
            (1.5, vec![], BadRatio(1.5)),
            (
                1.0,
                vec![spec(-0.1, [s("a"), None, None, None])],
                BadRuleRatio {
                    index: 0,
                    ratio: -0.1,
                },
            ),
            (
                1.0,
                vec![spec(1.0, [None, None, None, None])],
                NoScope { index: 0 },
            ),
            (
                1.0,
                vec![spec(1.0, [s("a"), None, s("t"), None])],
                TwoScopes { index: 0 },
            ),
            (
                1.0,
                vec![spec(1.0, [s("a"), None, None, s("sub")])],
                TwoScopes { index: 0 },
            ),
            (
                1.0,
                vec![spec(1.0, [None, s("Get"), None, None])],
                EndpointWithoutService { index: 0 },
            ),
            (
                1.0,
                vec![spec(1.0, [None, None, None, s("sub")])],
                SubscriptionWithoutTopic { index: 0 },
            ),
            (
                1.0,
                vec![spec(1.0, [s(""), None, None, None])],
                EmptyName { index: 0 },
            ),
            (
                1.0,
                vec![
                    spec(1.0, [s("a"), s("Get"), None, None]),
                    spec(0.5, [s("b"), None, None, None]),
                    spec(0.0, [s("a"), s("Get"), None, None]),
                ],
                Duplicate {
                    first: 0,
                    index: 2,
                    scope: "endpoint a.Get".into(),
                },
            ),
        ] {
            assert_eq!(head_from_spec(Some(ratio), rules), Err(want));
        }
    }

    #[test]
    fn a_topic_and_a_service_of_one_name_are_different_scopes() {
        let s = Some;
        head_from_spec(
            None,
            [
                spec(1.0, [s("a"), None, None, None]),
                spec(1.0, [None, None, s("a"), None]),
            ],
        )
        .unwrap();
    }

    #[test]
    fn names_with_dots_are_different_scopes() {
        let s = Some;
        head_from_spec(
            None,
            [
                spec(1.0, [s("a.b"), s("c"), None, None]),
                spec(1.0, [s("a"), s("b.c"), None, None]),
            ],
        )
        .unwrap();
    }
}
