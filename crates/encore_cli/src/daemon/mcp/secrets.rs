//! The secret tools: which of the app's secrets have a value for local
//! development, and setting one on this machine.
//!
//! A value comes from one of two places: Encore Cloud's values for local
//! development, shared by the team, or this machine's user secrets, in
//! `secrets.user.toml`, which override them. No value is ever shown, only
//! where one is.

use std::path::Path;

use encore_lib::metapb::Secret;
use encore_lib::metapb::secret::Scope as Declared;
use encore_lib::secrets_user;
use encore_platform::secret_values::Reason;
use serde_json::{Map, Value, json};

use super::{Tools, text};
use crate::daemon::secrets::{cloud_app_id, scope_to_set, set_user, sources};

impl Tools {
    /// The secrets the app's source declares, by name.
    async fn declared_secrets(&self, root: &Path) -> Result<Vec<Secret>, String> {
        let app = crate::daemon::app_meta(&self.daemon.workspaces, root)
            .await
            .map_err(|status| status.message().to_string())?;
        let mut declared: Vec<_> = app
            .data
            .resources
            .map(|resources| resources.secrets.into_values().collect())
            .unwrap_or_default();
        declared.sort_by(|a: &Secret, b| a.name.cmp(&b.name));
        Ok(declared)
    }

    pub(super) async fn secrets_list(&self) -> Result<String, String> {
        self.secrets_list_with_data().await.0
    }

    /// The `secrets_list` tool's answer, as text and as what its view shows
    /// (see [`apps`](super::apps)): each secret, who reads it, and where its
    /// value comes from. Never the value.
    pub(super) async fn secrets_list_with_data(&self) -> (Result<String, String>, Option<Value>) {
        match self.secrets_listed().await {
            Ok((text, data)) => (Ok(text), Some(data)),
            Err(err) => (Err(err), None),
        }
    }

    async fn secrets_listed(&self) -> Result<(String, Value), String> {
        let app_root = self.app_root()?;
        let root = Path::new(&app_root);
        let declared = self.declared_secrets(root).await?;
        if declared.is_empty() {
            let data = json!({ "view": "secrets", "secrets": [], "note": null });
            return Ok(("the app declares no secrets\n".to_string(), data));
        }

        let user = secrets_user::load(root).map_err(|err| err.to_string())?;
        // Encore Cloud's, fetched as a starting run fetches them.
        let app_id = cloud_app_id(root);
        let fetched = self.daemon.secrets.prime(&app_id, Reason::Starting).await;
        let cloud = self.daemon.secrets.cloud_values(&app_id);

        let mut out = String::new();
        let mut listed = Vec::new();
        for (secret, source) in declared.iter().zip(sources(&declared, &user, &cloud)) {
            let scope = match &secret.scope {
                Some(Declared::Local(service)) => format!("service {}", service.service),
                Some(Declared::Global(_)) => "every service".to_string(),
                _ => "shared".to_string(),
            };
            let (here, in_cloud) = (source.user, source.cloud);
            let status = match (here, in_cloud, source.optional) {
                (true, true, _) => "set locally (overriding the Encore Platform)".to_string(),
                (true, false, _) => "set on this machine".to_string(),
                (false, true, _) => "from the Encore Platform".to_string(),
                (false, false, true) => match &source.required_in {
                    Some(req) => format!("not set (optional; required in {req})"),
                    None => "not set (optional)".to_string(),
                },
                (false, false, false) => "NOT SET".to_string(),
            };
            out.push_str(&format!("{}  ({scope})  {status}\n", secret.name));
            listed.push(json!({
                "name": secret.name,
                "service": source.service,
                "here": here,
                "cloud": in_cloud,
                "optional": source.optional,
                "required_in": source.required_in,
            }));
        }
        let note = fetched.err().and_then(|missed| missed.warning());
        if let Some(warning) = &note {
            out.push_str(&format!("\nnote: {warning}\n"));
        }
        let data = json!({ "view": "secrets", "secrets": listed, "note": note });
        Ok((out, data))
    }

    pub(super) async fn secrets_set(&self, args: &Map<String, Value>) -> Result<String, String> {
        let name = text(args, "name").ok_or("`name` is required: the secret's name")?;
        let value = match args.get("value") {
            Some(Value::String(value)) => value.clone(),
            _ => return Err("`value` is required: the secret's value, as a string".to_string()),
        };
        let app_root = self.app_root()?;
        let root = Path::new(&app_root);
        let declared = self.declared_secrets(root).await?;
        let scope = scope_to_set(&declared, &name, text(args, "service"))?;
        let (replaced, _) = set_user(root, &scope, &name, &value)?;
        Ok(format!(
            "{} {name} ({scope}) locally in {}. Running services pick up the new value after \
             restarting.\n",
            if replaced { "Updated" } else { "Set" },
            secrets_user::FILE,
        ))
    }
}

/// The secret tools, as `tools/list` describes them.
pub(super) fn tools() -> Vec<Value> {
    vec![
        json!({
            "name": "secrets_list",
            "description": "List the app's declared secrets and where each local development \
                value comes from (local override in `secrets.user.toml`, the Encore Platform, or unset). \
                Secret values are never exposed. Hosts supporting MCP Apps also show a form so \
                the developer can enter values without sharing them in chat; prefer this over \
                asking for secrets directly.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
            "_meta": super::apps::tool_meta(super::apps::SECRETS),
        }),
        json!({
            "name": "secrets_set",
            "description": "Set a local development secret in `secrets.user.toml`, overriding \
                any value from the Encore Platform on this machine. Running services pick up the new \
                value after restarting.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "The secret's name." },
                    "value": { "type": "string", "description": "Its value." },
                    "service": { "type": "string", "description": "Which service's value, for a secret more than one service declares for itself. Otherwise it may be left out: the value goes where the secret's declaration says." }
                },
                "required": ["name", "value"]
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": true, "openWorldHint": false },
        }),
    ]
}
