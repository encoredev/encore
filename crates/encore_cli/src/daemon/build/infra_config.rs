//! Preflight for committed self-hosting configs. Neither the CLI environment
//! nor the daemon's is the container environment. Inspect references without
//! resolving them, and keep only the original file for packaging.
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use encore_appconfig::validate::PatternCache;
use encore_lib::metapb::{Data, secret::Scope};
use encore_runtimecfg::infracfg::{self, EnvInput, is_reference as reference};
use serde_json::Value;
use tokio::process::Command;

use super::{BuildEnv, BuildTx, PackageStep, images::Image};

static SCHEMA: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(infracfg::EDITOR_SCHEMA).expect("generated infra config schema")
});

pub(super) struct Config {
    pub path: String,
    pub text: String,
    inputs: Vec<EnvInput>,
}

pub(super) fn load(
    template: &Path,
    images: &[Image],
    meta: &Data,
) -> Result<HashMap<String, Config>, Vec<String>> {
    let template = template.to_string_lossy();
    if images.is_empty() {
        return Err(vec!["--config requires a container image".into()]);
    }
    if images.len() > 1 && !template.contains("{image}") {
        return Err(vec![
            "multiple images require {image} in --config, e.g. 'infra.{image}.json'".into(),
        ]);
    }
    let mut configs = HashMap::new();
    let mut errors = Vec::new();
    for image in images {
        if template.contains("{image}")
            && (image.name.contains(['/', '\\']) || matches!(image.name.as_str(), "." | ".."))
        {
            errors.push(format!(
                "invalid image name {:?} in config path",
                image.name
            ));
            continue;
        }
        let path = template.replace("{image}", &image.name);
        match std::fs::read_to_string(&path)
            .map_err(|e| vec![e.to_string()])
            .and_then(|text| validate(&path, text, image, meta))
        {
            Ok(config) => {
                configs.insert(image.name.clone(), config);
            }
            Err(issues) => errors.extend(
                issues
                    .into_iter()
                    .map(|err| format!("infra config {path} for image {:?}: {err}", image.name)),
            ),
        }
    }
    if errors.is_empty() {
        Ok(configs)
    } else {
        Err(errors)
    }
}

fn validate(path: &str, text: String, image: &Image, meta: &Data) -> Result<Config, Vec<String>> {
    let mut value: Value = serde_json::from_str(&text).map_err(|e| vec![e.to_string()])?;
    let inputs = infracfg::inspect(&mut value).map_err(|e| vec![e.to_string()])?;
    let mut errors = BTreeSet::new();
    for field in value.as_object().into_iter().flatten().map(|(key, _)| key) {
        if field != "hosted_workers" && SCHEMA["properties"].get(field).is_none() {
            errors.insert(format!("unknown infra config field {field:?}"));
        }
    }
    for err in PatternCache::default().validate_with_fallbacks(
        &SCHEMA,
        &value,
        encore_appconfig::Mode::Full,
        &["#/$defs/env", "#/$defs/interpolated", "#/$defs/env_ref"],
    ) {
        errors.insert(err.to_string());
    }
    for (i, server) in array(&value["sql_servers"]).enumerate() {
        if !server.is_object() || reference(server) {
            continue;
        }
        for key in ["host", "databases"] {
            if server.get(key).is_none() {
                errors.insert(format!("sql_servers[{i}].{key} is required"));
            }
        }
        if let Some(databases) = server["databases"].as_object() {
            for (name, db) in databases {
                if !db.is_object() || reference(db) || name == "$env" {
                    continue;
                }
                let path = format!("sql_servers[{i}].databases.{name}");
                if db.get("password").is_none()
                    && !reference(&db["auth_method"])
                    && db["auth_method"] != "gcp_iam"
                {
                    errors.insert(format!(
                        "{path}.password is required for password authentication"
                    ));
                }
            }
        }
    }
    coverage(&value, image, meta, &mut errors);
    if !errors.is_empty() {
        return Err(errors.into_iter().collect());
    }
    infracfg::validate_known(value, &inputs).map_err(|e| vec![e.to_string()])?;
    Ok(Config {
        path: path.into(),
        text,
        inputs,
    })
}

fn array(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

// A whole collection supplied at startup may contain any of its members.
fn has(map: &Value, key: &str) -> bool {
    reference(map) || map.get(key).is_some()
}

fn cluster_has(clusters: &Value, field: &str, key: &str) -> bool {
    reference(clusters) || array(clusters).any(|c| reference(c) || has(&c[field], key))
}

fn coverage(cfg: &Value, image: &Image, meta: &Data, errors: &mut BTreeSet<String>) {
    let hosted = &cfg["hosted_services"];
    let workers = &cfg["hosted_workers"];
    if !reference(hosted)
        && !reference(workers)
        && array(hosted).next().is_none()
        && array(workers).next().is_none()
    {
        errors.insert("no hosted_services or hosted_workers configured".into());
    }
    let mut services = BTreeSet::new();
    for worker in array(workers).filter_map(Value::as_str) {
        let owner = worker.split_once('.').and_then(|(name, id)| {
            let def = meta.resources.as_ref()?.services.get(name)?.def.as_ref()?;
            (image.members.iter().any(|m| m == name) && def.workers.iter().any(|w| w.name == id))
                .then_some(name)
        });
        if let Some(name) = owner {
            services.insert(name);
        } else {
            errors.insert(format!("worker {worker:?} is not in this image"));
        }
    }
    for name in array(hosted)
        .filter(|v| !reference(v))
        .filter_map(Value::as_str)
    {
        if !image.members.iter().any(|m| m == name) {
            errors.insert(format!("service {name:?} is not in this image"));
        } else {
            services.insert(name);
        }
    }

    let Some(resources) = &meta.resources else {
        return;
    };
    for name in &services {
        let Some(usage) = resources
            .services
            .get(*name)
            .and_then(|s| s.def.as_ref())
            .and_then(|d| d.resource_usage.as_ref())
        else {
            continue;
        };
        let mut require = |present: bool, kind: &str, key: &str| {
            if !present {
                errors.insert(format!("service {name:?} is missing {kind} {key:?}"));
            }
        };
        for u in &usage.sql_databases {
            require(
                cluster_has(&cfg["sql_servers"], "databases", &u.database),
                "SQL database",
                &u.database,
            );
        }
        for u in &usage.clickhouse_databases {
            require(
                cluster_has(&cfg["clickhouse_servers"], "databases", &u.database),
                "ClickHouse database",
                &u.database,
            );
        }
        for u in &usage.redis_databases {
            require(
                has(&cfg["redis"], &u.database),
                "Redis database",
                &u.database,
            );
        }
        for u in &usage.buckets {
            require(
                cluster_has(&cfg["object_storage"], "buckets", &u.bucket),
                "bucket",
                &u.bucket,
            );
        }
        for u in &usage.pubsub_topics {
            require(
                cluster_has(&cfg["pubsub"], "topics", &u.topic),
                "Pub/Sub topic",
                &u.topic,
            );
        }
        for u in &usage.pubsub_subscriptions {
            let present = reference(&cfg["pubsub"])
                || array(&cfg["pubsub"]).any(|c| {
                    let topics = &c["topics"];
                    let topic = &topics[&u.topic];
                    reference(c)
                        || reference(topics)
                        || reference(topic)
                        || has(&topic["subscriptions"], &u.subscription)
                });
            require(
                present,
                "Pub/Sub subscription",
                &format!("{}.{}", u.topic, u.subscription),
            );
        }
        for u in &usage.services {
            require(
                services.contains(u.service.as_str()) || has(&cfg["service_discovery"], &u.service),
                "service discovery for",
                &u.service,
            );
        }
    }
    for secret in resources.secrets.values().filter(|s| !s.optional) {
        let used = match &secret.scope {
            Some(Scope::Global(_)) => true,
            Some(Scope::Local(owner)) => services.contains(owner.service.as_str()),
            _ => services.iter().any(|name| {
                resources
                    .services
                    .get(*name)
                    .and_then(|s| s.def.as_ref())
                    .and_then(|d| d.resource_usage.as_ref())
                    .is_some_and(|u| u.secrets.iter().any(|s| s.secret == secret.name))
            }),
        };
        if used && !has(&cfg["secrets"], &secret.name) {
            errors.insert(format!("missing secret {:?}", secret.name));
        }
    }
}

pub(super) type Variables = BTreeMap<String, &'static str>;

pub(super) fn variable_lines(
    variables: &Variables,
    source: impl Fn(&str) -> Option<String>,
) -> Vec<String> {
    if variables.is_empty() {
        return Vec::new();
    }
    let name_width = variables.keys().map(String::len).max().unwrap_or_default();
    let type_width = variables
        .values()
        .map(|kind| kind.len())
        .max()
        .unwrap_or_default();
    let mut lines = vec!["Runtime environment variables".to_owned()];
    for (name, kind) in variables {
        lines.push(match source(name) {
            Some(status) => format!("  {name:name_width$}  {kind:type_width$}  {status}"),
            None => format!("  {name:name_width$}  {kind}"),
        });
    }
    lines
}

impl Config {
    pub fn variables(&self) -> Variables {
        self.inputs
            .iter()
            .map(|input| (input.name.clone(), input.kind()))
            .collect()
    }

    /// A variable is optional only when every use has a fallback. Avoid
    /// dumping entire objects or arrays into build logs.
    pub fn defaults(&self) -> BTreeMap<String, String> {
        let mut defaults = BTreeMap::new();
        for input in &self.inputs {
            let Some(value) = &input.default else {
                continue;
            };
            let label = match value {
                Value::String(s) if !s.is_empty() && !s.chars().any(char::is_control) => s.clone(),
                Value::Array(_) => "<array>".into(),
                Value::Object(_) => "<object>".into(),
                _ => value.to_string(),
            };
            defaults
                .entry(input.name.clone())
                .and_modify(|previous| {
                    if *previous != label {
                        *previous = "<varies by field>".into();
                    }
                })
                .or_insert(label);
        }
        for input in &self.inputs {
            if input.default.is_none() {
                defaults.remove(&input.name);
            }
        }
        defaults
    }

    pub async fn report(&self, image: &str, step: &PackageStep, env: &BuildEnv, tx: &BuildTx) {
        let defaults = if self.inputs.is_empty() {
            None
        } else {
            image_env(step, env).await
        };
        tx.errline(self.lines(image, defaults.as_ref()).join("\n"))
            .await;
    }

    fn lines(&self, image: &str, defaults: Option<&HashMap<String, String>>) -> Vec<String> {
        let mut lines = vec![format!(
            "Validated and embedded infra config {} in image {image:?}",
            self.path
        )];
        let fallbacks = self.defaults();
        lines.extend(variable_lines(&self.variables(), |name| {
            Some(match (defaults, fallbacks.get(name)) {
                (Some(env), fallback)
                    if env
                        .get(name)
                        .is_some_and(|s| !s.is_empty() || fallback.is_none()) =>
                {
                    "image default".into()
                }
                (Some(_), Some(value)) => format!("default: {value}"),
                (None, Some(value)) => format!("default: {value} (image defaults unavailable)"),
                (Some(_), None) => "required at runtime".into(),
                (None, None) => "supply at runtime (image defaults unavailable)".into(),
            })
        }));
        for input in &self.inputs {
            if let Some(value) = defaults.and_then(|env| env.get(&input.name)) {
                if input.secret {
                    lines.push(format!(
                        "warning: secret {} already has a value in the image",
                        input.name
                    ));
                } else if !input.accepts(value) {
                    lines.push(format!(
                        "warning: override {} at runtime, its image default is invalid for {}",
                        input.name, input.path
                    ));
                }
            }
        }
        lines
    }
}

// Inspect the delivered image, including inherited ENV. Never pass through
// inspect's output or stderr, both of which may contain secrets.
async fn image_env(step: &PackageStep, env: &BuildEnv) -> Option<HashMap<String, String>> {
    let PackageStep::Docker { tag, push, .. } = step else {
        return None;
    };
    let engine = encore_docker_build::engine_in(env.var("PATH").as_deref())?;
    let mut cmd = Command::new(engine.binary());
    env.apply(&mut cmd);
    if *push {
        cmd.args([
            "buildx",
            "imagetools",
            "inspect",
            "--format",
            "{{json .Image}}",
        ]);
    } else {
        cmd.args(["image", "inspect", "--format", "{{json .Config.Env}}"]);
    }
    let output = tokio::time::timeout(
        Duration::from_secs(15),
        cmd.arg(tag).kill_on_drop(true).output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let mut config: Value = serde_json::from_slice(&output.stdout).ok()?;
    if *push {
        config = config.pointer_mut("/config/Env")?.take();
    }
    let vars: Vec<String> = serde_json::from_value(config).ok()?;
    Some(
        vars.into_iter()
            .filter_map(|entry| {
                let (key, value) = entry.split_once('=')?;
                Some((key.into(), value.into()))
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_lib::metapb::{
        RedisDatabaseUsage, ResourceUsage, Resources, Service, ServiceDef, SqlDatabaseUsage,
    };
    use serde_json::json;

    fn image() -> Image {
        Image {
            name: "core".into(),
            members: vec!["users".into()],
        }
    }

    fn app() -> Data {
        let usage = ResourceUsage {
            sql_databases: vec![SqlDatabaseUsage {
                database: "users".into(),
                ..Default::default()
            }],
            redis_databases: vec![RedisDatabaseUsage {
                database: "cache".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let users = Service {
            def: Some(ServiceDef {
                resource_usage: Some(usage),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut resources = Resources::default();
        resources.services.insert("users".into(), users);
        Data {
            resources: Some(resources),
            ..Default::default()
        }
    }

    fn config() -> Value {
        json!({
            "hosted_services":["users"],
            "sql_servers":[{"host":"${HOST}:${PORT}", "databases":{"users":{
                "username":{"$env":"DB_USER"}, "password":"${PASSWORD}", "max_connections":"${POOL}"
            }}}],
            "redis": "${REDIS}",
            "log_config":"$${ESCAPED}"
        })
    }

    #[test]
    fn checks_references_and_image_defaults_without_printing_values() {
        let cfg = validate("infra.json", config().to_string(), &image(), &app()).unwrap();
        assert_eq!(
            cfg.variables(),
            BTreeMap::from([
                ("DB_USER".into(), "string"),
                ("HOST".into(), "string"),
                ("PASSWORD".into(), "secret"),
                ("POOL".into(), "integer"),
                ("PORT".into(), "string"),
                ("REDIS".into(), "object"),
            ])
        );
        let defaults = HashMap::from([
            ("PASSWORD".into(), "sensitive".into()),
            ("POOL".into(), "not-a-number".into()),
            ("PORT".into(), "5432".into()),
        ]);
        let report = cfg.lines("core", Some(&defaults)).join("\n");
        assert!(
            report.starts_with("Validated and embedded infra config infra.json in image \"core\"")
        );
        assert!(report.contains("  PORT      string   image default"));
        assert!(report.contains("  DB_USER   string   required at runtime"));
        assert!(report.contains("  POOL      integer  image default"));
        assert!(report.contains("warning: secret PASSWORD"));
        assert!(report.contains("warning: override POOL"));
        for value in defaults.values() {
            assert!(!report.contains(value));
        }
    }

    #[test]
    fn reports_file_defaults_only_when_needed_and_available_at_every_use() {
        let mut cfg = config();
        cfg["sql_servers"][0]["host"] = json!("${HOST:-db}:${PORT:-5432}");
        cfg["sql_servers"][0]["databases"]["users"]["max_connections"] =
            json!({"$env":"POOL", "default":20});
        cfg["metadata"] = json!({"app_id":"${HOST}"});
        let cfg = validate("infra.json", cfg.to_string(), &image(), &app()).unwrap();
        let defaults = cfg.defaults();
        assert_eq!(defaults["POOL"], "20");
        assert_eq!(defaults["PORT"], "5432");
        assert!(!defaults.contains_key("HOST"));
        let env = HashMap::from([
            ("POOL".into(), String::new()),
            ("PORT".into(), "9999".into()),
        ]);
        let report = cfg.lines("core", Some(&env)).join("\n");
        assert!(
            report.contains("POOL      integer  default: 20"),
            "{report}"
        );
        assert!(
            report.contains("PORT      string   image default"),
            "{report}"
        );
        assert!(
            report.contains("HOST      string   required at runtime"),
            "{report}"
        );
        assert!(!report.contains("9999") && !report.contains("warning:"));
        let unavailable = cfg.lines("core", None).join("\n");
        assert!(unavailable.contains("default: 20 (image defaults unavailable)"));
    }

    #[test]
    fn unresolved_port_does_not_hide_an_invalid_host_default() {
        let mut cfg = config();
        cfg["redis"] = json!({"cache":{"host":"${HOST:-bad host}:${PORT}", "database_index":0}});
        let errors = validate("infra.json", cfg.to_string(), &image(), &app())
            .err()
            .unwrap();
        assert!(errors[0].contains("redis.cache.host"), "{errors:?}");
        cfg["redis"]["cache"]["host"] = json!("${HOST:-localhost}:${PORT}");
        validate("infra.json", cfg.to_string(), &image(), &app()).unwrap();
    }

    #[test]
    fn validates_defaults_without_reading_the_environment() {
        let mut cfg = config();
        for (invalid, problem) in [
            (
                json!("${POOL:-many}"),
                "default for POOL must be an integer",
            ),
            (
                json!({"$env":"POOL","default":-1}),
                "must be a non-negative 32-bit integer",
            ),
            (
                json!({"$env":"POOL","default":"20"}),
                "must have the field's JSON type",
            ),
        ] {
            cfg["sql_servers"][0]["databases"]["users"]["max_connections"] = invalid;
            let errors = validate("infra.json", cfg.to_string(), &image(), &app())
                .err()
                .unwrap();
            assert!(errors[0].contains("sql_servers[0].databases.users.max_connections"));
            assert!(errors[0].contains(problem), "{errors:?}");
        }
    }

    #[test]
    fn checks_missing_resources_only_when_statically_known() {
        let mut cfg = config();
        cfg["sql_servers"] = json!([]);
        cfg["redis"] = json!({});
        let err = validate("infra.json", cfg.to_string(), &image(), &app())
            .err()
            .unwrap();
        assert_eq!(
            err,
            [
                "service \"users\" is missing Redis database \"cache\"",
                "service \"users\" is missing SQL database \"users\"",
            ]
        );
        cfg["sql_servers"] = json!({"$env":"SERVERS"});
        cfg["redis"] = json!("${REDIS}");
        validate("infra.json", cfg.to_string(), &image(), &app()).unwrap();
        cfg["hosted_services"] = json!(["billing"]);
        let err = validate("infra.json", cfg.to_string(), &image(), &app())
            .err()
            .unwrap();
        assert_eq!(err, ["service \"billing\" is not in this image"]);
    }

    #[test]
    fn invalid_literals_do_not_hide_behind_other_references() {
        for bad in [
            json!(-1),
            json!("ten"),
            json!("2${POOL}"),
            json!({"$env":"POOL","extra":3}),
            json!(false),
            json!(2),
        ] {
            let mut cfg = config();
            let db = &mut cfg["sql_servers"][0]["databases"]["users"];
            db["min_connections"] = json!(3);
            db["max_connections"] = bad;
            assert!(
                validate("infra.json", cfg.to_string(), &image(), &app()).is_err(),
                "{cfg}"
            );
        }
    }

    #[test]
    fn type_errors_identify_each_literal_even_next_to_references() {
        for username in ["user", "${USER}"] {
            let cfg = json!({
                "hosted_services":["users"],
                "sql_servers":[{"host":"db","databases":{"users":{
                    "username":username, "password":"password", "max_connections":"ten",
                }}, "tls_config":{"disabled":"no"}}],
            });
            let errors = validate("infra.json", cfg.to_string(), &image(), &Data::default())
                .err()
                .unwrap();
            assert_eq!(
                errors,
                [
                    "`sql_servers[0].databases.users.max_connections`: expected an integer, found a string",
                    "`sql_servers[0].tls_config.disabled`: expected a boolean, found a string",
                ]
            );
        }
    }

    #[test]
    fn confirms_embedding_even_without_inputs() {
        let cfg = validate(
            "prod.json",
            r#"{"hosted_services":["users"]}"#.into(),
            &image(),
            &Data::default(),
        )
        .unwrap();
        assert_eq!(
            cfg.lines("core", None),
            ["Validated and embedded infra config prod.json in image \"core\""]
        );
    }

    #[test]
    fn all_images_are_checked_before_packaging_and_keep_the_validated_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let other = Image {
            name: "other".into(),
            ..image()
        };
        let images = [image(), other];
        let path = dir.path().join("infra.{image}.json");
        let core = dir.path().join("infra.core.json");
        let second = dir.path().join("infra.other.json");
        let text = serde_json::to_string_pretty(&config()).unwrap();
        std::fs::write(&core, &text).unwrap();
        assert!(load(&core, &images, &app()).is_err());
        assert!(load(&path, &images, &app()).is_err());
        std::fs::write(&second, "{}").unwrap();
        assert!(load(&path, &images, &app()).is_err());
        std::fs::write(&second, &text).unwrap();
        let configs = load(&path, &images, &app()).unwrap();
        std::fs::write(&core, "{}").unwrap();
        assert_eq!(configs["core"].text, text);
    }
}
