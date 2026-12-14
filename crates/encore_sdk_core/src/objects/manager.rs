use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use crate::encore::runtime::v1 as pb;
use crate::names::EncoreName;
#[cfg(feature = "gcs")]
use crate::objects::gcs;
#[cfg(feature = "aws")]
use crate::objects::s3;
use crate::objects::{BucketImpl, ClusterImpl, noop};
use crate::resolver::{ResourceKind, ResourceResolver};
use crate::secrets;
use crate::telemetry;

use super::Bucket;
use super::lifecycle::ManagedBucket;
use crate::resource_lifecycle::Lifecycle;

/// Cached bucket implementations keyed by `(logical name, instance id)`.
type BucketCache = Arc<RwLock<HashMap<(EncoreName, String), Arc<dyn BucketImpl>>>>;

type BucketConfigs = HashMap<EncoreName, (Arc<dyn ClusterImpl>, pb::Bucket)>;

pub struct Manager {
    lifecycle: Lifecycle,
    telemetry: telemetry::Pipeline,
    bucket_cfg: RwLock<BucketConfigs>,

    /// Cached bucket implementations keyed by `(logical name, instance id)`. In
    /// test mode several instances of one bucket coexist (each isolated by a key
    /// prefix); otherwise only the "default" instance is ever used.
    buckets: BucketCache,

    /// Set in `encore test` test mode: resolves bucket instances on demand.
    resolver: Option<Arc<dyn ResourceResolver>>,

    /// The unique instance id used for name-only (`bucket(name)`) access in test
    /// mode, so this process gets its own isolated bucket. `None` outside test
    /// mode.
    implicit_instance: Option<String>,

    /// Set in a service of a test session: where the instances of a test's
    /// own data are asked for (see [`crate::test_data`]). What the service
    /// does on a bucket for a test is then done on the test's instance.
    test_data: Option<Arc<dyn ResourceResolver>>,
}

impl Manager {
    pub fn new(
        secrets: &secrets::Manager,
        telemetry: telemetry::Pipeline,
        clusters: Vec<pb::BucketCluster>,
        resolver: Option<Arc<dyn ResourceResolver>>,
        instance_strategy: crate::resolver::InstanceStrategy,
    ) -> Self {
        let bucket_cfg = make_cfg_maps(secrets, clusters);
        let implicit_instance = resolver
            .as_ref()
            .map(|_| instance_strategy.implicit_instance());

        Self {
            telemetry,
            bucket_cfg: RwLock::new(bucket_cfg),
            lifecycle: Lifecycle::new(),
            buckets: Arc::default(),
            resolver,
            implicit_instance,
            test_data: None,
        }
    }

    /// The manager, of a service of a test session: `test_data` is where
    /// the instances of a test's own data are asked for.
    pub fn with_test_data(mut self, test_data: Option<Arc<dyn ResourceResolver>>) -> Self {
        self.test_data = test_data;
        self
    }

    /// Cancel owned operations, drop response streams and release provider clients.
    pub async fn shutdown(&self) {
        self.lifecycle.shutdown().await;
        self.buckets.write().unwrap().clear();
        self.bucket_cfg.write().unwrap().clear();
    }

    /// Returns the bucket for name-only access. In test mode this is this
    /// process's own unique instance; otherwise the configured bucket.
    pub fn bucket(&self, name: EncoreName) -> Option<Bucket> {
        let instance = self.implicit_instance.as_deref().unwrap_or("default");
        self.bucket_instance(name, instance)
    }

    /// Returns the given instance of the named bucket, resolving (provisioning)
    /// it via the test-mode resolver on a cache miss.
    pub fn bucket_instance(&self, name: EncoreName, instance_id: &str) -> Option<Bucket> {
        let imp = self.bucket_impl(name, instance_id)?;
        Some(Bucket::new(
            imp,
            self.telemetry.clone(),
            self.lifecycle.clone(),
        ))
    }

    /// Whether each instance id names an isolated bucket of its own, as in
    /// `encore test` test mode. An SDK uses this to give every test its own
    /// instance (see [`Self::try_bucket_instance_from`]) rather than the
    /// process-wide one name-only access resolves to.
    pub fn isolates_instances(&self) -> bool {
        self.resolver.is_some() && self.implicit_instance.as_deref() != Some("default")
    }

    /// Returns the given instance of the named bucket, provisioning it on a
    /// cache miss — starting, then, from what the fixture `fixture` saved for
    /// the bucket rather than empty; an empty `fixture` is none. Unlike
    /// [`Self::bucket_instance`], a failure to provision is an error, not a
    /// bucket that does nothing.
    pub fn try_bucket_instance_from(
        &self,
        name: EncoreName,
        instance_id: &str,
        fixture: &str,
    ) -> anyhow::Result<Bucket> {
        anyhow::ensure!(!self.lifecycle.is_closed(), "object manager is shut down");
        let key = (name.clone(), instance_id.to_string());
        let cached = self.buckets.read().unwrap().get(&key).cloned();
        let imp = match cached {
            Some(imp) => imp,
            None => {
                let resolver = self
                    .resolver
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("bucket instances need `encore test`"))?;
                let imp = bucket_from(resolver.as_ref(), &name, instance_id, fixture)?;
                anyhow::ensure!(!self.lifecycle.is_closed(), "object manager is shut down");
                let imp = ManagedBucket::wrap(imp, self.lifecycle.clone());
                self.buckets.write().unwrap().insert(key, imp.clone());
                imp
            }
        };
        Ok(Bucket::new(
            imp,
            self.telemetry.clone(),
            self.lifecycle.clone(),
        ))
    }

    /// Releases a bucket instance (test mode): drops it locally and tells the
    /// daemon to tear it down.
    pub fn release_instance(&self, name: &EncoreName, instance_id: &str) {
        self.buckets
            .write()
            .unwrap()
            .remove(&(name.clone(), instance_id.to_string()));
        if let Some(resolver) = &self.resolver {
            resolver.release_instance(ResourceKind::Bucket, name, instance_id);
        }
    }

    fn bucket_impl(&self, name: EncoreName, instance_id: &str) -> Option<Arc<dyn BucketImpl>> {
        if self.lifecycle.is_closed() {
            // Unknown names also return a noop handle while open. Preserve that
            // lookup contract without resolving or constructing a provider;
            // operations on this handle report shutdown instead of not found.
            return Some(ManagedBucket::wrap(
                Arc::new(noop::Bucket::new(name)),
                self.lifecycle.clone(),
            ));
        }
        let key = (name.clone(), instance_id.to_string());
        if let Some(bkt) = self.buckets.read().unwrap().get(&key) {
            return Some(bkt.clone());
        }

        let bkt = {
            if let Some((cluster, bucket_cfg)) = self.bucket_cfg.read().unwrap().get(&name) {
                let bucket = cluster.clone().bucket(bucket_cfg);
                match &self.test_data {
                    Some(resolver) => super::routed::RoutedBucket::wrap(bucket, resolver.clone()),
                    None => bucket,
                }
            } else if let Some(resolver) = &self.resolver {
                bucket_from(resolver.as_ref(), &name, instance_id, "")
                    .map_err(|e| tracing::error!("failed to resolve bucket instance {name}: {e:#}"))
                    .unwrap_or_else(|()| Arc::new(noop::Bucket::new(name.clone())))
            } else {
                Arc::new(noop::Bucket::new(name.clone()))
            }
        };

        if self.lifecycle.is_closed() {
            return Some(ManagedBucket::wrap(bkt, self.lifecycle.clone()));
        }
        let bkt = ManagedBucket::wrap(bkt, self.lifecycle.clone());
        self.buckets.write().unwrap().insert(key, bkt.clone());
        Some(bkt)
    }
}

/// The instance `instance_id` of the bucket `name`, as `resolver` says to
/// reach it: asked for, and made if it is not there, starting from what the
/// fixture `fixture` saved if that is not empty.
pub(super) fn bucket_from(
    resolver: &dyn ResourceResolver,
    name: &EncoreName,
    instance_id: &str,
    fixture: &str,
) -> anyhow::Result<Arc<dyn BucketImpl>> {
    let delta =
        resolver.create_instance_from(ResourceKind::Bucket, name, None, instance_id, fixture)?;
    let incomplete = || anyhow::anyhow!("the daemon described no bucket for the instance");
    let cluster_cfg = delta
        .infra
        .and_then(|infra| infra.resources)
        .and_then(|resources| resources.bucket_clusters.into_iter().next())
        .ok_or_else(incomplete)?;
    let provider = cluster_cfg.provider.ok_or_else(incomplete)?;
    // Delta GCS clusters are anonymous, so an empty secrets manager suffices.
    let secrets = crate::secrets::Manager::new(vec![], &[]);
    let cluster = new_cluster(&secrets, provider);
    let bucket_cfg = cluster_cfg
        .buckets
        .into_iter()
        .next()
        .ok_or_else(incomplete)?;
    Ok(cluster.bucket(&bucket_cfg))
}

fn make_cfg_maps(secrets: &secrets::Manager, clusters: Vec<pb::BucketCluster>) -> BucketConfigs {
    let mut bucket_map = HashMap::new();

    for cluster_cfg in clusters {
        let cluster = match cluster_cfg.provider {
            Some(provider) => new_cluster(secrets, provider),
            None => {
                tracing::error!("missing bucket cluster provider: {}", cluster_cfg.rid);
                Arc::new(noop::Cluster::default())
            }
        };

        for bucket_cfg in cluster_cfg.buckets {
            bucket_map.insert(
                bucket_cfg.encore_name.clone().into(),
                (cluster.clone(), bucket_cfg),
            );
        }
    }

    bucket_map
}

fn new_cluster(
    secrets: &secrets::Manager,
    provider: pb::bucket_cluster::Provider,
) -> Arc<dyn ClusterImpl> {
    match provider {
        #[cfg(feature = "aws")]
        pb::bucket_cluster::Provider::S3(s3cfg) => {
            let access_key_id = s3cfg
                .access_key_id_data
                .as_ref()
                .map(|k| secrets.load(k.clone()));
            let secret_access_key = s3cfg
                .secret_access_key
                .as_ref()
                .map(|k| secrets.load(k.clone()));
            Arc::new(s3::Cluster::new(s3cfg, access_key_id, secret_access_key))
        }
        #[cfg(not(feature = "aws"))]
        pb::bucket_cluster::Provider::S3(_) => {
            let _ = secrets;
            let reason = crate::provider_not_compiled("S3 buckets", "`aws`");
            tracing::error!("{reason}");
            Arc::new(noop::Cluster::not_compiled(reason))
        }
        #[cfg(feature = "gcs")]
        pb::bucket_cluster::Provider::Gcs(gcscfg) => Arc::new(gcs::Cluster::new(gcscfg.clone())),
        #[cfg(not(feature = "gcs"))]
        pb::bucket_cluster::Provider::Gcs(_) => {
            let reason = crate::provider_not_compiled("GCS buckets", "`gcp` or `local`");
            tracing::error!("{reason}");
            Arc::new(noop::Cluster::not_compiled(reason))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::{Error, ExistsOptions, ListOptions};
    use crate::resource_lifecycle::Closed;

    fn manager() -> Manager {
        Manager::new(
            &secrets::Manager::new(vec![], &[]),
            telemetry::Pipeline::noop(),
            vec![],
            None,
            crate::resolver::InstanceStrategy::SharedDefault,
        )
    }

    fn configure(manager: &Manager, name: &str, cluster: Arc<dyn ClusterImpl>) {
        manager.bucket_cfg.write().unwrap().insert(
            name.into(),
            (
                cluster,
                pb::Bucket {
                    encore_name: name.into(),
                    ..Default::default()
                },
            ),
        );
    }

    async fn assert_closed(bucket: Bucket) {
        let err = bucket
            .object("key".into())
            .exists(ExistsOptions::default())
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Other(err) if err.is::<Closed>()));
        let err = bucket
            .list(ListOptions::default())
            .await
            .err()
            .expect("closed list");
        assert!(matches!(err, Error::Other(err) if err.is::<Closed>()));
    }

    #[tokio::test]
    async fn lookups_after_shutdown_preserve_closed_handles() {
        let manager = manager();
        configure(&manager, "cached", Arc::new(noop::Cluster::default()));
        configure(&manager, "uncached", Arc::new(noop::Cluster::default()));
        let retained = manager.bucket("cached".into()).unwrap();
        // Unknown names already use a noop handle, not a missing lookup.
        let unknown = manager.bucket("unknown".into()).unwrap();
        assert!(matches!(
            unknown
                .object("key".into())
                .exists(ExistsOptions::default())
                .await,
            Err(Error::Internal(_))
        ));

        manager.shutdown().await;
        assert_closed(retained).await;
        for name in ["cached", "uncached", "unknown", "never-looked-up"] {
            assert_closed(
                manager
                    .bucket(name.into())
                    .expect("lookup must preserve a handle"),
            )
            .await;
            assert_closed(
                manager
                    .bucket_instance(name.into(), "late-instance")
                    .unwrap(),
            )
            .await;
        }
        assert!(
            manager.buckets.read().unwrap().is_empty(),
            "closed lookups must not populate caches"
        );
    }

    #[derive(Debug)]
    struct ShutdownDuringLookup(Lifecycle);
    impl ClusterImpl for ShutdownDuringLookup {
        fn bucket(self: Arc<Self>, cfg: &pb::Bucket) -> Arc<dyn BucketImpl> {
            // No tasks are registered in this fixture, so cleanup completes
            // synchronously while the lookup holds the configuration read lock.
            futures::executor::block_on(self.0.shutdown());
            Arc::new(noop::Bucket::new(cfg.encore_name.clone().into()))
        }
    }

    #[tokio::test]
    async fn shutdown_racing_provider_lookup_returns_closed_handle() {
        let manager = manager();
        configure(
            &manager,
            "racing",
            Arc::new(ShutdownDuringLookup(manager.lifecycle.clone())),
        );
        let bucket = manager
            .bucket("racing".into())
            .expect("lookup raced shutdown");
        assert_closed(bucket).await;
        assert!(manager.buckets.read().unwrap().is_empty());
    }
    /// The session of a service of a test session: each test's instance of
    /// a bucket is the bucket under a prefix of the test's.
    #[cfg(feature = "gcs")]
    struct TestSession;

    #[cfg(feature = "gcs")]
    fn gcs_cluster(base: &str, name: &str, key_prefix: Option<String>) -> pb::BucketCluster {
        // As the daemon does, the public base URL includes the key prefix.
        let prefix = key_prefix.as_deref().unwrap_or("");
        let public_base_url = format!("{base}/{name}/{prefix}")
            .trim_end_matches('/')
            .to_string();
        pb::BucketCluster {
            rid: "cluster".into(),
            buckets: vec![pb::Bucket {
                encore_name: name.into(),
                cloud_name: name.into(),
                key_prefix,
                public_base_url: Some(public_base_url),
                ..Default::default()
            }],
            provider: Some(pb::bucket_cluster::Provider::Gcs(pb::bucket_cluster::Gcs {
                endpoint: Some("http://127.0.0.1:1".into()),
                anonymous: true,
                local_sign: None,
            })),
        }
    }

    #[cfg(feature = "gcs")]
    impl ResourceResolver for TestSession {
        fn create_instance(
            &self,
            kind: ResourceKind,
            encore_name: &str,
            _subscription_name: Option<&str>,
            instance_id: &str,
        ) -> anyhow::Result<pb::RuntimeConfig> {
            assert_eq!(kind, ResourceKind::Bucket);
            anyhow::ensure!(instance_id != "ended", "the test has ended");
            Ok(pb::RuntimeConfig {
                infra: Some(pb::Infrastructure {
                    resources: Some(pb::infrastructure::Resources {
                        bucket_clusters: vec![gcs_cluster(
                            "http://tests",
                            encore_name,
                            Some(format!("{instance_id}/")),
                        )],
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
        }

        fn release_instance(&self, _kind: ResourceKind, _name: &str, _instance_id: &str) {}
    }

    /// In a service of a test session, what is done on a bucket for a test
    /// is done on the test's own instance of it, whichever request the
    /// handle was made for.
    #[cfg(feature = "gcs")]
    #[tokio::test]
    async fn in_a_test_session_a_tests_objects_are_its_own() {
        use crate::objects::{DownloadOptions, UploadOptions};
        use opentelemetry::trace::FutureExt as _;

        let manager = Manager::new(
            &secrets::Manager::new(vec![], &[]),
            telemetry::Pipeline::noop(),
            vec![gcs_cluster("http://shared", "docs", None)],
            None,
            crate::resolver::InstanceStrategy::SharedDefault,
        )
        .with_test_data(Some(Arc::new(TestSession)));
        let for_test = |id: &str| {
            let field = crate::reqctx::encode(format!("{id:?}").as_bytes());
            crate::reqctx::Values::from_map(std::collections::BTreeMap::from([(
                crate::telemetry::propagation::TEST_FIELD.to_string(),
                field,
            )]))
            .in_context(&opentelemetry::Context::new())
        };

        // One handle, made for no request.
        let object = Arc::new(
            manager
                .bucket("docs".into())
                .unwrap()
                .object("a.txt".into()),
        );
        let url = |cx: opentelemetry::Context| {
            let object = object.clone();
            async move { object.public_url().map_err(|err| err.to_string()) }.with_context(cx)
        };
        assert_eq!(
            url(opentelemetry::Context::new()).await.unwrap(),
            "http://shared/docs/a.txt"
        );
        assert_eq!(
            url(for_test("t1")).await.unwrap(),
            "http://tests/docs/t1/a.txt"
        );
        assert_eq!(
            url(for_test("t2")).await.unwrap(),
            "http://tests/docs/t2/a.txt"
        );
        // A test whose data cannot be had is not given the session's.
        assert!(url(for_test("ended")).await.is_err());
        let err = object
            .exists(ExistsOptions::default())
            .with_context(for_test("ended"))
            .await
            .unwrap_err();
        let unavailable =
            "bucket docs: the data of the test ended is not available: the test has ended";
        assert_eq!(err.to_string(), unavailable);

        // A host begins an upload or a download in its request's context
        // and waits for it in none: it is the test's all the same.
        let (upload, download) = {
            let _guard = for_test("ended").attach();
            (
                object.upload(
                    Box::new(std::io::Cursor::new(Vec::new())),
                    UploadOptions::default(),
                ),
                object.download(DownloadOptions::default()),
            )
        };
        assert_eq!(upload.await.unwrap_err().to_string(), unavailable);
        assert_eq!(download.await.unwrap_err().to_string(), unavailable);

        // What a bucket lists is the test's too.
        let bucket = manager.bucket("docs".into()).unwrap();
        let listed = bucket
            .list(ListOptions::default())
            .with_context(for_test("ended"))
            .await;
        assert_eq!(listed.err().unwrap().to_string(), unavailable);
        let listed = bucket
            .list_versions(ListOptions::default())
            .with_context(for_test("ended"))
            .await;
        assert_eq!(listed.err().unwrap().to_string(), unavailable);
    }
}
