//! Parsing a declarative TOML config file into [`Unit`]s.
//!
//! The on-disk shape mirrors the manager's model closely; a command is written
//! as a bare argv array (`["program", "arg", …]`) or, when it needs its own
//! environment or working directory, as a table. Example:
//!
//! ```toml
//! [units.database]
//! description = "Postgres"
//! exec_start = ["postgres", "-D", "/var/lib/postgres"]
//! restart = "on-failure"
//! env = { PGDATA = "/var/lib/postgres" }
//!
//! [units.api]
//! exec_build = ["go", "build", "-o", "bin/api-server", "./cmd/api"]
//! exec_start_pre = [["api-migrate"]]
//! exec_start = ["bin/api-server", "--listen", ":8080"]
//! ready_tcp = "127.0.0.1:8080"
//! exec_reload = [["api-serverctl", "reload"]]
//! requires = ["database"]
//! after = ["database"]
//! restart = "always"
//! env = { RUST_LOG = "info" }
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use crate::error::ManagerError;
use crate::graph::validate_units;
use crate::unit::{CommandSpec, Dependencies, Probe, Readiness, RestartPolicy, Unit, UnitName};

/// An error encountered while loading a config file.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("reading config {path}: {source}")]
    Read {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("parsing config {path}: {source}")]
    Parse {
        path: String,
        #[source]
        source: toml::de::Error,
    },
    #[error("unit {0} has an empty command")]
    EmptyCommand(String),
    #[error(transparent)]
    Invalid(#[from] ManagerError),
}

/// The top-level shape of a config file.
#[derive(Debug, Deserialize)]
pub struct ConfigFile {
    #[serde(default)]
    pub units: BTreeMap<String, UnitConfig>,
}

/// The on-disk shape of a single unit.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnitConfig {
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub exec_build: Option<CommandConfig>,
    #[serde(default)]
    pub exec_start_pre: Vec<CommandConfig>,
    pub exec_start: CommandConfig,
    #[serde(default)]
    pub exec_start_post: Vec<CommandConfig>,
    #[serde(default)]
    pub exec_stop: Vec<CommandConfig>,
    #[serde(default)]
    pub exec_reload: Vec<CommandConfig>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub working_dir: Option<PathBuf>,
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default)]
    pub after: Vec<String>,
    #[serde(default)]
    pub binds_to: Vec<String>,
    #[serde(default)]
    pub restart: RestartConfig,
    #[serde(default)]
    pub restart_delay_ms: Option<u64>,
    #[serde(default)]
    pub max_restarts: Option<u32>,
    #[serde(default)]
    pub stop_timeout_ms: Option<u64>,
    /// A `host:port` the unit is ready once it accepts connections on.
    #[serde(default)]
    pub ready_tcp: Option<std::net::SocketAddr>,
    /// Bounds the readiness wait; omitted waits as long as the process lives.
    #[serde(default)]
    pub ready_timeout_ms: Option<u64>,
    /// Whether the unit's instances may not overlap. Omitted means they may
    /// not; see [`Unit::exclusive`].
    #[serde(default)]
    pub exclusive: Option<bool>,
}

/// A command, written either as an argv array or as a detailed table.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum CommandConfig {
    /// `["program", "arg1", "arg2"]`
    Argv(Vec<String>),
    /// `{ program = "…", args = […], env = {…}, working_dir = "…", ignore_failure = false }`
    Detailed {
        program: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default)]
        working_dir: Option<PathBuf>,
        #[serde(default)]
        ignore_failure: bool,
    },
}

impl CommandConfig {
    fn into_spec(self, unit: &str) -> Result<CommandSpec, ConfigError> {
        match self {
            CommandConfig::Argv(argv) => {
                let mut it = argv.into_iter();
                let program = it
                    .next()
                    .ok_or_else(|| ConfigError::EmptyCommand(unit.to_string()))?;
                Ok(CommandSpec {
                    program,
                    args: it.collect(),
                    env: BTreeMap::new(),
                    working_dir: None,
                    ignore_failure: false,
                    shell: false,
                })
            }
            CommandConfig::Detailed {
                program,
                args,
                env,
                working_dir,
                ignore_failure,
            } => {
                if program.is_empty() {
                    return Err(ConfigError::EmptyCommand(unit.to_string()));
                }
                Ok(CommandSpec {
                    program,
                    args,
                    env,
                    working_dir,
                    ignore_failure,
                    shell: false,
                })
            }
        }
    }
}

/// The restart policy as written in config.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RestartConfig {
    #[default]
    Never,
    OnFailure,
    Always,
}

impl From<RestartConfig> for RestartPolicy {
    fn from(value: RestartConfig) -> Self {
        match value {
            RestartConfig::Never => RestartPolicy::Never,
            RestartConfig::OnFailure => RestartPolicy::OnFailure,
            RestartConfig::Always => RestartPolicy::Always,
        }
    }
}

impl UnitConfig {
    fn into_unit(self, name: &str) -> Result<Unit, ConfigError> {
        let to_specs = |cmds: Vec<CommandConfig>| -> Result<Vec<CommandSpec>, ConfigError> {
            cmds.into_iter().map(|c| c.into_spec(name)).collect()
        };
        let to_names =
            |xs: Vec<String>| -> BTreeSet<UnitName> { xs.into_iter().map(UnitName).collect() };

        let mut unit = Unit::new(UnitName::new(name), self.exec_start.into_spec(name)?);
        unit.description = self.description;
        unit.exec_build = self.exec_build.map(|c| c.into_spec(name)).transpose()?;
        unit.exec_start_pre = to_specs(self.exec_start_pre)?;
        unit.exec_start_post = to_specs(self.exec_start_post)?;
        unit.exec_stop = to_specs(self.exec_stop)?;
        unit.exec_reload = to_specs(self.exec_reload)?;
        unit.env = self.env;
        unit.working_dir = self.working_dir;
        unit.dependencies = Dependencies {
            requires: to_names(self.requires),
            after: to_names(self.after),
            binds_to: to_names(self.binds_to),
        };
        unit.restart = self.restart.into();
        if let Some(ms) = self.restart_delay_ms {
            unit.restart_delay = Duration::from_millis(ms);
        }
        unit.max_restarts = self.max_restarts;
        if let Some(ms) = self.stop_timeout_ms {
            unit.stop_timeout = Duration::from_millis(ms);
        }
        unit.readiness = self.ready_tcp.map(|addr| Readiness {
            timeout: self.ready_timeout_ms.map(Duration::from_millis),
            ..Readiness::new(Probe::Tcp(addr))
        });
        if let Some(exclusive) = self.exclusive {
            unit.exclusive = exclusive;
        }
        Ok(unit)
    }
}

/// Parse config-file `text` into a validated map of units.
pub fn parse_config(text: &str) -> Result<BTreeMap<UnitName, Unit>, ConfigError> {
    let file: ConfigFile = toml::from_str(text).map_err(|source| ConfigError::Parse {
        path: "<memory>".to_string(),
        source,
    })?;
    to_units(file)
}

/// Read and parse a config file from `path` into a validated map of units.
pub fn load_config(path: &Path) -> Result<BTreeMap<UnitName, Unit>, ConfigError> {
    let display = path.display().to_string();
    let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
        path: display.clone(),
        source,
    })?;
    let file: ConfigFile = toml::from_str(&text).map_err(|source| ConfigError::Parse {
        path: display,
        source,
    })?;
    to_units(file)
}

/// Convert a parsed [`ConfigFile`] into units and validate the dependency graph.
fn to_units(file: ConfigFile) -> Result<BTreeMap<UnitName, Unit>, ConfigError> {
    let mut units = BTreeMap::new();
    for (name, cfg) in file.units {
        let unit = cfg.into_unit(&name)?;
        units.insert(UnitName::new(name), unit);
    }
    validate_units(&units)?;
    Ok(units)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_argv_and_detailed_commands() {
        let cfg = r#"
            [units.database]
            description = "Postgres"
            exec_start = ["postgres", "-D", "/var/lib/postgres"]
            restart = "on-failure"
            env = { PGDATA = "/var/lib/postgres" }

            [units.api]
            exec_start_pre = [["api-migrate"]]
            exec_start = ["api-server", "--listen", ":8080"]
            exec_reload = [["api-serverctl", "reload"]]
            exec_stop = [{ program = "api-serverctl", args = ["drain"], ignore_failure = true }]
            requires = ["database"]
            after = ["database"]
            restart = "always"
            restart_delay_ms = 500
            max_restarts = 3
        "#;

        let units = parse_config(cfg).expect("config should parse");
        assert_eq!(units.len(), 2);

        let db = &units[&UnitName::new("database")];
        let db_cmd = db.process_command().expect("database is a process unit");
        assert_eq!(db_cmd.program, "postgres");
        assert_eq!(db_cmd.args, vec!["-D", "/var/lib/postgres"]);
        assert_eq!(db.restart, RestartPolicy::OnFailure);
        assert_eq!(db.env["PGDATA"], "/var/lib/postgres");

        let api = &units[&UnitName::new("api")];
        assert_eq!(api.exec_start_pre.len(), 1);
        assert_eq!(api.exec_start_pre[0].program, "api-migrate");
        assert_eq!(api.exec_reload[0].args, vec!["reload"]);
        assert!(api.exec_stop[0].ignore_failure);
        assert!(
            api.dependencies
                .requires
                .contains(&UnitName::new("database"))
        );
        assert_eq!(api.restart, RestartPolicy::Always);
        assert_eq!(api.restart_delay, Duration::from_millis(500));
        assert_eq!(api.max_restarts, Some(3));
    }

    #[test]
    fn rejects_missing_required_dependency() {
        let cfg = r#"
            [units.api]
            exec_start = ["api-server"]
            requires = ["database"]
        "#;
        let err = parse_config(cfg).expect_err("missing dependency should fail validation");
        assert!(matches!(
            err,
            ConfigError::Invalid(ManagerError::MissingDependency { .. })
        ));
    }

    #[test]
    fn rejects_dependency_cycle() {
        let cfg = r#"
            [units.a]
            exec_start = ["a"]
            requires = ["b"]

            [units.b]
            exec_start = ["b"]
            requires = ["a"]
        "#;
        let err = parse_config(cfg).expect_err("cycle should fail validation");
        assert!(matches!(
            err,
            ConfigError::Invalid(ManagerError::DependencyCycle(_))
        ));
    }

    #[test]
    fn rejects_empty_command() {
        let cfg = r#"
            [units.a]
            exec_start = []
        "#;
        let err = parse_config(cfg).expect_err("empty command should fail");
        assert!(matches!(err, ConfigError::EmptyCommand(_)));
    }
}
