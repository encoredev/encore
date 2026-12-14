//! A high-level, resolved view of the settings with domain accessors.
//!
//! [`ResolvedSettings`] wraps a fully-layered [`StackedSettings`] and exposes typed
//! accessors for well-known keys, including service-set resolution that folds
//! in the configured `[svcset-aliases]`. Callers resolve once and pass the
//! object around rather than threading raw keys and the svcset parser together.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use serde::Deserialize;

use crate::svcset::{self, Expr};

use super::{
    Browser, Integration, LlmRules, SettingsEnv, SettingsGetError, SettingsLoadError,
    SettingsResultExt, StackedSettings, parse_integrations,
};

/// An error producing a resolved service set from settings.
#[derive(Debug, thiserror::Error)]
pub enum ServiceSetError {
    /// A settings value could not be read (missing or wrong type).
    #[error(transparent)]
    Settings(#[from] SettingsGetError),
    /// The `[svcset-aliases]` table is invalid (e.g. shadows a built-in).
    #[error("invalid [svcset-aliases] settings: {0}")]
    Aliases(#[source] svcset::Error),
    /// A service-set expression failed to parse.
    #[error("invalid service set {expr:?}: {source}")]
    Parse {
        expr: String,
        #[source]
        source: svcset::Error,
    },
}

/// A resolved settings view: the layered [`StackedSettings`] plus typed accessors.
#[derive(Clone, Debug)]
pub struct ResolvedSettings {
    stack: StackedSettings,
}

impl ResolvedSettings {
    /// Resolves settings for an app: its `.encore/settings.toml` layered over
    /// user settings and the built-in defaults.
    pub fn for_app(app_root: &Path) -> Result<Self, SettingsLoadError> {
        let mut env = SettingsEnv::from_environment();
        env.with_app(app_root);
        Ok(Self::from_stack(
            env.resolve_settings(StackedSettings::with_defaults())?,
        ))
    }

    /// Resolves user-level settings only (no app), over the built-in defaults.
    pub fn for_user() -> Result<Self, SettingsLoadError> {
        let env = SettingsEnv::from_environment();
        Ok(Self::from_stack(
            env.resolve_settings(StackedSettings::with_defaults())?,
        ))
    }

    /// Wraps an already-resolved stack (useful for tests).
    pub fn from_stack(stack: StackedSettings) -> Self {
        Self { stack }
    }

    /// The underlying layer stack, for arbitrary reads.
    pub fn stack(&self) -> &StackedSettings {
        &self.stack
    }

    /// Reads and deserializes the value at `name` (passthrough to the stack).
    pub fn get<'de, T: Deserialize<'de>>(&self, name: &str) -> Result<T, SettingsGetError> {
        self.stack.get(name)
    }

    /// `run.dashboard.browser`: how `encore run` opens the dev dashboard.
    pub fn dashboard_browser(&self) -> Result<Browser, SettingsGetError> {
        self.stack.get("run.dashboard.browser")
    }

    /// `bootstrap.llm-rules`: which agent instruction files a new app gets when
    /// `--llm-rules` is not given.
    ///
    /// Absent means write nothing. `none` anywhere in the list means the same:
    /// an explicit opt-out beats whatever it is listed beside, because the other
    /// reading (everything except none) is not what anyone means by it.
    pub fn bootstrap_llm_rules(&self) -> Result<Vec<LlmRules>, SettingsGetError> {
        Ok(self.bootstrap_llm_rules_preference()?.unwrap_or_default())
    }

    /// Keep a saved opt-out distinct from an absent setting when deciding
    /// whether to ask about agent setup.
    pub fn bootstrap_llm_rules_preference(
        &self,
    ) -> Result<Option<Vec<LlmRules>>, SettingsGetError> {
        let mut values = self
            .stack
            .get::<Vec<LlmRules>>("bootstrap.llm-rules")
            .optional()?;
        if let Some(tools) = &mut values
            && tools.contains(&LlmRules::None)
        {
            tools.clear();
        }
        Ok(values)
    }

    /// `run.watch`: whether `encore run` watches the source tree and
    /// live-reloads on changes. Defaults to `true` (see `default.toml`); the
    /// `--watch` flag overrides it per run.
    pub fn run_watch(&self) -> Result<bool, SettingsGetError> {
        self.stack.get("run.watch")
    }

    /// `namespaces.fork`: whether a new infra namespace starts as a fork of
    /// the app's `default` namespace, its data copied when it is first used,
    /// rather than empty. Defaults to `true` (see `default.toml`).
    pub fn namespaces_fork(&self) -> Result<bool, SettingsGetError> {
        self.stack.get("namespaces.fork")
    }

    /// `secrets.cloud`: whether a run's secret values include the ones the
    /// team shares on Encore Cloud, under `secrets.user.toml`'s, or come from
    /// that file alone. Defaults to `true` (see `default.toml`).
    pub fn secrets_cloud(&self) -> Result<bool, SettingsGetError> {
        self.stack.get("secrets.cloud")
    }

    /// `bug-reports.enabled`: whether agents may file bug reports with the
    /// Encore team, and the daemon follow them. Defaults to `true` (see
    /// `default.toml`).
    pub fn bug_reports_enabled(&self) -> Result<bool, SettingsGetError> {
        self.stack.get("bug-reports.enabled")
    }

    /// `run.listen`: the address of `encore run`'s app port — an interface,
    /// optionally with a port — which serves every service, gateway and
    /// frontend by name (workspace ADR 0008). Defaults to `"127.0.0.1:4000"`
    /// (loopback, fixed port — the app's URLs are user-facing, so they must
    /// not move between runs); the `--listen` and `--port` flags override it
    /// per run. Fold them all together with [`listen::plan`](super::listen::plan).
    pub fn run_listen(&self) -> Result<String, SettingsGetError> {
        self.stack.get("run.listen")
    }

    /// The gateways a `[run.gateways.<name>]` table names. Such a table gave
    /// a gateway a port of its own, which gateways no longer have: a client
    /// refuses one with the gateway's URLs on the app port
    /// ([`listen::gateway_urls_instead`](super::listen::gateway_urls_instead)).
    /// Empty when the table is absent.
    pub fn run_gateways(&self) -> Result<Vec<String>, SettingsGetError> {
        let sections = self
            .stack
            .get::<BTreeMap<String, serde::de::IgnoredAny>>("run.gateways")
            .optional()?
            .unwrap_or_default();
        Ok(sections.into_keys().collect())
    }

    /// `build.include`: the optional integrations `encore build` compiles
    /// into an app's runtime when `--include` is not given. Defaults to
    /// all of them (see `default.toml`).
    pub fn build_include(&self) -> Result<BTreeSet<Integration>, SettingsGetError> {
        const NAME: &str = "build.include";
        let specs: Vec<String> = self.stack.get(NAME)?;
        parse_integrations(&specs).map_err(|err| SettingsGetError::Type {
            name: NAME.to_string(),
            error: Box::new(err),
            source_path: None,
        })
    }

    /// `test.concurrency`: how many services `encore test` runs tests for in
    /// parallel when deriving per-service commands. `None` (the default) means
    /// the number of available CPUs; the `--concurrency` flag overrides it per
    /// invocation.
    pub fn test_concurrency(&self) -> Result<Option<usize>, SettingsGetError> {
        self.stack.get::<usize>("test.concurrency").optional()
    }

    /// `[svcset-aliases]`: shorthand names for service-set expressions. Returns
    /// an empty map when the table is absent.
    pub fn svcset_aliases(&self) -> Result<HashMap<String, String>, SettingsGetError> {
        Ok(self
            .stack
            .get::<HashMap<String, String>>("svcset-aliases")
            .optional()?
            .unwrap_or_default())
    }

    /// Parses a service-set expression into a resolved [`Expr`], expanding the
    /// configured `[svcset-aliases]`.
    pub fn parse_service_set(&self, expr: &str) -> Result<Expr, ServiceSetError> {
        let aliases = self.svcset_aliases()?;
        svcset::validate_aliases(&aliases).map_err(ServiceSetError::Aliases)?;
        svcset::parse(expr, &aliases).map_err(|source| ServiceSetError::Parse {
            expr: expr.to_string(),
            source,
        })
    }

    /// The configured default service set (`run.default-services`, defaulting to
    /// "all()"), parsed with the configured aliases. `None` if set to the empty
    /// string (meaning "start nothing eagerly").
    pub fn default_service_set(&self) -> Result<Option<Expr>, ServiceSetError> {
        let expr = self.stack.get::<String>("run.default-services")?;
        if expr.is_empty() {
            return Ok(None);
        }
        Ok(Some(self.parse_service_set(&expr)?))
    }

    /// Resolves the effective service set given an optionally-empty requested
    /// expression: parses `requested` if non-empty, otherwise falls back to the
    /// configured default ([`default_service_set`](Self::default_service_set)).
    pub fn service_set(&self, requested: &str) -> Result<Option<Expr>, ServiceSetError> {
        if requested.is_empty() {
            self.default_service_set()
        } else {
            Ok(Some(self.parse_service_set(requested)?))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{SettingsLayer, SettingsSource};

    fn all_expr() -> Expr {
        svcset::parse("all()", &HashMap::new()).unwrap()
    }

    fn resolved(toml: &str) -> ResolvedSettings {
        let mut stack = StackedSettings::with_defaults();
        stack.add_layer(SettingsLayer::parse(SettingsSource::App, toml).unwrap());
        ResolvedSettings::from_stack(stack)
    }

    #[test]
    fn default_service_set_defaults_to_all() {
        let settings = ResolvedSettings::from_stack(StackedSettings::with_defaults());
        assert_eq!(settings.default_service_set().unwrap(), Some(all_expr()));
    }

    #[test]
    fn parse_service_set_expands_aliases() {
        let settings = resolved("[svcset-aliases]\ncritical = \"all()\"\n");
        assert_eq!(settings.parse_service_set("critical").unwrap(), all_expr());
    }

    #[test]
    fn service_set_prefers_requested_over_default() {
        let settings = resolved("[run]\ndefault-services = \"all()\"\n");
        let requested = settings.service_set("none()").unwrap().unwrap();
        assert_eq!(requested, svcset::parse("none()", &HashMap::new()).unwrap());
        // No request falls back to the default.
        assert_eq!(settings.service_set("").unwrap(), Some(all_expr()));
    }

    #[test]
    fn build_include_defaults_to_all_and_is_overridable() {
        let unset = resolved("");
        assert_eq!(
            unset.build_include().unwrap(),
            Integration::ALL.into_iter().collect()
        );

        let set = resolved("[build]\ninclude = [\"cloud:aws\"]\n");
        assert_eq!(
            set.build_include().unwrap(),
            [Integration::Aws].into_iter().collect()
        );

        let invalid = resolved("[build]\ninclude = [\"cloud:azure\"]\n");
        let message = invalid.build_include().unwrap_err().to_string();
        assert!(message.contains("build.include"), "{message}");
    }

    #[test]
    fn test_concurrency_is_optional() {
        let unset = resolved("");
        assert_eq!(unset.test_concurrency().unwrap(), None);

        let set = resolved("[test]\nconcurrency = 3\n");
        assert_eq!(set.test_concurrency().unwrap(), Some(3));
    }

    #[test]
    fn bug_reports_are_on_unless_turned_off() {
        let settings = ResolvedSettings::from_stack(StackedSettings::with_defaults());
        assert!(settings.bug_reports_enabled().unwrap());
        let off = resolved("[bug-reports]\nenabled = false\n");
        assert!(!off.bug_reports_enabled().unwrap());
    }

    #[test]
    fn run_watch_defaults_to_true_and_is_overridable() {
        let settings = ResolvedSettings::from_stack(StackedSettings::with_defaults());
        assert!(settings.run_watch().unwrap(), "run.watch defaults to true");

        let off = resolved("[run]\nwatch = false\n");
        assert!(
            !off.run_watch().unwrap(),
            "app settings overrides run.watch"
        );
    }

    #[test]
    fn run_listen_defaults_to_loopback_on_a_fixed_port() {
        // Fixed, not OS-assigned: the gateway origin is user-facing (frontend
        // bundles bake it in at build time), so it has to survive a restart.
        let settings = ResolvedSettings::from_stack(StackedSettings::with_defaults());
        assert_eq!(settings.run_listen().unwrap(), "127.0.0.1:4000");

        let exposed = resolved("[run]\nlisten = \"0.0.0.0:4000\"\n");
        assert_eq!(exposed.run_listen().unwrap(), "0.0.0.0:4000");
    }

    /// A `[run.gateways.<name>]` table is read only for its names, to be
    /// refused with.
    #[test]
    fn run_gateways_names_the_tables_set() {
        let settings = ResolvedSettings::from_stack(StackedSettings::with_defaults());
        assert!(settings.run_gateways().unwrap().is_empty());

        let pinned = resolved(
            "[run.gateways.admin]\nlisten = \":4002\"\n[run.gateways.api]\nlisten = \"0.0.0.0\"\n",
        );
        assert_eq!(pinned.run_gateways().unwrap(), ["admin", "api"]);
    }

    #[test]
    fn empty_default_resolves_to_none() {
        let settings = resolved("[run]\ndefault-services = \"\"\n");
        assert_eq!(settings.default_service_set().unwrap(), None);
    }

    #[test]
    fn alias_shadowing_builtin_is_rejected() {
        let settings = resolved("[svcset-aliases]\nall = \"none()\"\n");
        let err = settings.parse_service_set("all()").unwrap_err();
        assert!(matches!(err, ServiceSetError::Aliases(_)));
    }
}
