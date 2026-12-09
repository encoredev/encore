//! The `encore exec` orchestrator.
//!
//! Backs the [`ExecOrchestration`](crate::daemon::pb) bidi-stream RPC. An
//! exec'd process's runtime (the SDK core) opens the stream, sends an
//! [`ExecInit`](crate::daemon::pb::ExecInit) carrying the app ref, then asks
//! for infrastructure resources as the command touches them — the same
//! just-in-time shape as `encore test`.
//!
//! The command runs as a system test's process does against the app's test
//! session (see [`test::system`](crate::daemon::test::system)), but against
//! the checkout's **run**: the session `encore run` serves, which the stream
//! opens if it is not open, and of which the process is a client for as long
//! as the stream lasts. It hosts every service, and is none of them:
//!
//! - its base config finds every service at the run's proxy, which starts the
//!   service on its first request, so the command calls the app's APIs as
//!   anything else does; and exports its traces to the run's collector, where
//!   the run's are;
//! - a resource it asks for is the run's own — the database its services
//!   connect to, the bucket they store in, the broker they publish to and are
//!   delivered from, their Redis server — so that what the command writes the
//!   services read, and what it publishes they handle. A database or bucket
//!   the app's `[resources.*]` remaps is reached where it is remapped to, as
//!   is a database its team points elsewhere for Local on Encore Cloud;
//! - the app's subscriptions run in the services that declare them: one the
//!   command's code declares is not delivered to in the command.
//!
//! The stream keeps none of the run's services up: each is started by what
//! first calls it, and stopped once idle, as in any run. Ending the stream
//! never destroys the run's data.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use encore_lib::runtimepb::RuntimeConfig;
use encore_lib::settings::{PubSubBinding, ResolvedSettings, ResourceBindings};
use encore_parser::AppProto;
use tokio_util::sync::CancellationToken;
use tonic::Status;

use super::infra::postgres::roles;
use super::pb;
use super::run::runtime_config::{EnvDesc, RuntimeConfigGenerator};
use super::run::{self, resources::SharedOutputs};
use super::workspace::{Registry, Workspace, attached, call};

/// How long the stream waits for the services the source's change made stale
/// to be built again, before the command runs against the run as it is.
const REBUILD_WAIT: Duration = Duration::from_secs(5 * 60);

/// What the session is called in what the process is told.
const SESSION: &str = "the app's run";

/// The command's place in the checkout's run: a client of it, which is none
/// of its services. Leave when the stream ends ([`ExecClient::leave`]).
pub(crate) struct ExecClient {
    workspace: Arc<Workspace>,
    client: u64,
    outputs: SharedOutputs,
    /// The Postgres driver's description: whether the daemon keeps roles.
    postgres: crate::daemon::infra::postgres::DriverMeta,
    /// The app's `[resources.*]` remaps, with the databases its team points
    /// elsewhere for Local on Encore Cloud among them.
    resource_bindings: Arc<ResourceBindings>,
}

impl ExecClient {
    /// Attaches the process `init` describes to the run of the checkout at
    /// `app_root`, opening it if it is not open. With no other client
    /// attached, the services the source's changes made stale are built
    /// again first, as for a system test: the command runs against the
    /// source as it is when it starts. What `warnings` gets is for the
    /// command's runtime to print. A database the app's team points
    /// elsewhere is reached where `secrets` has it pointed now.
    pub(crate) async fn join(
        workspaces: &Arc<Registry>,
        secrets: &super::secrets::SecretManager,
        app_root: &Path,
        init: &pb::ExecInit,
        warnings: &mut Vec<String>,
    ) -> Result<Self, Status> {
        let settings = ResolvedSettings::for_app(app_root)
            .map_err(|e| Status::internal(format!("load app config: {e}")))?;
        let resource_bindings = Arc::new(
            super::external_databases::resource_bindings(app_root, &settings, secrets)
                .map_err(|e| Status::invalid_argument(format!("resource config: {e}")))?,
        );
        let postgres = settings
            .postgres_driver()
            .map_err(|e| Status::invalid_argument(format!("postgres driver config: {e}")))?;
        let postgres = crate::daemon::infra::InfraManager::from_config(&postgres)
            .postgres()
            .meta();

        let (workspace, _) = workspaces.open(app_root).await?;
        if workspace.is_closed() {
            return Err(Status::failed_precondition(
                call::why_closed(&workspace).await,
            ));
        }
        if let Some(why) = workspace.unserved().await {
            return Err(Status::failed_precondition(why));
        }
        let alone = workspace.state().clients.is_empty();
        // The services the command is what starts start in its environment,
        // less what is its alone to have, as a system test's do.
        let environ = crate::daemon::test::system::service_environ(&init.environ);
        let client = workspaces.client_id();
        let attached = workspace
            .attach(
                &format!("exec ({})", init.pid),
                run::Attach {
                    client,
                    service_set: None,
                    frontends: false,
                    env: Some(Arc::new(crate::daemon::app_environment(app_root, &environ))),
                    reset: false,
                    // The run's services redact as the run does: `--redact`
                    // is for the command's own traces.
                    redact: None,
                },
            )
            .await;
        if attached.is_none() {
            return Err(Status::failed_precondition(
                call::why_closed(&workspace).await,
            ));
        }
        let Some(outputs) = workspace.control().outputs().await else {
            workspace.detach(client).await;
            return Err(Status::failed_precondition(
                call::why_closed(&workspace).await,
            ));
        };
        let joined = ExecClient {
            workspace,
            client,
            outputs,
            postgres,
            resource_bindings,
        };

        // Attaching caught the run's parse up with the source. What that made
        // stale is rebuilt for a command that is the run's only client; one
        // attached beside others leaves the run to them. Either way the
        // command runs: what failed to build, or is stale, is said.
        let stale = if alone {
            call::rebuild_and_wait(&joined.workspace, Instant::now() + REBUILD_WAIT).await
        } else {
            joined
                .workspace
                .with_state(|state| state.stale_services().to_vec())
        };
        if !stale.is_empty() {
            warnings.push(format!(
                "the app's run serves a build of {} from before the latest change: {}",
                stale.join(", "),
                match alone {
                    true => "the source failed to build (`encore run` shows why)",
                    false => "it is being built again",
                }
            ));
        }
        Ok(joined)
    }

    /// Leaves the run: the process's stream ended. What only it kept up is
    /// stopped; the run stays open for whoever else is attached, or until it
    /// is idle.
    pub(crate) async fn leave(&self) {
        self.workspace.detach(self.client).await;
    }

    /// The run's session id, for diagnostics.
    pub(crate) fn session_id(&self) -> &str {
        &self.workspace.session
    }

    /// Points `generator`, the process's base config, at the run: every
    /// service at its proxy, and the process's traces at its collector.
    pub(crate) async fn base_config<'a>(
        &self,
        generator: RuntimeConfigGenerator<'a>,
    ) -> Result<RuntimeConfigGenerator<'a>, Status> {
        attached::base_config(&self.workspace, &self.outputs, SESSION, generator).await
    }

    /// The role the process logs in to the run's databases with, and its
    /// password, in a cluster whose superuser is `superuser`: the one of a
    /// process hosting every service, which is a member of each service's
    /// role, where the daemon keeps roles; the superuser elsewhere.
    fn sql_login(&self, superuser: (&str, &str)) -> (String, String) {
        if !roles::manages_roles(self.postgres) {
            return (superuser.0.to_string(), superuser.1.to_string());
        }
        let password = roles::role_password(superuser.1, roles::APP);
        (roles::APP.to_string(), password)
    }

    /// The run's own instance of the resource `create` asks for, as a config
    /// delta. A subscription is the services' to run: its delta is empty, so
    /// that the command does not consume it.
    async fn instance(
        &self,
        meta: &AppProto,
        env: &EnvDesc,
        deploy_id: &str,
        create: &pb::CreateInstanceRequest,
    ) -> Result<RuntimeConfig, String> {
        let name = create.encore_name.as_str();
        let kind = pb::ResourceKind::try_from(create.kind).unwrap_or_default();
        if kind == pb::ResourceKind::PubsubSubscription {
            return Ok(RuntimeConfig::default());
        }
        // A topic remapped to a name NSQ doesn't take is on neither broker:
        // the run left it out, and says why.
        if kind == pb::ResourceKind::PubsubTopic
            && let Some(why) = super::run::invalid_remapped_topic(&self.resource_bindings, name)
        {
            return Err(why);
        }
        if let Some(delta) = remapped(meta, env, deploy_id, &self.resource_bindings, kind, name) {
            return Ok(delta);
        }
        let mut delta = attached::own_instance(
            &self.workspace,
            &self.outputs,
            meta,
            SESSION,
            RuntimeConfigGenerator::new(meta, env.clone(), deploy_id),
            |username, password| self.sql_login((username, password)),
            kind,
            name,
        )
        .await?;
        attached::only(&mut delta, kind, name)?;
        Ok(delta)
    }
}

/// The delta of the database or bucket `encore_name`, as `kind` says, that
/// reaches where the app's `[resources.*]` remaps it to, or `None` if it is
/// not remapped. Nothing is started for it: it is not Encore's.
fn remapped(
    meta: &AppProto,
    env: &EnvDesc,
    deploy_id: &str,
    bindings: &ResourceBindings,
    kind: pb::ResourceKind,
    encore_name: &str,
) -> Option<RuntimeConfig> {
    // Only this one, so that the delta holds nothing else.
    let mut only = ResourceBindings::default();
    match kind {
        pb::ResourceKind::SqlDatabase => {
            let binding = bindings.postgres.get(encore_name)?;
            only.postgres
                .insert(encore_name.to_string(), binding.clone());
        }
        pb::ResourceKind::Bucket => {
            let binding = bindings.objects.get(encore_name)?;
            only.objects
                .insert(encore_name.to_string(), binding.clone());
        }
        // Whether `[resources.pubsub]` remaps it or the default broker has
        // it, it is on an NSQ of its own.
        pb::ResourceKind::PubsubTopic => {
            let remapped = bindings.pubsub_topic(encore_name)?;
            only.pubsub.insert(
                encore_name.to_string(),
                PubSubBinding::Nsq {
                    hosts: remapped.hosts,
                    topic: Some(remapped.topic),
                },
            );
        }
        _ => return None,
    }
    let mut delta = RuntimeConfigGenerator::new(meta, env.clone(), deploy_id)
        .resource_bindings(Arc::new(only))
        .for_exec();
    // The topic alone: its subscriptions are the services' to consume.
    attached::only(&mut delta, kind, encore_name).ok()?;
    Some(delta)
}

/// Drives a single `ExecOrchestration` stream after the initial handshake,
/// answering the process's requests for resources until it disconnects,
/// then leaving the run.
pub(crate) async fn drive_stream(
    client: ExecClient,
    meta: Arc<AppProto>,
    env: EnvDesc,
    deploy_id: String,
    mut inbound: tonic::Streaming<pb::ExecOrchestrationRequest>,
    tx: tokio::sync::mpsc::Sender<Result<pb::ExecOrchestrationResponse, tonic::Status>>,
    shutdown: CancellationToken,
) {
    let done = client.workspace.done();
    loop {
        tokio::select! {
            // The daemon is shutting down: end the stream.
            _ = shutdown.cancelled() => {
                tracing::info!(session = client.session_id(), "exec orchestration: daemon shutting down, ending exec stream");
                break;
            }
            // The run ended: what the process was handed reaches nothing.
            _ = done.cancelled() => {
                let out = resp(pb::exec_orchestration_response::Msg::Error(
                    pb::OrchestrationError {
                        message: "the app's run ended".to_string(),
                        fatal: true,
                        instance: None,
                    },
                ));
                let _ = tx.send(Ok(out)).await;
                break;
            }
            msg = inbound.message() => match msg {
                Ok(Some(req)) => match req.msg {
                    Some(pb::exec_orchestration_request::Msg::CreateInstance(create)) => {
                        let out = match client.instance(&meta, &env, &deploy_id, &create).await {
                            Ok(delta) => resp(pb::exec_orchestration_response::Msg::InstanceReady(
                                pb::InstanceReady {
                                    kind: create.kind,
                                    encore_name: create.encore_name,
                                    instance_id: create.instance_id,
                                    runtime_config_delta: Some(delta),
                                },
                            )),
                            // The failure is this request's alone: the others
                            // the runtime has outstanding are still to be answered.
                            Err(message) => resp(pb::exec_orchestration_response::Msg::Error(
                                pb::OrchestrationError {
                                    message,
                                    fatal: false,
                                    instance: Some(pb::FailedInstance {
                                        kind: create.kind,
                                        encore_name: create.encore_name,
                                        instance_id: create.instance_id,
                                    }),
                                },
                            )),
                        };
                        if tx.send(Ok(out)).await.is_err() {
                            break;
                        }
                    }
                    // The run's data is never released: nothing to do.
                    Some(pb::exec_orchestration_request::Msg::ReleaseInstance(_)) => {}
                    // A second Init or an empty message: ignore.
                    _ => {}
                },
                // Client closed its write half or errored: end the stream.
                _ => break,
            },
            // Client fully disconnected: nothing left to relay to.
            _ = tx.closed() => break,
        }
    }

    tracing::info!(
        session = client.session_id(),
        "exec orchestration: stream closed, leaving the run"
    );
    client.leave().await;
}

fn resp(msg: pb::exec_orchestration_response::Msg) -> pb::ExecOrchestrationResponse {
    pb::ExecOrchestrationResponse { msg: Some(msg) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A database, a bucket and a topic the app's `[resources.*]` remaps are
    /// reached where they are remapped to, as `encore run`'s services reach
    /// them.
    #[test]
    fn a_remapped_database_bucket_and_topic_are_reached_where_they_are_remapped_to() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("encore.app.json"), "{}").unwrap();
        std::fs::create_dir(tmp.path().join(".encore")).unwrap();
        std::fs::write(
            tmp.path().join(".encore/settings.toml"),
            r#"
[resources.postgres]
users = "postgres://db.example.com:5432/users_prod?user=app"

[resources.objects]
images = "s3://images-prod?region=eu-north-1"

[resources.pubsub]
orders = "nsq://nsq:4150?topic=orders_v2"
"#,
        )
        .unwrap();
        let bindings = ResolvedSettings::for_app(tmp.path())
            .unwrap()
            .resource_bindings()
            .unwrap();
        let mut resources = encore_lib::metapb::Resources::default();
        resources.sql_databases.insert(
            "users".to_string(),
            encore_lib::metapb::SqlDatabase {
                name: "users".to_string(),
                ..Default::default()
            },
        );
        resources.buckets.insert(
            "images".to_string(),
            encore_lib::metapb::Bucket {
                name: "images".to_string(),
                ..Default::default()
            },
        );
        resources.pubsub_topics.insert(
            "orders".to_string(),
            encore_lib::metapb::PubSubTopic {
                name: "orders".to_string(),
                ..Default::default()
            },
        );
        resources.pubsub_subscriptions.insert(
            "orders.ship".to_string(),
            encore_lib::metapb::PubSubSubscription {
                topic: "orders".to_string(),
                name: "ship".to_string(),
                ..Default::default()
            },
        );
        let meta = AppProto {
            data: encore_lib::metapb::Data {
                resources: Some(resources),
                ..Default::default()
            },
            ..Default::default()
        };
        let env = EnvDesc::local("app", "app");
        let remap = |kind, name| remapped(&meta, &env, "d", &bindings, kind, name);

        let sql = remap(pb::ResourceKind::SqlDatabase, "users").expect("remapped");
        let clusters = sql.infra.unwrap().resources.unwrap().sql_clusters;
        assert_eq!(clusters.len(), 1, "{clusters:?}");
        assert_eq!(clusters[0].servers[0].host, "db.example.com:5432");
        assert_eq!(clusters[0].databases[0].cloud_name, "users_prod");

        let bucket = remap(pb::ResourceKind::Bucket, "images").expect("remapped");
        let clusters = bucket.infra.unwrap().resources.unwrap().bucket_clusters;
        assert_eq!(clusters.len(), 1, "{clusters:?}");
        assert_eq!(clusters[0].buckets[0].cloud_name, "images-prod");

        // A topic on an NSQ of its own is reached there, without its
        // subscriptions.
        let topic = remap(pb::ResourceKind::PubsubTopic, "orders").expect("remapped");
        let clusters = topic.infra.unwrap().resources.unwrap().pubsub_clusters;
        assert_eq!(clusters.len(), 1, "{clusters:?}");
        assert_eq!(clusters[0].topics[0].cloud_name, "orders_v2");
        assert!(clusters[0].subscriptions.is_empty(), "{clusters:?}");

        // One remapped to a name NSQ doesn't take is on neither broker.
        let mut long = bindings.clone();
        long.pubsub.insert(
            "orders".to_string(),
            PubSubBinding::Nsq {
                hosts: vec!["nsq:4150".to_string()],
                topic: Some("o".repeat(65)),
            },
        );
        let why = crate::daemon::run::invalid_remapped_topic(&long, "orders").expect("refused");
        assert!(why.contains("is not a name NSQ takes"), "{why}");
        assert!(crate::daemon::run::invalid_remapped_topic(&bindings, "orders").is_none());

        // What is not remapped is the run's.
        assert!(remap(pb::ResourceKind::Bucket, "avatars").is_none());
        assert!(remap(pb::ResourceKind::PubsubTopic, "users").is_none());
    }
}
