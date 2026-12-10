//! `encore config`: the app's config values — what each config resolves to in
//! an environment and where each value came from, the schema values are
//! checked against, and checking them. Every subcommand is a client of the
//! daemon's `Configs` service.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use clap::{Args, Subcommand};
use console::style;
use encore_daemon_api as v3;
use serde_json::Value;

use crate::{daemon_api, find_app_root, print_table, runtime, said, workspace};

#[derive(Subcommand)]
pub enum ConfigCommands {
    /// List declared configs
    ///
    /// Lists all configs declared by the app and whether each config's local
    /// value for `encore run` is valid.
    #[command(alias = "ls")]
    List {
        /// Print the list as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show the resolved value of a config
    ///
    /// Displays a config's merged value for an environment along with the
    /// file and line where each field was set.
    Show {
        /// Config name (or `<service>.<name>` for a service-scoped config)
        name: String,
        #[command(flatten)]
        env: EnvArgs,
        /// Print the response as JSON
        #[arg(long)]
        json: bool,
    },
    /// Print the JSON Schema for a config
    ///
    /// Prints the JSON Schema derived from the config's declared type.
    Schema {
        /// Config name (or `<service>.<name>` for a service-scoped config)
        name: String,
        /// Print the daemon URL serving this config's schema instead of the schema itself
        #[arg(long)]
        url: bool,
    },
    /// Set a config value
    ///
    /// Updates a single field in one of a config's files while preserving the
    /// rest of the file. Validates the new value against the config's schema
    /// before writing.
    ///
    /// Writes to the gitignored user override (`<name>.user.config.toml`) by
    /// default, which applies only to your local `encore run`. Specify another
    /// layer to edit shared config files. Running apps pick up changes
    /// without restarting.
    Set {
        /// Config name (or `<service>.<name>` for a service-scoped config)
        name: String,
        /// Field path to set (for example, `max_items`, `promo.code`, `rules[0].id`)
        path: String,
        /// Value to set (parsed as JSON when valid, otherwise stored as a string)
        value: String,
        /// Store the value as a string even if it parses as JSON
        #[arg(long)]
        string: bool,
        #[command(flatten)]
        layer: LayerArgs,
    },
    /// Remove a config value
    ///
    /// Removes a field from one of a config's files so it falls back to a
    /// lower layer or its default in code. Targets the user override by
    /// default.
    Unset {
        /// Config name (or `<service>.<name>` for a service-scoped config)
        name: String,
        /// Field path to remove (for example, `max_items`, `promo.code`, `rules[0].id`)
        path: String,
        #[command(flatten)]
        layer: LayerArgs,
    },
    /// Link config files to their JSON Schemas
    ///
    /// Adds schema references to config files so editors can validate and
    /// autocomplete fields (`#:schema` in TOML, `"$schema"` in JSON). The
    /// schemas are served locally by the Encore daemon over HTTP.
    ///
    /// Re-run after adding new config files. Files that already declare a
    /// schema are left unchanged.
    Link {
        /// Configs whose files to link (defaults to all configs)
        names: Vec<String>,
        /// Report which files would change without modifying them, exiting non-zero if any would
        #[arg(long)]
        check: bool,
    },
    /// Check config files
    ///
    /// Validates the app's config files and exits non-zero if any value is
    /// invalid.
    ///
    /// Without `--env-type` or `--env`, checks every environment type and every
    /// named environment that has an `@<name>` overlay. With `--value-file`,
    /// validates that standalone file against a single config instead.
    #[command(alias = "validate")]
    Check {
        /// Configs to check (defaults to all configs)
        names: Vec<String>,
        #[command(flatten)]
        env: EnvArgs,
        /// Check a standalone TOML or JSON file against the single named config
        #[arg(long, value_name = "PATH")]
        value_file: Option<PathBuf>,
        /// With --value-file, validate as a partial overlay (required fields may be omitted)
        #[arg(long, requires = "value_file")]
        layer: bool,
        /// Print the result as JSON
        #[arg(long)]
        json: bool,
    },
}

/// Which of a config's files to write. The user override when none is named.
#[derive(Args, Default)]
#[group(multiple = false)]
pub struct LayerArgs {
    /// Edit the base config file (`<name>.config.toml`), which applies to all environments
    #[arg(long)]
    base: bool,
    /// Edit an environment-type overlay (`<name>.<type>.config.toml`)
    #[arg(long, value_name = "TYPE")]
    env_type: Option<String>,
    /// Edit a named-environment overlay (`<name>.@<env>.config.toml`)
    #[arg(long, value_name = "NAME")]
    env: Option<String>,
    /// Edit the user override file (`<name>.user.config.toml`, default)
    #[arg(long)]
    user: bool,
}

impl LayerArgs {
    fn layer(&self) -> String {
        match (self.base, &self.env_type, &self.env) {
            (true, _, _) => "base".to_string(),
            (_, Some(t), _) => t.clone(),
            (_, _, Some(n)) => format!("@{n}"),
            _ => "user".to_string(),
        }
    }
}

/// Which environment to resolve for.
#[derive(Args, Default)]
pub struct EnvArgs {
    /// Environment type: local (used by `encore run`), test, development, preview, or production
    #[arg(long, value_name = "TYPE")]
    env_type: Option<String>,
    /// Environment name whose `@<name>` overlays apply
    #[arg(long, value_name = "NAME")]
    env: Option<String>,
    /// Include user overrides (`<name>.user.config.*`; included by default only for `local`)
    #[arg(long, overrides_with = "no_user")]
    user: bool,
    /// Exclude user overrides
    #[arg(long)]
    no_user: bool,
}

impl EnvArgs {
    fn given(&self) -> bool {
        self.env_type.is_some() || self.env.is_some() || self.user || self.no_user
    }

    fn message(&self) -> buffa::MessageField<v3::ConfigEnvironment> {
        if !self.given() {
            return buffa::MessageField::none();
        }
        buffa::MessageField::some(v3::ConfigEnvironment {
            r#type: self.env_type.clone().unwrap_or_default(),
            name: self.env.clone().unwrap_or_default(),
            user_overrides: match (self.user, self.no_user) {
                (true, _) => Some(true),
                (_, true) => Some(false),
                _ => None,
            },
            ..Default::default()
        })
    }
}

fn config_ref(name: &str) -> buffa::MessageField<v3::ConfigRef> {
    buffa::MessageField::some(v3::ConfigRef {
        name: name.to_string(),
        ..Default::default()
    })
}

pub fn run(cmd: ConfigCommands) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let configs = &api.configs;
        let ws = || workspace(&app_root, None);
        match cmd {
            ConfigCommands::List { json } => {
                let listed = configs
                    .list(v3::ListConfigsRequest {
                        workspace: ws(),
                        ..Default::default()
                    })
                    .await
                    .map_err(said)?
                    .into_owned();
                if json {
                    println!("{}", serde_json::to_string_pretty(&listed)?);
                    return Ok(());
                }
                if listed.configs.is_empty() {
                    println!("the app declares no configs");
                    return Ok(());
                }
                let rows = listed
                    .configs
                    .iter()
                    .map(|summary| {
                        let config = summary.config.as_option().cloned().unwrap_or_default();
                        let files = match summary.files.as_slice() {
                            [] => "-".to_string(),
                            files => files.join(", "),
                        };
                        vec![
                            key(&config),
                            scope(&config),
                            if summary.valid { "valid" } else { "INVALID" }.to_string(),
                            files,
                        ]
                    })
                    .collect();
                print_table(&["CONFIG", "SCOPE", "LOCAL VALUE", "FILES"], rows);
                Ok(())
            }
            ConfigCommands::Show { name, env, json } => {
                let got = configs
                    .get(v3::GetConfigRequest {
                        workspace: ws(),
                        config: config_ref(&name),
                        environment: env.message(),
                        ..Default::default()
                    })
                    .await
                    .map_err(said)?
                    .into_owned();
                if json {
                    println!("{}", serde_json::to_string_pretty(&show_json(&got)?)?);
                } else {
                    print!("{}", render_show(&got)?);
                }
                if !got.valid {
                    std::process::exit(1);
                }
                Ok(())
            }
            ConfigCommands::Schema { name, url } => {
                let got = configs
                    .schema(v3::GetConfigSchemaRequest {
                        workspace: ws(),
                        config: config_ref(&name),
                        ..Default::default()
                    })
                    .await
                    .map_err(said)?
                    .into_owned();
                if url {
                    let config = got.config.as_option().cloned().unwrap_or_default();
                    if config.schema_url.is_empty() {
                        bail!("the Encore daemon is not serving HTTP, so schemas are unavailable");
                    }
                    println!("{}", config.schema_url);
                    return Ok(());
                }
                let schema: Value =
                    serde_json::from_str(&got.json_schema).context("the schema is not JSON")?;
                println!("{}", serde_json::to_string_pretty(&schema)?);
                Ok(())
            }
            ConfigCommands::Set {
                name,
                path,
                value,
                string,
                layer,
            } => {
                let value_json = match serde_json::from_str::<Value>(&value) {
                    Ok(json) if !string => serde_json::to_string(&json)?,
                    _ => serde_json::to_string(&value)?,
                };
                let set = configs
                    .set(v3::SetConfigValueRequest {
                        workspace: ws(),
                        config: config_ref(&name),
                        layer: layer.layer(),
                        path: path.clone(),
                        value_json,
                        ..Default::default()
                    })
                    .await
                    .map_err(said)?
                    .into_owned();
                print!("{}", render_set(&set, &path, &layer.layer(), false));
                Ok(())
            }
            ConfigCommands::Unset { name, path, layer } => {
                let set = configs
                    .set(v3::SetConfigValueRequest {
                        workspace: ws(),
                        config: config_ref(&name),
                        layer: layer.layer(),
                        path: path.clone(),
                        remove: true,
                        ..Default::default()
                    })
                    .await
                    .map_err(said)?
                    .into_owned();
                print!("{}", render_set(&set, &path, &layer.layer(), true));
                Ok(())
            }
            ConfigCommands::Link { names, check } => {
                let linked = configs
                    .link(v3::LinkConfigFilesRequest {
                        workspace: ws(),
                        configs: names
                            .iter()
                            .map(|n| config_ref(n).as_option().cloned().unwrap_or_default())
                            .collect(),
                        check,
                        ..Default::default()
                    })
                    .await
                    .map_err(said)?
                    .into_owned();
                print!("{}", render_link(&linked, check));
                if check && linked.files.iter().any(|f| f.changed) {
                    std::process::exit(1);
                }
                Ok(())
            }
            ConfigCommands::Check {
                names,
                env,
                value_file,
                layer,
                json,
            } => {
                if let Some(path) = value_file {
                    let [name] = names.as_slice() else {
                        bail!("--value-file validates a single config; specify exactly one config name");
                    };
                    if env.given() {
                        bail!("--value-file validates a standalone file and cannot be combined with environment flags");
                    }
                    let value = read_value(&path)?;
                    let checked = configs
                        .validate_value(v3::ValidateConfigValueRequest {
                            workspace: ws(),
                            config: config_ref(name),
                            value_json: serde_json::to_string(&value)?,
                            layer,
                            ..Default::default()
                        })
                        .await
                        .map_err(said)?
                        .into_owned();
                    if json {
                        println!("{}", serde_json::to_string_pretty(&checked)?);
                    } else {
                        print!("{}", render_value_check(&path, name, &checked));
                    }
                    if !checked.valid {
                        std::process::exit(1);
                    }
                    return Ok(());
                }

                let checked = configs
                    .validate(v3::ValidateConfigsRequest {
                        workspace: ws(),
                        environment: env.message(),
                        configs: names
                            .iter()
                            .map(|n| config_ref(n).as_option().cloned().unwrap_or_default())
                            .collect(),
                        ..Default::default()
                    })
                    .await
                    .map_err(said)?
                    .into_owned();
                if json {
                    println!("{}", serde_json::to_string_pretty(&checked)?);
                } else {
                    print!("{}", render_validation(&checked));
                }
                if !checked.valid {
                    std::process::exit(1);
                }
                Ok(())
            }
        }
    })
}

/// A config's key: `<service>.<name>` for a service's own, else its name.
fn key(config: &v3::Config) -> String {
    match config.service.as_str() {
        "" => config.name.clone(),
        svc => format!("{svc}.{}", config.name),
    }
}

fn scope(config: &v3::Config) -> String {
    match config.scope.as_known() {
        Some(v3::ConfigScope::CONFIG_SCOPE_SERVICE) => format!("service {}", config.service),
        Some(v3::ConfigScope::CONFIG_SCOPE_SHARED) => "shared".to_string(),
        Some(v3::ConfigScope::CONFIG_SCOPE_GLOBAL) => "global".to_string(),
        _ => "-".to_string(),
    }
}

/// Reads a file of any config format as a JSON value.
fn read_value(path: &Path) -> anyhow::Result<Value> {
    let format = path
        .extension()
        .and_then(|e| e.to_str())
        .and_then(encore_appconfig::files::Format::from_extension)
        .with_context(|| format!("{}: expected a .toml or .json file", path.display()))?;
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    encore_appconfig::files::parse(format, &text)
        .map(|parsed| parsed.value)
        .map_err(|err| match err.position {
            Some(p) => anyhow::anyhow!(
                "{}:{}:{}: {}",
                path.display(),
                p.line,
                p.column,
                err.message
            ),
            None => anyhow::anyhow!("{}: {}", path.display(), err.message),
        })
}

/// `encore config show --json`: the response, with its value as JSON rather
/// than JSON text.
fn show_json(got: &v3::GetConfigResponse) -> anyhow::Result<Value> {
    let mut out = serde_json::to_value(got)?;
    if let Value::Object(map) = &mut out {
        map.remove("valueJson");
        map.insert("value".into(), serde_json::from_str(&got.value_json)?);
    }
    Ok(out)
}

fn diagnostic_line(d: &v3::ConfigDiagnostic) -> String {
    let level = if d.warning {
        style("warning").yellow().bold()
    } else {
        style("error").red().bold()
    };
    let at = match (d.file.as_str(), d.line) {
        ("", _) => String::new(),
        (file, 0) => format!("{file}: "),
        (file, line) => format!("{file}:{line}:{}: ", d.column),
    };
    format!("{level}: {at}{}", d.message)
}

/// `encore config show`: the config, the environment, the value with where
/// each part of it came from, and what is wrong with it.
fn render_show(got: &v3::GetConfigResponse) -> anyhow::Result<String> {
    let config = got.config.as_option().cloned().unwrap_or_default();
    let env = got.environment.as_option().cloned().unwrap_or_default();
    let mut out = String::new();

    let mut env_line = env.r#type.clone();
    if !env.name.is_empty() {
        env_line.push_str(&format!(" @{}", env.name));
    }
    if env.user_overrides == Some(true) {
        env_line.push_str(", with user overrides");
    }
    out.push_str(&format!(
        "{} {}\n{}\n",
        style(key(&config)).bold(),
        style(format!("({})", scope(&config))).dim(),
        style(format!("environment: {env_line}")).dim(),
    ));
    if !config.doc.is_empty() {
        for line in config.doc.lines() {
            out.push_str(&format!("{}\n", style(format!("  {line}")).dim()));
        }
    }
    out.push('\n');

    let value: Value = serde_json::from_str(&got.value_json)?;
    let origins: BTreeMap<&str, String> = got
        .origins
        .iter()
        .map(|o| {
            let file = got
                .layers
                .get(o.layer as usize)
                .map(|l| l.file.as_str())
                .unwrap_or("?");
            let at = match o.line {
                0 => file.to_string(),
                line => format!("{file}:{line}"),
            };
            (o.pointer.as_str(), at)
        })
        .collect();
    let mut lines = Vec::new();
    annotate(&value, "", 0, None, true, &origins, &mut lines);
    let width = lines
        .iter()
        .filter(|(_, note)| note.is_some())
        .map(|(text, _)| console::measure_text_width(text))
        .max()
        .unwrap_or(0)
        .min(60);
    for (text, note) in lines {
        match note {
            Some(note) => {
                let pad = width.saturating_sub(console::measure_text_width(&text));
                out.push_str(&format!(
                    "{text}{}  {}\n",
                    " ".repeat(pad),
                    style(format!("← {note}")).dim()
                ));
            }
            None => out.push_str(&format!("{text}\n")),
        }
    }

    if !config.secret_fields.is_empty() || !got.defaulted.is_empty() {
        out.push('\n');
    }
    for field in &config.secret_fields {
        out.push_str(&format!(
            "{} reads the secret {} ({})\n",
            encore_appconfig::pointer::display(&field.pointer),
            style(&field.secret).bold(),
            field.scope
        ));
    }
    if !got.defaulted.is_empty() {
        let fields: Vec<String> = got.defaulted.iter().map(|f| format!("`{f}`")).collect();
        out.push_str(&format!("defaults from code: {}\n", fields.join(", ")));
    }

    out.push('\n');
    match got.layers.as_slice() {
        [] => out.push_str(&format!(
            "{}\n",
            style("no config files set a value; all fields use their defaults in code").dim()
        )),
        layers => {
            let files: Vec<&str> = layers.iter().map(|l| l.file.as_str()).collect();
            out.push_str(&format!(
                "{}\n",
                style(format!("files, lowest first: {}", files.join(" → "))).dim()
            ));
        }
    }
    if !got.diagnostics.is_empty() {
        out.push('\n');
        for d in &got.diagnostics {
            out.push_str(&diagnostic_line(d));
            out.push('\n');
        }
    }
    Ok(out)
}

/// Lays `value` out as indented JSON, one line per member or element, each
/// line that holds a value its origin names given a note.
fn annotate(
    value: &Value,
    at: &str,
    depth: usize,
    key: Option<&str>,
    last: bool,
    origins: &BTreeMap<&str, String>,
    out: &mut Vec<(String, Option<String>)>,
) {
    let indent = "  ".repeat(depth);
    let prefix = match key {
        Some(k) => format!("{indent}{}: ", serde_json::to_string(k).unwrap_or_default()),
        None => indent.clone(),
    };
    let comma = if last { "" } else { "," };
    let inline = match value {
        Value::Object(map) => map.is_empty(),
        Value::Array(items) => items.iter().all(|i| !i.is_object() && !i.is_array()),
        _ => true,
    };
    if inline {
        let json = |v: &Value| serde_json::to_string(v).unwrap_or_default();
        let text = match value {
            Value::Array(items) => {
                format!(
                    "[{}]",
                    items.iter().map(json).collect::<Vec<_>>().join(", ")
                )
            }
            other => json(other),
        };
        out.push((format!("{prefix}{text}{comma}"), origins.get(at).cloned()));
        return;
    }
    match value {
        Value::Object(map) => {
            out.push((format!("{prefix}{{"), None));
            let n = map.len();
            for (i, (k, v)) in map.iter().enumerate() {
                let here = encore_appconfig::pointer::push(at, k);
                annotate(v, &here, depth + 1, Some(k), i + 1 == n, origins, out);
            }
            out.push((format!("{indent}}}{comma}"), None));
        }
        Value::Array(items) => {
            // An array is set whole by one layer: the note goes on its start.
            out.push((format!("{prefix}["), origins.get(at).cloned()));
            let n = items.len();
            for (i, v) in items.iter().enumerate() {
                let here = encore_appconfig::pointer::push_index(at, i);
                annotate(v, &here, depth + 1, None, i + 1 == n, origins, out);
            }
            out.push((format!("{indent}]{comma}"), None));
        }
        _ => unreachable!("scalars are inline"),
    }
}

/// `encore config check`.
fn render_validation(checked: &v3::ValidateConfigsResponse) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{}\n",
        style(format!("checked: {}", checked.checked.join(", "))).dim()
    ));
    let all = checked.checked.len();
    for d in &checked.diagnostics {
        out.push_str(&diagnostic_line(d));
        // Saying which environments matters only when it's not all of them.
        if !d.environments.is_empty() && d.environments.len() < all {
            out.push_str(&format!(
                " {}",
                style(format!("[{}]", d.environments.join(", "))).dim()
            ));
        }
        out.push('\n');
    }
    let errors = checked.diagnostics.iter().filter(|d| !d.warning).count();
    let warnings = checked.diagnostics.len() - errors;
    out.push_str(&match (errors, warnings) {
        (0, 0) => format!("{}\n", style("all config values are valid").green()),
        (0, w) => format!(
            "all config values are valid, with {w} warning{}\n",
            plural(w)
        ),
        (e, _) => format!(
            "{}\n",
            style(format!("{e} error{}", plural(e))).red().bold()
        ),
    });
    out
}

/// `encore config set` and `unset`.
fn render_set(set: &v3::SetConfigValueResponse, path: &str, layer: &str, removed: bool) -> String {
    let mut out = String::new();
    let what = match (removed, set.changed, set.file.is_empty()) {
        (true, _, true) => format!("no file exists in that layer; nothing to remove for `{path}`"),
        (true, false, _) => format!("{} does not set `{path}`", set.file),
        (true, true, _) => format!("removed `{path}` from {}", set.file),
        (false, false, _) => format!("{} already sets `{path}` to that value", set.file),
        (false, true, _) if set.created => format!("set `{path}` in {} (created)", set.file),
        (false, true, _) => format!("set `{path}` in {}", set.file),
    };
    out.push_str(&what);
    if layer == "user" && set.changed {
        out.push_str(&format!(
            " {}",
            style("(user override: applies to your local `encore run` only)").dim()
        ));
    }
    out.push('\n');
    for d in &set.diagnostics {
        out.push_str(&diagnostic_line(d));
        if !d.environments.is_empty() {
            out.push_str(&format!(
                " {}",
                style(format!("[{}]", d.environments.join(", "))).dim()
            ));
        }
        out.push('\n');
    }
    out
}

/// `encore config link`.
fn render_link(linked: &v3::LinkConfigFilesResponse, check: bool) -> String {
    if linked.files.is_empty() {
        return "no config files found to link\n".to_string();
    }
    let mut out = String::new();
    for file in &linked.files {
        if !file.not_linked.is_empty() {
            out.push_str(&format!(
                "{}  {} {}\n",
                style("not linked").yellow(),
                file.file,
                style(format!("({})", file.not_linked)).dim()
            ));
            continue;
        }
        let what = match (file.changed, check) {
            (true, true) => style("would link").yellow().to_string(),
            (true, false) => style("linked").green().to_string(),
            (false, _) => style("already linked").dim().to_string(),
        };
        out.push_str(&format!("{what}  {}\n", file.file));
    }
    let changed = linked.files.iter().filter(|f| f.changed).count();
    if changed > 0 && !check {
        out.push_str(&format!(
            "{}\n",
            style(
                "Editors fetch schemas from the Encore daemon, which must be running to validate \
                 these files."
            )
            .dim()
        ));
    }
    out
}

/// `encore config check --value-file`.
fn render_value_check(
    path: &Path,
    name: &str,
    checked: &v3::ValidateConfigValueResponse,
) -> String {
    if checked.valid {
        return format!(
            "{}\n",
            style(format!("{} is a valid value for {name}", path.display())).green()
        );
    }
    let mut out = String::new();
    for err in &checked.errors {
        let at = match err.pointer.as_str() {
            "" => String::new(),
            p => format!("{}: ", encore_appconfig::pointer::display(p)),
        };
        out.push_str(&format!(
            "{}: {}: {at}{}\n",
            style("error").red().bold(),
            path.display(),
            err.message
        ));
    }
    out
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(s: &str) -> String {
        console::strip_ansi_codes(s).into_owned()
    }

    #[test]
    fn show_notes_where_each_value_came_from() {
        let got = v3::GetConfigResponse {
            config: v3::Config {
                name: "checkout".into(),
                service: "shop".into(),
                scope: v3::ConfigScope::CONFIG_SCOPE_SERVICE.into(),
                secret_fields: vec![v3::ConfigSecretField {
                    pointer: "/stripe_key".into(),
                    secret: "StripeKey".into(),
                    scope: "shared".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }
            .into(),
            environment: v3::ConfigEnvironment {
                r#type: "local".into(),
                name: "local".into(),
                user_overrides: Some(true),
                ..Default::default()
            }
            .into(),
            value_json: r#"{"currencies":["USD","EUR"],"max_items":5,"promo":{"code":"A"}}"#.into(),
            valid: true,
            layers: vec![
                v3::ConfigLayer {
                    file: "shop/checkout.config.toml".into(),
                    ..Default::default()
                },
                v3::ConfigLayer {
                    file: "shop/checkout.user.config.toml".into(),
                    ..Default::default()
                },
            ],
            origins: vec![
                v3::ConfigValueOrigin {
                    pointer: "/currencies".into(),
                    layer: 0,
                    line: 2,
                    ..Default::default()
                },
                v3::ConfigValueOrigin {
                    pointer: "/max_items".into(),
                    layer: 1,
                    line: 1,
                    ..Default::default()
                },
                v3::ConfigValueOrigin {
                    pointer: "/promo/code".into(),
                    layer: 0,
                    line: 4,
                    ..Default::default()
                },
            ],
            defaulted: vec!["timeout".into()],
            ..Default::default()
        };
        let shown = plain(&render_show(&got).unwrap());
        assert_eq!(
            shown,
            "\
shop.checkout (service shop)
environment: local @local, with user overrides

{
  \"currencies\": [\"USD\", \"EUR\"],  ← shop/checkout.config.toml:2
  \"max_items\": 5,                ← shop/checkout.user.config.toml:1
  \"promo\": {
    \"code\": \"A\"                  ← shop/checkout.config.toml:4
  }
}

`stripe_key` reads the secret StripeKey (shared)
defaults from code: `timeout`

files, lowest first: shop/checkout.config.toml → shop/checkout.user.config.toml
"
        );
    }

    #[test]
    fn validation_names_environments_only_when_not_all() {
        let checked = v3::ValidateConfigsResponse {
            valid: false,
            checked: vec!["local".into(), "production".into()],
            diagnostics: vec![
                v3::ConfigDiagnostic {
                    message: "`max_items`: must be at least 1".into(),
                    file: "shop/checkout.production.config.toml".into(),
                    line: 1,
                    column: 1,
                    environments: vec!["production".into()],
                    ..Default::default()
                },
                v3::ConfigDiagnostic {
                    warning: true,
                    message: "no config named `chekout` is declared here; did you mean `checkout`?"
                        .into(),
                    file: "shop/chekout.config.toml".into(),
                    environments: vec!["local".into(), "production".into()],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert_eq!(
            plain(&render_validation(&checked)),
            "\
checked: local, production
error: shop/checkout.production.config.toml:1:1: `max_items`: must be at least 1 [production]
warning: shop/chekout.config.toml: no config named `chekout` is declared here; did you mean `checkout`?
1 error
"
        );
    }
}
