//! The service tools: the app's services, and adding one from a template.
//!
//! The same as `encore service list` and `encore service new`, through
//! [`crate::service::catalog`]: templates are searched by description or
//! listed by category (the picker's sections, as text), and written into the
//! app the same way the CLI writes them.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use encore_lib::metapb;
use encore_platform::secret_values::Reason;

use super::{Tools, pretty, text};
use crate::daemon::secrets::{cloud_app_id, sources};
use crate::service::catalog::{self, Category, Finder};
use crate::service::setup::{self, Sdk};

impl Tools {
    /// The app's services as of its latest parse.
    pub(super) async fn services_list(&self) -> Result<String, String> {
        let app_root = PathBuf::from(self.app_root()?);
        let app = crate::daemon::app_meta(&self.daemon.workspaces, &app_root)
            .await
            .map_err(|status| status.message().to_string())?;
        let services = crate::service::listed(&app.data, &app.repo, &app_root);
        if services.is_empty() {
            return Ok("the app has no services; add one with `service_create`\n".to_string());
        }
        Ok(pretty(&json!(services)))
    }

    /// Templates for a new service: the best matches for `query`, or every
    /// template by category.
    pub(super) async fn service_templates(
        &self,
        args: &Map<String, Value>,
    ) -> Result<String, String> {
        let category = match text(args, "category") {
            Some(name) => Some(parse_category(&name)?),
            None => None,
        };
        let (query, truncated) = catalog::normalize_query(&text(args, "query").unwrap_or_default());
        let finder = Finder::connect(text(args, "lang"))
            .await
            .map_err(|err| format!("{err:#}"))?;
        let templates = finder
            .search(&query, category)
            .await
            .map_err(|err| format!("{err:#}"))?;

        let mut out = String::new();
        if truncated {
            out.push_str("(only the first 100 characters of `query` were used)\n");
        }
        if query.is_empty() {
            out.push_str(&catalog::render_plain(&catalog::only(
                catalog::sections(&templates),
                category,
            )));
        } else if templates.is_empty() {
            out.push_str(&format!(
                "no templates match {query:?}; call `service_templates` without `query` to list \
                 all templates by category\n"
            ));
            return Ok(out);
        } else {
            out.push_str(&format!("templates matching {query:?}, best first:\n"));
            out.push_str(&catalog::render_matches(&templates));
            out.push('\n');
        }
        out.push_str(
            "Create a service with `service_create`, passing the template ID as `template`.\n",
        );
        Ok(out)
    }

    /// Writes a template into the app as a new service, installs its
    /// dependencies, and says what it adds: its infrastructure, and the
    /// secrets to set.
    pub(super) async fn service_create(&self, args: &Map<String, Value>) -> Result<String, String> {
        let mut noted = crate::service::Noted {
            picked_by: Some("template"),
            ..Default::default()
        };
        let result = self.create_service(args, &mut noted).await;
        crate::telemetry::send("service.create", noted.properties("mcp"));
        result
    }

    /// [`service_create`](Self::service_create), noting in `noted` what the
    /// `service.create` event says about it.
    async fn create_service(
        &self,
        args: &Map<String, Value>,
        noted: &mut crate::service::Noted,
    ) -> Result<String, String> {
        let app_root = PathBuf::from(self.app_root()?);
        let name = text(args, "name").ok_or("`name` is required: the new service's name")?;
        let template = text(args, "template")
            .ok_or("`template` is required: pass a template ID from `service_templates`")?;
        let install = match args.get("install") {
            None | Some(Value::Null) => true,
            Some(Value::Bool(install)) => *install,
            Some(_) => return Err("`install` must be a boolean".to_string()),
        };
        let dir = match text(args, "dir") {
            Some(dir) => {
                if Path::new(&dir).is_absolute() {
                    return Err(format!(
                        "`dir` ({dir:?}) must be relative to the app root, e.g. \"backend/{name}\""
                    ));
                }
                app_root.join(dir)
            }
            None => app_root.join(&name),
        };

        let finder = Finder::connect(None)
            .await
            .map_err(|err| format!("{err:#}"))?;
        let sdk = Sdk::current();
        let (fetched, before) = tokio::join!(finder.fetch(&template), self.resources(&app_root));
        let fetched = fetched.map_err(|err| format!("{err:#}"))?;
        let created = catalog::write(fetched, &app_root, &name, &dir, &sdk)
            .map_err(|err| format!("{err:#}"))?;
        let installed = setup::install(&created.dir, &sdk, install).await;
        let go_module = setup::complete_go_module(&created.dir, &app_root, install).await;
        noted.created(&created, installed.as_ref());

        // The checkout's parse takes the new files in now, not once its
        // watcher sees them, so the parse below and the next `status` have
        // the service.
        let files = created.files.iter().map(|f| created.dir.join(f)).collect();
        self.daemon.workspaces.wrote(&app_root, files).await;
        let after = self.resources(&app_root).await;
        let (added, problem) = match (&before, &after) {
            (Ok(before), Ok(after)) => {
                let have = self.secret_values(&app_root, after).await;
                let added = setup::added(before, after, &name, |secret, service| {
                    have.iter()
                        .any(|(n, s)| n == secret && s.as_deref() == service)
                });
                (Some(added), None)
            }
            (_, Err(err)) => (None, Some(err.clone())),
            (Err(_), Ok(_)) => (None, None),
        };

        let root = encore_lib::paths::canonicalize(&app_root).unwrap_or_else(|_| app_root.clone());
        let shown = created.dir.strip_prefix(&root).unwrap_or(&created.dir);
        let mut out = format!(
            "created service {} in {} from the {} template ({}):\n",
            created.name,
            shown.display(),
            created.template.title,
            created.template.id
        );
        for file in &created.files {
            out.push_str(&format!("  {file}\n"));
        }
        out.push_str(&console::strip_ansi_codes(&setup::render(
            installed.as_ref(),
            go_module.as_ref(),
            added.as_ref(),
            problem.as_deref(),
            shown,
        )));
        if added
            .as_ref()
            .is_some_and(|a| a.secrets.iter().any(|s| !s.set))
        {
            out.push_str(
                "\nAsk the user for the secret values and set them with `secrets_set`; never \
                 invent placeholder values.\n",
            );
        }
        if created.files.iter().any(|f| f == "README.md") {
            out.push_str(&format!(
                "\nSee {} for usage instructions.\n",
                shown.join("README.md").display()
            ));
        }
        out.push_str(
            "\nUse `status` to verify it is running and `call` to invoke its endpoints.\n",
        );
        Ok(out)
    }

    /// The app's resources as parsed now, or why it doesn't parse.
    async fn resources(&self, app_root: &Path) -> Result<metapb::Resources, String> {
        crate::daemon::app_meta(&self.daemon.workspaces, app_root)
            .await
            .map(|app| app.data.resources.unwrap_or_default())
            .map_err(|status| status.message().to_string())
    }

    /// The secrets of `resources` that have a value on this machine or in
    /// Encore Cloud: each one's name, and its service for a service's own.
    async fn secret_values(
        &self,
        app_root: &Path,
        resources: &metapb::Resources,
    ) -> Vec<(String, Option<String>)> {
        let declared: Vec<metapb::Secret> = resources.secrets.values().cloned().collect();
        let user = encore_lib::secrets_user::load(app_root).unwrap_or_default();
        let app_id = cloud_app_id(app_root);
        let _ = self.daemon.secrets.prime(&app_id, Reason::Starting).await;
        let cloud = self.daemon.secrets.cloud_values(&app_id);
        sources(&declared, &user, &cloud)
            .into_iter()
            .filter(|s| s.user || s.cloud)
            .map(|s| (s.name, s.service))
            .collect()
    }
}

fn parse_category(name: &str) -> Result<Category, String> {
    Category::ALL
        .into_iter()
        .find(|c| c.as_str() == name || c.title().eq_ignore_ascii_case(name))
        .ok_or_else(|| {
            format!("unknown `category` {name:?}; use \"integration\", \"framework\", or \"demo\"")
        })
}

/// The service tools' entries in `tools/list`.
pub(super) fn tools() -> Vec<Value> {
    vec![
        json!({
            "name": "services_list",
            "description": "List the app's services from the latest parse, including each service's \
                name, language, directory relative to the app root, and declared APIs. Parses the \
                app if not already open without starting services.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "service_templates",
            "description": "Find templates for creating a new service. With `query`, returns the \
                best matches ranked by relevance. Without `query`, lists all templates by \
                category: integrations (third-party services like Stripe, Resend, Slack, Clerk, \
                Sentry), frameworks (FastAPI, Django, Flask, Axum, Fastify, Next.js, Prisma, ...), \
                and demos (Encore features). Pass a template ID to `service_create`. Does not \
                require `app`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "What the service should do, e.g. \"accept Stripe payments\". Only the first 100 characters are used." },
                    "lang": { "type": "string", "enum": ["go", "typescript", "rust", "python"], "description": "Only templates in this language." },
                    "category": { "type": "string", "enum": ["integration", "framework", "demo"], "description": "Only templates in this category." }
                },
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": true },
        }),
        json!({
            "name": "service_create",
            "description": "Create a new service from a template (listed by `service_templates`). \
                Writes template files into a new directory with the service name and matching \
                Encore SDK version filled in, installs dependencies (`bun install`, `uv sync`, \
                `cargo fetch`), and reports the added APIs, infrastructure, and unset secrets. \
                Rejects duplicate service names, non-empty directories, and directories inside \
                another service.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "The new service's name: lowercase letters, digits and hyphens, e.g. \"billing\" or \"user-events\"." },
                    "template": { "type": "string", "description": "The template's id, e.g. \"typescript-stripe\"." },
                    "dir": { "type": "string", "description": "Where to create it, relative to the app root. Defaults to a directory named after the service." },
                    "install": { "type": "boolean", "description": "Install dependencies automatically. Defaults to true; set to false to skip it and show the install commands, where there are any." }
                },
                "required": ["name", "template"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "openWorldHint": true },
        }),
    ]
}
