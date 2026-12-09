//! `McpClients`: the MCP clients that have used each checkout, and the tools
//! they called (see [`mcp::clients`](crate::daemon::mcp::clients)).
//!
//! A Platform tool `encore mcp` calls is about an app, not a checkout of it:
//! it is recorded for every checkout of the app linked to the Encore Cloud id
//! it names, so that whichever of them the developer looks at shows it. Which
//! checkout the agent works in is not known to the call, and picking the most
//! recently used one would have the record depend on where else the developer
//! last ran something.

use std::collections::HashMap;

use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};
use encore_daemon_api as v3;

use super::Api;
use crate::daemon::app_registry::AppRegistry;
use crate::daemon::mcp::clients::{Called, ClientInfo, KEPT_CALLS, Seen, ToolCall};
use crate::daemon::run::namespace::DEFAULT_WORKTREE;

#[allow(refining_impl_trait)]
impl v3::McpClients for Api {
    async fn list(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ListMcpClientsRequest>,
    ) -> ServiceResult<v3::ListMcpClientsResponse> {
        let request = request.to_owned_message();
        let (Some(clients), Some(apps)) = (self.mcp_clients.as_ref(), self.apps.as_ref()) else {
            return Err(ConnectError::failed_precondition(
                "cannot list MCP clients: the daemon management database is unavailable",
            ));
        };
        // Only one workspace's, when the request names one.
        let only = match request.workspace.as_option() {
            Some(_) => {
                let target = self.target(&request.workspace)?;
                let identity = apps.identify(&target.app_root);
                Some((identity.key, identity.workspace))
            }
            None => None,
        };
        let seen = clients
            .list()
            .map_err(|err| ConnectError::internal(format!("list the MCP clients: {err}")))?;
        let ids = app_ids(apps);
        let clients = seen
            .iter()
            .filter(|seen| {
                only.as_ref().is_none_or(|(key, workspace)| {
                    seen.app_key == *key && seen.workspace == *workspace
                })
            })
            .map(|seen| client_of(seen, &ids))
            .collect();
        Response::ok(v3::ListMcpClientsResponse {
            clients,
            ..Default::default()
        })
    }

    async fn list_tool_calls(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ListMcpToolCallsRequest>,
    ) -> ServiceResult<v3::ListMcpToolCallsResponse> {
        let request = request.to_owned_message();
        let (Some(clients), Some(apps)) = (self.mcp_clients.as_ref(), self.apps.as_ref()) else {
            return Err(ConnectError::failed_precondition(
                "cannot list MCP tool calls: the daemon management database is unavailable",
            ));
        };
        let target = self.target(&request.workspace)?;
        let identity = apps.identify(&target.app_root);
        let limit = match request.limit {
            0 => DEFAULT_CALLS,
            n => (n as usize).min(KEPT_CALLS),
        };
        let calls = clients
            .calls(&identity.key, &identity.workspace, limit)
            .map_err(|err| ConnectError::internal(format!("list the MCP tool calls: {err}")))?;
        Response::ok(v3::ListMcpToolCallsResponse {
            calls: calls.iter().map(tool_call_of).collect(),
            ..Default::default()
        })
    }

    async fn record_platform_tool_call(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::RecordPlatformToolCallRequest>,
    ) -> ServiceResult<v3::RecordPlatformToolCallResponse> {
        let request = request.to_owned_message();
        let (Some(clients), Some(apps)) = (self.mcp_clients.as_ref(), self.apps.as_ref()) else {
            return Err(ConnectError::failed_precondition(
                "cannot record an MCP tool call: the daemon management database is unavailable",
            ));
        };
        if request.tool.is_empty() {
            return Err(ConnectError::invalid_argument("a tool call names its tool"));
        }
        let checkouts: Vec<_> = match request.app_slug.as_str() {
            "" => Vec::new(),
            slug => apps
                .list()
                .map_err(|err| ConnectError::internal(format!("list the apps: {err}")))?
                .into_iter()
                .filter(|app| app.cloud_id.as_deref() == Some(slug))
                .flat_map(|app| app.workspaces)
                .collect(),
        };
        let client = ClientInfo::of(&serde_json::json!({ "name": request.client }));
        let call = ToolCall {
            tool: request.tool,
            arguments: serde_json::from_str(&request.arguments).unwrap_or_default(),
            started_ms: request.started_unix_ms,
            duration_ms: request.duration_ms,
            failed: request.failed,
            platform: true,
        };
        for checkout in &checkouts {
            clients
                .called(client.as_ref(), &checkout.app_key, &checkout.name, &call)
                .map_err(|err| {
                    ConnectError::internal(format!("record the MCP tool call: {err}"))
                })?;
        }
        Response::ok(v3::RecordPlatformToolCallResponse {
            workspaces: checkouts.len() as u32,
            ..Default::default()
        })
    }
}

/// How many tool calls a request that doesn't say is answered with.
const DEFAULT_CALLS: usize = 50;

fn tool_call_of(called: &Called) -> v3::McpToolCall {
    v3::McpToolCall {
        id: called.id,
        client: called.client.clone(),
        tool: called.call.tool.clone(),
        arguments: called.call.arguments.to_string(),
        started_unix_ms: called.call.started_ms,
        duration_ms: called.call.duration_ms,
        failed: called.call.failed,
        platform: called.call.platform,
        ..Default::default()
    }
}

/// Each app's id, by its storage key: what a client's workspace is named by.
fn app_ids(apps: &AppRegistry) -> HashMap<String, String> {
    apps.list()
        .unwrap_or_default()
        .into_iter()
        .map(|app| (app.key.clone(), app.app_id().to_string()))
        .collect()
}

fn client_of(seen: &Seen, app_ids: &HashMap<String, String>) -> v3::McpClient {
    let app_id = app_ids.get(&seen.app_key).unwrap_or(&seen.app_key);
    v3::McpClient {
        name: seen.name.clone(),
        version: seen.version.clone(),
        workspace: match seen.workspace.as_str() {
            DEFAULT_WORKTREE => app_id.clone(),
            workspace => format!("{app_id}#{workspace}"),
        },
        first_seen_unix_ms: seen.first_seen_ms,
        last_seen_unix_ms: seen.last_seen_ms,
        ..Default::default()
    }
}
