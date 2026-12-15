//! Application config values: what a config's value is now, and how it
//! changes while the process runs.
//!
//! Every value is validated against its config's schema before it is used:
//! at startup, where an invalid value stops the runtime from starting, and
//! for each new value from the config source, where an invalid one is logged
//! and left unused. A value is handed out with a placeholder where each field
//! that reads a secret goes (see [`encore_appconfig::secrets`]), which the
//! SDK's secret types deserialize from.

use std::collections::HashMap;
use std::path::PathBuf;
#[cfg(feature = "ffi")]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::Context;
use encore_appconfig::secrets::{SecretField, insert_placeholders, secret_fields};
use encore_appconfig::{Mode, live, validate};
use serde_json::Value;
use tokio::sync::watch;

use crate::encore::runtime::v1 as pb;
use crate::secrets;
use encore_runtimecfg::EVERY_SERVICE;

/// The key of a secret field's placeholder; see [`encore_appconfig::secrets`].
pub use encore_appconfig::secrets::PLACEHOLDER_KEY;

/// What a duration string in a config looks like; see
/// [`encore_appconfig::schema`].
pub use encore_appconfig::schema::DURATION_PATTERN;

/// How often the config source is checked for new values.
const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// How closely a value given to this process fits it, best first, as for
/// secrets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Fit {
    /// Given to every service, or to the first hosted service.
    First,
    /// Given only to another hosted service.
    Other,
}

/// The app's configs given to the services this process hosts, by name.
///
/// The runtime config lists each value with the services it is given to
/// (`AppConfig.services`, `"*"` for every service). A config name has one scope
/// across the app, so the configs given to one service have distinct names, and
/// a lookup is by name alone, as a secret's is: two services may still hold
/// different values under one name, each in its own entry.
pub struct Manager {
    configs: HashMap<String, Arc<Config>>,
}

impl Manager {
    /// `hosted` is the services this process hosts, the first one first. A
    /// process running one service is given the configs that name it and
    /// those given to every service; with no hosted service, only the latter.
    /// A process hosting several (`encore exec` hosts every service, as does
    /// an `encore test` process outside any service) is given those of any of
    /// them, and of two services' own configs of one name, the first hosted
    /// service's; as for secrets.
    ///
    /// Validates every config's value given to it against its schema. Any that
    /// does not satisfy it is an error, naming the config and every reason: the
    /// process must not start on a value its code can't read. `secrets` says
    /// which secrets have a value, which an optional secret field is there only
    /// for. Two values of one name that fit equally well are a deployer's
    /// mistake, and an error too.
    pub fn new(
        app_configs: Vec<pb::AppConfig>,
        hosted: &[String],
        secrets: &secrets::Manager,
    ) -> anyhow::Result<Self> {
        let mut best: HashMap<String, (Fit, Vec<pb::AppConfig>)> = HashMap::new();
        for c in app_configs {
            let fit = c
                .services
                .iter()
                .filter_map(|s| {
                    if s == EVERY_SERVICE || hosted.first() == Some(s) {
                        Some(Fit::First)
                    } else if hosted.contains(s) {
                        Some(Fit::Other)
                    } else {
                        None
                    }
                })
                .min();
            let Some(fit) = fit else {
                continue;
            };
            match best.get_mut(&c.encore_name) {
                None => {
                    best.insert(c.encore_name.clone(), (fit, vec![c]));
                }
                Some(held) if fit < held.0 => *held = (fit, vec![c]),
                Some(held) if fit == held.0 => held.1.push(c),
                Some(_) => {}
            }
        }
        let mut configs = HashMap::new();
        let mut invalid = Vec::new();
        for (name, (_, mut given)) in best {
            if given.len() > 1 {
                anyhow::bail!(
                    "runtime config specifies multiple values for config {} in this process",
                    label(&given[0])
                );
            }
            let c = given.remove(0);
            let label = label(&c);
            if c.json_schema.is_empty() {
                // Values from an infra config, read without the supervisor.
                anyhow::bail!(
                    "config {label} has no schema: the supervisor gives a value from an infra \
                     config the schema its image declares"
                );
            }
            let schema: Value = serde_json::from_str(&c.json_schema)
                .with_context(|| format!("config {label} has a schema that is not valid JSON"))?;
            let value: Value = serde_json::from_slice(&c.value)
                .with_context(|| format!("config {label} has a value that is not valid JSON"))?;
            let errors = validate(&schema, &value, Mode::Full);
            if !errors.is_empty() {
                invalid.push(format!(
                    "config {label} does not satisfy its schema:\n{}",
                    errors
                        .iter()
                        .map(|e| format!("  - {e}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                ));
                continue;
            }
            // The secret a field reads is looked up as the SDK reads it.
            let has_value = |field: &SecretField| secrets.get(field.name.clone().into()).is_some();
            configs.insert(
                name,
                Arc::new(Config::new(
                    c.services,
                    c.encore_name,
                    schema,
                    value,
                    &has_value,
                )),
            );
        }
        if !invalid.is_empty() {
            invalid.sort();
            anyhow::bail!("invalid config values:\n{}", invalid.join("\n"));
        }
        Ok(Self { configs })
    }

    /// The config `name` given to the service this process hosts, whatever its
    /// scope: a name has one scope across the app. `None` when the process is
    /// given no config of that name.
    pub fn get(&self, name: &str) -> Option<Arc<Config>> {
        self.configs.get(name).cloned()
    }

    /// Watches the config source for new values, on `rt`, for as long as the
    /// runtime runs.
    pub fn watch(&self, source: Option<pb::ConfigSource>, rt: &tokio::runtime::Handle) {
        let Some(pb::config_source::Source::File(path)) = source.and_then(|s| s.source) else {
            return;
        };
        let configs = self.configs.clone();
        rt.spawn(poll(PathBuf::from(path), configs));
    }

    /// Applies a live file's values: the core of [`watch`](Self::watch), apart
    /// so it can be tested without waiting on the clock. A value the file gives
    /// a service's own config applies only to the config given to that
    /// service, so another service's own config of the name is left alone.
    fn apply(configs: &HashMap<String, Arc<Config>>, file: &live::LiveFile) {
        for c in &file.configs {
            let config = configs.get(&c.name).filter(|config| match &c.service {
                Some(svc) => config.services.iter().any(|s| s == svc),
                None => true,
            });
            let label = match &c.service {
                Some(svc) => format!("{:?} of service {svc:?}", c.name),
                None => format!("{:?}", c.name),
            };
            match config {
                Some(config) => {
                    if let Err(errors) = config.update(c.value.clone()) {
                        tracing::error!(
                            "config {label} was given a value that does not satisfy its schema, \
                             so it keeps its last one:\n{}",
                            errors.join("\n")
                        );
                    }
                }
                None => tracing::debug!("config source names {label}, which this process lacks"),
            }
        }
    }
}

/// How a config is named in messages: `"checkout"`, or `"checkout" (for
/// orders)` when it names the services it is given to.
fn label(config: &pb::AppConfig) -> String {
    match config.services.is_empty() {
        true => format!("{:?}", config.encore_name),
        false => format!(
            "{:?} (for {})",
            config.encore_name,
            config.services.join(", ")
        ),
    }
}

/// Checks `path` every [`POLL_INTERVAL`], applying each new revision.
async fn poll(path: PathBuf, configs: HashMap<String, Arc<Config>>) {
    let mut interval = tokio::time::interval(POLL_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut seen: Option<(SystemTime, u64)> = None;
    let mut revision: Option<String> = None;
    loop {
        interval.tick().await;
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        let stamp = (
            meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            meta.len(),
        );
        if seen == Some(stamp) {
            continue;
        }
        let file = match live::read(&path) {
            Ok(file) => file,
            Err(err) => {
                // Possibly mid-write by a writer that doesn't rename; the next
                // tick sees the finished file.
                tracing::debug!("could not read config source {}: {err}", path.display());
                continue;
            }
        };
        seen = Some(stamp);
        if revision.as_deref() == Some(file.revision.as_str()) {
            continue;
        }
        revision = Some(file.revision.clone());
        Manager::apply(&configs, &file);
    }
}

/// One config: its schema, and its value now.
pub struct Config {
    /// The services the value is given to, `"*"` for every service.
    services: Vec<String>,
    name: String,
    schema: Value,
    secret_fields: Vec<SecretField>,
    /// The value as given, before placeholders: what a new one is compared
    /// with, so an unchanged value is no new revision.
    given: Mutex<Value>,
    /// The revision now, which subscribers are sent: each change is the
    /// revision itself, so what a subscriber reads is what it was told of.
    current: watch::Sender<Arc<Revision>>,
    /// Lets FFI hosts check a cached snapshot without calling into Rust.
    #[cfg(feature = "ffi")]
    pub(crate) revision: Arc<AtomicU64>,
}

/// A config's value at one point: the value, with placeholders for its
/// secret fields, and which revision it is. Revisions count up from 0, the
/// value the process started with.
#[derive(Debug)]
pub struct Revision {
    pub number: u64,
    pub value: Value,
}

impl Config {
    /// An optional secret field whose secret has no value (`has_value`) is
    /// left out of every revision, so it reads as absent.
    fn new(
        services: Vec<String>,
        name: String,
        schema: Value,
        given: Value,
        has_value: &dyn Fn(&SecretField) -> bool,
    ) -> Self {
        let mut secret_fields = secret_fields(&schema);
        secret_fields.retain(|f| !f.optional() || has_value(f));
        let mut value = given.clone();
        insert_placeholders(&mut value, &secret_fields);
        Self {
            services,
            name,
            schema,
            secret_fields,
            given: Mutex::new(given),
            current: watch::channel(Arc::new(Revision { number: 0, value })).0,
            #[cfg(feature = "ffi")]
            revision: Arc::new(AtomicU64::new(0)),
        }
    }

    /// A config not given by the runtime config, for tests.
    pub fn new_for_test(name: &str, schema: Value, value: Value) -> anyhow::Result<Self> {
        let errors = validate(&schema, &value, Mode::Full);
        if !errors.is_empty() {
            anyhow::bail!("invalid value: {errors:?}");
        }
        Ok(Self::new(
            vec![EVERY_SERVICE.to_string()],
            name.to_string(),
            schema,
            value,
            &|_| true,
        ))
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The services the value is given to, `"*"` for every service.
    pub fn services(&self) -> &[String] {
        &self.services
    }

    /// The config's JSON Schema.
    pub fn schema(&self) -> &Value {
        &self.schema
    }

    /// Validates `value` against the config's schema and puts the
    /// placeholders for its secret fields in, as a revision would hold it:
    /// for a value given in a test.
    pub fn prepare(&self, mut value: Value) -> Result<Value, Vec<String>> {
        let errors = validate(&self.schema, &value, Mode::Full);
        if !errors.is_empty() {
            return Err(errors.iter().map(ToString::to_string).collect());
        }
        insert_placeholders(&mut value, &self.secret_fields);
        Ok(value)
    }

    /// The value now.
    pub fn current(&self) -> Arc<Revision> {
        self.current.borrow().clone()
    }

    /// Sent each new revision, starting from the one now, which counts as
    /// seen. Changes that come faster than a subscriber reads them are
    /// coalesced: it sees the latest, once. Read the revision from the
    /// receiver (`borrow_and_update`), not from [`current`](Self::current),
    /// which may have moved on since the change woke it.
    pub fn subscribe(&self) -> watch::Receiver<Arc<Revision>> {
        self.current.subscribe()
    }

    /// Makes `value` the config's value, if it satisfies the schema and
    /// differs from the value now. On failure, the reasons it doesn't.
    pub fn update(&self, given: Value) -> Result<(), Vec<String>> {
        let value = self.prepare(given.clone())?;
        // Held until the revision is sent, so revisions go out in order.
        let mut current_given = self.given.lock().unwrap_or_else(|e| e.into_inner());
        if *current_given == given {
            return Ok(());
        }
        *current_given = given;
        self.current.send_modify(|current| {
            let number = current.number + 1;
            *current = Arc::new(Revision { number, value });
            // Publish under the watch lock, before waking listeners. A reader
            // that sees the new number can only fetch this revision or later.
            #[cfg(feature = "ffi")]
            self.revision.store(number, Ordering::SeqCst);
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn schema() -> String {
        json!({
            "type": "object",
            "properties": {
                "max_items": {"type": "integer", "minimum": 1},
                "api_key": {"x-encore-secret": "StripeKey"},
            },
            "required": ["max_items"],
            "additionalProperties": false,
        })
        .to_string()
    }

    /// A service's own config, given to `service`, or a shared one given to
    /// every service.
    fn app_config(service: Option<&str>, name: &str, value: Value) -> pb::AppConfig {
        pb::AppConfig {
            rid: format!("config:{name}"),
            encore_name: name.to_string(),
            services: vec![service.unwrap_or(EVERY_SERVICE).to_string()],
            json_schema: schema(),
            value: serde_json::to_vec(&value).unwrap(),
        }
    }

    fn no_secrets() -> secrets::Manager {
        secrets::Manager::new(Vec::new(), &[])
    }

    fn hosted(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn an_invalid_value_stops_startup_and_says_why() {
        let err = Manager::new(
            vec![app_config(
                Some("orders"),
                "checkout",
                json!({"max_items": 0}),
            )],
            &hosted(&["orders"]),
            &no_secrets(),
        )
        .err()
        .expect("an invalid value is an error");
        let message = format!("{err:#}");
        assert!(message.contains("\"checkout\" (for orders)"), "{message}");
        assert!(
            message.contains("`max_items`: must be at least 1"),
            "{message}"
        );
    }

    #[test]
    fn a_value_without_a_schema_stops_startup() {
        let mut config = app_config(None, "flags", json!({"max_items": 1}));
        config.json_schema = String::new();
        let err = Manager::new(vec![config], &hosted(&["orders"]), &no_secrets())
            .err()
            .expect("a value without a schema is an error");
        let message = format!("{err:#}");
        assert!(
            message.contains("\"flags\" (for *) has no schema"),
            "{message}"
        );
    }

    #[test]
    fn values_get_placeholders_for_secret_fields() {
        let mgr = Manager::new(
            vec![app_config(None, "checkout", json!({"max_items": 3}))],
            &hosted(&["orders"]),
            &no_secrets(),
        )
        .unwrap();
        let rev = mgr.get("checkout").unwrap().current();
        assert_eq!(rev.number, 0);
        assert_eq!(
            rev.value,
            json!({
                "max_items": 3,
                "api_key": {"$encore_secret": "StripeKey"},
            })
        );
    }

    #[test]
    fn an_optional_secret_field_is_there_only_when_its_secret_has_a_value() {
        let schema = json!({
            "type": "object",
            "properties": {
                "webhook": {"anyOf": [
                    {"x-encore-secret": "Webhook"},
                    {"type": "null"},
                ]},
            },
            "additionalProperties": false,
        });
        let config = pb::AppConfig {
            rid: "config:checkout".into(),
            encore_name: "checkout".into(),
            services: vec!["orders".into()],
            json_schema: schema.to_string(),
            value: b"{}".to_vec(),
        };
        let webhook = |value: &str| {
            secrets::Manager::new(
                vec![pb::AppSecret {
                    rid: "secret:orders.Webhook".into(),
                    encore_name: "Webhook".into(),
                    data: Some(pb::SecretData {
                        encoding: pb::secret_data::Encoding::None as i32,
                        source: Some(pb::secret_data::Source::Embedded(value.into())),
                        sub_path: None,
                    }),
                    services: vec!["orders".into()],
                }],
                &hosted(&["orders"]),
            )
        };

        let unset =
            Manager::new(vec![config.clone()], &hosted(&["orders"]), &no_secrets()).unwrap();
        let rev = unset.get("checkout").unwrap().current();
        assert_eq!(rev.value, json!({}));

        let set = Manager::new(vec![config], &hosted(&["orders"]), &webhook("whsec")).unwrap();
        let rev = set.get("checkout").unwrap().current();
        assert_eq!(rev.value, json!({"webhook": {"$encore_secret": "Webhook"}}));
    }

    #[test]
    fn a_service_is_given_the_configs_that_name_it_and_tests_prefer_the_first() {
        let configs = vec![
            app_config(Some("orders"), "checkout", json!({"max_items": 1})),
            app_config(Some("billing"), "invoicing", json!({"max_items": 2})),
            app_config(Some("billing"), "both", json!({"max_items": 3})),
            app_config(Some("orders"), "both", json!({"max_items": 4})),
            app_config(None, "shared", json!({"max_items": 5})),
        ];
        let value = |mgr: &Manager, name: &str| {
            mgr.get(name)
                .map(|c| c.current().value["max_items"].clone())
        };

        // A service's own configs, and the shared ones: by name alone.
        let one = Manager::new(configs.clone(), &hosted(&["orders"]), &no_secrets()).unwrap();
        assert_eq!(value(&one, "checkout"), Some(json!(1)));
        assert_eq!(value(&one, "invoicing"), None);
        assert_eq!(value(&one, "both"), Some(json!(4)));
        assert_eq!(value(&one, "shared"), Some(json!(5)));

        // A process hosting several (`encore exec`): every service's, the first
        // hosted service's of a name several declare.
        let all = Manager::new(configs, &hosted(&["billing", "orders"]), &no_secrets()).unwrap();
        assert_eq!(value(&all, "invoicing"), Some(json!(2)));
        assert_eq!(value(&all, "checkout"), Some(json!(1)));
        assert_eq!(value(&all, "both"), Some(json!(3)));
        assert_eq!(value(&all, "nothing"), None);
    }

    #[test]
    fn two_values_of_one_name_for_one_service_stop_startup() {
        let configs = vec![
            app_config(Some("orders"), "checkout", json!({"max_items": 1})),
            app_config(None, "checkout", json!({"max_items": 2})),
        ];
        let err = Manager::new(configs, &hosted(&["orders"]), &no_secrets())
            .err()
            .expect("two values are an error");
        assert!(format!("{err:#}").contains("multiple values"), "{err:#}");
    }

    #[test]
    fn a_new_value_is_a_new_revision_and_an_invalid_one_is_ignored() {
        let mgr = Manager::new(
            vec![app_config(
                Some("orders"),
                "checkout",
                json!({"max_items": 1}),
            )],
            &hosted(&["orders"]),
            &no_secrets(),
        )
        .unwrap();
        let config = mgr.get("checkout").unwrap();
        #[cfg(feature = "ffi")]
        let counter = config.revision.clone();
        let mut changes = config.subscribe();
        let file = |revision: &str, value: Value| live::LiveFile {
            revision: revision.into(),
            configs: vec![live::LiveConfig {
                name: "checkout".into(),
                service: Some("orders".into()),
                value,
            }],
        };

        Manager::apply(&mgr.configs, &file("1", json!({"max_items": 7})));
        assert!(changes.has_changed().unwrap());
        assert_eq!(changes.borrow_and_update().number, 1);
        #[cfg(feature = "ffi")]
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        assert_eq!(config.current().value["max_items"], json!(7));

        // Invalid: the last good value stays.
        Manager::apply(&mgr.configs, &file("2", json!({"max_items": "lots"})));
        assert!(!changes.has_changed().unwrap());
        assert_eq!(config.current().number, 1);

        // Unchanged: no new revision.
        Manager::apply(&mgr.configs, &file("3", json!({"max_items": 7})));
        assert!(!changes.has_changed().unwrap());

        #[cfg(feature = "ffi")]
        assert_eq!(counter.load(Ordering::SeqCst), 1);

        // Another service's own config of the name is not this one.
        let billing = live::LiveFile {
            revision: "4".into(),
            configs: vec![live::LiveConfig {
                name: "checkout".into(),
                service: Some("billing".into()),
                value: json!({"max_items": 9}),
            }],
        };
        Manager::apply(&mgr.configs, &billing);
        assert!(!changes.has_changed().unwrap());
        assert_eq!(config.current().value["max_items"], json!(7));
    }

    #[test]
    fn a_subscriber_sees_rapid_changes_once_as_the_latest() {
        let config = Config::new_for_test(
            "checkout",
            serde_json::from_str(&schema()).unwrap(),
            json!({"max_items": 1}),
        )
        .unwrap();
        let mut changes = config.subscribe();
        // Two changes before the subscriber looks: it is told once, of the
        // second, and what it reads is that revision.
        config.update(json!({"max_items": 2})).unwrap();
        config.update(json!({"max_items": 3})).unwrap();
        assert!(changes.has_changed().unwrap());
        let rev = changes.borrow_and_update().clone();
        assert_eq!((rev.number, rev.value["max_items"].clone()), (2, json!(3)));
        assert!(!changes.has_changed().unwrap());

        // A change after it has looked is a new one, holding its own value
        // even once the value has moved on again.
        config.update(json!({"max_items": 4})).unwrap();
        assert!(changes.has_changed().unwrap());
        let rev = changes.borrow_and_update().clone();
        config.update(json!({"max_items": 5})).unwrap();
        assert_eq!((rev.number, rev.value["max_items"].clone()), (3, json!(4)));
    }

    #[test]
    fn the_source_file_is_polled() {
        let dir = tempfile_dir();
        let path = dir.join("configs.json");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mgr = Manager::new(
            vec![app_config(None, "checkout", json!({"max_items": 1}))],
            &hosted(&["orders"]),
            &no_secrets(),
        )
        .unwrap();
        mgr.watch(
            Some(pb::ConfigSource {
                source: Some(pb::config_source::Source::File(
                    path.to_string_lossy().into(),
                )),
            }),
            rt.handle(),
        );
        let config = mgr.get("checkout").unwrap();
        let mut changes = config.subscribe();
        live::write(
            &path,
            &live::LiveFile {
                revision: "a".into(),
                configs: vec![live::LiveConfig {
                    name: "checkout".into(),
                    service: None,
                    value: json!({"max_items": 9}),
                }],
            },
        )
        .unwrap();
        rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), changes.changed())
                .await
                .expect("the new value arrives")
                .unwrap();
        });
        assert_eq!(config.current().value["max_items"], json!(9));
        let _ = std::fs::remove_dir_all(dir);
    }

    fn tempfile_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "encore-config-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
