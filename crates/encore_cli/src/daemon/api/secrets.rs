//! `Secrets`: where the values of an app's secrets come from for local
//! development, and setting them on this machine.
//!
//! What the MCP server's `secrets_*` tools do, for a client that shows it:
//! the same [`sources`] and [`scope_to_set`], and the same file. No value is
//! ever returned.

use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};
use encore_daemon_api as v3;
use encore_lib::metapb::Secret;
use encore_lib::secrets_user;
use encore_platform::secret_values::Reason;

use super::{Api, Target, status};
use crate::daemon::secrets::{
    POLL_INTERVAL, cloud_app_id, scope_to_set, set_user, sources, unset_user,
};

#[allow(refining_impl_trait)]
impl v3::Secrets for Api {
    async fn list(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ListSecretsRequest>,
    ) -> ServiceResult<v3::ListSecretsResponse> {
        let request = request.to_owned_message();
        Response::ok(self.secrets_list(&request.workspace, false).await?)
    }

    async fn refresh(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ListSecretsRequest>,
    ) -> ServiceResult<v3::ListSecretsResponse> {
        let request = request.to_owned_message();
        Response::ok(self.secrets_list(&request.workspace, true).await?)
    }

    async fn set(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::SetSecretRequest>,
    ) -> ServiceResult<v3::SetSecretResponse> {
        let request = request.to_owned_message();
        let target = self.target(&request.workspace)?;
        let declared = self.declared_secrets(&target).await?;
        let scope = scope_to_set(&declared, &request.name, service(&request.service))
            .map_err(ConnectError::invalid_argument)?;
        let (replaced, path) = set_user(&target.app_root, &scope, &request.name, &request.value)
            .map_err(ConnectError::failed_precondition)?;
        Response::ok(v3::SetSecretResponse {
            replaced,
            path: path.to_string_lossy().into_owned(),
            ..Default::default()
        })
    }

    async fn unset(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::UnsetSecretRequest>,
    ) -> ServiceResult<v3::UnsetSecretResponse> {
        let request = request.to_owned_message();
        let target = self.target(&request.workspace)?;
        let declared = self.declared_secrets(&target).await?;
        let scope = scope_to_set(&declared, &request.name, service(&request.service))
            .map_err(ConnectError::invalid_argument)?;
        let removed = unset_user(&target.app_root, &scope, &request.name)
            .map_err(ConnectError::failed_precondition)?;
        Response::ok(v3::UnsetSecretResponse {
            removed,
            ..Default::default()
        })
    }
}

impl Api {
    /// The app's secrets and where their values come from. Encore Cloud's
    /// values are fetched first when `refresh` asks, or when they haven't
    /// been checked for as long as a running app's are polled.
    async fn secrets_list(
        &self,
        workspace: &buffa::MessageField<v3::WorkspaceRef>,
        refresh: bool,
    ) -> Result<v3::ListSecretsResponse, ConnectError> {
        let target = self.target(workspace)?;
        let declared = self.declared_secrets(&target).await?;
        let user = secrets_user::load(&target.app_root)
            .map_err(|err| ConnectError::failed_precondition(err.to_string()))?;

        let manager = &self.daemon.secrets;
        let app_id = cloud_app_id(&target.app_root);
        let due = manager.checked_at(&app_id).is_none_or(|at| {
            chrono::Utc::now()
                .signed_duration_since(at)
                .to_std()
                .is_ok_and(|age| age >= POLL_INTERVAL)
        });
        let warning = if refresh || due {
            manager
                .prime(&app_id, Reason::Starting)
                .await
                .err()
                .and_then(|missed| missed.warning())
        } else {
            None
        };
        let cloud = manager.cloud_values(&app_id);

        let mut secrets: Vec<v3::SecretSource> = sources(&declared, &user, &cloud)
            .into_iter()
            .map(|source| v3::SecretSource {
                name: source.name,
                service: source.service.unwrap_or_default(),
                user: source.user,
                cloud: source.cloud,
                optional: source.optional,
                required_in: source.required_in.unwrap_or_default(),
                ..Default::default()
            })
            .collect();
        // A secret declared in more than one place is one secret.
        secrets.sort_by(|a, b| (&a.name, &a.service).cmp(&(&b.name, &b.service)));
        secrets.dedup_by(|a, b| a.name == b.name && a.service == b.service);

        Ok(v3::ListSecretsResponse {
            secrets,
            cloud: v3::CloudSecrets {
                synced_unix_ms: manager.checked_at(&app_id).map(|at| at.timestamp_millis()),
                app_id,
                warning: warning.unwrap_or_default(),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        })
    }

    /// The secrets the app declares: an open workspace's, as it has parsed
    /// them, or else parsed for the asking.
    async fn declared_secrets(&self, target: &Target) -> Result<Vec<Secret>, ConnectError> {
        let app = crate::daemon::app_meta(&self.daemon.workspaces, &target.app_root)
            .await
            .map_err(status)?;
        let mut declared: Vec<Secret> = app
            .data
            .resources
            .map(|resources| resources.secrets.into_values().collect())
            .unwrap_or_default();
        declared.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(declared)
    }
}

/// A request's `service`, which is empty when it names none.
fn service(service: &str) -> Option<String> {
    Some(service.to_string()).filter(|s| !s.is_empty())
}
