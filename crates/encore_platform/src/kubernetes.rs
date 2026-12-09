//! The Kubernetes clusters behind an app's environment.
//!
//! What `encore platform kubernetes configure` needs to write a kubeconfig: the
//! clusters an environment runs on, and the URL of the platform's API proxy in
//! front of each. `kubectl` never reaches a cluster directly — every request
//! goes through the platform, authenticated with the same access token the rest
//! of this crate uses.

use serde::Deserialize;

use crate::PlatformClient;
use crate::app::check_app_id;
use crate::config::{PlatformConfig, path_segment};
use crate::error::PlatformError;
use crate::secret::Secret;

/// An environment's clusters, and the names the platform knows it by.
///
/// The app and environment names come back from the platform rather than being
/// echoed from the request, so a kubeconfig context is named the way the
/// dashboard names things even when the caller passed an id.
#[derive(Debug, Clone, Deserialize)]
pub struct Clusters {
    #[serde(rename = "app")]
    pub app: String,
    #[serde(rename = "env")]
    pub env: String,
    #[serde(default)]
    pub clusters: Vec<Cluster>,
}

/// One Kubernetes cluster.
#[derive(Debug, Clone, Deserialize)]
pub struct Cluster {
    pub env_id: String,
    pub res_id: String,
    /// The cluster's name, which distinguishes contexts when an environment has
    /// more than one.
    pub name: String,
    /// The namespace a context should select, when the platform names one.
    #[serde(default)]
    pub namespace: String,
}

impl Cluster {
    /// The API server URL `kubectl` should talk to: the platform's proxy in
    /// front of this cluster.
    ///
    /// The trailing slash is deliberate and is what the Go CLI writes; the
    /// proxy routes on the path prefix.
    pub fn proxy_url(&self, config: &PlatformConfig) -> Result<String, PlatformError> {
        let path = format!("/k8s-api-proxy/{}/{}/", self.env_id, self.res_id);
        Ok(config.endpoint_url(&path)?.to_string())
    }
}

/// The clusters running `env` of `app`.
///
/// `env` must be an environment *name*: this endpoint looks it up with
/// `GetByName`, so neither an environment id nor `@primary` resolves here — the
/// one platform route in this crate that does not accept them.
pub async fn clusters(
    client: &PlatformClient,
    token: &Secret,
    app: &str,
    env: &str,
) -> Result<Clusters, PlatformError> {
    let path = format!(
        "/apps/{}/envs/{}/k8s-clusters",
        check_app_id(app)?,
        path_segment(env)
    );
    client.get(&path, Some(token)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(json: &str) -> Clusters {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn reads_the_platforms_cluster_listing() {
        let wire = r#"{"app":"shop-a4b2","env":"prod","clusters":[
            {"env_id":"env-1","res_id":"res-1","name":"eu","namespace":"shop"}]}"#;
        let clusters = decode(wire);

        assert_eq!(clusters.app, "shop-a4b2");
        assert_eq!(clusters.env, "prod");
        assert_eq!(clusters.clusters[0].name, "eu");
        assert_eq!(clusters.clusters[0].namespace, "shop");
    }

    /// `namespace` is `omitempty` on the wire, so it is often simply absent.
    #[test]
    fn treats_an_absent_namespace_as_none_chosen() {
        let wire = r#"{"app":"shop-a4b2","env":"prod","clusters":[
            {"env_id":"env-1","res_id":"res-1","name":"eu"}]}"#;
        assert_eq!(decode(wire).clusters[0].namespace, "");
    }

    /// An environment with no Kubernetes at all sends no `clusters` key.
    #[test]
    fn treats_an_absent_cluster_list_as_empty() {
        let clusters = decode(r#"{"app":"shop-a4b2","env":"prod"}"#);
        assert!(clusters.clusters.is_empty());
    }

    #[test]
    fn points_kubectl_at_the_platforms_proxy() {
        let config = PlatformConfig::new("https://api.encore.dev", "1.0.0").unwrap();
        let cluster = decode(
            r#"{"app":"a","env":"b","clusters":[{"env_id":"env-1","res_id":"res-2","name":"eu"}]}"#,
        )
        .clusters
        .remove(0);

        assert_eq!(
            cluster.proxy_url(&config).unwrap(),
            "https://api.encore.dev/k8s-api-proxy/env-1/res-2/"
        );
    }
}
