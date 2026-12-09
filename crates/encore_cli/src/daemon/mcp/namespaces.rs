//! The namespace tools: the app's infra namespaces, and forking or emptying
//! one, so that an agent working in a checkout can get fresh data, or none,
//! itself (see [`namespaces`](crate::daemon::namespaces)).

use std::path::Path;
use std::time::Duration;

use encore_daemon_api as v3;
use serde_json::{Map, Value, json};

use super::{Tools, flag, said, text};
use crate::daemon::api::workspace_at;
use crate::daemon::namespaces::{Forked, PARENT};

impl Tools {
    /// The endpoint's checkout, with the namespace `args` names, if it does.
    fn namespace_ref(
        &self,
        args: &Map<String, Value>,
    ) -> Result<buffa::MessageField<v3::WorkspaceRef>, String> {
        let mut workspace = workspace_at(Path::new(&self.app_root()?));
        if let (Some(workspace), Some(namespace)) =
            (workspace.as_option_mut(), text(args, "namespace"))
        {
            workspace.namespace = namespace;
        }
        Ok(workspace)
    }

    pub(super) async fn namespace_list(&self) -> Result<String, String> {
        let listed = self
            .api
            .namespaces_list(v3::ListNamespacesRequest {
                workspace: self.namespace_ref(&Map::new())?,
                ..Default::default()
            })
            .map_err(said)?;
        let own = self.checkout.as_ref().map(|c| c.workspace.clone());
        let mut out = String::new();
        for ns in &listed.namespaces {
            let mut line = ns.name.clone();
            if !ns.parent.is_empty() {
                line.push_str(&format!(" · forked from {}", ns.parent));
            }
            match ns.workspaces.as_slice() {
                [] => line.push_str(" · unused"),
                users => line.push_str(&format!(" · used by {}", users.join(", "))),
            }
            if own.as_ref().is_some_and(|own| ns.workspaces.contains(own)) {
                line.push_str(" (current)");
            }
            if ns.open {
                line.push_str(" · session open");
            }
            out.push_str(&line);
            out.push('\n');
        }
        if out.is_empty() {
            out.push_str("the app has no infra namespaces yet\n");
        }
        Ok(out)
    }

    pub(super) async fn namespace_fork(&self, args: &Map<String, Value>) -> Result<String, String> {
        let parent = text(args, "parent").unwrap_or_else(|| PARENT.to_string());
        let forked = self
            .api
            .namespaces_fork(v3::ForkNamespaceRequest {
                workspace: self.namespace_ref(args)?,
                parent,
                replace: flag(args, "replace").unwrap_or(false),
                ..Default::default()
            })
            .await
            .map_err(said)?;
        let summary = Forked {
            parent: forked.parent.clone(),
            postgres: forked.postgres,
            clickhouse: forked.clickhouse,
            redis: forked.redis,
            buckets: forked.buckets as usize,
            took: Duration::from_millis(forked.took_ms),
        };
        let mut out = format!("infra namespace {} {summary}\n", forked.namespace);
        if !forked.stopped_sessions.is_empty() {
            out.push_str(&format!(
                "stopped session {} first; the next call to the app starts a new one\n",
                forked.stopped_sessions.join(", ")
            ));
        }
        Ok(out)
    }

    pub(super) async fn namespace_delete(
        &self,
        args: &Map<String, Value>,
    ) -> Result<String, String> {
        let namespace = text(args, "namespace")
            .filter(|n| !n.is_empty())
            .ok_or("specify the namespace to delete")?;
        self.api
            .namespaces_delete(v3::DeleteNamespaceRequest {
                workspace: self.namespace_ref(args)?,
                ..Default::default()
            })
            .await
            .map_err(said)?;
        Ok(format!("deleted infra namespace {namespace}"))
    }

    pub(super) async fn namespace_empty(
        &self,
        args: &Map<String, Value>,
    ) -> Result<String, String> {
        let emptied = self
            .api
            .namespaces_empty(v3::EmptyNamespaceRequest {
                workspace: self.namespace_ref(args)?,
                ..Default::default()
            })
            .await
            .map_err(said)?;
        let mut out = format!(
            "infra namespace {} has been emptied and will not be forked again automatically\n",
            emptied.namespace
        );
        if !emptied.stopped_sessions.is_empty() {
            out.push_str(&format!(
                "stopped session {} first; the next call to the app starts a new one\n",
                emptied.stopped_sessions.join(", ")
            ));
        }
        Ok(out)
    }
}

/// The namespace tools, as `tools/list` describes them.
pub(super) fn tools() -> Vec<Value> {
    let namespace = json!({
        "type": "string",
        "description": "Target namespace name. Defaults to the namespace for `app`'s workspace."
    });
    vec![
        json!({
            "name": "namespace_list",
            "description": "List the app's infra namespaces, which isolate local data (databases, \
                Redis, object storage, and Pub/Sub messages). Each workspace (git worktree or jj \
                workspace) gets its own namespace, forked from `default` on first use. Shows each \
                namespace's parent and which workspaces use it.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "namespace_fork",
            "description": "Fork a namespace from another, copying its Postgres databases, Redis \
                data, and objects in milliseconds regardless of size (Pub/Sub messages are not \
                copied). Use `replace: true` to overwrite a namespace that already has data \
                (existing data is lost). Stops any active session in the target namespace first. \
                Requires the native Postgres driver.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "parent": { "type": "string", "description": "Source namespace to fork from. Defaults to `default`." },
                    "namespace": namespace,
                    "replace": { "type": "boolean", "description": "Overwrite the target namespace if it already has data. Defaults to false." }
                }
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": false },
        }),
        json!({
            "name": "namespace_empty",
            "description": "Delete all data in a namespace (databases, Redis, objects, and Pub/Sub \
                messages) and keep it empty without automatically re-forking on next use. \
                Databases are recreated and migrated the next time the app needs them. Stops any \
                active session in that namespace first.",
            "inputSchema": {
                "type": "object",
                "properties": { "namespace": namespace }
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "namespace_delete",
            "description": "Delete the named local infrastructure namespace and its data. Stop sessions using it first. Existing forks keep their own data.",
            "inputSchema": {"type":"object","properties":{"namespace":{"type":"string","description":"Exact namespace name to delete."}},"required":["namespace"]},
            "annotations":{"readOnlyHint":false,"destructiveHint":true,"openWorldHint":false}
        }),
    ]
}
