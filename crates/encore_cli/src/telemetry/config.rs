//! `telemetry.json`: whether telemetry is on, and the anonymous id it reports
//! under.
//!
//! The file is shared with the Go CLI, so its format is not ours to change: the
//! field names, Go's zero values for anything missing, and `sent_events` as a
//! map of event name to an empty object (Go's `map[string]struct{}`). An
//! existing install keeps its id and its opt-out whichever binary reads it.

use std::collections::BTreeMap;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};

/// The file's name inside the Encore config directory.
const FILE_NAME: &str = "telemetry.json";

/// The variable that forces telemetry off.
const DISABLE_ENV: &str = "DISABLE_ENCORE_TELEMETRY";

/// The variable that logs every event as it is sent.
const DEBUG_ENV: &str = "ENCORE_TELEMETRY_DEBUG";

/// The file's contents.
///
/// `Default` is Go's zero value — disabled, with no id — which is what an
/// unreadable file amounts to there. A *missing* file is different: see
/// [`Config::fresh`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Config {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub anon_id: String,
    /// The events [`send_once`](super::send_once) has already reported.
    #[serde(default, deserialize_with = "null_as_empty")]
    pub sent_events: BTreeMap<String, Empty>,
    /// Whether the first-run notice has been shown.
    #[serde(default)]
    pub shown_warning: bool,
    #[serde(default)]
    pub debug: bool,
}

/// Go's `struct{}`, which encodes as `{}`.
///
/// Reads anything, so a value some other writer put there does not make the
/// whole file unreadable.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Empty {}

impl<'de> Deserialize<'de> for Empty {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        serde::de::IgnoredAny::deserialize(deserializer)?;
        Ok(Empty {})
    }
}

/// Go writes a nil map as `null`, which is what a file written before any
/// event was sent once may hold.
fn null_as_empty<'de, D>(deserializer: D) -> Result<BTreeMap<String, Empty>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

impl Config {
    /// The configuration of an install that has never had one: on, under a new
    /// id. Telemetry is opt-out, as it is in the Go CLI.
    pub fn fresh() -> Self {
        Config {
            enabled: true,
            anon_id: new_anon_id(),
            ..Config::default()
        }
    }

    /// Turns telemetry on or off, reporting whether that changed anything.
    ///
    /// Turning it on also makes sure there is an id to report under, which a
    /// file that was unreadable when loaded would not have had.
    pub fn set_enabled(&mut self, enabled: bool) -> bool {
        let mut changed = self.enabled != enabled;
        self.enabled = enabled;
        if enabled && self.anon_id.is_empty() {
            self.anon_id = new_anon_id();
            changed = true;
        }
        changed
    }

    /// Replaces the anonymous id.
    ///
    /// Done on logout: the platform aliases the id to whoever is logged in when
    /// it reports, and an alias cannot be given to a second account.
    pub fn rotate_anon_id(&mut self) {
        self.anon_id = new_anon_id();
    }

    /// Records the environment's overrides in the file, reporting whether that
    /// changed anything.
    ///
    /// Persisted, as the Go CLI does: running one command with
    /// `DISABLE_ENCORE_TELEMETRY=1` turns telemetry off for good, which is also
    /// how a daemon that was already running hears about it. Debug follows the
    /// variable on every command, so it is on exactly while it is asked for.
    pub fn apply_overrides(&mut self, overrides: Overrides) -> bool {
        let mut changed = false;
        if overrides.disabled && self.enabled {
            self.enabled = false;
            changed = true;
        }
        if self.debug != overrides.debug {
            self.debug = overrides.debug;
            changed = true;
        }
        changed
    }

    /// Whether events should be reported, given the environment.
    ///
    /// The variable wins whatever the file says, so a process started with it
    /// — a daemon, say — never reports even if the file is changed under it.
    pub fn effective_enabled(&self, overrides: Overrides) -> bool {
        self.enabled && !overrides.disabled && !self.anon_id.is_empty()
    }

    /// Whether events should be logged as they are sent, given the environment.
    pub fn effective_debug(&self, overrides: Overrides) -> bool {
        self.debug || overrides.debug
    }
}

/// A new anonymous id: a random UUID, as the Go CLI generates.
fn new_anon_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// What the environment says about telemetry.
///
/// Read once and passed around rather than consulted ad hoc, so the logic that
/// uses it is testable without mutating the process environment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Overrides {
    /// `DISABLE_ENCORE_TELEMETRY=1`.
    pub disabled: bool,
    /// `ENCORE_TELEMETRY_DEBUG=1`.
    pub debug: bool,
}

impl Overrides {
    pub fn from_env() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// Only exactly `1` counts, as in the Go CLI.
    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let set = |name| lookup(name).is_some_and(|value| value == "1");
        Overrides {
            disabled: set(DISABLE_ENV),
            debug: set(DEBUG_ENV),
        }
    }
}

/// Where the configuration lives, and reading and writing it.
#[derive(Debug, Clone)]
pub(crate) struct Store {
    path: PathBuf,
}

impl Store {
    /// The store for the current user, in the Encore config directory.
    pub fn from_env() -> Option<Self> {
        match encore_lib::paths::config_dir() {
            Ok(dir) => Some(Self::at(dir.join(FILE_NAME))),
            Err(err) => {
                tracing::debug!(error = %err, "no config directory for telemetry");
                None
            }
        }
    }

    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The stored configuration.
    ///
    /// Never fails. A missing file is a new install, which gets
    /// [`Config::fresh`] and keeps it. An unreadable or corrupt one reads as
    /// disabled and is left alone: guessing would mean reporting under a new
    /// id, or overwriting a file someone may want to look at.
    ///
    /// A missing file that cannot be created reads as disabled too: otherwise
    /// every read would make up a new install, enabled under an id of its own.
    pub fn load(&self) -> Config {
        match self.read() {
            Some(config) => config,
            // Created under the lock, so that two processes starting at once
            // agree on one id.
            None => {
                let config = self.update(|_| false);
                match self.read() {
                    Some(_) => config,
                    None => Config::default(),
                }
            }
        }
    }

    /// The configuration as the file has it, or `None` when there is no file,
    /// without creating one or taking the lock: for a caller that must not
    /// wait on another process.
    pub fn peek(&self) -> Option<Config> {
        self.read()
    }

    /// Changes the stored configuration, saving it if `change` says it
    /// changed. Returns the configuration as it now is.
    ///
    /// The read, the change and the write happen under a lock every process
    /// of this CLI takes, the daemon included, so that none of them writes
    /// back a configuration another has changed since it read it: a
    /// `telemetry disable`, or the new id a logout gives. The Go CLI takes no
    /// such lock.
    pub fn update(&self, change: impl FnOnce(&mut Config) -> bool) -> Config {
        let _lock = self.lock();
        let (mut config, created) = match self.read() {
            Some(config) => (config, false),
            None => (Config::fresh(), true),
        };
        if change(&mut config) || created {
            self.save_or_log(&config);
        }
        config
    }

    /// The configuration as the file has it, or `None` when there is no file.
    fn read(&self) -> Option<Config> {
        let data = match std::fs::read(&self.path) {
            Ok(data) => data,
            Err(err) if err.kind() == ErrorKind::NotFound => return None,
            Err(err) => {
                tracing::debug!(path = %self.path.display(), error = %err, "read telemetry config");
                return Some(Config::default());
            }
        };
        Some(serde_json::from_slice(&data).unwrap_or_else(|err| {
            tracing::debug!(path = %self.path.display(), error = %err, "parse telemetry config");
            Config::default()
        }))
    }

    /// Takes the lock on the file, held until what is returned is dropped.
    ///
    /// The lock is on a file beside it (`telemetry.json.lock`), since the
    /// file itself is replaced on every save. `None` when the lock file can't
    /// be had: telemetry carries on without it rather than fail the command.
    fn lock(&self) -> Option<std::fs::File> {
        let mut name = self.path.clone().into_os_string();
        name.push(".lock");
        let lock = (|| {
            let dir = self.path.parent().unwrap_or(Path::new("."));
            std::fs::create_dir_all(dir)?;
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&name)?;
            file.lock()?;
            Ok::<_, std::io::Error>(file)
        })();
        lock.inspect_err(|err| {
            tracing::debug!(path = ?name, error = %err, "lock telemetry config");
        })
        .ok()
    }

    /// Replaces the stored configuration.
    ///
    /// Written to a temporary file and renamed into place, so a concurrent
    /// reader — the daemon, or the Go CLI — never sees half a file.
    fn save(&self, config: &Config) -> std::io::Result<()> {
        let dir = self.path.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir)?;
        let json = serde_json::to_vec(config)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        // The Go CLI's 0644. tempfile creates 0600, which would hide the file
        // from nobody who matters but differ from what was there before.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tmp.as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o644))?;
        }
        tmp.write_all(&json)?;
        tmp.persist(&self.path).map_err(|err| err.error)?;
        Ok(())
    }

    /// As [`save`](Self::save), for the callers that carry on regardless.
    fn save_or_log(&self, config: &Config) {
        if let Err(err) = self.save(config) {
            tracing::debug!(path = %self.path.display(), error = %err, "save telemetry config");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().join("encore").join(FILE_NAME));
        (tmp, store)
    }

    fn write(store: &Store, contents: &str) {
        std::fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        std::fs::write(store.path(), contents).unwrap();
    }

    /// What the Go CLI writes once it has sent a `SendOnce` event.
    const GO_FILE: &str = r#"{"enabled":true,"anon_id":"7c9e6679-7425-40de-944b-e07fc1f90ae7","sent_events":{"dash.opened":{}},"shown_warning":true,"debug":false}"#;

    #[test]
    fn reads_a_file_the_go_cli_wrote() {
        let (_tmp, store) = store();
        write(&store, GO_FILE);

        let config = store.load();

        assert!(config.enabled);
        assert_eq!(config.anon_id, "7c9e6679-7425-40de-944b-e07fc1f90ae7");
        assert!(config.sent_events.contains_key("dash.opened"));
        assert!(config.shown_warning);
        assert!(!config.debug);
    }

    #[test]
    fn writes_what_the_go_cli_reads() {
        // Byte for byte: the same field names, in the same order, with the
        // same encoding of the sent-events set.
        let (_tmp, store) = store();
        write(&store, GO_FILE);

        let config = store.load();
        store.save(&config).unwrap();

        assert_eq!(std::fs::read_to_string(store.path()).unwrap(), GO_FILE);
    }

    #[test]
    fn reads_go_s_nil_map() {
        // A Go config that never sent a once-event holds a nil map, which
        // encodes as `null`.
        let (_tmp, store) = store();
        write(
            &store,
            r#"{"enabled":true,"anon_id":"x","sent_events":null,"shown_warning":false,"debug":false}"#,
        );

        let config = store.load();

        assert!(config.enabled);
        assert!(config.sent_events.is_empty());
    }

    #[test]
    fn missing_fields_take_go_s_zero_values() {
        let (_tmp, store) = store();
        write(&store, r#"{"anon_id":"x"}"#);

        assert_eq!(
            store.load(),
            Config {
                anon_id: "x".to_owned(),
                ..Config::default()
            }
        );
    }

    #[test]
    fn a_new_install_is_on_by_default_under_a_new_id_and_keeps_it() {
        let (_tmp, store) = store();

        let first = store.load();
        assert!(first.enabled);
        assert!(uuid::Uuid::parse_str(&first.anon_id).is_ok(), "{first:?}");
        assert_eq!(
            uuid::Uuid::parse_str(&first.anon_id)
                .unwrap()
                .get_version_num(),
            4
        );

        // Saved, so the next command reports under the same id.
        assert!(store.path().exists());
        assert_eq!(store.load(), first);
    }

    #[test]
    fn every_new_install_gets_its_own_id() {
        assert_ne!(Config::fresh().anon_id, Config::fresh().anon_id);
    }

    #[test]
    fn a_corrupt_file_reads_as_disabled_and_is_left_alone() {
        let (_tmp, store) = store();
        write(&store, "{not json");

        let config = store.load();

        assert!(!config.enabled);
        assert!(!config.effective_enabled(Overrides::default()));
        assert_eq!(std::fs::read_to_string(store.path()).unwrap(), "{not json");
    }

    #[test]
    fn enabling_a_config_with_no_id_gives_it_one() {
        // A corrupt file reads as Go's zero value; turning telemetry back on
        // must not then report under an empty id.
        let mut config = Config::default();

        assert!(config.set_enabled(true));
        assert!(!config.anon_id.is_empty());
        assert!(config.effective_enabled(Overrides::default()));
    }

    #[test]
    fn enabling_twice_changes_nothing_the_second_time() {
        let mut config = Config::fresh();
        let id = config.anon_id.clone();

        assert!(!config.set_enabled(true));
        assert_eq!(config.anon_id, id);
    }

    #[test]
    fn rotating_replaces_the_id_and_nothing_else() {
        let (_tmp, store) = store();
        write(&store, GO_FILE);
        let mut config = store.load();

        config.rotate_anon_id();
        store.save(&config).unwrap();
        let rotated = store.load();

        assert_ne!(rotated.anon_id, "7c9e6679-7425-40de-944b-e07fc1f90ae7");
        assert!(uuid::Uuid::parse_str(&rotated.anon_id).is_ok());
        assert!(rotated.enabled);
        assert!(rotated.shown_warning);
        assert!(rotated.sent_events.contains_key("dash.opened"));
    }

    // --- the environment ---

    fn env(vars: &[(&str, &str)]) -> Overrides {
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Overrides::from_lookup(|name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()))
    }

    #[test]
    fn only_a_1_sets_a_variable() {
        assert_eq!(env(&[]), Overrides::default());
        assert!(env(&[(DISABLE_ENV, "1")]).disabled);
        assert!(env(&[(DEBUG_ENV, "1")]).debug);
        // As in the Go CLI, which compares against "1" exactly.
        assert!(!env(&[(DISABLE_ENV, "true")]).disabled);
        assert!(!env(&[(DEBUG_ENV, "yes")]).debug);
    }

    #[test]
    fn the_disable_variable_wins_over_the_file() {
        let config = Config::fresh();
        assert!(config.effective_enabled(Overrides::default()));
        assert!(!config.effective_enabled(env(&[(DISABLE_ENV, "1")])));
    }

    #[test]
    fn the_disable_variable_is_persisted() {
        let mut config = Config::fresh();

        assert!(config.apply_overrides(env(&[(DISABLE_ENV, "1")])));
        assert!(!config.enabled);
        // Once off, running without the variable does not turn it back on.
        assert!(!config.apply_overrides(Overrides::default()));
        assert!(!config.enabled);
    }

    #[test]
    fn debug_follows_the_variable() {
        let mut config = Config::fresh();

        assert!(config.apply_overrides(env(&[(DEBUG_ENV, "1")])));
        assert!(config.debug);
        assert!(!config.apply_overrides(env(&[(DEBUG_ENV, "1")])));
        assert!(config.apply_overrides(Overrides::default()));
        assert!(!config.debug);
    }

    #[test]
    fn the_debug_variable_turns_debug_on_without_the_file() {
        let config = Config::fresh();
        assert!(!config.effective_debug(Overrides::default()));
        assert!(config.effective_debug(env(&[(DEBUG_ENV, "1")])));
    }

    #[test]
    fn updates_from_separate_handles_are_not_lost() {
        // Each thread has its own `Store`, and so its own handle on the lock
        // file, as each process does.
        let (_tmp, store) = store();
        let first = store.load();
        let threads: Vec<_> = (0..8)
            .map(|thread| {
                let store = Store::at(store.path());
                std::thread::spawn(move || {
                    for i in 0..25 {
                        store.update(|config| {
                            config
                                .sent_events
                                .insert(format!("event.{thread}.{i}"), Empty {});
                            true
                        });
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }

        let config = store.load();
        assert_eq!(config.sent_events.len(), 8 * 25);
        assert_eq!(config.anon_id, first.anon_id);
    }

    #[test]
    fn processes_starting_at_once_agree_on_one_id() {
        let (_tmp, store) = store();
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let store = Store::at(store.path());
                std::thread::spawn(move || store.load().anon_id)
            })
            .collect();
        let ids: std::collections::BTreeSet<String> =
            threads.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(ids.len(), 1, "{ids:?}");
    }
}
