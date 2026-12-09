//! The `encore settings` command suite: inspect and edit the settings files
//! that customize how the Encore tooling behaves, mirroring `jj config`.
//!
//! (Not to be confused with an application's own per-service configuration —
//! that is a separate concept, exposed to app code rather than managed here.)
//!
//! These commands operate purely on local files, resolved from the current
//! working directory and environment — so, like `jj config`, they run in the
//! CLI rather than going through the daemon (which is a background process and
//! would not share this terminal's cwd, environment, or `edit` session).
//!
//! Encore has two file-backed settings levels:
//! - `--user`: the platform user settings (`<config_dir>/encore/settings.toml`
//!   and its `settings.d/*.toml` drop-ins), or whatever `$ENCORE_SETTINGS`
//!   points at.
//! - `--app`: the application's `<app-root>/.encore/settings.toml`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, anyhow, bail};
use clap::{Args, Subcommand};
use toml_edit::{Decor, DocumentMut, Item, Value};

use encore_lib::settings::{
    ResolvedSettings, SettingsEnv, SettingsFile, SettingsGetError, SettingsLayer,
    SettingsNamePathBuf, SettingsSource,
};

/// `encore settings <SUBCOMMAND>`.
#[derive(Subcommand)]
pub(crate) enum SettingsCommands {
    /// Print the path to a settings file
    ///
    /// The file at the printed path may not exist yet. For `--user`, this is
    /// the file written by `set` and `edit`; for `--app`, it is
    /// `<app-root>/.encore/settings.toml`. Use `encore settings edit` to open
    /// it.
    #[command(visible_alias = "p")]
    Path(LevelArgs),

    /// Get a setting value
    #[command(visible_alias = "g")]
    Get(GetArgs),

    /// List settings
    #[command(alias = "ls", visible_alias = "l")]
    List(ListArgs),

    /// Set a setting value
    #[command(visible_alias = "s")]
    Set(SetArgs),

    /// Unset a setting
    #[command(visible_alias = "u")]
    Unset(UnsetArgs),

    /// Open a settings file in your editor
    #[command(visible_alias = "e")]
    Edit(LevelArgs),
}

/// Selects which settings file a command targets. Exactly one is required.
#[derive(Args, Clone, Copy)]
#[group(required = true, multiple = false)]
pub(crate) struct LevelArgs {
    /// Target user-level settings
    #[arg(long)]
    user: bool,
    /// Target app-level settings
    #[arg(long)]
    app: bool,
}

impl LevelArgs {
    fn level(self) -> Level {
        // clap's `required = true, multiple = false` guarantees exactly one.
        if self.user { Level::User } else { Level::App }
    }
}

/// Optionally restricts a listing to a single settings level.
#[derive(Args, Clone, Copy)]
#[group(multiple = false)]
pub(crate) struct LevelFilter {
    /// Only list user-level settings
    #[arg(long)]
    user: bool,
    /// Only list app-level settings
    #[arg(long)]
    app: bool,
}

impl LevelFilter {
    fn level(self) -> Option<Level> {
        if self.user {
            Some(Level::User)
        } else if self.app {
            Some(Level::App)
        } else {
            None
        }
    }
}

#[derive(Args)]
pub(crate) struct GetArgs {
    /// Setting name to read (for example, `run.dashboard.browser`)
    name: String,
}

#[derive(Args)]
pub(crate) struct ListArgs {
    /// Only list settings at or under this key (for example, `run`)
    name: Option<String>,
    #[command(flatten)]
    level: LevelFilter,
}

#[derive(Args)]
pub(crate) struct SetArgs {
    #[command(flatten)]
    level: LevelArgs,
    /// Setting name to set (for example, `run.dashboard.browser`)
    name: String,
    /// Value to set (parsed as TOML when valid, otherwise stored as a string)
    value: String,
}

#[derive(Args)]
pub(crate) struct UnsetArgs {
    #[command(flatten)]
    level: LevelArgs,
    /// Setting name to unset (for example, `run.dashboard.browser`)
    name: String,
}

/// A file-backed settings level.
#[derive(Clone, Copy)]
enum Level {
    User,
    App,
}

impl Level {
    fn source(self) -> SettingsSource {
        match self {
            Level::User => SettingsSource::User,
            Level::App => SettingsSource::App,
        }
    }
}

/// Entry point for `encore settings`.
pub(crate) fn run(cmd: SettingsCommands) -> anyhow::Result<()> {
    match cmd {
        SettingsCommands::Path(args) => path(args.level()),
        SettingsCommands::Get(args) => get(&args.name),
        SettingsCommands::List(args) => list(args.name.as_deref(), args.level.level()),
        SettingsCommands::Set(args) => set(args.level.level(), &args.name, &args.value),
        SettingsCommands::Unset(args) => unset(args.level.level(), &args.name),
        SettingsCommands::Edit(args) => edit(args.level()),
    }
}

// ---- path -----------------------------------------------------------------

fn path(level: Level) -> anyhow::Result<()> {
    println!("{}", level_path(level)?.display());
    Ok(())
}

/// The settings file a command targets for `level`. Creates nothing — the path
/// may not exist yet. For the user level this is the canonical file `set`/`edit`
/// write to; for the app level it is `<app-root>/.encore/settings.toml` (which
/// requires being inside an application).
fn level_path(level: Level) -> anyhow::Result<PathBuf> {
    match level {
        Level::User => SettingsEnv::from_environment()
            .new_user_settings_path()
            .ok_or_else(|| anyhow!("could not determine the user settings directory")),
        Level::App => {
            let app_root = crate::find_app_root().context("locate the Encore application")?;
            let mut env = SettingsEnv::from_environment();
            env.with_app(&app_root);
            Ok(env
                .app_settings_path()
                .expect("app settings path is set after with_app")
                .to_path_buf())
        }
    }
}

// ---- get ------------------------------------------------------------------

fn get(name: &str) -> anyhow::Result<()> {
    let settings = merged_settings()?;
    let value = settings.stack().get_value(name).map_err(|err| match err {
        SettingsGetError::NotFound { .. } => anyhow!("setting `{name}` is not defined"),
        other => anyhow::Error::new(other),
    })?;
    if value.is_inline_table() {
        bail!("setting `{name}` is a table, not a single value; use `encore settings list {name}`");
    }
    // A string prints unquoted (it is a plain value to the caller); every other
    // kind prints as its TOML literal (numbers bare, arrays bracketed, etc.).
    match value.as_str() {
        Some(text) => println!("{text}"),
        None => println!("{}", value_repr(&value)),
    }
    Ok(())
}

// ---- list -----------------------------------------------------------------

fn list(prefix: Option<&str>, level: Option<Level>) -> anyhow::Result<()> {
    let layers = list_layers(level)?;
    // Flatten each layer low → high priority so a higher layer's value wins; a
    // BTreeMap keeps the output sorted by name.
    let mut flat: BTreeMap<String, String> = BTreeMap::new();
    for layer in &layers {
        flatten_item("", layer.data.as_item(), &mut flat);
    }
    for (name, value) in &flat {
        if matches_prefix(name, prefix) {
            println!("{name} = {value}");
        }
    }
    Ok(())
}

/// The settings layers to list for an optional level filter: user files, the app
/// file, or both (the merged file-backed settings). Built-in defaults are
/// deliberately excluded — `list` reports what is *set in files*.
fn list_layers(level: Option<Level>) -> anyhow::Result<Vec<SettingsLayer>> {
    let app_root = app_root_for(level, crate::find_app_root())?;

    let mut env = SettingsEnv::from_environment();
    if let Some(app_root) = &app_root {
        env.with_app(app_root);
    }

    let mut layers = Vec::new();
    if matches!(level, None | Some(Level::User)) {
        for path in env.existing_user_settings_paths() {
            layers.push(
                SettingsLayer::load_from_file(SettingsSource::User, path.clone())
                    .with_context(|| format!("read {}", path.display()))?,
            );
        }
    }
    if matches!(level, None | Some(Level::App))
        && let Some(path) = env.app_settings_path()
        && path.is_file()
    {
        layers.push(
            SettingsLayer::load_from_file(SettingsSource::App, path.to_path_buf())
                .with_context(|| format!("read {}", path.display()))?,
        );
    }
    Ok(layers)
}

// ---- set / unset ----------------------------------------------------------

fn set(level: Level, name: &str, value: &str) -> anyhow::Result<()> {
    let path = level_path(level)?;
    let name = parse_name(name)?;
    let mut file =
        SettingsFile::load_or_empty(level.source(), path).context("load settings file")?;
    file.set_value(&name, parse_value(value))
        .with_context(|| format!("set {name}"))?;
    file.save().context("save settings file")?;
    Ok(())
}

fn unset(level: Level, name: &str) -> anyhow::Result<()> {
    let path = level_path(level)?;
    let name = parse_name(name)?;
    let mut file =
        SettingsFile::load_or_empty(level.source(), path).context("load settings file")?;
    if file.delete_value(&name).is_none() {
        bail!("setting `{name}` is not set in this file");
    }
    file.save().context("save settings file")?;
    Ok(())
}

// ---- edit -----------------------------------------------------------------

fn edit(level: Level) -> anyhow::Result<()> {
    let path = level_path(level)?;
    // Ensure the file (and its parent directory) exists, so the editor has
    // something to open and can save in place.
    if !path.exists() {
        SettingsFile::load_or_empty(level.source(), path.clone())
            .context("prepare settings file")?
            .save()
            .context("create settings file")?;
    }

    let editor = resolve_editor();
    let mut parts = editor.split_whitespace();
    let program = parts
        .next()
        .ok_or_else(|| anyhow!("no editor configured; set ui.editor, $VISUAL, or $EDITOR"))?;
    let status = Command::new(program)
        .args(parts)
        .arg(&path)
        .status()
        .with_context(|| format!("launch editor `{editor}`"))?;
    if !status.success() {
        bail!("editor `{editor}` exited with a non-zero status");
    }
    Ok(())
}

/// Resolves the editor to launch: the `ui.editor` setting, else `$VISUAL`,
/// else `$EDITOR`, else `vi`.
fn resolve_editor() -> String {
    if let Ok(settings) = merged_settings()
        && let Ok(editor) = settings.get::<String>("ui.editor")
        && !editor.is_empty()
    {
        return editor;
    }
    for var in ["VISUAL", "EDITOR"] {
        if let Ok(value) = std::env::var(var)
            && !value.is_empty()
        {
            return value;
        }
    }
    "vi".to_string()
}

// ---- helpers --------------------------------------------------------------

/// The effective settings (built-in defaults plus user and, when inside
/// one, app settings) used for read commands.
fn merged_settings() -> anyhow::Result<ResolvedSettings> {
    match crate::find_app_root() {
        Ok(app_root) => ResolvedSettings::for_app(&app_root).context("load settings"),
        Err(_) => ResolvedSettings::for_user().context("load settings"),
    }
}

/// The app root to layer over, given what the lookup found.
///
/// `Ok(None)` means "no app, and that is fine" — the user's own settings are the
/// answer. An error is only an error when the app level was asked for by name.
///
/// Split from [`list_layers`] so the decision is a pure function of its inputs:
/// testing it through the real lookup would mean changing the process's working
/// directory, which is shared state in a parallel test binary.
///
/// The lookup's error is passed through rather than replaced. It is the typed
/// `RootError`, and that is what carries the hint naming `encore app init`; a
/// message written here would be a third wording of the same failure, arriving
/// without the way out attached.
fn app_root_for(
    level: Option<Level>,
    found: anyhow::Result<PathBuf>,
) -> anyhow::Result<Option<PathBuf>> {
    match found {
        Ok(root) => Ok(Some(root)),
        Err(err) if matches!(level, Some(Level::App)) => Err(err),
        Err(_) => Ok(None),
    }
}

fn parse_name(name: &str) -> anyhow::Result<SettingsNamePathBuf> {
    let parsed: SettingsNamePathBuf = name
        .parse()
        .map_err(|e| anyhow!("invalid setting name `{name}`: {e}"))?;
    if parsed.is_root() {
        bail!("a setting name is required");
    }
    Ok(parsed)
}

/// Parses a user-supplied value: a valid TOML literal (`42`, `true`, `"x"`,
/// `[1, 2]`) keeps its type; anything else is taken as a plain string.
fn parse_value(input: &str) -> Value {
    let probe = format!("__encore__ = {input}");
    if let Ok(doc) = probe.parse::<DocumentMut>()
        && let Some(value) = doc.get("__encore__").and_then(Item::as_value)
    {
        let mut value = value.clone();
        // Drop the decor the probe's ` = ` left behind so the value writes
        // cleanly into its real key.
        *value.decor_mut() = Decor::default();
        return value;
    }
    Value::from(input.to_string())
}

/// Renders a TOML value as it would appear in a file (strings quoted, scalars
/// bare), trimming the surrounding whitespace `toml_edit` keeps as decor.
fn value_repr(value: &Value) -> String {
    value.to_string().trim().to_string()
}

/// Recursively flattens a TOML item into `dotted.name = value` entries.
fn flatten_item(prefix: &str, item: &Item, out: &mut BTreeMap<String, String>) {
    match item {
        Item::Table(table) => {
            for (key, child) in table.iter() {
                flatten_item(&join_key(prefix, key), child, out);
            }
        }
        Item::Value(value) => flatten_value(prefix, value, out),
        Item::ArrayOfTables(_) => {
            out.insert(prefix.to_string(), item.to_string().trim().to_string());
        }
        Item::None => {}
    }
}

fn flatten_value(prefix: &str, value: &Value, out: &mut BTreeMap<String, String>) {
    match value {
        Value::InlineTable(table) => {
            for (key, child) in table.iter() {
                flatten_value(&join_key(prefix, key), child, out);
            }
        }
        scalar => {
            out.insert(prefix.to_string(), value_repr(scalar));
        }
    }
}

/// Appends `key` to a dotted `prefix`, quoting the key if it is not a bare
/// identifier (so a key with dots stays a single component).
fn join_key(prefix: &str, key: &str) -> String {
    let bare = !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    let key = if bare {
        key.to_string()
    } else {
        format!("{key:?}")
    };
    if prefix.is_empty() {
        key
    } else {
        format!("{prefix}.{key}")
    }
}

/// Whether `name` is the prefix itself or sits under it (`run` matches `run` and
/// `run.dashboard.browser`, but not `running`).
fn matches_prefix(name: &str, prefix: Option<&str>) -> bool {
    match prefix {
        None => true,
        Some(prefix) => name == prefix || name.starts_with(&format!("{prefix}.")),
    }
}

#[cfg(test)]
mod tests {
    /// The lookup failure, as `find_app_root` would produce it.
    fn no_app_here() -> anyhow::Error {
        encore_lib::paths::RootError::NoEncoreApp {
            start: "/somewhere".to_string(),
        }
        .into()
    }

    /// Asking for the app level outside an app must fail with the hint naming
    /// the way in, not with a message of its own.
    ///
    /// Regression: this discarded the typed error with `.ok()` and then
    /// `bail!`ed a third wording of "no encore.app.json", which arrived with no hint.
    #[test]
    fn the_app_level_outside_an_app_says_how_to_make_one() {
        let err = super::app_root_for(Some(super::Level::App), Err(no_app_here()))
            .expect_err("outside an app, --app has nothing to list");

        let rendered = crate::report::render_anyhow(&err);
        assert!(
            rendered.contains("hint: run `encore app init`"),
            "got {rendered:?}"
        );
    }

    #[test]
    fn no_app_is_not_a_failure_unless_the_app_level_was_asked_for() {
        // `encore settings list` outside an app lists the user's files, which is
        // a useful answer rather than an error.
        assert_eq!(super::app_root_for(None, Err(no_app_here())).unwrap(), None);
        assert_eq!(
            super::app_root_for(Some(super::Level::User), Err(no_app_here())).unwrap(),
            None
        );
    }

    #[test]
    fn an_app_root_is_used_at_every_level() {
        let root = PathBuf::from("/app");
        for level in [None, Some(super::Level::User), Some(super::Level::App)] {
            assert_eq!(
                super::app_root_for(level, Ok(root.clone())).unwrap(),
                Some(root.clone())
            );
        }
    }
    use super::*;

    fn flatten(toml: &str) -> BTreeMap<String, String> {
        let doc: DocumentMut = toml.parse().unwrap();
        let mut out = BTreeMap::new();
        flatten_item("", doc.as_item(), &mut out);
        out
    }

    #[test]
    fn parses_typed_values() {
        // `toml_edit::Value` has no PartialEq, so compare the rendered literal.
        assert_eq!(value_repr(&parse_value("42")), "42");
        assert_eq!(value_repr(&parse_value("true")), "true");
        assert_eq!(value_repr(&parse_value("3.5")), "3.5");
        assert_eq!(parse_value("\"quoted\"").as_str(), Some("quoted"));
    }

    #[test]
    fn parses_bare_words_as_strings() {
        // Not valid TOML literals, so they fall back to plain strings.
        assert_eq!(parse_value("auto").as_str(), Some("auto"));
        assert_eq!(
            parse_value("users | billing").as_str(),
            Some("users | billing")
        );
    }

    #[test]
    fn parsed_value_has_no_leading_decor() {
        // The value writes cleanly (no stray space from the probe's ` = `).
        assert_eq!(parse_value("never").to_string(), "\"never\"");
        assert_eq!(parse_value("8080").to_string(), "8080");
    }

    #[test]
    fn flattens_nested_tables_and_inline_tables() {
        // `ports` is a top-level inline table; the `[...]` headers come after it
        // so they don't capture it.
        let flat = flatten(
            "ports = { http = 80, https = 443 }\n\
             [run.dashboard]\nbrowser = \"auto\"\n\
             [svcset-aliases]\ncritical = \"users | billing\"\n",
        );
        assert_eq!(flat["run.dashboard.browser"], "\"auto\"");
        assert_eq!(flat["svcset-aliases.critical"], "\"users | billing\"");
        assert_eq!(flat["ports.http"], "80");
        assert_eq!(flat["ports.https"], "443");
    }

    #[test]
    fn quotes_non_identifier_keys() {
        let flat = flatten("tools.\"my.tool\".path = \"/bin\"\n");
        assert_eq!(flat["tools.\"my.tool\".path"], "\"/bin\"");
    }

    #[test]
    fn prefix_matching_is_segment_aware() {
        assert!(matches_prefix("run.dashboard.browser", Some("run")));
        assert!(matches_prefix("run", Some("run")));
        assert!(!matches_prefix("running", Some("run")));
        assert!(matches_prefix("anything", None));
    }

    #[test]
    fn value_repr_trims_decor() {
        let doc: DocumentMut = "x = \"hi\"".parse().unwrap();
        let value = doc.get("x").unwrap().as_value().unwrap();
        assert_eq!(value_repr(value), "\"hi\"");
    }
}
