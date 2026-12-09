//! The config tools: the configs the app declares, what each resolves to in
//! an environment and where each value came from, the schema values are
//! checked against, and checking them — through the API's `Configs`
//! handlers, which the CLI's `encore config` calls too.
//!
//! `config_set` sets one value in one of a config's files, keeping the rest
//! of the file as it was, so an agent need not rewrite a file to change a
//! value; `config_validate` checks a value before anything is written.
//! `config_ask` has the developer give a value the agent chose the place of,
//! in a form (see [`apps`](super::apps)) that writes it with `config_set`.

use std::path::Path;

use encore_daemon_api as v3;
use serde_json::{Map, Value, json};

use super::{Tools, apps, flag, said, text};
use crate::daemon::api::configs::layer_of;
use crate::daemon::api::workspace_at;

impl Tools {
    fn config_workspace(&self) -> Result<buffa::MessageField<v3::WorkspaceRef>, String> {
        Ok(workspace_at(Path::new(&self.app_root()?)))
    }

    pub(super) async fn config_list(&self) -> Result<String, String> {
        let listed = self
            .api
            .configs_list(v3::ListConfigsRequest {
                workspace: self.config_workspace()?,
                ..Default::default()
            })
            .await
            .map_err(said)?;
        if listed.configs.is_empty() {
            return Ok("the app declares no configs\n".to_string());
        }
        let mut out = String::new();
        for summary in &listed.configs {
            let config = summary.config.as_option().cloned().unwrap_or_default();
            out.push_str(&format!(
                "{}  ({})  value for `encore run`: {}",
                key(&config),
                scope(&config),
                if summary.valid { "valid" } else { "INVALID" }
            ));
            match summary.files.as_slice() {
                [] => out.push_str("  · no files, defaults from code\n"),
                files => out.push_str(&format!("  · {}\n", files.join(" → "))),
            }
        }
        out.push_str(
            "\nA config's value is layered from <name>.config.toml (or .json), \
             <name>.<env-type>.config.toml, <name>.@<env-name>.config.toml and the developer's \
             own <name>.user.config.toml, beside the declaring service's encore.service.json (or \
             encore.app.json for a shared or global config). Use config_show for a value and where \
             it came from, config_schema for what a value may hold.\n",
        );
        Ok(out)
    }

    pub(super) async fn config_show(&self, args: &Map<String, Value>) -> Result<String, String> {
        let name = text(args, "name").ok_or("`name` is required: the config's name")?;
        let got = self
            .api
            .configs_get(v3::GetConfigRequest {
                workspace: self.config_workspace()?,
                config: config_ref(&name),
                environment: environment(args),
                ..Default::default()
            })
            .await
            .map_err(said)?;
        let config = got.config.as_option().cloned().unwrap_or_default();
        let env = got.environment.as_option().cloned().unwrap_or_default();
        let value: Value = serde_json::from_str(&got.value_json).unwrap_or(Value::Null);

        let mut out = format!(
            "{} ({}), for environment type {}{}{}: {}\n\n",
            key(&config),
            scope(&config),
            env.r#type,
            if env.name.is_empty() {
                String::new()
            } else {
                format!(" named {}", env.name)
            },
            if env.user_overrides == Some(true) {
                ", with the user overrides"
            } else {
                ""
            },
            if got.valid { "valid" } else { "INVALID" },
        );
        out.push_str(&serde_json::to_string_pretty(&value).unwrap_or_default());
        out.push_str("\n\nwhere each value came from:\n");
        for origin in &got.origins {
            let file = got
                .layers
                .get(origin.layer as usize)
                .map(|l| l.file.as_str())
                .unwrap_or("?");
            out.push_str(&format!(
                "  {}  {file}{}\n",
                origin.pointer,
                match origin.line {
                    0 => String::new(),
                    line => format!(":{line}"),
                }
            ));
        }
        if got.origins.is_empty() {
            out.push_str("  (no file sets a value)\n");
        }
        if !got.defaulted.is_empty() {
            out.push_str(&format!(
                "fields taking their default in code: {}\n",
                got.defaulted.join(", ")
            ));
        }
        for field in &config.secret_fields {
            out.push_str(&format!(
                "{} reads the secret {} ({}); config never sets it\n",
                field.pointer, field.secret, field.scope
            ));
        }
        if !got.diagnostics.is_empty() {
            out.push_str("\nproblems:\n");
            for d in &got.diagnostics {
                out.push_str(&format!("  {}\n", diagnostic(d)));
            }
        }
        Ok(out)
    }

    pub(super) async fn config_set(&self, args: &Map<String, Value>) -> Result<String, String> {
        let name = text(args, "name").ok_or("`name` is required: the config's name")?;
        let path = text(args, "path").ok_or("`path` is required: where the value goes")?;
        let layer = text(args, "layer").ok_or(
            "`layer` is required: \"base\" (every environment, committed), \"user\" (this \
             developer's own runs, gitignored), an environment type, or \"@<env-name>\"",
        )?;
        let remove = flag(args, "remove").unwrap_or(false);
        let value = match (args.get("value"), remove) {
            (_, true) => None,
            (Some(value), false) => Some(value.clone()),
            (None, false) => return Err("`value` is required, unless `remove` is true".to_string()),
        };
        let set = self
            .api
            .configs_set(v3::SetConfigValueRequest {
                workspace: self.config_workspace()?,
                config: config_ref(&name),
                layer: layer.clone(),
                path: path.clone(),
                value_json: value
                    .map(|v| serde_json::to_string(&v).unwrap_or_default())
                    .unwrap_or_default(),
                remove,
                ..Default::default()
            })
            .await
            .map_err(said)?;
        let mut out = match (remove, set.changed, set.file.is_empty()) {
            (true, _, true) => format!("no {layer} file to remove `{path}` from\n"),
            (true, false, _) => format!("{} has no `{path}`\n", set.file),
            (true, true, _) => format!("removed `{path}` from {}\n", set.file),
            (false, false, _) => format!("{} already had that value\n", set.file),
            (false, true, _) if set.created => {
                format!("set `{path}` in {} (a new file)\n", set.file)
            }
            (false, true, _) => format!("set `{path}` in {}\n", set.file),
        };
        if set.changed {
            out.push_str("A running `encore run` session has the new value without restarting.\n");
        }
        if !set.diagnostics.is_empty() {
            // The value form (apps/ask.html) looks for "still have problems".
            out.push_str("\nthe config's files still have problems:\n");
            for d in &set.diagnostics {
                out.push_str(&format!("  {}", diagnostic(d)));
                if !d.environments.is_empty() {
                    out.push_str(&format!(" [{}]", d.environments.join(", ")));
                }
                out.push('\n');
            }
        }
        Ok(out)
    }

    /// The `config_ask` tool's answer, and what its view shows: the value's
    /// place, the schema it is checked against there, and what it is now.
    pub(super) async fn config_ask(
        &self,
        args: &Map<String, Value>,
    ) -> (Result<String, String>, Option<Value>) {
        match self.config_asked(args).await {
            Ok((text, data)) => (Ok(text), Some(data)),
            Err(err) => (Err(err), None),
        }
    }

    async fn config_asked(&self, args: &Map<String, Value>) -> Result<(String, Value), String> {
        let name = text(args, "name").ok_or("`name` is required: the config's name")?;
        let layer = text(args, "layer").ok_or(
            "`layer` is required: \"base\" (every environment, committed), \"user\" (this \
             developer's own runs, gitignored), an environment type, or \"@<env-name>\"",
        )?;
        layer_of(&layer)?;
        let path = text(args, "path").ok_or("`path` is required: where the value goes")?;
        let tokens = encore_appconfig::files::edit::path(&path)?;
        let pointer = tokens
            .iter()
            .fold(String::new(), |p, t| encore_appconfig::pointer::push(&p, t));

        let got = self
            .api
            .configs_schema(v3::GetConfigSchemaRequest {
                workspace: self.config_workspace()?,
                config: config_ref(&name),
                ..Default::default()
            })
            .await
            .map_err(said)?;
        let config = got.config.as_option().cloned().unwrap_or_default();
        let schema: Value = serde_json::from_str(&got.json_schema).unwrap_or(Value::Null);
        // What it is now, where the layer applies; the layer's file, if it
        // has one.
        let current = self
            .api
            .configs_get(v3::GetConfigRequest {
                workspace: self.config_workspace()?,
                config: config_ref(&name),
                environment: layer_environment(&layer),
                ..Default::default()
            })
            .await
            .ok();
        let value: Option<Value> = current
            .as_ref()
            .and_then(|got| serde_json::from_str(&got.value_json).ok());

        let field = field_schema(&schema, &tokens, value.as_ref())
            .map_err(|err| format!("{}: {err}", key(&config)))?;
        if let Some(secret) = field.get(encore_appconfig::schema::SECRET_KEYWORD) {
            return Err(format!(
                "`{path}` of {} reads the secret {}, which config never sets: have the developer \
                 set the secret instead (secrets_list shows a form for it)",
                key(&config),
                secret.as_str().unwrap_or_default(),
            ));
        }

        let (mut now, mut from, mut file) = (Value::Null, Value::Null, Value::Null);
        if let Some(got) = &current {
            if let Some(value) = &value {
                now = value.pointer(&pointer).cloned().unwrap_or(Value::Null);
            }
            if let Some(origin) = origin_of(&got.origins, &pointer)
                && let Some(layer) = got.layers.get(origin.layer as usize)
            {
                from = json!(match origin.line {
                    0 => layer.file.clone(),
                    line => format!("{}:{line}", layer.file),
                });
            }
            if let Some(found) = got.layers.iter().find(|l| is_layer(l, &layer)) {
                file = json!(found.file);
            }
        }
        let data = json!({
            "view": "config",
            "config": name,
            "key": key(&config),
            "scope": scope(&config),
            "layer": layer,
            "file": file,
            "path": path,
            "pointer": pointer,
            "schema": field,
            "now": now,
            "from": from,
            "reason": text(args, "reason"),
        });
        let text = format!(
            "Asking the developer for `{path}` of {}, to go in its {layer} layer. {}",
            key(&config),
            super::env::ASKED.replace("{set}", "config_set"),
        );
        Ok((text, data))
    }

    pub(super) async fn config_schema(&self, args: &Map<String, Value>) -> Result<String, String> {
        let name = text(args, "name").ok_or("`name` is required: the config's name")?;
        let got = self
            .api
            .configs_schema(v3::GetConfigSchemaRequest {
                workspace: self.config_workspace()?,
                config: config_ref(&name),
                ..Default::default()
            })
            .await
            .map_err(said)?;
        let schema: Value = serde_json::from_str(&got.json_schema).unwrap_or(Value::Null);
        let config = got.config.as_option().cloned().unwrap_or_default();
        let mut out = format!(
            "The JSON Schema of {}'s value, derived from its declared type. Fields with \
             x-encore-secret read a secret and are never set in config; x-encore-format \
             \"duration\" is a string like \"30s\" or \"1h30m\".\n\n{}\n",
            key(&config),
            serde_json::to_string_pretty(&schema).unwrap_or_default()
        );
        if !config.schema_url.is_empty() {
            out.push_str(&format!(
                "\nAn editor checks the config's files against {} once a file names it \
                 (`encore config link` names it in every file).\n",
                config.schema_url
            ));
        }
        Ok(out)
    }

    pub(super) async fn config_validate(
        &self,
        args: &Map<String, Value>,
    ) -> Result<String, String> {
        if let Some(value) = args.get("value") {
            let name = text(args, "name")
                .ok_or("`name` is required with `value`: the config the value is for")?;
            let checked = self
                .api
                .configs_validate_value(v3::ValidateConfigValueRequest {
                    workspace: self.config_workspace()?,
                    config: config_ref(&name),
                    value_json: serde_json::to_string(value).unwrap_or_default(),
                    layer: flag(args, "layer").unwrap_or(false),
                    ..Default::default()
                })
                .await
                .map_err(said)?;
            if checked.valid {
                return Ok(format!("the value is valid for {name}\n"));
            }
            let mut out = format!("the value is not valid for {name}:\n");
            for err in &checked.errors {
                match err.pointer.as_str() {
                    "" => out.push_str(&format!("  {}\n", err.message)),
                    p => out.push_str(&format!("  {p}: {}\n", err.message)),
                }
            }
            return Ok(out);
        }

        let checked = self
            .api
            .configs_validate(v3::ValidateConfigsRequest {
                workspace: self.config_workspace()?,
                environment: environment(args),
                configs: text(args, "name")
                    .map(|n| config_ref(&n).as_option().cloned().unwrap_or_default())
                    .into_iter()
                    .collect(),
                ..Default::default()
            })
            .await
            .map_err(said)?;
        let mut out = format!("checked: {}\n", checked.checked.join(", "));
        for d in &checked.diagnostics {
            out.push_str(&diagnostic(d));
            if d.environments.len() < checked.checked.len() {
                out.push_str(&format!(" [{}]", d.environments.join(", ")));
            }
            out.push('\n');
        }
        out.push_str(if checked.valid {
            "every config value is valid\n"
        } else {
            "some config values are invalid\n"
        });
        Ok(out)
    }
}

fn config_ref(name: &str) -> buffa::MessageField<v3::ConfigRef> {
    buffa::MessageField::some(v3::ConfigRef {
        name: name.to_string(),
        ..Default::default()
    })
}

/// The environment `args` names; none when it names nothing, which the API
/// takes as `encore run`'s.
fn environment(args: &Map<String, Value>) -> buffa::MessageField<v3::ConfigEnvironment> {
    let (env_type, name, user) = (
        text(args, "env_type"),
        text(args, "env"),
        flag(args, "user_overrides"),
    );
    if env_type.is_none() && name.is_none() && user.is_none() {
        return buffa::MessageField::none();
    }
    buffa::MessageField::some(v3::ConfigEnvironment {
        r#type: env_type.unwrap_or_default(),
        name: name.unwrap_or_default(),
        user_overrides: user,
        ..Default::default()
    })
}

fn key(config: &v3::Config) -> String {
    match config.service.as_str() {
        "" => config.name.clone(),
        svc => format!("{svc}.{}", config.name),
    }
}

fn scope(config: &v3::Config) -> String {
    match config.scope.as_known() {
        Some(v3::ConfigScope::CONFIG_SCOPE_SERVICE) => format!("service {}'s own", config.service),
        Some(v3::ConfigScope::CONFIG_SCOPE_SHARED) => "shared".to_string(),
        Some(v3::ConfigScope::CONFIG_SCOPE_GLOBAL) => "global".to_string(),
        _ => "unknown scope".to_string(),
    }
}

fn diagnostic(d: &v3::ConfigDiagnostic) -> String {
    let level = if d.warning { "warning" } else { "error" };
    match (d.file.as_str(), d.line) {
        ("", _) => format!("{level}: {}", d.message),
        (file, 0) => format!("{level}: {file}: {}", d.message),
        (file, line) => format!("{level}: {file}:{line}:{}: {}", d.column, d.message),
    }
}

/// The environment a value in `layer` is seen in: `encore run`'s for the base
/// and user layers, else the overlay's own. A named environment is one the
/// app is deployed to, where the developer's own overrides never apply.
fn layer_environment(layer: &str) -> buffa::MessageField<v3::ConfigEnvironment> {
    let (r#type, name, user_overrides) = match layer {
        "base" | "user" => return buffa::MessageField::none(),
        layer => match layer.strip_prefix('@') {
            Some(name) => (String::new(), name.to_string(), Some(false)),
            None => (layer.to_string(), String::new(), None),
        },
    };
    buffa::MessageField::some(v3::ConfigEnvironment {
        r#type,
        name,
        user_overrides,
        ..Default::default()
    })
}

/// Which origin says where the value at `pointer` came from: its own, or
/// that of the nearest value holding it that has one, since an array is
/// recorded whole.
fn origin_of<'a>(
    origins: &'a [v3::ConfigValueOrigin],
    pointer: &str,
) -> Option<&'a v3::ConfigValueOrigin> {
    let mut at = Some(pointer);
    while let Some(pointer) = at {
        if let Some(origin) = origins.iter().find(|o| o.pointer == pointer) {
            return Some(origin);
        }
        at = encore_appconfig::pointer::parent(pointer);
    }
    None
}

/// Whether `found` is the file of `layer`.
fn is_layer(found: &v3::ConfigLayer, layer: &str) -> bool {
    use v3::ConfigLayerKind as Kind;
    match (found.kind.as_known(), layer) {
        (Some(Kind::CONFIG_LAYER_KIND_BASE), "base") => true,
        (Some(Kind::CONFIG_LAYER_KIND_USER), "user") => true,
        (Some(Kind::CONFIG_LAYER_KIND_ENV_NAME), layer) => {
            layer.strip_prefix('@') == Some(found.environment.as_str())
        }
        (Some(Kind::CONFIG_LAYER_KIND_ENV_TYPE), layer) => layer == found.environment,
        _ => false,
    }
}

/// The part of the config schema `schema` that the value at `path` is
/// checked against, its `$ref`s followed, with the description its field
/// has. A nullable value's is the non-null one's. Of a value that is one of
/// several shapes, it is the one `current`, the config's value now, has —
/// told apart by the fields each shape fixes with `const`, such as an enum's
/// tag — and a key that shape lacks is refused, since the value written
/// would not fit it; with no value now, it is the first shape with the key.
pub(super) fn field_schema(
    schema: &Value,
    path: &[String],
    current: Option<&Value>,
) -> Result<Value, String> {
    fn resolve_in<'a>(schema: &'a Value, mut node: &'a Value) -> Result<Value, String> {
        let mut description = node.get("description").cloned();
        for _ in 0..32 {
            if let Some(Value::String(target)) = node.get("$ref") {
                let found = target
                    .strip_prefix('#')
                    .and_then(|pointer| schema.pointer(pointer))
                    .ok_or_else(|| format!("the schema has no {target}"))?;
                node = found;
            } else if let Some(Value::Array(branches)) = node.get("anyOf") {
                let not_null: Vec<&Value> = branches
                    .iter()
                    .filter(|b| b.get("type") != Some(&json!("null")))
                    .collect();
                match not_null.as_slice() {
                    [only] => node = only,
                    _ => break,
                }
            } else {
                break;
            }
            description = description.or_else(|| node.get("description").cloned());
        }
        let mut out = node.clone();
        if let (Some(description), Value::Object(out)) = (description, &mut out) {
            out.insert("description".into(), description);
        }
        Ok(out)
    }
    let resolve = |node: &Value| resolve_in(schema, node);

    let mut node = resolve(schema)?;
    let mut at = String::new();
    // The value now at `at`, where there is one.
    let mut here = current;
    for token in path {
        if let Some(Value::Array(branches)) = node.get("oneOf") {
            let branches: Vec<Value> = branches.iter().map(resolve).collect::<Result<_, _>>()?;
            let tags = |branch: &Value| -> Vec<(String, Value)> {
                let Some(Value::Object(properties)) = branch.get("properties") else {
                    return Vec::new();
                };
                properties
                    .iter()
                    .filter_map(|(key, p)| Some((key.clone(), p.get("const")?.clone())))
                    .collect()
            };
            let chosen = here.filter(|h| h.is_object()).and_then(|here| {
                branches.iter().find(|branch| {
                    let tags = tags(branch);
                    !tags.is_empty() && tags.iter().all(|(key, value)| here.get(key) == Some(value))
                })
            });
            match chosen {
                Some(branch) if branch["properties"].get(token).is_none() => {
                    let place = if at.is_empty() {
                        "the config's value".to_string()
                    } else {
                        format!("`{at}`")
                    };
                    let tags: Vec<String> = tags(branch)
                        .iter()
                        .map(|(key, value)| format!("`{key}` = {value}"))
                        .collect();
                    return Err(format!(
                        "{place} is the shape with {} now, which has no `{token}`: change {} \
                         first, or set the whole of {place}",
                        tags.join(", "),
                        if tags.len() == 1 { "that" } else { "those" },
                    ));
                }
                Some(branch) => node = branch.clone(),
                None => {
                    if let Some(branch) = branches
                        .into_iter()
                        .find(|b| b["properties"].get(token).is_some())
                    {
                        node = branch;
                    }
                }
            }
        }
        here = here.and_then(|h| match h {
            Value::Array(items) => items.get(token.parse::<usize>().ok()?),
            h => h.get(token),
        });
        let next = match node.get("type").and_then(Value::as_str) {
            Some("array") if token.parse::<usize>().is_ok() => node.get("items"),
            Some("object") => node
                .get("properties")
                .and_then(|p| p.get(token))
                .or_else(|| node.get("additionalProperties").filter(|a| a.is_object())),
            _ => None,
        };
        let shown = if token.parse::<usize>().is_ok() {
            format!("{at}[{token}]")
        } else if at.is_empty() {
            token.clone()
        } else {
            format!("{at}.{token}")
        };
        node = match next {
            Some(next) => resolve(next)?,
            None => return Err(format!("the config has no `{shown}`")),
        };
        at = shown;
    }
    Ok(node)
}

/// The environment arguments the reading tools share.
fn environment_properties() -> Value {
    json!({
        "env_type": { "type": "string", "enum": ["local", "test", "development", "preview", "production"], "description": "The environment type. Left out: local, what `encore run` uses." },
        "env": { "type": "string", "description": "The environment's name, whose <name>.@<env>.config.* overlays apply." },
        "user_overrides": { "type": "boolean", "description": "Whether the developer's own <name>.user.config.* files apply. Left out: for local only, as on `encore run`." }
    })
}

/// The config tools, as `tools/list` describes them.
pub(super) fn tools() -> Vec<Value> {
    let mut show = environment_properties();
    show["name"] = json!({ "type": "string", "description": "The config's name, or <service>.<name> for a service's own config." });
    let mut validate = environment_properties();
    validate["name"] = json!({ "type": "string", "description": "Check only this config (<name> or <service>.<name>). Required with `value`." });
    validate["value"] = json!({ "description": "A value to check for the config `name`, as JSON, instead of the files. Check a value before writing it to a file." });
    validate["layer"] = json!({ "type": "boolean", "description": "With `value`: check it as an overlay, which may leave out required fields, rather than as the whole value." });
    vec![
        json!({
            "name": "config_list",
            "description": "The configs the app declares (typed values its services read, with values in <name>.config.toml or .json files), who each belongs to, whether its value for `encore run` is valid, and the files it comes from.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "config_show",
            "description": "Show a config's effective value in an environment by merging layers from lowest to highest (base, env-type overlay, env-name overlay, user override). Reports the source file and line for each value, any fields using code defaults, and any validation errors. Running `encore run` sessions pick up config edits without restarting.",
            "inputSchema": { "type": "object", "properties": show, "required": ["name"], "additionalProperties": false },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "config_schema",
            "description": "The JSON Schema a config's values are checked against, derived from the type the config is declared with in code. Read it before writing a config file.",
            "inputSchema": {
                "type": "object",
                "properties": { "name": { "type": "string", "description": "The config's name, or <service>.<name> for a service's own config." } },
                "required": ["name"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "config_set",
            "description": "Set or remove a single value in a config file while preserving comments, formatting, and key order. Creates the file if missing, and validates the value against the config schema before writing. Choose the layer carefully: \"user\" affects only local `encore run` (gitignored, never used in tests or deploys); \"base\" sets the committed default for all environments; an environment type (e.g. \"production\") or \"@<env-name>\" edits that overlay. Running `encore run` sessions pick up changes without restarting.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "The config's name, or <service>.<name> for a service's own config." },
                    "layer": { "type": "string", "description": "Which file: \"base\", \"user\", an environment type (local, test, development, preview, production), or \"@<env-name>\"." },
                    "path": { "type": "string", "description": "Where the value goes: \"max_items\", \"promo.code\", \"rules[0].id\" (an index one past the end appends), or a JSON pointer." },
                    "value": { "description": "The value, as JSON. Its type must be what config_schema says." },
                    "remove": { "type": "boolean", "description": "Remove the value instead, so a lower layer's, or its default in code, applies." }
                },
                "required": ["name", "layer", "path"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "config_ask",
            "description": "Ask the developer for one config value, rather than asking in the conversation: a host that shows MCP Apps shows a form for it, with the field's type, docs and current value, which writes the value with config_set itself. You choose the config, the layer and the path, as for config_set; the developer gives the value. Use it when the value is the developer's to decide or to know: a limit, an account id, a URL.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "The config's name, or <service>.<name> for a service's own config." },
                    "layer": { "type": "string", "description": "Which file: \"base\", \"user\", an environment type (local, test, development, preview, production), or \"@<env-name>\"." },
                    "path": { "type": "string", "description": "Where the value goes: \"max_items\", \"promo.code\", \"rules[0].id\", or a JSON pointer." },
                    "reason": { "type": "string", "description": "What the value is for, in a sentence the developer reads above the field: where to find it, what it changes." }
                },
                "required": ["name", "layer", "path"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
            "_meta": apps::tool_meta(apps::ASK),
        }),
        json!({
            "name": "config_validate",
            "description": "Validate the app's config files and report any errors with file:line locations. If no environment is specified, validates all environment types and all `@<name>` overlays across every environment type they can apply to. Pass `value` to validate a single candidate value without writing it.",
            "inputSchema": { "type": "object", "properties": validate, "additionalProperties": false },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_array_elements_origin_is_its_arrays() {
        let origin = |pointer: &str, line: u32| v3::ConfigValueOrigin {
            pointer: pointer.to_string(),
            line,
            ..Default::default()
        };
        let origins = [origin("/max_items", 1), origin("/rules", 3)];
        assert_eq!(origin_of(&origins, "/rules/0/id").unwrap().line, 3);
        assert_eq!(origin_of(&origins, "/rules").unwrap().line, 3);
        assert_eq!(origin_of(&origins, "/max_items").unwrap().line, 1);
        assert!(origin_of(&origins, "/promo/code").is_none());
    }
}
