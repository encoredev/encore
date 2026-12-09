//! `[run.telemetry.sampling.head]`: head sampling, read into a
//! [`encore_runtimecfg::sampling::Head`]. The local receiver writes every
//! recorded trace directly to the local store.
//!
//! ```toml
//! [run.telemetry.sampling.head]
//! ratio = 0.25                  # share of new traces recorded, 0 to 1
//!
//! # A ratio for the traces rooted in one scope; the most specific wins.
//! [[run.telemetry.sampling.head.rule]]
//! service = "users"             # every endpoint of a service
//! ratio = 1
//! [[run.telemetry.sampling.head.rule]]
//! service = "users"             # one endpoint, over its service
//! endpoint = "Health"
//! ratio = 0
//! [[run.telemetry.sampling.head.rule]]
//! topic = "signups"             # every subscription of a topic, or
//! subscription = "welcome"      # one, over its topic
//! ratio = 0.5
//! ```
//!
//! Unset, every trace is recorded
//! ([`encore_runtimecfg::sampling::Head::RECORD_ALL`]), as in v1.

use serde::Deserialize;

use super::{ResolvedSettings, SettingsGetError, SettingsResultExt};
use encore_runtimecfg::sampling::{HeadSamplingError, SamplingRuleSpec, head_from_spec};

#[derive(Debug, thiserror::Error)]
pub enum TelemetrySettingsError {
    #[error(transparent)]
    Settings(#[from] SettingsGetError),
    #[error("head: {0}")]
    Head(#[from] HeadSamplingError),
    #[error("unknown key {key:?}; [run.telemetry.sampling] takes head only")]
    UnknownSamplingKey { key: String },
    #[error("{key}: {why}")]
    RemovedKey {
        key: &'static str,
        why: &'static str,
    },
}

type Error = TelemetrySettingsError;

impl ResolvedSettings {
    /// `[run.telemetry.sampling.head]`, validated;
    /// [`RECORD_ALL`](encore_runtimecfg::sampling::Head::RECORD_ALL) when unset.
    pub fn telemetry_head(&self) -> Result<encore_runtimecfg::sampling::Head, Error> {
        self.check_sampling_keys()?;
        let Some(spec) = self
            .stack()
            .get::<HeadSpec>("run.telemetry.sampling.head")
            .optional()?
        else {
            return Ok(encore_runtimecfg::sampling::Head::RECORD_ALL);
        };
        Ok(head_from_spec(spec.ratio, spec.rule)?)
    }

    /// Rejects keys of `[run.telemetry.sampling]` other than `head`.
    fn check_sampling_keys(&self) -> Result<(), Error> {
        let Some(table) = self
            .stack()
            .get_table("run.telemetry.sampling")
            .optional()?
        else {
            return Ok(());
        };
        let unknown = table
            .iter()
            .map(|(k, _)| k)
            .find(|k| *k != "head")
            .map(str::to_owned);
        match unknown.as_deref() {
            Some("tail") => Err(Error::RemovedKey {
                key: "run.telemetry.sampling.tail",
                why: "removed; the local receiver writes recorded traces directly to the local store",
            }),
            Some(_) => Err(Error::UnknownSamplingKey {
                key: unknown.unwrap_or_default(),
            }),
            None => Ok(()),
        }
    }
}

/// `[run.telemetry.sampling.head]` as written.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct HeadSpec {
    #[serde(default)]
    ratio: Option<f64>,
    #[serde(default)]
    rule: Vec<SamplingRuleSpec>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{SettingsLayer, SettingsSource, StackedSettings};

    fn settings(toml: &str) -> ResolvedSettings {
        let mut stack = StackedSettings::with_defaults();
        stack.add_layer(SettingsLayer::parse(SettingsSource::App, toml).unwrap());
        ResolvedSettings::from_stack(stack)
    }

    #[test]
    fn absent_is_the_default() {
        let settings = ResolvedSettings::from_stack(StackedSettings::with_defaults());
        assert_eq!(
            settings.telemetry_head().unwrap(),
            encore_runtimecfg::sampling::Head::RECORD_ALL
        );
    }

    #[test]
    fn non_table_is_a_type_error() {
        let err = settings("[run.telemetry]\nsampling = true\n")
            .telemetry_head()
            .unwrap_err();
        assert!(
            matches!(err, Error::Settings(SettingsGetError::Type { .. })),
            "{err}"
        );
    }

    #[test]
    fn head_ratio() {
        let head = |text: &str| {
            settings(&format!("[run.telemetry.sampling.head]\n{text}")).telemetry_head()
        };
        assert_eq!(head("ratio = 0.25").unwrap().ratio, Some(0.25));
        assert_eq!(head("ratio = 0.0").unwrap().ratio, Some(0.0));
        assert_eq!(head("ratio = 1.0").unwrap().ratio, Some(1.0));
        for bad in ["ratio = 1.5", "ratio = -0.1", "ratio = nan"] {
            let err = head(bad).unwrap_err();
            assert!(
                matches!(err, Error::Head(HeadSamplingError::BadRatio(_))),
                "{bad}: {err}"
            );
        }
        let err = head("ratio = 0.5\nrate = 1").unwrap_err();
        assert!(
            matches!(err, Error::Settings(SettingsGetError::Type { .. })),
            "{err}"
        );
    }

    #[test]
    fn head_rules() {
        use encore_runtimecfg::sampling::sampling_rule::{Endpoint, PubSubSubscription, Scope};
        let head = |text: &str| {
            settings(&format!("[run.telemetry.sampling.head]\n{text}")).telemetry_head()
        };
        let parsed = head(
            "ratio = 0.1\n\
             [[run.telemetry.sampling.head.rule]]\nservice = \"users\"\nratio = 1\n\
             [[run.telemetry.sampling.head.rule]]\nservice = \"users\"\nendpoint = \"Get\"\nratio = 0\n\
             [[run.telemetry.sampling.head.rule]]\ntopic = \"signups\"\nratio = 0.5\n\
             [[run.telemetry.sampling.head.rule]]\ntopic = \"signups\"\nsubscription = \"welcome\"\nratio = 0.25\n",
        )
        .unwrap();
        assert_eq!(parsed.ratio, Some(0.1));
        let rules: Vec<_> = parsed
            .rules
            .into_iter()
            .map(|r| (r.rate, r.scope.unwrap()))
            .collect();
        assert_eq!(
            rules,
            [
                (1.0, Scope::Service("users".into())),
                (
                    0.0,
                    Scope::Endpoint(Endpoint {
                        service: "users".into(),
                        endpoint: "Get".into()
                    })
                ),
                (0.5, Scope::Topic("signups".into())),
                (
                    0.25,
                    Scope::PubsubSubscription(PubSubSubscription {
                        topic: "signups".into(),
                        subscription: "welcome".into()
                    })
                ),
            ]
        );

        // Rules alone: the default ratio is 1.
        let parsed =
            settings("[[run.telemetry.sampling.head.rule]]\ntopic = \"signups\"\nratio = 0\n")
                .telemetry_head()
                .unwrap();
        assert_eq!((parsed.default_ratio(), parsed.rules.len()), (1.0, 1));

        let rule = |body: &str| format!("[[run.telemetry.sampling.head.rule]]\n{body}\n");
        for (text, want) in [
            (
                rule("service = \"a\"\ntopic = \"t\"\nratio = 1"),
                HeadSamplingError::TwoScopes { index: 0 },
            ),
            (
                rule("service = \"a\"\nratio = 1.5"),
                HeadSamplingError::BadRuleRatio {
                    index: 0,
                    ratio: 1.5,
                },
            ),
            (
                rule("service = \"a\"\nratio = 1") + &rule("service = \"a\"\nratio = 0"),
                HeadSamplingError::Duplicate {
                    first: 0,
                    index: 1,
                    scope: "service a".into(),
                },
            ),
            (
                rule("endpoint = \"Get\"\nratio = 1"),
                HeadSamplingError::EndpointWithoutService { index: 0 },
            ),
            (rule("ratio = 1"), HeadSamplingError::NoScope { index: 0 }),
        ] {
            let err = settings(&text).telemetry_head().unwrap_err();
            assert!(
                matches!(&err, Error::Head(e) if *e == want),
                "{text}: {err}"
            );
        }
        let err = settings(&rule("service = \"a\"\nratio = 1\nsampled = true"))
            .telemetry_head()
            .unwrap_err();
        assert!(
            matches!(err, Error::Settings(SettingsGetError::Type { .. })),
            "{err}"
        );
    }

    #[test]
    fn tail_is_removed() {
        for text in [
            "[run.telemetry.sampling.tail]\ndecision-timeout = \"10s\"",
            "[[run.telemetry.sampling.tail.policy]]\nalways = true",
            "[run.telemetry.sampling]\ntail = true",
        ] {
            let err = settings(text).telemetry_head().unwrap_err();
            assert!(
                matches!(
                    err,
                    Error::RemovedKey {
                        key: "run.telemetry.sampling.tail",
                        ..
                    }
                ),
                "{text}: {err}"
            );
            assert!(
                err.to_string().contains("directly to the local store"),
                "{err}"
            );
        }
    }

    #[test]
    fn unknown_sampling_key_rejected() {
        for text in [
            "[run.telemetry.sampling]\ntrace-idle-timeout = \"5s\"",
            "[[run.telemetry.sampling.policy]]\nalways = true",
        ] {
            let err = settings(text).telemetry_head().unwrap_err();
            assert!(
                matches!(err, Error::UnknownSamplingKey { .. }),
                "{text}: {err}"
            );
        }
    }

    #[test]
    fn settings_example_is_valid() {
        let example: String = include_str!("default.toml")
            .lines()
            .skip_while(|l| *l != "# [run.telemetry.sampling.head]")
            .take_while(|l| !l.is_empty())
            .map(|l| format!("{}\n", l.trim_start_matches('#').trim_start()))
            .collect();
        let head = settings(&example).telemetry_head().unwrap();
        assert_eq!(head.default_ratio(), 1.0);
        assert_eq!(head.rules.len(), 3);
    }
}
