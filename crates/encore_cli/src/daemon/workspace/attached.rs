//! What a session hands a process that is its client but none of its
//! services: a system test's process, of the app's test session
//! ([`test::system`](crate::daemon::test::system)), and the command `encore
//! exec` runs, of the checkout's run ([`exec`](crate::daemon::exec)).
//!
//! Such a process hosts every service, and is no service: it finds each
//! service at the session's proxy, which starts the service on its first
//! request, exports its traces to the session's collector, and reaches the
//! session's own instance of each resource — the database its services
//! connect to, the broker they publish to and are delivered from — directly,
//! as a process hosting every service does.

use std::time::{Duration, Instant};

use encore_lib::runtimepb::RuntimeConfig;
use encore_parser::AppProto;
use tonic::Status;

use super::Workspace;
use crate::daemon::pb;
use crate::daemon::run::resources::{ResourceOutputs, SharedOutputs};
use crate::daemon::run::runtime_config::{
    ClickHouseDatabaseConn, RuntimeConfigGenerator, SqlDatabaseConn, redis_databases,
};

/// How long a resource the session starts once the app is parsed — its
/// object storage, its broker, its Redis server, its trace collector — may
/// take to be up for a process that attached just as it opened.
const UP_WAIT: Duration = Duration::from_secs(10);

/// How often [`up`] looks.
const UP_POLL: Duration = Duration::from_millis(20);

/// What `get` reads of the session's outputs, once it is there: `None` if it
/// is not within [`UP_WAIT`], or the session closes first.
async fn up<T>(
    workspace: &Workspace,
    outputs: &SharedOutputs,
    get: impl Fn(&ResourceOutputs) -> Option<T>,
) -> Option<T> {
    let until = Instant::now() + UP_WAIT;
    loop {
        if let Some(found) = get(&outputs.lock().unwrap()) {
            return Some(found);
        }
        if workspace.is_closed() || Instant::now() >= until {
            return None;
        }
        tokio::time::sleep(UP_POLL).await;
    }
}

/// Points `generator`, the base config of a process attached to the session
/// `workspace`, at the session: every service at its proxy, and the
/// process's traces at its collector. `what` names the session, for the
/// error saying its proxy is not up.
pub(crate) async fn base_config<'a>(
    workspace: &Workspace,
    outputs: &SharedOutputs,
    what: &str,
    mut generator: RuntimeConfigGenerator<'a>,
) -> Result<RuntimeConfigGenerator<'a>, Status> {
    let proxy = workspace
        .with_state(|state| state.proxy_url().map(str::to_string))
        .ok_or_else(|| Status::unavailable(format!("{what}'s service proxy is not up")))?;
    generator = generator.every_service_url(|service| format!("{proxy}/{service}"));
    let collector = up(workspace, outputs, |out| {
        out.trace.as_ref().map(|t| t.endpoint.clone())
    })
    .await;
    if let Some(collector) = collector {
        generator = generator.telemetry_collector(collector);
    }
    Ok(generator)
}

/// The session's own instance of the database, bucket, topic or Redis
/// database `name`, as `kind` says: the one its services use, started if it
/// is not. `generator` makes the delta, which describes the resource among
/// others of its kind (see [`only`]); the process logs in to a database as
/// `login` says, given the cluster's superuser. `what` names the session,
/// for the error saying a resource of it is not up.
///
/// Subscriptions are the services' to run, and are not asked of here.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn own_instance(
    workspace: &Workspace,
    outputs: &SharedOutputs,
    meta: &AppProto,
    what: &str,
    generator: RuntimeConfigGenerator<'_>,
    login: impl Fn(&str, &str) -> (String, String),
    kind: pb::ResourceKind,
    name: &str,
) -> Result<RuntimeConfig, String> {
    let not_up = |resource: &str| format!("{what}'s {resource} is not up");
    let resources = meta.data.resources.as_ref();
    let unknown = |resource: &str| format!("the app declares no {resource} named {name:?}");
    Ok(match kind {
        pb::ResourceKind::SqlDatabase => {
            workspace
                .control()
                .ensure_database(name)
                .await
                .map_err(|e| format!("database {name}: {e}"))?;
            let (cluster, database) = {
                let out = outputs.lock().unwrap();
                (
                    out.sql_cluster.clone(),
                    out.sql_databases.get(name).cloned(),
                )
            };
            let (cluster, database) = cluster
                .zip(database)
                .ok_or_else(|| not_up(&format!("database {name}")))?;
            let (username, password) =
                login(&cluster.superuser_username, &cluster.superuser_password);
            generator
                .sql_tls(cluster.tls)
                .sql_cluster(
                    cluster.host,
                    [SqlDatabaseConn {
                        encore_name: name.to_string(),
                        cloud_name: database.cloud_name,
                        username,
                        password,
                    }],
                )
                .for_tests()
        }
        pb::ResourceKind::Bucket => {
            if !resources.is_some_and(|r| r.buckets.contains_key(name)) {
                return Err(unknown("bucket"));
            }
            let objects = up(workspace, outputs, |out| out.objects.clone())
                .await
                .ok_or_else(|| not_up("object storage"))?;
            generator
                .objects(objects.endpoint, objects.public_base_url)
                .for_tests()
        }
        pb::ResourceKind::PubsubTopic => {
            if !resources.is_some_and(|r| r.pubsub_topics.contains_key(name)) {
                return Err(unknown("topic"));
            }
            let pubsub = up(workspace, outputs, |out| out.pubsub.clone())
                .await
                .ok_or_else(|| not_up("Pub/Sub broker"))?;
            generator.pubsub(pubsub.host).for_tests()
        }
        pb::ResourceKind::CacheCluster => {
            let declared = resources.is_some_and(|r| {
                redis_databases(r)
                    .iter()
                    .any(|(database, _)| database == name)
            });
            if !declared {
                return Err(unknown("Redis database"));
            }
            let cache = up(workspace, outputs, |out| out.cache.clone())
                .await
                .ok_or_else(|| not_up("Redis server"))?;
            generator.cache(cache.host, cache.databases).for_tests()
        }
        pb::ResourceKind::ClickhouseDatabase => {
            let server = workspace
                .control()
                .ensure_clickhouse(name)
                .await
                .map_err(|e| format!("ClickHouse database {name}: {e}"))?;
            generator
                .clickhouse(
                    format!("http://127.0.0.1:{}", server.http_port),
                    [ClickHouseDatabaseConn::for_app(name, name)],
                )
                .for_tests()
        }
        pb::ResourceKind::PubsubSubscription => {
            return Err(format!(
                "subscription {name} is run by the service that declares it"
            ));
        }
        pb::ResourceKind::Unspecified => {
            return Err("the request names no kind of resource".to_string());
        }
    })
}

/// Leaves only the resource `name` of `kind` in `delta`, whose infrastructure
/// describes it among others of its kind: the process reads the first of a
/// delta's as the instance's. The topics' subscriptions go too: they are the
/// services' to run. An error if `delta` does not have it.
pub(crate) fn only(
    delta: &mut RuntimeConfig,
    kind: pb::ResourceKind,
    name: &str,
) -> Result<(), String> {
    let Some(resources) = delta.infra.as_mut().and_then(|i| i.resources.as_mut()) else {
        return Ok(());
    };
    for cluster in &mut resources.bucket_clusters {
        cluster.buckets.retain(|b| b.encore_name == name);
    }
    resources.bucket_clusters.retain(|c| !c.buckets.is_empty());
    for cluster in &mut resources.pubsub_clusters {
        cluster.topics.retain(|t| t.encore_name == name);
        cluster.subscriptions.clear();
    }
    resources.pubsub_clusters.retain(|c| !c.topics.is_empty());
    for cluster in &mut resources.redis_clusters {
        cluster.databases.retain(|d| d.encore_name == name);
    }
    resources.redis_clusters.retain(|c| !c.databases.is_empty());
    let found = match kind {
        pb::ResourceKind::Bucket => !resources.bucket_clusters.is_empty(),
        pb::ResourceKind::PubsubTopic => !resources.pubsub_clusters.is_empty(),
        pb::ResourceKind::CacheCluster => !resources.redis_clusters.is_empty(),
        _ => true,
    };
    if !found {
        return Err(format!(
            "the app declares no {} named {name:?}",
            match kind {
                pb::ResourceKind::Bucket => "bucket",
                pb::ResourceKind::PubsubTopic => "topic",
                _ => "Redis database",
            }
        ));
    }
    Ok(())
}
