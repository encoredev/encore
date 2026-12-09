//! The environment variable tools: setting a variable in one of the app's
//! `.env` files, and asking the developer for one's value (ADR 0012).
//!
//! The `.env` and `.env.local` at the app root set variables for every
//! service, those beside a service's `encore.service.json` for that service;
//! `.env.local` is the developer's own, over `.env`. A value is written as it
//! is, nothing in it substituted ([`encore_lib::dotenv::set`]), and the rest
//! of the file is kept as it was.

use std::path::{Path, PathBuf};

use encore_lib::dotenv::{self, FILES};
use serde_json::{Map, Value, json};

use super::{Tools, apps, text};
use crate::daemon::api::configs::write_config_file;

/// Where a variable goes: which file, of which directory.
struct Target {
    name: String,
    /// The service whose directory the file is in; `None` for the app root.
    service: Option<String>,
    /// The file, absolute.
    path: PathBuf,
    /// The file, relative to the app root, as it is shown.
    shown: String,
}

impl Tools {
    /// The variable and file `args` name.
    async fn env_target(&self, args: &Map<String, Value>) -> Result<Target, String> {
        let name = text(args, "name").ok_or("`name` is required: the variable's name")?;
        if !dotenv::is_name(&name) {
            return Err(format!(
                "`{name}` is not a variable name: letters, digits, `_` and `.`, starting with \
                 a letter or `_`"
            ));
        }
        if encore_runtimecfg::env_vars::is_reserved(&name) {
            return Err(format!(
                "Encore sets {name} for the app's processes itself: no service is given a value \
                 an .env file sets for it"
            ));
        }
        let file = text(args, "file").ok_or(
            "`file` is required: \".env\" (committed, shared with the team) or \".env.local\" \
             (this developer's own, usually gitignored)",
        )?;
        if !FILES.contains(&file.as_str()) {
            return Err(format!(
                "`file` is {file:?}: it is \".env\" or \".env.local\""
            ));
        }
        let app_root = self.app_root()?;
        let root = Path::new(&app_root);
        let service = text(args, "service");
        let dir = match &service {
            None => root.to_path_buf(),
            Some(service) => {
                let meta = crate::daemon::app_meta(&self.daemon.workspaces, root)
                    .await
                    .map_err(|status| status.message().to_string())?;
                let dirs = crate::daemon::config::service_dirs(&meta);
                let found = dirs
                    .iter()
                    .find(|dir| &dir.name == service)
                    .ok_or_else(|| {
                        let names: Vec<&str> = dirs.iter().map(|dir| dir.name.as_str()).collect();
                        format!(
                            "the app has no service {service}; its services are {}",
                            if names.is_empty() {
                                "none".to_string()
                            } else {
                                names.join(", ")
                            }
                        )
                    })?;
                root.join(&found.dir)
            }
        };
        let path = dir.join(&file);
        let shown = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        Ok(Target {
            name,
            service,
            path,
            shown,
        })
    }

    pub(super) async fn env_set(&self, args: &Map<String, Value>) -> Result<String, String> {
        let target = self.env_target(args).await?;
        let value = match args.get("value") {
            Some(Value::String(value)) => value.clone(),
            _ => return Err("`value` is required: the variable's value, as a string".to_string()),
        };
        let root = PathBuf::from(self.app_root()?);
        let (existed, replaced, changed) = edit_dotenv(&root, &target, &value)?;
        if changed {
            self.daemon
                .workspaces
                .wrote(&root, vec![target.path.clone()])
                .await;
        }
        Ok(format!(
            "{} {} in {}{}, for {}. A service reads its environment when it starts: one already \
             running is stale until it restarts, which `call` does first.\n",
            if replaced { "replaced" } else { "set" },
            target.name,
            target.shown,
            if existed { "" } else { " (a new file)" },
            match &target.service {
                Some(service) => format!("service {service}"),
                None => "every service".to_string(),
            },
        ))
    }

    /// The `env_ask` tool's answer, and what its view shows: the variable,
    /// the file it goes in, and whether a file sets it already. Never a
    /// value.
    pub(super) async fn env_ask(
        &self,
        args: &Map<String, Value>,
    ) -> (Result<String, String>, Option<Value>) {
        match self.env_asked(args).await {
            Ok((text, data)) => (Ok(text), Some(data)),
            Err(err) => (Err(err), None),
        }
    }

    async fn env_asked(&self, args: &Map<String, Value>) -> Result<(String, Value), String> {
        let target = self.env_target(args).await?;
        let root = PathBuf::from(self.app_root()?);
        let here = std::fs::read_to_string(&target.path)
            .ok()
            .and_then(|source| dotenv::parse(&source, &dotenv::Scope::EMPTY).ok())
            .is_some_and(|entries| entries.iter().any(|(key, _)| key == &target.name));
        // What the service, or every service, is given now, by any file.
        let read = encore_parser::dotenv::read(&root);
        let given = encore_parser::dotenv::environment(&read.vars, target.service.as_deref())
            .contains_key(&target.name);
        let data = json!({
            "view": "env",
            "name": target.name,
            "file": target.shown,
            "local": target.path.file_name().is_some_and(|name| name == ".env.local"),
            "service": target.service,
            "here": here,
            "elsewhere": given && !here,
            "reason": text(args, "reason"),
        });
        let text = format!(
            "Asking the developer for the value of {}, to go in {}. {}",
            target.name,
            target.shown,
            ASKED.replace("{set}", "env_set"),
        );
        Ok((text, data))
    }
}

/// Sets the variable `target` names to `value` in its file, as
/// [`dotenv::set`] edits it: whether the file was there, whether it set the
/// variable already, and whether anything changed. One edit at a time, so
/// that two calls at once (an agent's parallel tool calls) do not each write
/// the file as it was before the other's edit.
fn edit_dotenv(root: &Path, target: &Target, value: &str) -> Result<(bool, bool, bool), String> {
    static EDITING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _editing = EDITING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (source, existed) = match std::fs::read_to_string(&target.path) {
        Ok(source) => (source, true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (String::new(), false),
        Err(err) => return Err(format!("read {}: {err}", target.shown)),
    };
    let (edited, replaced) = dotenv::set(&source, &target.name, value)
        .map_err(|err| format!("{}: {err}", target.shown))?;
    let changed = edited != source || !existed;
    if changed {
        write_config_file(root, &target.path, &edited)
            .map_err(|err| format!("write {}: {err}", target.shown))?;
    }
    Ok((existed, replaced, changed))
}

/// What an ask tool's text says of the form, for the agent: `{set}` is the
/// tool that sets the value without one.
pub(super) const ASKED: &str = "Hosts that support MCP Apps display a form for the \
    developer, write the value directly, and post the result back in the conversation. End your \
    turn and wait for that confirmation instead of continuing. If the host does not support MCP \
    Apps, ask the developer for the value in the conversation and set it with {set}.\n";

/// The arguments that say which variable, in which file.
fn target_properties() -> Map<String, Value> {
    let properties = json!({
        "name": { "type": "string", "description": "The variable's name." },
        "file": { "type": "string", "enum": FILES, "description": "Which file: \".env\", committed and shared with the team, or \".env.local\", this developer's own (usually gitignored), over .env. Choose deliberately: anything credential-like belongs in .env.local, or better in a secret." },
        "service": { "type": "string", "description": "The service whose directory the file is in, for a variable only that service is given. Left out: the app root's, for every service." }
    });
    match properties {
        Value::Object(properties) => properties,
        _ => unreachable!("an object"),
    }
}

/// The environment variable tools, as `tools/list` describes them.
pub(super) fn tools() -> Vec<Value> {
    let mut set = target_properties();
    set.insert(
        "value".into(),
        json!({ "type": "string", "description": "Its value, as it is: nothing in it is substituted." }),
    );
    let mut ask = target_properties();
    ask.insert(
        "reason".into(),
        json!({ "type": "string", "description": "What the value is for, in a sentence the developer reads above the field: where to find it, what it changes." }),
    );
    vec![
        json!({
            "name": "env_set",
            "description": "Set an environment variable in an `.env` file (either at the app root for all services, or inside a specific service directory). Preserves the rest of the file, replaces any existing entry for that variable, and writes the literal value with quoting as needed (no variable expansion). Running services pick up the change on restart (triggered automatically by the next `call`). Prefer secrets (`secrets_list`) for credentials.",
            "inputSchema": { "type": "object", "properties": set, "required": ["name", "file", "value"], "additionalProperties": false },
            "annotations": { "readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "env_ask",
            "description": "Prompt the developer for an environment variable value using an MCP App form instead of asking in chat. You specify the variable name and target `.env` file; the form writes the value directly so it never passes through the conversation. Use this for developer-specific values like account IDs or local paths.",
            "inputSchema": { "type": "object", "properties": ask, "required": ["name", "file"], "additionalProperties": false },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
            "_meta": apps::tool_meta(apps::ASK),
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variables_set_at_once_are_all_kept() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join(".env.local");
        let threads = 16;
        let start = std::sync::Barrier::new(threads);
        std::thread::scope(|scope| {
            for i in 0..threads {
                let (root, path, start) = (&root, &path, &start);
                scope.spawn(move || {
                    let target = Target {
                        name: format!("PAR_{i}"),
                        service: None,
                        path: path.clone(),
                        shown: ".env.local".to_string(),
                    };
                    start.wait();
                    edit_dotenv(root, &target, "x").unwrap();
                });
            }
        });
        let written = std::fs::read_to_string(&path).unwrap();
        for i in 0..threads {
            assert!(written.contains(&format!("PAR_{i}=x\n")), "{written}");
        }
    }
}
