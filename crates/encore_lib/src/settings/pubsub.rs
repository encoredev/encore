//! Settings schema for the Pub/Sub broker of a local run.
//!
//! `encore run` serves an application's topics from a broker of its own,
//! unless `pubsub.default-broker` names a `[pubsub.broker.<name>]` section
//! describing an NSQ to use instead:
//!
//! ```toml
//! [pubsub]
//! default-broker = "team-nsq"
//!
//! [pubsub.broker.team-nsq]
//! type = "nsq"
//! hosts = ["nsq-a:4150", "nsq-b:4150"]   # nsqds, or nsqlookupds: ["http://lookupd:4161"]
//! topic-prefix = "myapp."                # optional
//! ```
//!
//! A topic `[resources.pubsub]` remaps goes where that says instead. Tests
//! use neither: a test session's topics are its own.
//!
//! This module only describes and validates the settings; the daemon turns
//! them into the run's runtime config.

use std::collections::HashMap;

use serde::Deserialize;

use super::{ResolvedSettings, SettingsGetError, SettingsResultExt};

/// The port an nsqd takes TCP connections on unless told otherwise.
const NSQD_PORT: u16 = 4150;

/// The port an nsqlookupd answers HTTP on unless told otherwise.
const LOOKUPD_PORT: u16 = 4161;

/// Which kind of broker a `[pubsub.broker.<name>]` section configures (its
/// `type` key).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PubSubBrokerType {
    /// The run's own broker, which is what an unset `default-broker` uses.
    Local,
    /// An NSQ Encore doesn't run.
    Nsq,
}

/// The raw, deserialized form of a `[pubsub.broker.<name>]` section,
/// validated into an [`NsqBroker`] by [`ResolvedSettings::pubsub_broker`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct PubSubBrokerSettings {
    /// Which broker this section configures.
    #[serde(rename = "type")]
    pub typ: PubSubBrokerType,
    /// NSQ: the nsqds (`host:port`) or nsqlookupds (`http://host:port`).
    pub hosts: Option<Vec<String>>,
    /// NSQ: what each topic's name on the broker starts with.
    pub topic_prefix: Option<String>,
}

/// The NSQ `[pubsub] default-broker` puts every topic on that
/// `[resources.pubsub]` doesn't remap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NsqBroker {
    /// The `[pubsub.broker.<name>]` section it is.
    pub name: String,
    /// The nsqds (`host:port`) or nsqlookupds (`http://host:port`), each with
    /// its port.
    pub hosts: Vec<String>,
    /// What each topic's name on the broker starts with.
    pub topic_prefix: Option<String>,
}

/// An error resolving the configured Pub/Sub broker.
#[derive(Debug, thiserror::Error)]
pub enum PubSubBrokerError {
    /// A settings value could not be read (e.g. a malformed section).
    #[error(transparent)]
    Settings(#[from] SettingsGetError),
    /// `pubsub.default-broker` names a section that does not exist.
    #[error("pubsub.default-broker = {name:?} but there is no [pubsub.broker.{name}] section")]
    UnknownBroker { name: String },
    /// An NSQ broker without hosts.
    #[error("[pubsub.broker.{name}] has type \"nsq\" but no hosts are set")]
    MissingHosts { name: String },
    /// A host that is neither an nsqd's address nor an nsqlookupd's URL.
    #[error(
        "[pubsub.broker.{name}] has host {host:?}, but a host is an nsqd's \"host[:port]\" or an \
         nsqlookupd's \"http://host[:port]\""
    )]
    InvalidHost { name: String, host: String },
    /// A topic prefix NSQ doesn't take in a topic name.
    #[error(
        "[pubsub.broker.{name}] has topic-prefix = {prefix:?}, but NSQ topic names are 1 to 64 \
         letters, digits, '.', '_' and '-'"
    )]
    InvalidTopicPrefix { name: String, prefix: String },
    /// Settings for an NSQ on the run's own broker.
    #[error("[pubsub.broker.{name}] has type \"local\", which takes no {key}")]
    LocalWithSettings { name: String, key: &'static str },
}

impl ResolvedSettings {
    /// The configured `[pubsub.broker.<name>]` sections, keyed by name.
    pub fn pubsub_brokers(
        &self,
    ) -> Result<HashMap<String, PubSubBrokerSettings>, SettingsGetError> {
        Ok(self
            .stack()
            .get::<HashMap<String, PubSubBrokerSettings>>("pubsub.broker")
            .optional()?
            .unwrap_or_default())
    }

    /// The NSQ `pubsub.default-broker` names, or `None` when it is unset or
    /// names a local broker: then the run serves its topics itself.
    pub fn pubsub_broker(&self) -> Result<Option<NsqBroker>, PubSubBrokerError> {
        let Some(name) = self
            .stack()
            .get::<String>("pubsub.default-broker")
            .optional()?
        else {
            return Ok(None);
        };
        let section = self
            .pubsub_brokers()?
            .remove(&name)
            .ok_or_else(|| PubSubBrokerError::UnknownBroker { name: name.clone() })?;
        match section.typ {
            PubSubBrokerType::Local => {
                let key = if section.hosts.is_some() {
                    "hosts"
                } else if section.topic_prefix.is_some() {
                    "topic-prefix"
                } else {
                    return Ok(None);
                };
                Err(PubSubBrokerError::LocalWithSettings { name, key })
            }
            PubSubBrokerType::Nsq => {
                let raw = section.hosts.unwrap_or_default();
                if raw.is_empty() {
                    return Err(PubSubBrokerError::MissingHosts { name });
                }
                let hosts = raw
                    .into_iter()
                    .map(|host| {
                        nsq_host(&host).ok_or_else(|| PubSubBrokerError::InvalidHost {
                            name: name.clone(),
                            host,
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                // A prefix is part of a name, so it is valid as one.
                if let Some(prefix) = &section.topic_prefix
                    && !valid_nsq_name(prefix)
                {
                    return Err(PubSubBrokerError::InvalidTopicPrefix {
                        name,
                        prefix: prefix.clone(),
                    });
                }
                Ok(Some(NsqBroker {
                    name,
                    hosts,
                    topic_prefix: section.topic_prefix,
                }))
            }
        }
    }
}

/// Whether NSQ takes `name` as a topic or channel name.
pub(crate) fn valid_nsq_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// `host` as the runtime takes it, with its port: an nsqd's `host[:port]`,
/// or an nsqlookupd's `http(s)://host[:port]`. `None` when it is neither.
pub(crate) fn nsq_host(host: &str) -> Option<String> {
    let (scheme, addr, port) = match host.split_once("://") {
        Some((scheme @ ("http" | "https"), addr)) => (Some(scheme), addr, LOOKUPD_PORT),
        Some(_) => return None,
        None => (None, host, NSQD_PORT),
    };
    let addr = addr.strip_suffix('/').unwrap_or(addr);
    if addr.is_empty()
        || addr.contains(['/', '?', '#', '@', ','])
        || addr.contains(char::is_whitespace)
    {
        return None;
    }
    let addr = if has_port(addr)? {
        addr.to_string()
    } else {
        format!("{addr}:{port}")
    };
    Some(match scheme {
        Some(scheme) => format!("{scheme}://{addr}"),
        None => addr,
    })
}

/// Whether `addr`, a `host[:port]`, has a port; `None` when it isn't one.
fn has_port(addr: &str) -> Option<bool> {
    if let Some(rest) = addr.strip_prefix('[') {
        // An IPv6 address.
        let (_, after) = rest.split_once(']')?;
        return match after.strip_prefix(':') {
            None if after.is_empty() => Some(false),
            Some(port) => port.parse::<u16>().ok().map(|_| true),
            None => None,
        };
    }
    match addr.split_once(':') {
        None => Some(false),
        Some((host, port)) if !host.is_empty() => port.parse::<u16>().ok().map(|_| true),
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{SettingsLayer, SettingsSource, StackedSettings};

    fn resolved(toml: &str) -> ResolvedSettings {
        let mut stack = StackedSettings::with_defaults();
        stack.add_layer(SettingsLayer::parse(SettingsSource::App, toml).unwrap());
        ResolvedSettings::from_stack(stack)
    }

    #[test]
    fn an_unset_default_broker_is_the_runs_own() {
        let settings = ResolvedSettings::from_stack(StackedSettings::with_defaults());
        assert_eq!(settings.pubsub_broker().unwrap(), None);
    }

    #[test]
    fn a_local_default_broker_is_the_runs_own() {
        let settings = resolved(
            "[pubsub]\ndefault-broker = \"mine\"\n[pubsub.broker.mine]\ntype = \"local\"\n",
        );
        assert_eq!(settings.pubsub_broker().unwrap(), None);
    }

    #[test]
    fn an_nsq_default_broker_resolves_with_ports() {
        let settings = resolved(
            "[pubsub]\ndefault-broker = \"team\"\n\
             [pubsub.broker.team]\ntype = \"nsq\"\n\
             hosts = [\"nsq-a\", \"nsq-b:4250\", \"http://lookupd\", \"[fd00::1]\"]\n\
             topic-prefix = \"myapp.\"\n",
        );
        assert_eq!(
            settings.pubsub_broker().unwrap(),
            Some(NsqBroker {
                name: "team".to_string(),
                hosts: vec![
                    "nsq-a:4150".to_string(),
                    "nsq-b:4250".to_string(),
                    "http://lookupd:4161".to_string(),
                    "[fd00::1]:4150".to_string(),
                ],
                topic_prefix: Some("myapp.".to_string()),
            })
        );
    }

    #[test]
    fn a_broker_set_in_user_settings_is_used_by_every_app() {
        let mut stack = StackedSettings::with_defaults();
        stack.add_layer(
            SettingsLayer::parse(
                SettingsSource::User,
                "[pubsub]\ndefault-broker = \"team\"\n\
                 [pubsub.broker.team]\ntype = \"nsq\"\nhosts = [\"nsq:4150\"]\n",
            )
            .unwrap(),
        );
        let settings = ResolvedSettings::from_stack(stack);
        assert_eq!(
            settings.pubsub_broker().unwrap().map(|b| b.hosts),
            Some(vec!["nsq:4150".to_string()])
        );
    }

    #[test]
    fn a_broker_that_cant_be_used_is_an_error() {
        let cases = [
            (
                "[pubsub]\ndefault-broker = \"missing\"\n",
                "pubsub.default-broker = \"missing\" but there is no [pubsub.broker.missing] section",
            ),
            (
                "[pubsub]\ndefault-broker = \"t\"\n[pubsub.broker.t]\ntype = \"nsq\"\n",
                "[pubsub.broker.t] has type \"nsq\" but no hosts are set",
            ),
            (
                "[pubsub]\ndefault-broker = \"t\"\n[pubsub.broker.t]\ntype = \"nsq\"\nhosts = [\"nsq://a\"]\n",
                "[pubsub.broker.t] has host \"nsq://a\", but a host is an nsqd's \"host[:port]\" or \
                 an nsqlookupd's \"http://host[:port]\"",
            ),
            (
                "[pubsub]\ndefault-broker = \"t\"\n[pubsub.broker.t]\ntype = \"nsq\"\nhosts = [\"a\"]\ntopic-prefix = \"my app/\"\n",
                "[pubsub.broker.t] has topic-prefix = \"my app/\", but NSQ topic names are 1 to 64 \
                 letters, digits, '.', '_' and '-'",
            ),
            (
                "[pubsub]\ndefault-broker = \"t\"\n[pubsub.broker.t]\ntype = \"local\"\nhosts = [\"a\"]\n",
                "[pubsub.broker.t] has type \"local\", which takes no hosts",
            ),
        ];
        for (toml, want) in cases {
            let err = resolved(toml).pubsub_broker().unwrap_err();
            assert_eq!(err.to_string(), want, "{toml}");
        }
    }

    #[test]
    fn an_unknown_broker_type_is_a_settings_error() {
        let err =
            resolved("[pubsub]\ndefault-broker = \"t\"\n[pubsub.broker.t]\ntype = \"kafka\"\n")
                .pubsub_broker()
                .unwrap_err();
        assert!(matches!(err, PubSubBrokerError::Settings(_)), "{err:?}");
    }

    #[test]
    fn hosts_are_nsqds_or_nsqlookupds() {
        assert_eq!(nsq_host("localhost").as_deref(), Some("localhost:4150"));
        assert_eq!(nsq_host("localhost:1").as_deref(), Some("localhost:1"));
        assert_eq!(
            nsq_host("https://lookupd:443/").as_deref(),
            Some("https://lookupd:443")
        );
        for bad in ["", "a:b", ":4150", "a/b", "ftp://a", "[::1", "a b"] {
            assert_eq!(nsq_host(bad), None, "{bad:?}");
        }
    }
}
