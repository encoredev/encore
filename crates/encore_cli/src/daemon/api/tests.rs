use super::*;
use crate::daemon::store::DaemonStore;
use crate::daemon::{VERSION, ipc, pb};
use encore_os::ipc::UnixListener;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tonic::transport::Server;
use v3::__buffa::oneof::attach_message::Msg;
use v3::__buffa::oneof::event::Kind;
use v3::__buffa::oneof::stop_session_request::Target;

/// `path`, an app-relative path written with `/`, as the daemon reports it on
/// this platform: with its separators.
fn native(path: &str) -> String {
    std::path::Path::new(path)
        .components()
        .collect::<std::path::PathBuf>()
        .display()
        .to_string()
}

/// A daemon serving both APIs on a local socket, and a client of it.
struct Daemon {
    client: Client,
    socket: PathBuf,
    apps: Arc<AppRegistry>,
    /// What is served, for a test to set up what it runs.
    service: DaemonService,
    /// The requests in flight on the socket.
    requests: super::requests::Requests,
    shutdown: CancellationToken,
    _dir: tempfile::TempDir,
}

impl Daemon {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let incoming = ipc::Incoming(UnixListener::bind(&socket).unwrap());
        let shutdown = CancellationToken::new();
        let daemon = DaemonService::new().with_shutdown_token(shutdown.clone());
        let store = Arc::new(DaemonStore::in_memory().await.unwrap());
        let apps = Arc::new(AppRegistry::new(store));
        let api = Api::new(daemon.clone(), Some(apps.clone()));
        let requests = api.requests.clone();
        let legacy = Routes::new(pb::daemon_server::DaemonServer::new(daemon.clone()));
        let serving = shutdown.clone();
        tokio::spawn(async move {
            Server::builder()
                .add_routes(local_routes(legacy, &api))
                .serve_with_incoming_shutdown(incoming, serving.cancelled())
                .await
                .unwrap();
        });
        Self {
            client: connect(&socket),
            socket,
            apps,
            service: daemon,
            requests,
            shutdown,
            _dir: dir,
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

/// An app on disk with one service that is never started. Everything of it
/// — the app, and what the daemon kept for it — is removed when it is
/// dropped, which a test that fails does too.
struct AppOnDisk {
    root: PathBuf,
    /// The directories the daemon keeps the app's data in, by its key.
    kept: Vec<PathBuf>,
}

impl Drop for AppOnDisk {
    fn drop(&mut self) {
        for dir in std::iter::once(&self.root).chain(&self.kept) {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn app_on_disk(tag: &str) -> (PathBuf, AppOnDisk) {
    let dir = std::env::temp_dir().join(format!("encore_api_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let svc = dir.join("users");
    std::fs::create_dir_all(&svc).unwrap();
    std::fs::write(dir.join("encore.app.json"), "{}").unwrap();
    std::fs::write(
        svc.join("encore.service.json"),
        r#"{ "name": "users", "lang": "typescript",
            "dev": { "cmd": ["true"] } }"#,
    )
    .unwrap();
    std::fs::write(
        svc.join("api.ts"),
        "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
         export const avatars = new Bucket(\"avatars\");\n",
    )
    .unwrap();
    let dir = encore_lib::paths::canonicalize(&dir).unwrap();
    let identity = app_registry::identify(&dir);
    let cluster = identity.cluster(crate::daemon::infra::postgres::ClusterType::Run);
    // `<cache>/encore/{traces,objects}/<key>/<namespace>`: the key's directory
    // is the app's own.
    let kept = [
        crate::daemon::run::resources::trace_db_path_for(&cluster)
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf),
        crate::daemon::run::resources::objects_data_dir(&cluster)
            .parent()
            .map(Path::to_path_buf),
    ];
    let guard = AppOnDisk {
        root: dir.clone(),
        kept: kept.into_iter().flatten().collect(),
    };
    (dir, guard)
}

/// An HTTP client naming its TLS provider, as the daemon's clients do.
fn http() -> reqwest::Client {
    encore_platform::tls::http_client().build().unwrap()
}

async fn within<T>(what: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(20), what)
        .await
        .expect("the daemon answered in time")
}

#[tokio::test]
async fn the_local_socket_serves_both_apis() {
    let daemon = Daemon::start().await;
    within(async {
        // The older API, for the SDK core's orchestration streams: one that
        // ends before saying which app it is about is refused.
        let mut legacy = crate::daemon::connect(&daemon.socket).await.unwrap();
        let refused = legacy
            .test_orchestration(tokio_stream::empty())
            .await
            .unwrap_err();
        assert_eq!(refused.code(), tonic::Code::InvalidArgument, "{refused}");

        let response = daemon
            .client
            .host
            .version(v3::VersionRequest::default())
            .await
            .unwrap()
            .into_owned();
        assert_eq!(response.version, VERSION.as_str());
        // And which build it is, on which account and local state, as a CLI
        // works them out to compare.
        use crate::daemon::identity::Identity;
        assert_eq!(Identity::from(response), *Identity::current());
    })
    .await;
}

#[tokio::test]
async fn a_daemon_from_before_the_api_says_it_does_not_have_it() {
    // What an older daemon serves: the older API alone. The CLI tells the
    // developer to restart it on exactly this answer.
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let incoming = ipc::Incoming(UnixListener::bind(&socket).unwrap());
    let shutdown = CancellationToken::new();
    let serving = shutdown.clone();
    tokio::spawn(async move {
        Server::builder()
            .add_service(pb::daemon_server::DaemonServer::new(DaemonService::new()))
            .serve_with_incoming_shutdown(incoming, serving.cancelled())
            .await
            .unwrap();
    });
    let refused = within(connect(&socket).host.version(v3::VersionRequest::default()))
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::Unimplemented, "{refused}");
    shutdown.cancel();
}

#[tokio::test]
async fn a_cli_leaves_a_daemon_from_before_the_api_to_the_developer() {
    // It can't serve the CLI, but nor can it be asked what it runs, so it is
    // not restarted: the CLI says to restart it, and it serves on.
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let incoming = ipc::Incoming(UnixListener::bind(&socket).unwrap());
    let shutdown = CancellationToken::new();
    let serving = shutdown.clone();
    tokio::spawn(async move {
        Server::builder()
            .add_service(pb::daemon_server::DaemonServer::new(DaemonService::new()))
            .serve_with_incoming_shutdown(incoming, serving.cancelled())
            .await
            .unwrap();
    });
    let refused = within(crate::daemon_connect::connect(&socket))
        .await
        .err()
        .expect("the CLI refuses a daemon from before the API");
    assert!(
        refused
            .to_string()
            .contains("Restart it with `encore daemon`"),
        "{refused:#}"
    );
    assert!(within(crate::daemon::connect(&socket)).await.is_ok());
    shutdown.cancel();
}

#[tokio::test]
async fn a_cli_neither_uses_nor_restarts_a_daemon_that_does_not_answer() {
    // A stuck one, say: its socket takes connections, and nothing answers on
    // them. It may be on another account, and running an app.
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let _stuck = UnixListener::bind(&socket).unwrap();
    let refused = within(crate::daemon_connect::connect(&socket))
        .await
        .err()
        .expect("the CLI refuses a daemon that does not answer");
    assert!(
        refused
            .to_string()
            .contains("didn't say which Encore it is"),
        "{refused:#}"
    );
}

/// Whether the daemon says a restart would stop nothing.
async fn says_idle(daemon: &Daemon) -> bool {
    within(daemon.client.host.version(v3::VersionRequest::default()))
        .await
        .unwrap()
        .into_owned()
        .idle
}

#[tokio::test]
async fn a_daemon_is_not_idle_while_a_request_is_in_flight() {
    // A stream held open, as the runtime holds one for as long as the tests
    // of `encore test` run.
    let daemon = Daemon::start().await;
    let mut legacy = within(crate::daemon::connect(&daemon.socket))
        .await
        .unwrap();
    let held = tokio::spawn(async move {
        let _ = legacy
            .test_orchestration(tokio_stream::pending::<pb::TestOrchestrationRequest>())
            .await;
    });
    within(async {
        while says_idle(&daemon).await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    held.abort();
    within(async {
        while !daemon.requests.none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
}

#[tokio::test]
async fn a_daemon_is_not_idle_while_a_job_runs_with_no_workspace_open() {
    // A test run an agent asked for over MCP: the daemon runs it on its own,
    // with no workspace open and no request in flight.
    let daemon = Daemon::start().await;
    let app = tempfile::tempdir().unwrap();
    daemon.service.jobs.record(
        app.path(),
        crate::daemon::trace::TraceStore::in_memory().await.unwrap(),
        pb::Job {
            id: "test-1".to_string(),
            kind: "test".to_string(),
            state: "running".to_string(),
            ..Default::default()
        },
    );
    assert!(!says_idle(&daemon).await);
}

#[tokio::test]
async fn a_request_has_to_say_which_workspace() {
    let daemon = Daemon::start().await;
    within(async {
        let unnamed = daemon
            .client
            .workspaces
            .get_state(v3::GetStateRequest::default())
            .await
            .unwrap_err();
        assert_eq!(unnamed.code, ErrorCode::InvalidArgument, "{unnamed}");

        let by_ref = |reference: &str| v3::GetStateRequest {
            workspace: buffa::MessageField::some(v3::WorkspaceRef {
                by: Some(By::Ref(reference.to_string())),
                ..Default::default()
            }),
            ..Default::default()
        };
        let unknown = daemon
            .client
            .workspaces
            .get_state(by_ref("nope#feature"))
            .await
            .unwrap_err();
        assert_eq!(unknown.code, ErrorCode::NotFound, "{unknown}");
        let malformed = daemon
            .client
            .workspaces
            .get_state(by_ref("#feature"))
            .await
            .unwrap_err();
        assert_eq!(malformed.code, ErrorCode::InvalidArgument, "{malformed}");
    })
    .await;
}

#[tokio::test]
async fn an_app_is_listed_once_seen_and_named_by_its_ref() {
    let daemon = Daemon::start().await;
    let (app, cleanup) = app_on_disk("list");
    within(async {
        let list = || async {
            daemon
                .client
                .apps
                .list(v3::ListAppsRequest::default())
                .await
                .unwrap()
                .into_owned()
                .apps
        };
        assert!(list().await.is_empty());

        let identity = daemon.apps.track(&app);
        let apps = list().await;
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].id, identity.key);
        assert_eq!(apps[0].name, identity.key);
        assert!(!apps[0].linked);
        let workspace = &apps[0].workspaces[0];
        assert_eq!(workspace.r#ref, identity.key);
        assert_eq!(workspace.name, "default");
        assert_eq!(workspace.namespace, "default");
        assert_eq!(workspace.app_root, app.to_string_lossy());
        assert!(workspace.last_seen_unix_ms > 0);
        assert!(!workspace.open);

        // The ref is what a dashboard names it by: it reaches the same app.
        let state = daemon
            .client
            .workspaces
            .get_state(v3::GetStateRequest {
                workspace: buffa::MessageField::some(v3::WorkspaceRef {
                    by: Some(By::Ref(workspace.r#ref.clone())),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned();
        assert_eq!(state.app_root, app.to_string_lossy());
        assert_eq!(state.r#ref, workspace.r#ref);
        assert_eq!(state.workspace, "default");
        assert!(!state.open);

        // Forgotten, it is no longer listed, and is not there to forget twice.
        let forget = || async {
            daemon
                .client
                .apps
                .forget(v3::ForgetWorkspaceRequest {
                    workspace: workspace_at(&app),
                    ..Default::default()
                })
                .await
                .unwrap()
                .into_owned()
                .forgotten
        };
        assert!(forget().await);
        assert!(!forget().await);
        assert!(list().await.is_empty());
    })
    .await;
    drop(cleanup);
}

#[tokio::test]
async fn tracking_an_app_lists_it_and_opens_nothing() {
    let daemon = Daemon::start().await;
    let (app, cleanup) = app_on_disk("track");
    within(async {
        let tracked = daemon
            .client
            .apps
            .track(v3::TrackAppRequest {
                workspace: workspace_at(&app),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned();
        let identity = app_registry::identify(&app);
        assert_eq!(tracked.app_id, identity.app_id());
        // This daemon serves no HTTP: there is no dashboard to point at.
        assert_eq!(tracked.dashboard_url, "");

        // Listed, and not opened.
        let apps = daemon
            .client
            .apps
            .list(v3::ListAppsRequest::default())
            .await
            .unwrap()
            .into_owned()
            .apps;
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].workspaces[0].app_root, app.to_string_lossy());
        assert!(!apps[0].workspaces[0].open);

        // A directory that is not an app is refused.
        let elsewhere = tempfile::tempdir().unwrap();
        let refused = daemon
            .client
            .apps
            .track(v3::TrackAppRequest {
                workspace: workspace_at(elsewhere.path()),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("not an Encore app"),
            "{refused}"
        );
    })
    .await;
    drop(cleanup);
}

#[tokio::test]
async fn a_v1_app_being_upgraded_is_reached_by_its_ref() {
    let daemon = Daemon::start().await;
    let dir = tempfile::tempdir().unwrap();
    let root = encore_lib::paths::canonicalize(dir.path()).unwrap();
    std::fs::write(root.join("encore.app"), r#"{"id": "automativity"}"#).unwrap();
    std::fs::write(
        root.join("package.json"),
        r#"{"dependencies": {"encore.dev": "^1.50.0"}}"#,
    )
    .unwrap();
    within(async {
        daemon
            .client
            .migrations
            .get(v3::GetMigrationRequest {
                workspace: workspace_at(&root),
                ..Default::default()
            })
            .await
            .unwrap();
        // The ref the migration's dashboard URL names it by.
        let app_ref = daemon.apps.identify(&root).app_ref();
        assert_eq!(app_ref, "automativity");
        let migration = daemon
            .client
            .migrations
            .get(v3::GetMigrationRequest {
                workspace: buffa::MessageField::some(v3::WorkspaceRef {
                    by: Some(By::Ref(app_ref)),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned();
        assert_eq!(migration.app_root, root.to_string_lossy());

        // `encore dashboard` tracks it as any app.
        let tracked = daemon
            .client
            .apps
            .track(v3::TrackAppRequest {
                workspace: workspace_at(&root),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned();
        assert_eq!(tracked.app_id, daemon.apps.identify(&root).app_id());
    })
    .await;
}

#[tokio::test]
async fn the_dashboard_shows_a_checkout_by_its_ref() {
    let daemon = Daemon::start().await;
    let (app, cleanup) = app_on_disk("dashboard_ref");
    let root = Path::new(&app);
    // Linked, so the app is named by its Encore Cloud id.
    std::fs::write(root.join("encore.app.json"), r#"{ "id": "shop-ab12" }"#).unwrap();
    let git = |dir: &Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=Test", "-c", "user.email=test@encore.dev"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(root, &["init", "--quiet"]);
    git(root, &["add", "--all"]);
    git(root, &["commit", "--quiet", "--message", "commit"]);
    let feature = root.with_file_name(format!(
        "{}-feature",
        root.file_name().unwrap().to_str().unwrap()
    ));
    let _ = std::fs::remove_dir_all(&feature);
    git(
        root,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "feature",
            feature.to_str().unwrap(),
        ],
    );
    let feature = encore_lib::paths::canonicalize(&feature).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let api = Api::new(
        DaemonService::new().with_shutdown_token(daemon.shutdown.clone()),
        Some(daemon.apps.clone()),
    );
    api.serve_http_at(addr);
    serve_http(listener, &api);

    let track = |root: PathBuf| async move {
        let res = http()
            .post(format!("http://{addr}/encore.daemon.v3.Apps/Track"))
            .header("content-type", "application/json")
            .body(serde_json::json!({ "workspace": { "appRoot": root } }).to_string())
            .send()
            .await
            .unwrap();
        assert!(res.status().is_success());
        let tracked: serde_json::Value = serde_json::from_str(&res.text().await.unwrap()).unwrap();
        tracked["dashboardUrl"].as_str().unwrap().to_string()
    };
    within(async {
        // The default checkout is named by the app's id alone.
        assert_eq!(
            track(root.to_path_buf()).await,
            format!("http://{addr}/shop-ab12")
        );
        // Another is named by its ref, whose `#` is escaped: in a URL it
        // would start the fragment.
        let workspace = daemon.apps.identify(&feature).workspace;
        assert_ne!(workspace, "default");
        assert_eq!(
            track(feature.clone()).await,
            format!("http://{addr}/shop-ab12%23{workspace}")
        );
    })
    .await;
    git(
        root,
        &["worktree", "remove", "--force", feature.to_str().unwrap()],
    );
    let _ = std::fs::remove_dir_all(&feature);
    drop(cleanup);
}

#[tokio::test]
async fn a_workspace_is_created_listed_and_removed() {
    let daemon = Daemon::start().await;
    let (app, cleanup) = app_on_disk("create_workspace");
    let root = Path::new(&app);
    let git = |dir: &Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=Test", "-c", "user.email=test@encore.dev"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(root, &["init", "--quiet"]);
    git(root, &["add", "--all"]);
    git(root, &["commit", "--quiet", "--message", "commit"]);
    // A branch whose tree has no app in it, left beside the checkout's.
    git(root, &["rm", "--quiet", "--cached", "encore.app.json"]);
    git(root, &["commit", "--quiet", "--message", "no app"]);
    git(root, &["branch", "no-app"]);
    git(root, &["reset", "--quiet", "--soft", "HEAD~1"]);
    git(root, &["add", "--all"]);
    let checkouts = tempfile::tempdir().unwrap();
    let checkouts = encore_lib::paths::canonicalize(checkouts.path()).unwrap();
    let apps = &daemon.client.apps;
    let create = |name: &str, copy_from: &str, empty: bool| {
        apps.create_workspace(v3::CreateWorkspaceRequest {
            workspace: workspace_at(root),
            name: name.to_string(),
            path: checkouts.join(name).to_string_lossy().into_owned(),
            copy_from: copy_from.to_string(),
            empty,
            ..Default::default()
        })
    };
    let names = || async {
        apps.list(v3::ListAppsRequest::default())
            .await
            .unwrap()
            .into_owned()
            .apps
            .into_iter()
            .flat_map(|app| app.workspaces)
            .map(|workspace| workspace.name)
            .collect::<Vec<_>>()
    };

    within(async {
        // The app's main checkout is known first, as the dashboard's would be.
        daemon.apps.track(root);

        let made = create("feature", "", false)
            .await
            .unwrap()
            .into_owned()
            .workspace
            .into_option()
            .unwrap();
        assert_eq!(made.name, "feature");
        assert_eq!(made.vcs, "git");
        assert_eq!(made.namespace, "feature");
        let feature = checkouts.join("feature");
        assert_eq!(made.app_root, feature.to_string_lossy());
        assert!(feature.join("encore.app.json").exists());
        assert!(made.r#ref.ends_with("#feature"), "{}", made.r#ref);
        // The same app, listed beside the main checkout.
        let mut listed = names().await;
        listed.sort();
        assert_eq!(listed, ["default", "feature"]);

        // Its branch is one to start the next from, beside the one checked
        // out here, which an empty revision starts from.
        let list = |limit: u32| {
            apps.list_revisions(v3::ListRevisionsRequest {
                workspace: workspace_at(root),
                limit,
                ..Default::default()
            })
        };
        let listed = list(0).await.unwrap().into_owned();
        assert_eq!(listed.vcs, "git");
        assert!(
            listed
                .revisions
                .iter()
                .any(|r| r.name == "feature" && !r.current)
        );
        assert_eq!(listed.revisions.iter().filter(|r| r.current).count(), 1);
        assert_eq!(list(1).await.unwrap().into_owned().revisions.len(), 1);

        // Not twice.
        let again = create("feature", "", false).await.unwrap_err();
        assert_eq!(again.code, connectrpc::ErrorCode::AlreadyExists, "{again}");
        // A checkout of a revision with no app in it is no workspace of it.
        let no_app = apps
            .create_workspace(v3::CreateWorkspaceRequest {
                workspace: workspace_at(root),
                name: "old".to_string(),
                revision: "no-app".to_string(),
                path: checkouts.join("old").to_string_lossy().into_owned(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(
            no_app.code,
            connectrpc::ErrorCode::FailedPrecondition,
            "{no_app}"
        );
        assert!(!checkouts.join("old").exists());
        // Nor is anything made of, or removed from, a repository that is no app.
        let elsewhere = tempfile::tempdir().unwrap();
        git(elsewhere.path(), &["init", "--quiet"]);
        let not_app = apps
            .create_workspace(v3::CreateWorkspaceRequest {
                workspace: workspace_at(elsewhere.path()),
                name: "other".to_string(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(
            not_app.code,
            connectrpc::ErrorCode::InvalidArgument,
            "{not_app}"
        );
        let not_app = apps
            .remove_workspace(v3::RemoveWorkspaceRequest {
                workspace: workspace_at(elsewhere.path()),
                force: true,
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(
            not_app.code,
            connectrpc::ErrorCode::InvalidArgument,
            "{not_app}"
        );

        // One way to start its data, not two.
        let both = create("both", "default", true).await.unwrap_err();
        assert_eq!(both.code, connectrpc::ErrorCode::InvalidArgument, "{both}");
        // Data that cannot be set up as asked leaves no checkout behind.
        let unforked = create("unforked", "nothing-here", false).await.unwrap_err();
        assert_ne!(unforked.code, connectrpc::ErrorCode::Unknown, "{unforked}");
        assert!(!checkouts.join("unforked").exists());
        assert!(!names().await.contains(&"unforked".to_string()));

        // A change not committed is kept, unless it is to be lost.
        std::fs::write(feature.join("new.ts"), "export {}").unwrap();
        let remove = |force: bool| {
            apps.remove_workspace(v3::RemoveWorkspaceRequest {
                workspace: workspace_at(&feature),
                force,
                ..Default::default()
            })
        };
        let kept = remove(false).await.unwrap_err();
        assert_eq!(
            kept.code,
            connectrpc::ErrorCode::FailedPrecondition,
            "{kept}"
        );
        assert!(feature.exists());
        remove(true).await.unwrap();
        assert!(!feature.exists());
        assert_eq!(names().await, ["default"]);

        // One whose app file was deleted, not committed, is no app by its
        // directory, but still the app's by its ref, and removed by force.
        let gone = create("gone", "", false)
            .await
            .unwrap()
            .into_owned()
            .workspace
            .into_option()
            .unwrap();
        let gone_root = checkouts.join("gone");
        std::fs::remove_file(gone_root.join("encore.app.json")).unwrap();
        let by_dir = apps
            .remove_workspace(v3::RemoveWorkspaceRequest {
                workspace: workspace_at(&gone_root),
                force: true,
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(
            by_dir.code,
            connectrpc::ErrorCode::InvalidArgument,
            "{by_dir}"
        );
        apps.remove_workspace(v3::RemoveWorkspaceRequest {
            workspace: buffa::MessageField::some(v3::WorkspaceRef {
                by: Some(v3::__buffa::oneof::workspace_ref::By::Ref(
                    gone.r#ref.clone(),
                )),
                ..Default::default()
            }),
            force: true,
            ..Default::default()
        })
        .await
        .unwrap();
        assert!(!gone_root.exists());

        // Without Encore's mark either, the folder may be another checkout
        // made at the same path since: it is not removed by the old ref.
        let reused = create("reused", "", false)
            .await
            .unwrap()
            .into_owned()
            .workspace
            .into_option()
            .unwrap();
        let reused_root = checkouts.join("reused");
        std::fs::remove_file(reused_root.join("encore.app.json")).unwrap();
        std::fs::remove_dir_all(reused_root.join(".encore")).unwrap();
        let refused = apps
            .remove_workspace(v3::RemoveWorkspaceRequest {
                workspace: buffa::MessageField::some(v3::WorkspaceRef {
                    by: Some(v3::__buffa::oneof::workspace_ref::By::Ref(
                        reused.r#ref.clone(),
                    )),
                    ..Default::default()
                }),
                force: true,
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(
            refused.code,
            connectrpc::ErrorCode::FailedPrecondition,
            "{refused}"
        );
        assert!(reused_root.exists());
        git(
            root,
            &[
                "worktree",
                "remove",
                "--force",
                reused_root.to_str().unwrap(),
            ],
        );

        // The main checkout is never removed.
        let main = apps
            .remove_workspace(v3::RemoveWorkspaceRequest {
                workspace: workspace_at(root),
                force: true,
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(
            main.code,
            connectrpc::ErrorCode::FailedPrecondition,
            "{main}"
        );
        assert!(root.join("encore.app.json").exists());
    })
    .await;
    drop(cleanup);
}

/// The next message of an `Attach` stream.
macro_rules! next {
    ($stream:expr) => {
        within($stream.message())
            .await
            .unwrap()
            .expect("the stream carries on")
            .to_owned_message()
            .msg
            .expect("a message says something")
    };
}

#[tokio::test]
async fn a_worker_is_stopped_and_restarted_by_its_name() {
    let daemon = Daemon::start().await;
    let (app, _cleanup) = app_on_disk("worker_units");
    // The app's `users` service, with a Worker.
    std::fs::write(
        app.join("users").join("encore.service.json"),
        r#"{ "name": "users", "lang": "typescript",
            "dev": { "cmd": ["true"] },
            "workers": { "indexer": { "dev": { "cmd": ["true"] } } } }"#,
    )
    .unwrap();
    let mut client = within(daemon.client.workspaces.attach(v3::AttachRequest {
        workspace: workspace_at(&app),
        client: "test".to_string(),
        ..Default::default()
    }))
    .await
    .unwrap();
    // Parsed and serving once it has started.
    loop {
        if let Msg::Event(event) = next!(client)
            && matches!(event.kind, Some(Kind::Started(_)))
        {
            break;
        }
    }

    within(daemon.client.workspaces.stop(v3::StopUnitRequest {
        workspace: workspace_at(&app),
        unit: "users.indexer".into(),
        ..Default::default()
    }))
    .await
    .unwrap();
    within(daemon.client.workspaces.restart(v3::RestartUnitRequest {
        workspace: workspace_at(&app),
        unit: "users.indexer".into(),
        ..Default::default()
    }))
    .await
    .unwrap();
    // One the service does not declare is not.
    let refused = within(daemon.client.workspaces.stop(v3::StopUnitRequest {
        workspace: workspace_at(&app),
        unit: "users.nobody".into(),
        ..Default::default()
    }))
    .await
    .unwrap_err();
    assert_eq!(refused.code, ErrorCode::NotFound, "{refused}");
}

/// The terminal may see progress before Attached. Keep the stream open
/// throughout FinishRun, as the CLI does.
async fn terminal(daemon: &Daemon, app: &Path, opened: bool) -> (impl Send, v3::FinishRunRequest) {
    let mut stream = within(
        daemon.client.workspaces.attach(v3::AttachRequest {
            workspace: workspace_at(app),
            client: "encore run".into(),
            interactive: true,
            ports: opened
                .then(|| v3::Ports {
                    port: vec!["0".into()],
                    ..Default::default()
                })
                .into(),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    let mut progress = Vec::new();
    let attached = loop {
        match next!(stream) {
            Msg::Progress(phase) => progress.push(phase),
            Msg::Attached(info) => break info,
            other => panic!("unexpected startup message {other:?}"),
        }
    };
    assert_eq!(attached.opened, opened);
    if opened {
        assert_eq!(progress, ["Starting infrastructure", "Starting services"]);
    }
    let state = attached.state.as_option().unwrap();
    assert!(!state.session.is_empty());
    (
        stream,
        v3::FinishRunRequest {
            session: state.session.clone(),
            client_id: attached.client_id,
            ..Default::default()
        },
    )
}

#[tokio::test]
async fn foreground_interrupt_frees_the_port_and_cannot_stop_a_replacement() {
    let daemon = Daemon::start().await;
    let (app, _cleanup) = app_on_disk("foreground_stop");
    let (_first_stream, first) = terminal(&daemon, &app, true).await;
    let registry = &daemon.service.workspaces;
    let addr = registry.get(&app).unwrap().app_addr().unwrap();
    let api = &daemon.client.workspaces;
    let reply = within(api.finish_run(first.clone()))
        .await
        .unwrap()
        .into_owned();
    assert!(reply.stopped);
    assert!(registry.get(&app).is_none());
    assert!(std::net::TcpStream::connect(addr).is_err());
    let (_second_stream, second) = terminal(&daemon, &app, true).await;
    assert_eq!(
        within(api.finish_run(first)).await.unwrap_err().code,
        ErrorCode::NotFound
    );
    assert_eq!(registry.get(&app).unwrap().session, second.session);
    assert!(
        within(api.finish_run(second))
            .await
            .unwrap()
            .into_owned()
            .stopped
    );
}

#[tokio::test]
async fn cancelling_finish_run_still_stops_the_app_and_refuses_new_clients() {
    let daemon = Daemon::start().await;
    let (app, _cleanup) = app_on_disk("cancel_finish");
    let (_stream, owner) = terminal(&daemon, &app, true).await;
    let ws = daemon.service.workspaces.get(&app).unwrap();
    let addr = ws.app_addr().unwrap();

    // A second interrupt drops the handler after it has decided to stop,
    // but before the stop command fits in the driver's queue.
    let held = ws.control().hold_commands().await;
    tokio::select! {
        biased;
        result = ws.finish_run(owner.client_id, false) => panic!("finished early: {result:?}"),
        _ = std::future::ready(()) => {}
    }

    let join = within(daemon.client.workspaces.attach(v3::AttachRequest {
        workspace: workspace_at(&app),
        session: v3::SessionChoice::SESSION_CHOICE_OPEN.into(),
        ..Default::default()
    }))
    .await;
    let refused = match join {
        Err(err) => err,
        Ok(mut stream) => match within(stream.message()).await {
            Err(err) => err,
            Ok(_) => panic!("a closing session must reject the attachment"),
        },
    };
    assert_eq!(refused.code, ErrorCode::FailedPrecondition, "{refused}");

    drop(held);
    within(ws.done().cancelled()).await;
    assert!(std::net::TcpStream::connect(addr).is_err());
}

#[tokio::test]
async fn foreground_interrupt_respects_other_terminals_and_the_clients_that_joined() {
    let daemon = Daemon::start().await;
    let (app, _cleanup) = app_on_disk("foreground_shared");
    let (owner_stream, owner) = terminal(&daemon, &app, true).await;
    let (_other_stream, other) = terminal(&daemon, &app, false).await;
    assert_eq!(owner.session, other.session);
    let api = &daemon.client.workspaces;
    let reply = within(api.finish_run(owner)).await.unwrap().into_owned();
    assert!(!reply.stopped);
    assert!(!reply.app_url.is_empty());
    // Even as the only remaining terminal, the joiner doesn't own this run.
    drop(owner_stream);
    let ws = daemon.service.workspaces.get(&app).unwrap();
    within(async {
        while ws.state().clients.len() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(
        !within(api.finish_run(other))
            .await
            .unwrap()
            .into_owned()
            .stopped
    );
    ws.stop().await;
}

#[tokio::test]
async fn foreground_interrupt_preserves_an_agent_even_between_calls() {
    let daemon = Daemon::start().await;
    let (app, _cleanup) = app_on_disk("foreground_agent");
    let (_owner_stream, owner) = terminal(&daemon, &app, true).await;
    let ws = daemon.service.workspaces.get(&app).unwrap();
    ws.default_live_reload(false).await;
    let reply = within(daemon.client.workspaces.finish_run(owner))
        .await
        .unwrap()
        .into_owned();
    assert!(!reply.stopped);
    assert!(!ws.is_closed());
    ws.stop().await;
}

#[tokio::test]
async fn background_run_keeps_one_client_across_streams() {
    let daemon = Daemon::start().await;
    let (app, _cleanup) = app_on_disk("foreground_background");
    let api = &daemon.client.workspaces;
    for opened in [true, false] {
        let (_run_stream, run) = terminal(&daemon, &app, opened).await;
        let reply = within(api.finish_run(v3::FinishRunRequest {
            background: true,
            ..run
        }))
        .await
        .unwrap()
        .into_owned();
        assert!(!reply.stopped);
        assert!(reply.app_url.starts_with("http://127.0.0.1:"));
    }
    let ws = daemon.service.workspaces.get(&app).unwrap();
    let state = ws.state();
    assert_eq!(state.clients.len(), 1);
    assert_eq!(state.clients[0].name, "encore run -d");
    within(ws.stop()).await;
}

#[tokio::test]
async fn a_client_attaches_and_is_told_what_happens() {
    let daemon = Daemon::start().await;
    let (app, cleanup) = app_on_disk("attach");
    let attach = |client: &str| v3::AttachRequest {
        workspace: workspace_at(&app),
        client: client.to_string(),
        ..Default::default()
    };

    // The first to need the app opens it, and reads the run from its start.
    let mut first = within(daemon.client.workspaces.attach(attach("first")))
        .await
        .unwrap();
    let Msg::Attached(attached) = next!(first) else {
        panic!("the first message says who the client is");
    };
    assert!(attached.client_id > 0);
    assert!(attached.watch);
    let state = attached.state.as_option().expect("how things stand");
    assert!(state.open);
    assert_eq!(state.app_root, app.to_string_lossy());
    assert!(state.units.is_empty(), "nothing has been reported yet");

    // What the run then says is told as events, each after the one before.
    let (mut seq, mut started, mut seen_service) = (state.cursor, false, false);
    // Everything it said, for a failure to show.
    let mut said = Vec::new();
    while !(started && seen_service) {
        match next!(first) {
            Msg::Event(event) => {
                said.push(format!("{:?}", event.kind));
                assert!(event.seq > seq, "events come in order");
                seq = event.seq;
                match &event.kind {
                    Some(Kind::Started(run)) => {
                        started = true;
                        assert!(run.proxy_url.starts_with("http://127.0.0.1:"));
                    }
                    Some(Kind::Unit(unit)) if unit.name == "users" => seen_service = true,
                    _ => {}
                }
            }
            Msg::Refresh(event) => assert_eq!(event.seq, 0, "a refresh is not stored"),
            other => panic!("unexpected {other:?} after:\n{}", said.join("\n")),
        }
    }

    // A second client is told how things stand rather than how they came to.
    let mut second = within(daemon.client.workspaces.attach(attach("second")))
        .await
        .unwrap();
    let Msg::Attached(attached) = next!(second) else {
        panic!("the first message says who the client is");
    };
    let state = attached.state.as_option().expect("how things stand");
    assert!(state.started.is_set());
    assert!(state.units.iter().any(|unit| unit.name == "users"));
    assert!(state.clients.iter().any(|client| client.name == "first"));
    assert!(state.cursor >= seq);

    // Both are listed for as long as they are attached.
    let state = || async {
        daemon
            .client
            .workspaces
            .get_state(v3::GetStateRequest {
                workspace: workspace_at(&app),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned()
    };
    let clients = |state: &v3::State| -> Vec<String> {
        state.clients.iter().map(|c| c.name.clone()).collect()
    };
    assert_eq!(clients(&within(state()).await), ["first", "second"]);

    // What the app does not declare cannot be stopped or restarted.
    let refused = within(daemon.client.workspaces.stop(v3::StopUnitRequest {
        workspace: workspace_at(&app),
        unit: "nobody".into(),
        ..Default::default()
    }))
    .await
    .unwrap_err();
    assert_eq!(refused.code, ErrorCode::NotFound, "{refused}");
    let refused = within(daemon.client.workspaces.restart(v3::RestartUnitRequest {
        workspace: workspace_at(&app),
        unit: "nobody".into(),
        ..Default::default()
    }))
    .await
    .unwrap_err();
    assert_eq!(refused.code, ErrorCode::NotFound, "{refused}");

    // Ending the stream is leaving.
    drop(second);
    within(async {
        while clients(&state().await) != ["first"] {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;

    // Open, the workspace is a session, listed with its app and its state.
    let listed = within(
        daemon
            .client
            .sessions
            .list(v3::ListSessionsRequest::default()),
    )
    .await
    .unwrap()
    .into_owned();
    let [session] = &listed.sessions[..] else {
        panic!("one session: {:?}", listed.sessions);
    };
    assert!(
        session.id.starts_with("s-") && session.id.len() == 8,
        "{}",
        session.id
    );
    let session_state = session.state.as_option().expect("its state");
    assert_eq!(session_state.app_root, app.to_string_lossy());
    assert_eq!(session_state.session, session.id);
    assert!(session_state.units.iter().any(|unit| unit.name == "users"));
    assert_eq!(within(state()).await.session, session.id);

    // Stopped by its id, the session ends, and the client that was watching
    // is told so. The app has no Postgres database: there was no cluster.
    let stopped = within(daemon.client.sessions.stop(v3::StopSessionRequest {
        target: Some(Target::Session(session.id.clone())),
        ..Default::default()
    }))
    .await
    .unwrap()
    .into_owned();
    assert_eq!(
        stopped.session.as_option().map(|s| s.id.clone()),
        Some(session.id.clone())
    );
    assert_eq!(
        stopped.postgres_cluster.as_known(),
        Some(v3::PostgresClusterStop::POSTGRES_CLUSTER_STOP_NONE)
    );
    // No test of it has run: it had no test session, and no test cluster.
    assert!(stopped.test_session.as_option().is_none());
    assert_eq!(
        stopped.test_postgres_cluster.as_known(),
        Some(v3::PostgresClusterStop::POSTGRES_CLUSTER_STOP_NONE)
    );
    loop {
        if let Msg::Closed(_) = next!(first) {
            break;
        }
    }
    assert!(within(first.message()).await.unwrap().is_none());
    assert!(!within(state()).await.open);
    let listed = within(
        daemon
            .client
            .sessions
            .list(v3::ListSessionsRequest::default()),
    )
    .await
    .unwrap()
    .into_owned();
    assert!(listed.sessions.is_empty(), "{:?}", listed.sessions);

    // What it did is still there to read, as the events it was told.
    let read = within(daemon.client.telemetry.query(v3::QueryEventsRequest {
        workspace: workspace_at(&app),
        ..Default::default()
    }))
    .await
    .unwrap()
    .into_owned();
    assert!(
        read.events
            .iter()
            .any(|event| matches!(event.kind, Some(Kind::Started(_))))
    );
    assert!(read.cursor >= seq);

    // Until it is cleared; the cursor carries on from where it was.
    within(daemon.client.telemetry.clear(v3::ClearTelemetryRequest {
        workspace: workspace_at(&app),
        ..Default::default()
    }))
    .await
    .unwrap();
    let cleared = within(daemon.client.telemetry.query(v3::QueryEventsRequest {
        workspace: workspace_at(&app),
        newest: true,
        limit: 10,
        ..Default::default()
    }))
    .await;
    // With no run recorded any more there is none to read.
    match cleared {
        Ok(read) => assert!(read.into_owned().events.is_empty()),
        Err(err) => assert_eq!(err.code, ErrorCode::NotFound, "{err}"),
    }
    drop(cleanup);
}

#[tokio::test]
async fn the_metrics_a_workspace_reported_are_listed_and_read() {
    use encore_telemetry::otlp::collector::metrics::v1::ExportMetricsServiceRequest;
    use encore_telemetry::otlp::common::v1::{AnyValue, InstrumentationScope, KeyValue, any_value};
    use encore_telemetry::otlp::metrics::v1::{
        AggregationTemporality, Exemplar, Histogram, HistogramDataPoint, Metric, NumberDataPoint,
        ResourceMetrics, ScopeMetrics, Sum, exemplar, metric, number_data_point,
    };
    use encore_telemetry::otlp::resource::v1::Resource;
    use v3::__buffa::oneof::metric_value::Value;

    let daemon = Daemon::start().await;
    let (app, cleanup) = app_on_disk("metrics");
    // Declared, never recorded to.
    std::fs::write(
        app.join("users/metrics.ts"),
        "import { Counter } from \"@encore.dev/sdk/metrics\";\n\
         /** Users logged in. */\n\
         export const logins = new Counter(\"logins\", { unit: \"{user}\" });\n\
         export const placed = new Counter(\"placed\", { scope: \"shared\", unit: \"{order}\" });\n",
    )
    .unwrap();
    // A shared metric is declared once; another service binds it by name.
    std::fs::create_dir_all(app.join("billing")).unwrap();
    std::fs::write(
        app.join("billing/encore.service.json"),
        r#"{ "name": "billing", "lang": "typescript",
            "dev": { "cmd": ["true"] } }"#,
    )
    .unwrap();
    std::fs::write(
        app.join("billing/metrics.ts"),
        "import { Counter } from \"@encore.dev/sdk/metrics\";\n\
         export const placed = Counter.named(\"placed\");\n",
    )
    .unwrap();
    let kv = |key: &str, value: &str| KeyValue {
        key: key.into(),
        value: Some(AnyValue {
            value: Some(any_value::Value::StringValue(value.into())),
        }),
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64;
    let count = |status: &str, time: u64, n: i64| NumberDataPoint {
        attributes: vec![kv("status", status)],
        start_time_unix_nano: 1,
        time_unix_nano: time,
        value: Some(number_data_point::Value::AsInt(n)),
        ..Default::default()
    };
    let export = |time: u64, paid: i64| ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
            resource: Some(Resource {
                attributes: vec![kv("service.name", "users")],
                ..Default::default()
            }),
            scope_metrics: vec![ScopeMetrics {
                metrics: vec![
                    Metric {
                        name: "signups".into(),
                        unit: "{user}".into(),
                        data: Some(metric::Data::Sum(Sum {
                            data_points: vec![count("paid", time, paid), count("free", time, 1)],
                            aggregation_temporality: AggregationTemporality::Cumulative as i32,
                            is_monotonic: true,
                        })),
                        ..Default::default()
                    },
                    Metric {
                        name: "latency".into(),
                        unit: "s".into(),
                        data: Some(metric::Data::Histogram(Histogram {
                            data_points: vec![HistogramDataPoint {
                                time_unix_nano: time,
                                count: 2,
                                sum: Some(0.4),
                                bucket_counts: vec![0, 2, 0],
                                explicit_bounds: vec![1.0, 3.0],
                                exemplars: vec![Exemplar {
                                    time_unix_nano: time,
                                    value: Some(exemplar::Value::AsDouble(0.2)),
                                    trace_id: vec![0xab; 16],
                                    span_id: vec![0xcd; 8],
                                    ..Default::default()
                                }],
                                ..Default::default()
                            }],
                            aggregation_temporality: AggregationTemporality::Cumulative as i32,
                        })),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        }],
    };
    // Of the scope `encore`: the shared `placed`, merged across services, and
    // the built-in `db.client.operation.duration`, each service's own.
    let encore = |service: &str, time: u64, n: i64| ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
            resource: Some(Resource {
                attributes: vec![kv("service.name", service)],
                ..Default::default()
            }),
            scope_metrics: vec![ScopeMetrics {
                scope: Some(InstrumentationScope {
                    name: "encore".into(),
                    ..Default::default()
                }),
                metrics: vec![
                    Metric {
                        name: "placed".into(),
                        unit: "{order}".into(),
                        data: Some(metric::Data::Sum(Sum {
                            data_points: vec![NumberDataPoint {
                                start_time_unix_nano: 1,
                                time_unix_nano: time,
                                value: Some(number_data_point::Value::AsInt(n)),
                                ..Default::default()
                            }],
                            aggregation_temporality: AggregationTemporality::Cumulative as i32,
                            is_monotonic: true,
                        })),
                        ..Default::default()
                    },
                    Metric {
                        name: "db.client.operation.duration".into(),
                        unit: "s".into(),
                        data: Some(metric::Data::Histogram(Histogram {
                            data_points: vec![HistogramDataPoint {
                                time_unix_nano: time,
                                count: n as u64,
                                sum: Some(0.01),
                                ..Default::default()
                            }],
                            aggregation_temporality: AggregationTemporality::Cumulative as i32,
                        })),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        }],
    };
    let identity = app_registry::identify(&app);
    let cluster = identity.cluster(crate::daemon::infra::postgres::ClusterType::Run);
    let store = crate::daemon::trace::TraceStore::open(
        &crate::daemon::run::resources::trace_db_path_for(&cluster),
    )
    .await
    .unwrap();
    // As the session's collector stores them: under the checkout's name.
    let checkout = crate::daemon::workspace::WorkspaceId::resolve(&app).worktree;
    store
        .insert_metrics(&checkout, &export(now - 5_000_000_000, 2))
        .unwrap();
    store.insert_metrics(&checkout, &export(now, 5)).unwrap();
    store
        .insert_metrics("another-checkout", &export(now, 100))
        .unwrap();
    store
        .insert_metrics(&checkout, &encore("users", now, 3))
        .unwrap();
    store
        .insert_metrics(&checkout, &encore("billing", now, 4))
        .unwrap();

    within(async {
        let listed = daemon
            .client
            .telemetry
            .list_metrics(v3::ListMetricsRequest {
                workspace: workspace_at(&app),
                // Every point's, each first point counted from its start.
                since_unix_ms: Some(0),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned();
        let names: Vec<_> = listed
            .metrics
            .iter()
            .map(|m| m.metric.as_option().unwrap().name.as_str())
            .collect();
        let db = "db.client.operation.duration";
        assert_eq!(
            names,
            [db, db, "latency", "placed", "signups", "users.logins"]
        );
        // Each name once for each service recording it, an app-wide one's
        // once; the runtime's built in.
        let services: Vec<_> = listed
            .metrics
            .iter()
            .map(|m| {
                let metric = m.metric.as_option().unwrap();
                (
                    metric.name.as_str(),
                    metric.service.as_str(),
                    metric.services.join(","),
                    m.series_count,
                    m.built_in,
                )
            })
            .collect();
        assert_eq!(
            services[..4],
            [
                (db, "billing", "billing".to_string(), 1, true),
                (db, "users", "users".to_string(), 1, true),
                ("latency", "users", "users".to_string(), 1, false),
                ("placed", "", "billing,users".to_string(), 1, false),
            ]
        );
        let scopes = |i: usize| listed.metrics[i].metric.as_option().unwrap().scopes.clone();
        assert_eq!(scopes(0), ["encore"]);
        assert_eq!(scopes(2), [""]);
        let stats = |i: usize| listed.metrics[i].stats.as_option().cloned().unwrap();
        assert_eq!(stats(3).increase, Some(7.0));
        let signups = &listed.metrics[4];
        let metric = signups.metric.as_option().unwrap();
        assert_eq!(metric.service, "users");
        assert_eq!(metric.services, ["users"]);
        assert_eq!(metric.unit, "{user}");
        assert_eq!(
            metric.kind.as_known(),
            Some(v3::MetricKind::METRIC_KIND_SUM)
        );
        assert_eq!(
            metric.temporality.as_known(),
            Some(v3::MetricTemporality::METRIC_TEMPORALITY_CUMULATIVE)
        );
        assert!(metric.monotonic);
        assert_eq!(signups.series_count, 2);
        let attributes: Vec<_> = signups
            .attributes
            .iter()
            .map(|a| {
                let values: Vec<_> = a
                    .values
                    .iter()
                    .map(|v| (v.value.as_str(), v.count))
                    .collect();
                (a.key.as_str(), a.count, a.distinct, values)
            })
            .collect();
        assert_eq!(
            attributes,
            [("status", 2, 2, vec![("free", 1), ("paid", 1)])]
        );
        assert_eq!(stats(4).increase, Some(6.0));
        assert!(stats(4).rate.is_some_and(|r| r > 0.0));
        let latency = stats(2).distribution.as_option().cloned().unwrap();
        assert_eq!(latency.count, 2);
        assert_eq!(latency.p50, Some(2.0));

        // A declared Encore metric with no data: under its exported name,
        // as declared.
        let logins = &listed.metrics[5];
        let metric = logins.metric.as_option().unwrap();
        assert_eq!(
            (
                metric.scope.as_str(),
                metric.services.as_slice(),
                metric.unit.as_str(),
                metric.description.trim(),
                metric.monotonic,
            ),
            (
                "encore.sdk",
                &["users".to_string()][..],
                "{user}",
                "Users logged in.",
                true
            )
        );
        assert_eq!(
            metric.kind.as_known(),
            Some(v3::MetricKind::METRIC_KIND_SUM)
        );
        assert_eq!(logins.series_count, 0);
        assert!(logins.stats.as_option().is_none());
        assert!(!logins.built_in);

        let read = daemon
            .client
            .telemetry
            .get_metric(v3::GetMetricRequest {
                workspace: workspace_at(&app),
                name: "signups".into(),
                attributes: ["service.name=users", "status=paid"]
                    .map(|l| {
                        let (key, value) = l.split_once('=').unwrap();
                        v3::Attribute {
                            key: key.into(),
                            value: value.into(),
                            ..Default::default()
                        }
                    })
                    .into(),
                points: true,
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned();
        assert_eq!(read.series.len(), 1);
        let series = &read.series[0];
        let attribute = |key: &str| {
            series
                .attributes
                .iter()
                .find(|l| l.key == key)
                .map(|l| l.value.clone())
        };
        assert_eq!(attribute("status").as_deref(), Some("paid"));
        assert_eq!(attribute("service.name").as_deref(), Some("users"));
        let values: Vec<_> = series
            .points
            .iter()
            .map(|p| p.value.as_option().and_then(|v| v.value.clone()))
            .collect();
        assert_eq!(values, [Some(Value::Number(2.0)), Some(Value::Number(5.0))]);

        // Since a time; a histogram's points carry their exemplars.
        let read = daemon
            .client
            .telemetry
            .get_metric(v3::GetMetricRequest {
                workspace: workspace_at(&app),
                name: "latency".into(),
                since_unix_ms: Some(now / 1_000_000 - 1_000),
                points: true,
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned();
        let points = &read.series[0].points;
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].exemplars[0].trace_id, "ab".repeat(16));
        assert_eq!(points[0].exemplars[0].span_id, "cd".repeat(8));

        // A shared metric's series are merged; a built-in one's are not.
        let series = |name: &str| {
            let daemon = &daemon;
            let app = &app;
            let name = name.to_string();
            async move {
                daemon
                    .client
                    .telemetry
                    .get_metric(v3::GetMetricRequest {
                        workspace: workspace_at(app),
                        name,
                        ..Default::default()
                    })
                    .await
                    .unwrap()
                    .into_owned()
                    .series
                    .iter()
                    .map(|s| {
                        let service = s.attributes.iter().find(|l| l.key == "service.name");
                        service.map(|l| l.value.clone()).unwrap_or_default()
                    })
                    .collect::<Vec<_>>()
            }
        };
        assert_eq!(series("placed").await, [""]);
        assert_eq!(series(db).await, ["billing", "users"]);

        // Grouped by a resource attribute, and filtered by the scope's.
        let read = daemon
            .client
            .telemetry
            .get_metric(v3::GetMetricRequest {
                workspace: workspace_at(&app),
                name: "placed".into(),
                attributes: vec![v3::Attribute {
                    key: "otel.scope.name".into(),
                    value: "encore".into(),
                    ..Default::default()
                }],
                group_by: Some(v3::MetricGroupBy {
                    keys: vec!["service.name".into()],
                    ..Default::default()
                })
                .into(),
                since_unix_ms: Some(0),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned();
        let placed: Vec<_> = read
            .series
            .iter()
            .map(|s| {
                let attributes: Vec<_> = s
                    .attributes
                    .iter()
                    .map(|l| format!("{}={}", l.key, l.value))
                    .collect();
                let increase = s.stats.as_option().and_then(|st| st.increase);
                (attributes.join(" "), increase)
            })
            .collect();
        assert_eq!(
            placed,
            [
                ("service.name=billing".to_string(), Some(4.0)),
                ("service.name=users".to_string(), Some(3.0)),
            ]
        );
    })
    .await;
    drop(cleanup);
}

#[tokio::test]
async fn what_is_asked_of_a_run_needs_one() {
    let daemon = Daemon::start().await;
    let (app, cleanup) = app_on_disk("closed");
    within(async {
        let refused = daemon
            .client
            .workspaces
            .rebuild(v3::RebuildRequest {
                workspace: workspace_at(&app),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::FailedPrecondition, "{refused}");
        // Nor has it a service to stop or restart.
        let refused = daemon
            .client
            .workspaces
            .stop(v3::StopUnitRequest {
                workspace: workspace_at(&app),
                unit: "users".into(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::FailedPrecondition, "{refused}");
        let refused = daemon
            .client
            .workspaces
            .restart(v3::RestartUnitRequest {
                workspace: workspace_at(&app),
                unit: "users".into(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::FailedPrecondition, "{refused}");
        // A workspace that is not open has no session to stop, and nor does
        // an id no session has.
        let stop = |target| {
            daemon.client.sessions.stop(v3::StopSessionRequest {
                target,
                ..Default::default()
            })
        };
        let workspace = workspace_at(&app).as_option().cloned().unwrap();
        for target in [
            Target::from(workspace),
            Target::Session("s-000000".into()),
            Target::Session("nobody#nothing".into()),
        ] {
            let refused = stop(Some(target)).await.unwrap_err();
            assert_eq!(refused.code, ErrorCode::NotFound, "{refused}");
        }
        let refused = stop(None).await.unwrap_err();
        assert_eq!(refused.code, ErrorCode::InvalidArgument, "{refused}");
    })
    .await;
    drop(cleanup);
}

#[tokio::test]
async fn the_parsed_app_is_given_once_per_revision() {
    let daemon = Daemon::start().await;
    let (app, cleanup) = app_on_disk("meta");
    within(async {
        let metadata = |have: &str| {
            daemon
                .client
                .workspaces
                .get_metadata(v3::GetMetadataRequest {
                    workspace: workspace_at(&app),
                    have_revision: have.to_string(),
                    ..Default::default()
                })
        };
        let first = metadata("").await.unwrap().into_owned();
        assert!(!first.unchanged);
        let data: encore_lib::metapb::Data = prost::Message::decode(first.data.as_slice()).unwrap();
        let resources = data.resources.expect("an app has resources");
        assert_eq!(resources.services.keys().collect::<Vec<_>>(), ["users"]);

        let again = metadata(&first.revision).await.unwrap().into_owned();
        assert!(again.unchanged);
        assert_eq!(again.revision, first.revision);
        assert!(again.data.is_empty());
    })
    .await;
    drop(cleanup);
}

#[tokio::test]
async fn objects_are_listed_and_their_bytes_go_by_url() {
    let daemon = Daemon::start().await;
    let (app, cleanup) = app_on_disk("objects");
    // The API over HTTP, which is where an object's bytes go.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let api = Api::new(
        DaemonService::new().with_shutdown_token(daemon.shutdown.clone()),
        None,
    );
    api.serve_http_at(addr);
    serve_http(listener, &api);
    let rpc = |method: &str, body: serde_json::Value| {
        http()
            .post(format!("http://{addr}/encore.daemon.v3.Objects/{method}"))
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
    };
    let json = |response: reqwest::Response| async move {
        let status = response.status();
        let text = response.text().await.unwrap();
        assert!(status.is_success(), "{status}: {text}");
        serde_json::from_str::<serde_json::Value>(&text).unwrap()
    };
    let workspace = serde_json::json!({ "appRoot": app });

    within(async {
        // An upload URL takes the bytes, and says what was stored.
        let url = json(
            rpc(
                "UploadUrl",
                serde_json::json!({ "workspace": workspace, "bucket": "avatars", "key": "team/a.txt" }),
            )
            .await
            .unwrap(),
        )
        .await;
        let stored = http()
            .put(url["url"].as_str().unwrap())
            .header("content-type", "text/plain")
            .body("hello")
            .send()
            .await
            .unwrap();
        let stored = json(stored).await;
        assert_eq!(stored["key"], "team/a.txt");
        assert_eq!(stored["contentType"], "text/plain");
        // An upload URL is not one to read from.
        let misused = http().get(url["url"].as_str().unwrap()).send().await.unwrap();
        assert_eq!(misused.status(), 404);

        // A folder view shows the folder; the folder shows the object.
        let listed = json(
            rpc(
                "List",
                serde_json::json!({ "workspace": workspace, "bucket": "avatars" }),
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(listed["prefixes"], serde_json::json!(["team/"]));
        let listed = json(
            rpc(
                "List",
                serde_json::json!({ "workspace": workspace, "bucket": "avatars", "prefix": "team/" }),
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(listed["objects"][0]["key"], "team/a.txt");
        assert_eq!(listed["objects"][0]["size"], "5");
        // With what the store knows of it besides.
        assert_eq!(listed["objects"][0]["contentType"], "text/plain");
        assert!(listed["objects"][0]["etag"].as_str().is_some_and(|etag| !etag.is_empty()));

        // The bucket says how much it holds, and where on disk it is kept.
        let buckets = json(
            rpc("ListBuckets", serde_json::json!({ "workspace": workspace }))
                .await
                .unwrap(),
        )
        .await;
        let avatars = buckets["buckets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["name"] == "avatars")
            .expect("the avatars bucket is listed");
        assert_eq!(avatars["objectCount"], "1");
        let local_dir = std::path::PathBuf::from(avatars["localDir"].as_str().unwrap());
        assert!(local_dir.ends_with("avatars"), "{}", local_dir.display());
        assert!(
            local_dir.join("team").is_dir(),
            "the object is stored under {}",
            local_dir.display()
        );

        // An object, a folder and the bucket can be shown in the file manager
        // (which a test never opens), where there is a desktop to show them in.
        let reveal = |key: &str| {
            rpc(
                "Reveal",
                serde_json::json!({ "workspace": workspace, "bucket": "avatars", "key": key }),
            )
        };
        for key in ["team/a.txt", "team/", ""] {
            let revealed = reveal(key).await.unwrap();
            if crate::desktop::supported() {
                json(revealed).await;
            } else {
                let text = revealed.text().await.unwrap();
                assert!(text.contains("failed_precondition"), "{key:?}: {text}");
            }
        }
        if crate::desktop::supported() {
            let missing = reveal("team/gone.txt").await.unwrap();
            assert_eq!(missing.status(), 404);
        }

        // An empty folder is made, and shows as a folder.
        json(
            rpc(
                "CreateFolder",
                serde_json::json!({ "workspace": workspace, "bucket": "avatars", "prefix": "empty/" }),
            )
            .await
            .unwrap(),
        )
        .await;
        let listed = json(
            rpc(
                "List",
                serde_json::json!({ "workspace": workspace, "bucket": "avatars" }),
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(listed["prefixes"], serde_json::json!(["empty/", "team/"]));

        // A search reaches into folders, and finds objects, never folders.
        let found = json(
            rpc(
                "Search",
                serde_json::json!({ "workspace": workspace, "bucket": "avatars", "query": "**.txt", "mode": "SEARCH_MODE_GLOB" }),
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(found["objects"][0]["key"], "team/a.txt");
        assert_eq!(found["objects"].as_array().unwrap().len(), 1);
        let refused = rpc(
            "Search",
            serde_json::json!({ "workspace": workspace, "bucket": "avatars", "query": "[", "mode": "SEARCH_MODE_GLOB" }),
        )
        .await
        .unwrap();
        assert_eq!(refused.status(), 400);

        // A download URL gives the bytes back, as what they were stored as.
        let url = json(
            rpc(
                "DownloadUrl",
                serde_json::json!({ "workspace": workspace, "bucket": "avatars", "key": "team/a.txt" }),
            )
            .await
            .unwrap(),
        )
        .await;
        let read = http().get(url["url"].as_str().unwrap()).send().await.unwrap();
        assert_eq!(read.headers()["content-type"], "text/plain");
        assert_eq!(
            read.headers()["content-disposition"],
            "inline; filename=\"a.txt\""
        );
        assert_eq!(read.text().await.unwrap(), "hello");
        // A URL that says anything but what the daemon signed leads nowhere.
        let tampered = url["url"].as_str().unwrap().replace("a.txt", "b.txt");
        assert_eq!(http().get(tampered).send().await.unwrap().status(), 404);
        // One to save the object as a file says so.
        let url = json(
            rpc(
                "DownloadUrl",
                serde_json::json!({ "workspace": workspace, "bucket": "avatars", "key": "team/a.txt", "attachment": true }),
            )
            .await
            .unwrap(),
        )
        .await;
        let read = http().get(url["url"].as_str().unwrap()).send().await.unwrap();
        assert_eq!(
            read.headers()["content-disposition"],
            "attachment; filename=\"a.txt\""
        );
        // What it serves cannot run a script on the dashboard's origin.
        let html = json(
            rpc(
                "UploadUrl",
                serde_json::json!({ "workspace": workspace, "bucket": "avatars", "key": "page.html" }),
            )
            .await
            .unwrap(),
        )
        .await;
        http()
            .put(html["url"].as_str().unwrap())
            .header("content-type", "text/html")
            .body("<script>fetch('/encore.daemon.v3.Apps/List')</script>")
            .send()
            .await
            .unwrap();
        let url = json(
            rpc(
                "DownloadUrl",
                serde_json::json!({ "workspace": workspace, "bucket": "avatars", "key": "page.html" }),
            )
            .await
            .unwrap(),
        )
        .await;
        let read = http().get(url["url"].as_str().unwrap()).send().await.unwrap();
        assert_eq!(read.headers()["content-security-policy"], "sandbox");
        // A key that reads as a path outside the bucket is an object in it,
        // as in Cloud Storage: it is stored, listed and read back, and
        // nothing is written outside the bucket.
        let store = crate::daemon::objects_data_dir(&app_registry::identify(&app).cluster(
            crate::daemon::infra::postgres::ClusterType::Run,
        ));
        for key in ["../../outside.txt", "/tmp/outside.txt", "a/../b.txt"] {
            let url = json(
                rpc(
                    "UploadUrl",
                    serde_json::json!({ "workspace": workspace, "bucket": "avatars", "key": key }),
                )
                .await
                .unwrap(),
            )
            .await;
            let stored = http()
                .put(url["url"].as_str().unwrap())
                .body(key)
                .send()
                .await
                .unwrap();
            assert_eq!(json(stored).await["key"], key);
            let url = json(
                rpc(
                    "DownloadUrl",
                    serde_json::json!({ "workspace": workspace, "bucket": "avatars", "key": key }),
                )
                .await
                .unwrap(),
            )
            .await;
            let read = http().get(url["url"].as_str().unwrap()).send().await.unwrap();
            assert_eq!(read.text().await.unwrap(), key);
        }
        assert!(!store.join("outside.txt").exists());
        assert!(!store.parent().unwrap().join("outside.txt").exists());
        let listed = json(
            rpc(
                "List",
                serde_json::json!({ "workspace": workspace, "bucket": "avatars", "recursive": true }),
            )
            .await
            .unwrap(),
        )
        .await;
        let keys: Vec<&str> = listed["objects"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["key"].as_str().unwrap())
            .collect();
        for key in ["../../outside.txt", "/tmp/outside.txt", "a/../b.txt"] {
            assert!(keys.contains(&key), "{key} in {keys:?}");
        }
        // What Cloud Storage refuses is refused.
        let refused = rpc(
            "UploadUrl",
            serde_json::json!({ "workspace": workspace, "bucket": "avatars", "key": ".." }),
        )
        .await
        .unwrap();
        assert_eq!(refused.status(), 400);
        // And a namespace is a name, not a path.
        let refused = rpc(
            "List",
            serde_json::json!({ "workspace": { "appRoot": app, "namespace": "../../elsewhere" }, "bucket": "avatars" }),
        )
        .await
        .unwrap();
        assert_eq!(refused.status(), 400);

        // There is no URL for what is not there, nor for another app's bucket.
        let missing = rpc(
            "DownloadUrl",
            serde_json::json!({ "workspace": workspace, "bucket": "avatars", "key": "nope" }),
        )
        .await
        .unwrap();
        assert_eq!(missing.status(), 404);
        let undeclared = rpc(
            "List",
            serde_json::json!({ "workspace": workspace, "bucket": "secrets" }),
        )
        .await
        .unwrap();
        assert_eq!(undeclared.status(), 404);

        // A folder that holds something is not deleted, nor anything with it.
        let refused = rpc(
            "Delete",
            serde_json::json!({ "workspace": workspace, "bucket": "avatars", "keys": ["empty/", "team/"] }),
        )
        .await
        .unwrap();
        let said: serde_json::Value = serde_json::from_str(&refused.text().await.unwrap()).unwrap();
        assert_eq!(said["code"], "failed_precondition", "{said}");
        let too_many: Vec<String> = (0..1001).map(|i| format!("k{i}")).collect();
        let refused = rpc(
            "Delete",
            serde_json::json!({ "workspace": workspace, "bucket": "avatars", "keys": too_many }),
        )
        .await
        .unwrap();
        assert_eq!(refused.status(), 400);

        // Deleted by its key, it is gone; and with it, the folder it was in.
        let deleted = json(
            rpc(
                "Delete",
                serde_json::json!({ "workspace": workspace, "bucket": "avatars", "keys": [
                    "team/a.txt", "nope", "empty/", "../../outside.txt", "/tmp/outside.txt", "a/../b.txt",
                ] }),
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(deleted["deleted"], "5");
        let listed = json(
            rpc(
                "List",
                serde_json::json!({ "workspace": workspace, "bucket": "avatars" }),
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(listed["prefixes"], serde_json::Value::Null);
    })
    .await;
    drop(cleanup);
}

/// Serves the API over HTTP on `listener`, as the daemon does: saying where
/// each connection came from, which the guard goes by.
fn serve_http(listener: tokio::net::TcpListener, api: &Api) {
    let addr = listener.local_addr().unwrap();
    let routes = web::routes(api, web::Guard::new(addr, &[]))
        .into_make_service_with_connect_info::<std::net::SocketAddr>();
    tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
}

#[tokio::test]
async fn a_test_s_service_call_is_answered_beside_the_api_with_an_error() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let api = Api::new(DaemonService::new(), None);
    serve_http(listener, &api);

    // From a page that is not the dashboard's, too: there is nothing to guard.
    let url = crate::daemon::test::calls::Target::Service.url(&format!("http://{addr}"), "billing");
    let response = http()
        .post(format!("{url}/invoices"))
        .header("origin", "http://evil.example")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::NOT_IMPLEMENTED);
    let body: serde_json::Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
    assert_eq!(body["code"], "unimplemented");
    let message = body["message"].as_str().unwrap();
    assert!(
        message.contains("\"billing\" service (POST /invoices)"),
        "{message}"
    );
}

#[tokio::test]
async fn a_redis_database_is_listed_and_its_keys_need_the_session() {
    let daemon = Daemon::start().await;
    let (app, cleanup) = app_on_disk("redis");
    std::fs::write(
        Path::new(&app).join("users/cache.ts"),
        "import { Database } from \"@encore.dev/sdk/storage/redis\";\n\
         // Sessions and their tokens.\n\
         export const sessions = new Database(\"sessions\");\n",
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let api = Api::new(
        DaemonService::new().with_shutdown_token(daemon.shutdown.clone()),
        None,
    );
    api.serve_http_at(addr);
    serve_http(listener, &api);
    let rpc = |method: &str, body: serde_json::Value| {
        http()
            .post(format!(
                "http://{addr}/encore.daemon.v3.RedisDatabases/{method}"
            ))
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
    };
    let workspace = serde_json::json!({ "appRoot": app });

    within(async {
        // What the app declares is listed without its session, as holding
        // nothing, since there is no server to hold it.
        let listed = rpc("List", serde_json::json!({ "workspace": workspace }))
            .await
            .unwrap();
        let ok = listed.status().is_success();
        let listed = listed.text().await.unwrap();
        assert!(ok, "{listed}");
        let listed: serde_json::Value = serde_json::from_str(&listed).unwrap();
        assert_eq!(listed["running"], serde_json::Value::Null, "{listed}");
        let sessions = &listed["databases"][0];
        assert_eq!(sessions["name"], "sessions");
        assert_eq!(sessions["keyPrefix"], "sessions/");
        assert_eq!(sessions["doc"], "Sessions and their tokens.");
        assert_eq!(sessions["uri"], serde_json::Value::Null);

        // What it holds is the session's, and there is none.
        for (method, body) in [
            ("ListKeys", serde_json::json!({ "workspace": workspace, "database": "sessions" })),
            (
                "GetKey",
                serde_json::json!({ "workspace": workspace, "database": "sessions", "key": "k" }),
            ),
            (
                "DeleteKeys",
                serde_json::json!({ "workspace": workspace, "database": "sessions", "pattern": "*" }),
            ),
            (
                "SetKey",
                serde_json::json!({ "workspace": workspace, "database": "sessions", "key": "k", "text": "v" }),
            ),
            (
                "SetKeyExpiry",
                serde_json::json!({ "workspace": workspace, "database": "sessions", "key": "k", "expiry": { "never": true } }),
            ),
            (
                "IncrementKey",
                serde_json::json!({ "workspace": workspace, "database": "sessions", "key": "k", "by": 1 }),
            ),
        ] {
            let refused = rpc(method, body).await.unwrap().text().await.unwrap();
            assert!(refused.contains("failed_precondition"), "{method}: {refused}");
        }

        // The calls its code made are its traces', which outlive the session.
        let none = rpc("ListCalls", serde_json::json!({ "workspace": workspace }))
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(none, "{}", "an app that never ran made no calls");
        let cluster = crate::daemon::cluster_id_with_namespace(Path::new(&app), None);
        let store = crate::daemon::trace::TraceStore::open(
            &crate::daemon::run::resources::trace_db_path_for(&cluster),
        )
        .await
        .unwrap();
        let checkout = crate::daemon::workspace::WorkspaceId::resolve(Path::new(&app)).worktree;
        store
            .insert_for(&checkout, &cache_spans("users"))
            .unwrap();
        let listed = rpc("ListCalls", serde_json::json!({ "workspace": workspace }))
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let listed: serde_json::Value = serde_json::from_str(&listed).unwrap();
        let call = &listed["calls"][0];
        assert_eq!(call["database"], "sessions", "{listed}");
        assert_eq!(call["key"], "token/1");
        assert_eq!(call["operation"], "get");
        assert_eq!(call["result"], "miss");
        assert_eq!(call["service"], "users");
        assert_eq!(call["request"], "GET /me");
        assert_eq!(call["traceId"], "07".repeat(16));
        // A keyless call is listed with its database all the same.
        let scan = &listed["calls"][1];
        assert_eq!(scan["operation"], "scan", "{listed}");
        assert_eq!(scan["database"], "sessions", "{listed}");
        assert_eq!(scan["key"], serde_json::Value::Null);
        // Read on from its cursor, there is nothing newer.
        let after = rpc(
            "ListCalls",
            serde_json::json!({ "workspace": workspace, "after": listed["cursor"] }),
        )
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
        let after: serde_json::Value = serde_json::from_str(&after).unwrap();
        assert_eq!(after["calls"], serde_json::Value::Null, "{after}");
        assert_eq!(after["cursor"], listed["cursor"]);
    })
    .await;
    drop(cleanup);
}

/// A request to `service`, `GET /me`, that misses on the cache key
/// `sessions/token/1`, then scans `sessions`.
fn cache_spans(service: &str) -> Vec<encore_telemetry::otlp::items::Item> {
    use encore_telemetry::otlp::common::v1::{AnyValue, KeyValue, any_value};
    use encore_telemetry::otlp::resource::v1::Resource;
    use encore_telemetry::otlp::trace::v1::{Span, span::SpanKind};
    let text = |key: &str, value: &str| KeyValue {
        key: key.into(),
        value: Some(AnyValue {
            value: Some(any_value::Value::StringValue(value.into())),
        }),
    };
    let origin = std::sync::Arc::new(encore_telemetry::otlp::items::Origin::new(
        Some(Resource {
            attributes: vec![text("service.name", service)],
            ..Default::default()
        }),
        String::new(),
        None,
        String::new(),
    ));
    let span = |id: u8, parent: Option<u8>, name: &str, kind: SpanKind, attrs| Span {
        trace_id: vec![7; 16],
        span_id: vec![id; 8],
        parent_span_id: parent.map(|p| vec![p; 8]).unwrap_or_default(),
        name: name.into(),
        kind: kind as i32,
        start_time_unix_nano: 1_000 + id as u64,
        end_time_unix_nano: 2_000,
        attributes: attrs,
        ..Default::default()
    };
    [
        span(1, None, "GET /me", SpanKind::Server, vec![]),
        span(
            2,
            Some(1),
            "get sessions",
            SpanKind::Client,
            vec![
                text(
                    encore_telemetry::semconv::attr::ENCORE_CACHE_DATABASE,
                    "sessions",
                ),
                text(
                    encore_telemetry::semconv::attr::ENCORE_CACHE_OPERATION,
                    "get",
                ),
                text(
                    encore_telemetry::semconv::attr::ENCORE_CACHE_KEY,
                    "sessions/token/1",
                ),
                text(encore_telemetry::semconv::attr::ENCORE_CACHE_RESULT, "miss"),
            ],
        ),
        span(
            3,
            Some(1),
            "scan sessions",
            SpanKind::Client,
            vec![
                text(
                    encore_telemetry::semconv::attr::ENCORE_CACHE_DATABASE,
                    "sessions",
                ),
                text(
                    encore_telemetry::semconv::attr::ENCORE_CACHE_OPERATION,
                    "scan",
                ),
                text(encore_telemetry::semconv::attr::ENCORE_CACHE_RESULT, "ok"),
            ],
        ),
    ]
    .into_iter()
    .map(|span| {
        encore_telemetry::otlp::items::Item::Span(
            encore_telemetry::otlp::items::SpanItem::new(origin.clone(), span).expect("valid ids"),
        )
    })
    .collect()
}

#[tokio::test]
async fn a_secret_is_set_and_unset_on_this_machine() {
    let daemon = Daemon::start().await;
    let (app, cleanup) = app_on_disk("secrets");
    std::fs::write(
        Path::new(&app).join("users/secrets.ts"),
        "import { secret } from \"@encore.dev/sdk/config\";\n\
         export const apiKey = secret(\"ApiKey\");\n\
         export const signingKey = secret(\"SigningKey\", { scope: \"shared\" });\n",
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let api = Api::new(
        DaemonService::new().with_shutdown_token(daemon.shutdown.clone()),
        None,
    );
    api.serve_http_at(addr);
    serve_http(listener, &api);
    let rpc = |method: &'static str, body: serde_json::Value| async move {
        let res = http()
            .post(format!("http://{addr}/encore.daemon.v3.Secrets/{method}"))
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        let ok = res.status().is_success();
        let text = res.text().await.unwrap();
        (
            ok,
            serde_json::from_str::<serde_json::Value>(&text).unwrap(),
        )
    };
    let workspace = serde_json::json!({ "appRoot": app });
    let sources = |listed: &serde_json::Value| {
        listed["secrets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| {
                (
                    s["name"].as_str().unwrap().to_string(),
                    s["service"].as_str().unwrap_or_default().to_string(),
                    s["user"].as_bool().unwrap_or_default(),
                )
            })
            .collect::<Vec<_>>()
    };

    within(async {
        // Nothing is set, and the app isn't on Encore Cloud.
        let (ok, listed) = rpc("List", serde_json::json!({ "workspace": workspace })).await;
        assert!(ok, "{listed}");
        assert_eq!(
            sources(&listed),
            [
                ("ApiKey".to_string(), "users".to_string(), false),
                ("SigningKey".to_string(), String::new(), false),
            ]
        );
        assert_eq!(
            listed["cloud"]["appId"],
            serde_json::Value::Null,
            "{listed}"
        );

        // A service's own secret goes to its table, without naming it.
        let (ok, set) = rpc(
            "Set",
            serde_json::json!({ "workspace": workspace, "name": "ApiKey", "value": "k1" }),
        )
        .await;
        assert!(ok, "{set}");
        let file = std::fs::read_to_string(Path::new(&app).join("secrets.user.toml")).unwrap();
        assert!(
            file.contains("[users]") && file.contains("ApiKey = \"k1\""),
            "{file}"
        );
        let ignored = std::fs::read_to_string(Path::new(&app).join(".gitignore")).unwrap();
        assert!(ignored.contains("secrets.user.toml"), "{ignored}");
        let (_, listed) = rpc("List", serde_json::json!({ "workspace": workspace })).await;
        assert!(sources(&listed)[0].2, "{listed}");
        // No value comes back.
        assert!(!listed.to_string().contains("k1"), "{listed}");

        // Setting what the app doesn't declare is refused.
        let (ok, refused) = rpc(
            "Set",
            serde_json::json!({ "workspace": workspace, "name": "Nope", "value": "v" }),
        )
        .await;
        assert!(!ok && refused["code"] == "invalid_argument", "{refused}");

        let (ok, unset) = rpc(
            "Unset",
            serde_json::json!({ "workspace": workspace, "name": "ApiKey" }),
        )
        .await;
        assert!(ok && unset["removed"] == true, "{unset}");
        let (_, unset) = rpc(
            "Unset",
            serde_json::json!({ "workspace": workspace, "name": "ApiKey" }),
        )
        .await;
        assert_eq!(unset["removed"], serde_json::Value::Null, "{unset}");
    })
    .await;
    drop(cleanup);
}

#[tokio::test]
async fn the_mcp_clients_seen_are_listed_by_workspace() {
    use crate::daemon::mcp::clients::{ClientInfo, Clients};

    let daemon = Daemon::start().await;
    let (root, _app) = app_on_disk("mcp_clients");
    let identity = daemon.apps.track(&root);
    let clients = Clients::new(daemon.apps.store().clone());
    let claude = ClientInfo::of(&serde_json::json!({ "name": "claude-code", "version": "2.1" }));
    clients
        .seen(&claude.unwrap(), &identity.key, &identity.workspace)
        .unwrap();
    let elsewhere = ClientInfo::of(&serde_json::json!({ "name": "cursor" }));
    clients
        .seen(&elsewhere.unwrap(), "another-app", "default")
        .unwrap();

    within(async {
        let list = |workspace| async {
            daemon
                .client
                .mcp_clients
                .list(v3::ListMcpClientsRequest {
                    workspace,
                    ..Default::default()
                })
                .await
                .unwrap()
                .into_owned()
                .clients
        };
        let every = list(buffa::MessageField::none()).await;
        assert_eq!(every.len(), 2);
        let mine = list(workspace_at(&root)).await;
        assert_eq!(mine.len(), 1);
        assert_eq!(
            (mine[0].name.as_str(), mine[0].version.as_str()),
            ("claude-code", "2.1")
        );
        assert_eq!(mine[0].workspace, identity.app_ref());
        assert!(mine[0].last_seen_unix_ms >= mine[0].first_seen_unix_ms);
        assert!(mine[0].first_seen_unix_ms > 0);
    })
    .await;
}

#[tokio::test]
async fn the_bug_reports_filed_are_listed_and_seen() {
    use crate::daemon::bug_reports::BugReports;
    use encore_platform::bug_reports::{Filed, Report};

    let daemon = Daemon::start().await;
    let reports = BugReports::new(daemon.apps.store().clone());
    let filed: Filed = serde_json::from_value(serde_json::json!({
        "id": "bug_00000000000000000001", "kind": "friction", "status": "open", "authenticated": false
    }))
    .unwrap();
    let report = Report {
        title: "Confusing error".into(),
        description: "d".into(),
        reproducer: "encore run".into(),
        ..Report::default()
    };
    reports
        .record(&filed, &report, "/apps/shop", "2.0.0")
        .unwrap();

    within(async {
        // Without asking Encore Cloud, which a test can't reach.
        let listed = daemon
            .client
            .bug_reports
            .list(v3::ListBugReportsRequest {
                cached: true,
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned();
        assert_eq!(listed.reports.len(), 1);
        let got = &listed.reports[0];
        assert_eq!(got.id, "bug_00000000000000000001");
        assert_eq!(
            got.kind.as_known(),
            Some(v3::BugReportKind::BUG_REPORT_KIND_FRICTION)
        );
        assert_eq!(
            got.status.as_known(),
            Some(v3::BugReportStatus::BUG_REPORT_STATUS_OPEN)
        );
        assert_eq!(got.reproducer, "encore run");
        assert_eq!(got.app_root, "/apps/shop");
        // Open is no news.
        assert!(!got.unseen);
        assert_eq!(listed.unseen, 0);

        // A time ahead counts as now, not as when it says.
        daemon
            .client
            .bug_reports
            .mark_seen(v3::MarkBugReportsSeenRequest {
                as_of_unix_ms: u64::MAX / 2,
                ..Default::default()
            })
            .await
            .unwrap();
    })
    .await;
    let seen = reports.list().unwrap()[0].seen_ms.unwrap();
    assert!(seen <= crate::daemon::bug_reports::now_ms(), "{seen}");
    // Discarding forgets it; an empty request is refused.
    within(async {
        let refused = daemon
            .client
            .bug_reports
            .discard(v3::DiscardBugReportsRequest::default())
            .await;
        assert!(refused.is_err());
        let discarded = daemon
            .client
            .bug_reports
            .discard(v3::DiscardBugReportsRequest {
                ids: vec!["bug_00000000000000000001".into(), "bug_unknown".into()],
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned();
        assert_eq!(discarded.discarded, 1);
    })
    .await;
    assert!(reports.list().unwrap().is_empty());
}

#[tokio::test]
async fn the_mcp_tool_calls_are_listed_for_one_workspace() {
    use crate::daemon::mcp::clients::{ClientInfo, Clients, ToolCall};

    let daemon = Daemon::start().await;
    let (root, _app) = app_on_disk("mcp_tool_calls");
    let identity = daemon.apps.track(&root);
    let clients = Clients::new(daemon.apps.store().clone());
    let claude = ClientInfo::of(&serde_json::json!({ "name": "claude-code" })).unwrap();
    let call = |tool: &str, arguments: serde_json::Value| ToolCall {
        tool: tool.to_string(),
        arguments,
        started_ms: 1_700_000_000_000,
        duration_ms: 42,
        failed: false,
        platform: false,
    };
    for (tool, arguments) in [
        ("status", serde_json::json!({})),
        (
            "call",
            serde_json::json!({ "method": "POST", "path": "/orders" }),
        ),
    ] {
        clients
            .called(
                Some(&claude),
                &identity.key,
                &identity.workspace,
                &call(tool, arguments),
            )
            .unwrap();
    }
    clients
        .called(
            None,
            "another-app",
            "default",
            &call("logs", serde_json::json!({})),
        )
        .unwrap();

    within(async {
        let (client, root) = (&daemon.client, &root);
        let list = move |limit| async move {
            client
                .mcp_clients
                .list_tool_calls(v3::ListMcpToolCallsRequest {
                    workspace: workspace_at(root),
                    limit,
                    ..Default::default()
                })
                .await
                .unwrap()
                .into_owned()
                .calls
        };
        let calls = list(0).await;
        assert_eq!(calls.len(), 2);
        assert_eq!(
            (calls[0].client.as_str(), calls[0].tool.as_str()),
            ("claude-code", "call")
        );
        let arguments: serde_json::Value = serde_json::from_str(&calls[0].arguments).unwrap();
        assert_eq!(
            arguments,
            serde_json::json!({ "method": "POST", "path": "/orders" })
        );
        assert_eq!(
            (
                calls[0].started_unix_ms,
                calls[0].duration_ms,
                calls[0].failed
            ),
            (1_700_000_000_000, 42, false)
        );
        assert_eq!(calls[1].tool, "status");
        assert_eq!(list(1).await.len(), 1);
    })
    .await;
}

#[tokio::test]
async fn a_platform_tool_call_is_recorded_for_every_checkout_of_its_linked_app() {
    let daemon = Daemon::start().await;
    let (root, _app) = app_on_disk("mcp_platform_calls");
    std::fs::write(root.join("encore.app.json"), r#"{ "id": "shop-ab12" }"#).unwrap();
    let git = |dir: &Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=Test", "-c", "user.email=test@encore.dev"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&root, &["init", "--quiet"]);
    git(&root, &["add", "--all"]);
    git(&root, &["commit", "--quiet", "--message", "commit"]);
    let feature = root.with_file_name(format!(
        "{}-feature",
        root.file_name().unwrap().to_str().unwrap()
    ));
    let _ = std::fs::remove_dir_all(&feature);
    git(
        &root,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "feature",
            feature.to_str().unwrap(),
        ],
    );
    let feature = encore_lib::paths::canonicalize(&feature).unwrap();
    daemon.apps.track(&root);
    daemon.apps.track(&feature);

    within(async {
        let client = &daemon.client;
        let record = |app_slug: &str, failed: bool| {
            let request = v3::RecordPlatformToolCallRequest {
                client: "claude-code".into(),
                tool: "rollout_list".into(),
                app_slug: app_slug.into(),
                arguments: serde_json::json!({ "app_slug": app_slug, "env_name": "staging" })
                    .to_string(),
                started_unix_ms: 1_700_000_000_000,
                duration_ms: 42,
                failed,
                ..Default::default()
            };
            async move {
                client
                    .mcp_clients
                    .record_platform_tool_call(request)
                    .await
                    .unwrap()
                    .into_owned()
                    .workspaces
            }
        };
        assert_eq!(record("shop-ab12", true).await, 2);
        // About no app, or one not on this machine: not recorded.
        assert_eq!(record("", false).await, 0);
        assert_eq!(record("other-cd34", false).await, 0);

        for checkout in [&root, &feature] {
            let calls = client
                .mcp_clients
                .list_tool_calls(v3::ListMcpToolCallsRequest {
                    workspace: workspace_at(checkout),
                    ..Default::default()
                })
                .await
                .unwrap()
                .into_owned()
                .calls;
            assert_eq!(calls.len(), 1, "{}", checkout.display());
            let call = &calls[0];
            assert_eq!(
                (
                    call.client.as_str(),
                    call.tool.as_str(),
                    call.platform,
                    call.failed
                ),
                ("claude-code", "rollout_list", true, true)
            );
            let arguments: serde_json::Value = serde_json::from_str(&call.arguments).unwrap();
            assert_eq!(arguments, serde_json::json!({ "env_name": "staging" }));
        }

        let err = client
            .mcp_clients
            .record_platform_tool_call(v3::RecordPlatformToolCallRequest {
                app_slug: "shop-ab12".into(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidArgument, "{err}");
    })
    .await;
    git(
        &root,
        &["worktree", "remove", "--force", feature.to_str().unwrap()],
    );
}

#[tokio::test]
async fn a_product_telemetry_event_is_accepted_and_needs_a_name() {
    let daemon = Daemon::start().await;
    let request: v3::ReportEventRequest = serde_json::from_value(serde_json::json!({
        "event": "page.view.flow",
        "properties": { "page": "flow" },
        "once": true,
    }))
    .unwrap();
    within(daemon.client.product_telemetry.report(request))
        .await
        .expect("an event is accepted, whether or not telemetry is on");

    let err = within(
        daemon
            .client
            .product_telemetry
            .report(v3::ReportEventRequest::default()),
    )
    .await
    .expect_err("an event needs a name");
    assert_eq!(err.code, ErrorCode::InvalidArgument);
}

#[tokio::test]
async fn the_dashboard_reports_product_telemetry_over_http() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    serve_http(listener, &Api::new(DaemonService::new(), None));
    let reported = within(
        http()
            .post(format!(
                "http://{addr}/encore.daemon.v3.ProductTelemetry/Report"
            ))
            .header("content-type", "application/json")
            .header("origin", format!("http://127.0.0.1:{}", addr.port()))
            .body(r#"{"event":"page.view.flow","properties":{"page":"flow"}}"#)
            .send(),
    )
    .await
    .unwrap();
    assert_eq!(reported.status(), 200);
}

#[tokio::test]
async fn namespaces_are_served_over_http() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    serve_http(listener, &Api::new(DaemonService::new(), None));
    let listed = within(
        http()
            .post(format!("http://{addr}/encore.daemon.v3.Namespaces/List"))
            .header("content-type", "application/json")
            .body("{}")
            .send(),
    )
    .await
    .unwrap();
    // The handler's answer: a request that names no app is refused by it,
    // not by a route that isn't there.
    let status = listed.status();
    let body: serde_json::Value = serde_json::from_str(&listed.text().await.unwrap())
        .expect("a Connect answer, not the router's 404");
    assert_eq!(body["code"], "invalid_argument", "{status}: {body}");
}

#[tokio::test]
async fn clickhouse_databases_are_served_over_http() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    serve_http(listener, &Api::new(DaemonService::new(), None));
    let listed = within(
        http()
            .post(format!(
                "http://{addr}/encore.daemon.v3.ClickHouseDatabases/List"
            ))
            .header("content-type", "application/json")
            .body("{}")
            .send(),
    )
    .await
    .unwrap();
    // The handler's answer: a request that names no workspace is refused by
    // it, not by a route that isn't there.
    let status = listed.status();
    let body: serde_json::Value = serde_json::from_str(&listed.text().await.unwrap())
        .expect("a Connect answer, not the router's 404");
    assert_eq!(body["code"], "invalid_argument", "{status}: {body}");
}

#[tokio::test]
async fn policies_are_served_over_http() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    serve_http(listener, &Api::new(DaemonService::new(), None));
    for method in ["Check", "List", "Eval"] {
        let answered = within(
            http()
                .post(format!("http://{addr}/encore.daemon.v3.Policies/{method}"))
                .header("content-type", "application/json")
                .body("{}")
                .send(),
        )
        .await
        .unwrap();
        // The handler's answer: a request that names no app is refused by
        // it, not by a route that isn't there.
        let status = answered.status();
        let body: serde_json::Value = serde_json::from_str(&answered.text().await.unwrap())
            .unwrap_or_else(|_| panic!("{method}: a Connect answer, not the router's {status}"));
        assert_eq!(
            body["code"], "invalid_argument",
            "{method}: {status}: {body}"
        );
    }
}

#[tokio::test]
async fn cors_is_served_over_http() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    serve_http(listener, &Api::new(DaemonService::new(), None));
    for method in ["List", "Simulate"] {
        let answered = within(
            http()
                .post(format!("http://{addr}/encore.daemon.v3.Cors/{method}"))
                .header("content-type", "application/json")
                .body(r#"{"origin":"https://x.example"}"#)
                .send(),
        )
        .await
        .unwrap();
        // The handler's answer: a request that names no app is refused by
        // it, not by a route that isn't there.
        let status = answered.status();
        let body: serde_json::Value = serde_json::from_str(&answered.text().await.unwrap())
            .unwrap_or_else(|_| panic!("{method}: a Connect answer, not the router's {status}"));
        assert_eq!(
            body["code"], "invalid_argument",
            "{method}: {status}: {body}"
        );
    }
}

#[tokio::test]
async fn over_http_a_request_has_to_be_local() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    serve_http(listener, &Api::new(DaemonService::new(), None));
    let version = || {
        http()
            .post(format!("http://{addr}/encore.daemon.v3.Host/Version"))
            .header("content-type", "application/json")
            .body("{}")
    };
    let origin = format!("http://127.0.0.1:{}", addr.port());

    within(async {
        // As Connect, in JSON: what a browser speaks, and curl. Nothing to
        // carry but the request.
        let answered = version().send().await.unwrap();
        assert_eq!(answered.status(), 200);
        let body: serde_json::Value =
            serde_json::from_str(&answered.text().await.unwrap()).unwrap();
        assert_eq!(body["version"], VERSION.as_str());
        let from_the_dashboard = version().header("origin", &origin).send().await.unwrap();
        assert_eq!(from_the_dashboard.status(), 200);

        let foreign = version()
            .header("origin", "https://evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(foreign.status(), 403);
        let rebound = version()
            .header("host", format!("evil.example:{}", addr.port()))
            .send()
            .await
            .unwrap();
        assert_eq!(rebound.status(), 403);

        // A browser asks first. The dashboard's own page is told it may; any
        // other is told nothing.
        let preflight = |origin: &str| {
            http()
                .request(
                    reqwest::Method::OPTIONS,
                    format!("http://{addr}/encore.daemon.v3.Host/Version"),
                )
                .header("origin", origin)
                .header("access-control-request-method", "POST")
                .header("access-control-request-headers", "content-type")
                .send()
        };
        let allowed = preflight(&origin).await.unwrap();
        assert_eq!(
            allowed.headers()["access-control-allow-origin"],
            origin.as_str()
        );
        let refused = preflight("https://evil.example").await.unwrap();
        assert!(
            !refused
                .headers()
                .contains_key("access-control-allow-origin")
        );

        // The MCP server is behind the same guard.
        let mcp = |origin: Option<&str>| {
            let request = http()
                .post(format!("http://{addr}/mcp"))
                .header("content-type", "application/json")
                .body(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#);
            match origin {
                Some(origin) => request.header("origin", origin),
                None => request,
            }
            .send()
        };
        assert_eq!(
            mcp(Some("https://evil.example")).await.unwrap().status(),
            403
        );
        // Past it, the server answers.
        assert_eq!(mcp(None).await.unwrap().status(), 200);
    })
    .await;
}

/// Checks that `message`, of the older API, is its counterpart `B` of the
/// newer one on the wire: that turning one into the other loses nothing.
///
/// The check goes through JSON, which carries only what `B` has fields for.
/// A field of the older message that the newer has no place for would be
/// passed along in bytes all the same — and be missing here.
/// Why `users` is stale, every way it can be.
fn stale_reasons() -> pb::RunStaleReasons {
    pb::RunStaleReasons {
        service: "users".into(),
        reasons: vec![
            pb::RunStaleReason {
                kind: pb::RunStaleKind::Source as i32,
                secrets: vec![],
                changed: vec![],
            },
            pb::RunStaleReason {
                kind: pb::RunStaleKind::Secrets as i32,
                secrets: vec!["StripeKey".into()],
                changed: vec![],
            },
            pb::RunStaleReason {
                kind: pb::RunStaleKind::Config as i32,
                secrets: vec![],
                changed: vec!["gateways".into(), "dotenv".into()],
            },
        ],
    }
}

fn agrees<P, B>(message: P)
where
    P: prost::Message + Default + PartialEq + std::fmt::Debug,
    B: buffa::Message + serde::Serialize + serde::de::DeserializeOwned,
{
    let newer: B = up(&message);
    let json = serde_json::to_string(&newer).unwrap();
    let read: B = serde_json::from_str(&json).unwrap_or_else(|err| panic!("{err}: {json}"));
    assert_eq!(down::<B, P>(&read), message, "{json}");
}

/// A stored trace, in the telemetry crate's OTLP types, is typed OTLP in this
/// API, and keeps its ids through the JSON the dashboard reads.
#[test]
fn a_trace_is_given_as_typed_otlp() {
    use encore_telemetry::otlp::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
    use encore_telemetry::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span};

    let spans = vec![ResourceSpans {
        scope_spans: vec![ScopeSpans {
            spans: vec![Span {
                trace_id: vec![0xab; 16],
                span_id: vec![0xcd; 8],
                name: "users.Get".into(),
                start_time_unix_nano: 1,
                end_time_unix_nano: 2,
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    }];
    let logs = vec![ResourceLogs {
        scope_logs: vec![ScopeLogs {
            log_records: vec![LogRecord {
                trace_id: vec![0xab; 16],
                span_id: vec![0xcd; 8],
                event_name: "encore.payload".into(),
                time_unix_nano: 1,
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    }];
    let stored = crate::daemon::trace::StoredTrace {
        resource_spans: spans.clone(),
        resource_logs: logs.clone(),
    };

    let trace = super::telemetry::typed(stored).unwrap();
    let span = &trace.resource_spans[0].scope_spans[0].spans[0];
    assert_eq!(span.name, "users.Get");
    assert_eq!(span.trace_id, vec![0xab; 16]);
    let record = &trace.resource_logs[0].scope_logs[0].log_records[0];
    assert_eq!(record.event_name, "encore.payload");

    let json = serde_json::to_string(&trace).unwrap();
    assert!(
        json.contains(r#""traceId":"q6urq6urq6urq6urq6urqw==""#),
        "{json}"
    );
    let read: v3::Trace = serde_json::from_str(&json).unwrap();
    let spans_read: Vec<ResourceSpans> = read.resource_spans.iter().map(down).collect();
    let logs_read: Vec<ResourceLogs> = read.resource_logs.iter().map(down).collect();
    assert_eq!(spans_read, spans);
    assert_eq!(logs_read, logs);
}

/// A policy report with one blocking finding, for the agreement checks.
fn policy_report() -> pb::RunPolicyReport {
    pb::RunPolicyReport {
        findings: vec![pb::RunPolicyFinding {
            related: vec![pb::RunPolicyRelated {
                message: "the policy applies: `self.access` is WRITE: writes it here".into(),
                file: "reports/api.ts".into(),
                line: 6,
            }],
            kind: pb::run_policy_finding::Kind::Violation as i32,
            blocking: true,
            policy: "pci-writes".into(),
            domain: "billing".into(),
            subject: "resource_link:reports->postgres_database:ledger".into(),
            message: "reports writes PCI data".into(),
            rendered: "error[ENC0061]: reports writes PCI data".into(),
            file: "reports/api.ts".into(),
            line: 6,
            label: "reports writes ledger here".into(),
        }],
        policies: 2,
    }
}

/// Every message the newer API carried over from the older, with every field
/// set — the struct literals name them all, so one added to the older API
/// does not compile here until it is thought about.
#[test]
fn the_two_apis_agree() {
    use pb::run_message::Msg as Run;

    let started = pb::RunStarted {
        app: "shop".into(),
        namespace: "default".into(),
        watch: true,
        proxy_url: "http://127.0.0.1:4000".into(),
        dashboard_url: "http://127.0.0.1:9400/shop".into(),
        service_idle_ms: 600_000,
        external_databases: Vec::new(),
        external_topics: Vec::new(),
    };
    let gateways = pb::RunGateways {
        urls: [("api".to_string(), "http://api.localhost:4000".to_string())].into(),
        default_gateway: "api".into(),
    };
    let unit = pb::RunServiceState {
        name: "users".into(),
        frontend: true,
        state: pb::RunUnitState::Building as i32,
        port: Some(5173),
        url: Some("http://users.localhost:4000".into()),
        fallback_url: Some("http://localhost:5173".into()),
        reqs: Some(12),
        errs: Some(1),
        p95_ms: Some(40),
        lang: "ts".into(),
        cause: Some(pb::RunCause {
            request_id: Some(7),
            text: "service set".into(),
        }),
        previous_build: true,
        since_unix_ms: 1_700_000_000_000,
        command: "vite dev --port ${port}".into(),
        env: [("PORT".to_string(), "5173".to_string())].into(),
        starts: 3,
        last_exit: Some(pb::RunUnitExit {
            code: Some(1),
            reason: pb::RunExitReason::Exited as i32,
            at_unix_ms: 1_700_000_000_000,
        }),
        removed: true,
    };
    let infra = pb::RunInfraState {
        kind: pb::RunInfraKind::Cache as i32,
        state: pb::RunUnitState::Active as i32,
        endpoint: Some("127.0.0.1:5432".into()),
        summary: "2 databases".into(),
        uri: Some("postgres://localhost".into()),
        children: vec![pb::RunInfraChild {
            name: "users".into(),
            status: "migrated".into(),
            warn: Some("dirty".into()),
            active: true,
            uri: Some("postgres://localhost/users".into()),
        }],
    };
    let database = pb::RunDatabaseState {
        name: "users".into(),
        state: pb::RunUnitState::Failed as i32,
        services: vec!["users".into()],
        detail: "3 migrations".into(),
        duration_ms: 900,
        since_unix_ms: 1_700_000_000_000,
        pending_migrations: vec![pb::RunMigration {
            number: 4,
            filename: "4_add_email.up.sql".into(),
            description: "add_email".into(),
        }],
        removed: true,
    };
    let problem = pb::RunProblem {
        id: "build/users".into(),
        unit: "users".into(),
        kind: pb::RunProblemKind::Crash as i32,
        summary: "exited".into(),
        detail: "panic".into(),
        command: "cargo build".into(),
        exit_code: Some(101),
        attempts: 2,
        previous_build: true,
        resource: Some(pb::RunResourceRef {
            kind: pb::RunResourceKind::Subscription as i32,
            name: "send-receipt".into(),
            parent: "payment-made".into(),
        }),
    };
    let usage = pb::RunUnitStats {
        name: "users".into(),
        cpu_pct: 12.5,
        mem_bytes: 1 << 33,
        pid: Some(48213),
        in_flight: 2,
        last_active_unix_ms: 1_700_000_000_000,
        frontend: true,
    };
    // The one float there is, looked at directly rather than through JSON:
    // `serde_json` is built in this workspace with arbitrary precision, under
    // which the generated code cannot read a float back. Nothing the daemon
    // is sent has one.
    assert_eq!(up::<_, v3::UnitStats>(&usage).cpu_pct, 12.5);
    let stats = pb::RunStats {
        units: vec![pb::RunUnitStats {
            cpu_pct: 0.0,
            ..usage
        }],
        at_unix_ms: 1_700_000_000_000,
    };
    let request = pb::RunRequestStarted {
        id: 9,
        trace_id: "4f2a91c0".into(),
        source: pb::RunRequestSource::Cron as i32,
        method: "POST".into(),
        path: "/users".into(),
        service: "users".into(),
        ts: "2026-10-06T20:00:00Z".into(),
        span_id: "aa".into(),
        parent_span_id: "bb".into(),
        test_id: "4f2a91c03b7d5e68".into(),
    };
    let job = pb::Job {
        id: "test-3".into(),
        kind: "test".into(),
        state: "failed".into(),
        title: "encore test".into(),
        started_unix_ms: 1,
        ended_unix_ms: Some(2),
        exit_code: Some(1),
        entry: "job/test-3".into(),
    };
    let client = pb::WorkspaceClient {
        id: 3,
        name: "encore run".into(),
        services: vec!["users".into()],
        frontends: true,
        environment: true,
    };

    agrees::<_, v3::Client>(client.clone());
    agrees::<_, v3::Job>(job.clone());
    agrees::<_, v3::Problem>(problem.clone());
    agrees::<_, v3::State>(pb::WorkspaceState {
        app_root: "/src/shop".into(),
        app_id: "shop-ab12".into(),
        namespace: "default".into(),
        open: true,
        cursor: 99,
        started: Some(started.clone()),
        gateways: Some(gateways.clone()),
        services: vec![unit.clone()],
        infra: vec![infra.clone()],
        databases: vec![database.clone()],
        problems: vec![problem.clone()],
        stats: Some(stats.clone()),
        stale: vec!["users".into()],
        requests: vec![request.clone()],
        clients: vec![client],
        jobs: vec![job],
        stale_reasons: vec![stale_reasons()],
        policy_report: Some(policy_report()),
        clickhouse_databases: vec![database.clone()],
    });

    // Everything a run reports, but a fetched trace: that was an answer to
    // one client, and is asked for with `Telemetry.GetTrace` now.
    let reported = [
        Run::Started(started),
        Run::ServiceState(unit),
        Run::InfraState(infra),
        Run::RequestStarted(request),
        Run::RequestEnded(pb::RunRequestEnded {
            id: 9,
            status: 500,
            duration_ms: 12,
            error: true,
            held_ms: 4,
        }),
        Run::Log(pb::RunLog {
            service: "users".into(),
            level: pb::RunLogLevel::Error as i32,
            message: "boom".into(),
            fields: vec![pb::RunLogField {
                key: "user".into(),
                value: "7".into(),
            }],
            ts: "2026-10-06T20:00:00Z".into(),
            trace_id: "4f2a91c0".into(),
            span_id: "aa".into(),
            logger: String::new(),
        }),
        Run::Output(pb::RunOutput {
            stdout: b"out".to_vec(),
            stderr: b"err".to_vec(),
            unit: "users".into(),
            build: true,
            notice: true,
        }),
        Run::Diagnostic(pb::RunDiagnostic {
            warning: true,
            summary: "unused".into(),
            rendered: "warning: unused".into(),
            fatal: true,
        }),
        Run::Exit(pb::RunExit { code: 3 }),
        Run::Gateways(gateways),
        Run::DatabaseState(database.clone()),
        Run::ClickhouseDatabaseState(database),
        Run::Stats(stats),
        Run::Reload(pb::RunReload {
            id: 4,
            ended: true,
            paths: vec!["users/api.ts".into()],
            affected: vec!["users".into()],
            total: 2,
            errors: 1,
            frontends_changed: true,
            affected_frontends: 1,
        }),
        Run::Problem(problem),
        Run::ProblemResolved(pb::RunProblemResolved {
            id: "build/users".into(),
        }),
        Run::Stale(pb::RunStale {
            services: vec!["users".into()],
            reasons: vec![stale_reasons()],
        }),
        Run::PolicyReport(policy_report()),
        Run::Propagation(pb::RunPropagation {
            verdict: "context_dropped".into(),
            callee: "billing".into(),
            caller: "api:orders.Pay".into(),
            method: "POST".into(),
            path: "/charge".into(),
            trace_id: "4f2a91c0000000000000000000000001".into(),
            count: 3,
        }),
    ];
    for msg in reported {
        agrees::<_, v3::Event>(pb::RunMessage {
            ts_unix_ms: 1_791_319_775_000,
            msg: Some(msg),
        });
    }

    agrees::<_, v3::Filter>(pb::LogFilter {
        entry: "req/4f2a91c0".into(),
        trace_id: "4f2a91c0".into(),
        service: "users".into(),
        min_level: pb::RunLogLevel::Warn as i32,
        text: "boom".into(),
        lines_only: true,
        events: vec!["encore.request.end".into()],
        attributes: vec![pb::Attribute {
            key: "order.id".into(),
            value: "7".into(),
        }],
    });

    use pb::command_message::Msg as Command;
    let output = pb::CommandOutput {
        stdout: b"out".to_vec(),
        stderr: b"err".to_vec(),
    };
    for msg in [
        Command::Output(output.clone()),
        Command::Exit(pb::CommandExit { code: 2 }),
    ] {
        agrees::<_, v3::CommandEvent>(pb::CommandMessage { msg: Some(msg) });
    }

    use pb::build_message::Msg as Build;
    let built = [
        Build::Started(pb::BuildStarted {
            app: "shop".into(),
            target: pb::BuildTargetKind::Docker as i32,
            service_count: 2,
        }),
        Build::ServiceState(pb::BuildServiceState {
            service: "users".into(),
            status: pb::BuildStatus::Failed as i32,
            detail: Some("exit 1".into()),
        }),
        Build::Output(pb::BuildOutput {
            stdout: b"out".to_vec(),
            stderr: b"err".to_vec(),
            service: "users".into(),
        }),
        Build::Diagnostic(pb::BuildDiagnostic {
            warning: true,
            summary: "unused".into(),
            rendered: "warning: unused".into(),
            fatal: true,
        }),
        Build::Exit(pb::BuildExit { code: 1 }),
        Build::Image(pb::BuildImage {
            name: "users".into(),
        }),
    ];
    for msg in built {
        agrees::<_, v3::BuildEvent>(pb::BuildMessage {
            ts: Some(prost_types::Timestamp {
                seconds: 1_791_319_775,
                nanos: 5_000_000,
            }),
            msg: Some(msg),
        });
    }

    use pb::check_message::Msg as Check;
    let checked = [
        Check::Output(output),
        Check::Result(pb::SpecCommandResult {
            index: 1,
            total: 2,
            display: "curl /".into(),
            stdout: b"ok".to_vec(),
            stderr: b"warn".to_vec(),
            exit_code: 7,
        }),
        Check::Complete(pb::SpecComplete {
            succeeded: 1,
            total: 2,
            error: "the app did not start".into(),
            services_ready: 2,
            services_total: 3,
        }),
    ];
    for msg in checked {
        agrees::<_, v3::CheckEvent>(pb::CheckMessage { msg: Some(msg) });
    }
    agrees::<_, v3::SpecCommand>(pb::SpecCommand {
        cmd: Some(pb::spec_command::Cmd::Curl(pb::CurlCommand {
            path: "/users".into(),
            args: vec!["-i".into()],
            target: Some(pb::curl_command::Target::Gateway("api".into())),
        })),
    });
    agrees::<_, v3::SpecCommand>(pb::SpecCommand {
        cmd: Some(pb::spec_command::Cmd::Curl(pb::CurlCommand {
            path: "/health".into(),
            args: vec![],
            target: Some(pb::curl_command::Target::Service("users".into())),
        })),
    });
}

/// An app on disk declaring a topic with one subscription, which retries a
/// message five times.
fn pubsub_app_on_disk(tag: &str) -> (PathBuf, AppOnDisk) {
    let (app, mut cleanup) = app_on_disk(tag);
    std::fs::write(
        app.join("users").join("api.ts"),
        "import { Topic, Subscription } from \"@encore.dev/sdk/pubsub\";\n\
         export const signups = new Topic<{ id: string }>(\"signups\", \
         { deliveryGuarantee: \"at-least-once\" });\n\
         export const welcome = new Subscription(signups, \"send-welcome\", \
         { handler: async () => {}, retryPolicy: { maxAttempts: 5 } });\n",
    )
    .unwrap();
    let identity = app_registry::identify(&app);
    let cluster = identity.cluster(crate::daemon::infra::postgres::ClusterType::Run);
    if let Some(key_dir) = crate::daemon::infra::pubsub::data_dir(&cluster).parent() {
        cleanup.kept.push(key_dir.to_path_buf());
    }
    (app, cleanup)
}

#[tokio::test]
async fn pubsub_queues_are_seen_and_changed_with_the_workspace_closed() {
    use v3::PubSubMessageState as State;
    let daemon = Daemon::start().await;
    let (app, _cleanup) = pubsub_app_on_disk("pubsub");
    let pubsub = &daemon.client.pubsub;
    let topics = || async {
        pubsub
            .list_topics(v3::ListPubSubTopicsRequest {
                workspace: workspace_at(&app),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned()
            .topics
    };
    let queued = || async {
        pubsub
            .list_queued(v3::ListQueuedPubSubMessagesRequest {
                workspace: workspace_at(&app),
                topic: "signups".into(),
                subscription: "send-welcome".into(),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned()
    };

    within(async {
        // The topic and its subscription, as declared, with nothing waiting.
        let listed = topics().await;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "signups");
        assert!(!listed[0].ordered);
        let sub = &listed[0].subscriptions[0];
        assert_eq!(
            (sub.name.as_str(), sub.service.as_str()),
            ("send-welcome", "users")
        );
        assert_eq!((sub.waiting, sub.max_attempts), (0, 5));

        // Published with nothing running, it waits.
        let published = pubsub
            .publish(v3::PublishPubSubMessageRequest {
                workspace: workspace_at(&app),
                topic: "signups".into(),
                body: br#"{"id":"u1"}"#.to_vec(),
                attrs: [("region".to_string(), "eu".to_string())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned();
        assert_eq!(published.subscriptions, ["send-welcome"]);
        let page = queued().await;
        assert_eq!(page.total, 1);
        let message = &page.messages[0];
        assert_eq!(message.id, published.id, "known by its publisher's id");
        assert_eq!(
            message.state.as_known(),
            Some(State::PUB_SUB_MESSAGE_STATE_WAITING)
        );
        assert_eq!(message.preview, r#"{"id":"u1"}"#);
        assert_eq!(message.ordering_key, None, "an unordered topic has no keys");

        // Its history has its body and attributes as published.
        let got = pubsub
            .get_message(v3::GetPubSubMessageRequest {
                workspace: workspace_at(&app),
                id: published.id.clone(),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned();
        assert_eq!(got.body, br#"{"id":"u1"}"#);
        assert_eq!(got.attrs.get("region").map(String::as_str), Some("eu"));
        let delivery = &got.summary.deliveries[0];
        assert_eq!(delivery.subscription, "send-welcome");

        // Paused, the subscription says so, and so does the topic.
        pubsub
            .pause(v3::PausePubSubRequest {
                workspace: workspace_at(&app),
                topic: "signups".into(),
                subscription: "send-welcome".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(topics().await[0].subscriptions[0].paused);
        pubsub
            .pause(v3::PausePubSubRequest {
                workspace: workspace_at(&app),
                topic: "signups".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(topics().await[0].paused);

        // Only dead and retrying messages are released.
        let refused = pubsub
            .release(v3::ReleasePubSubMessagesRequest {
                workspace: workspace_at(&app),
                topic: "signups".into(),
                states: vec![State::PUB_SUB_MESSAGE_STATE_WAITING.into()],
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::InvalidArgument, "{refused}");

        // Discarded, it is gone from the queue and kept as history.
        let discarded = pubsub
            .discard(v3::DiscardPubSubMessagesRequest {
                workspace: workspace_at(&app),
                topic: "signups".into(),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned();
        assert_eq!(discarded.count, 1);
        assert_eq!(queued().await.total, 0);
        let history = pubsub
            .history(v3::PubSubHistoryRequest {
                workspace: workspace_at(&app),
                topic: "signups".into(),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned();
        assert_eq!(history.messages.len(), 1);
        assert_eq!(
            history.messages[0].deliveries[0].state.as_known(),
            Some(State::PUB_SUB_MESSAGE_STATE_DISCARDED)
        );
        let purged = pubsub
            .purge(v3::PurgePubSubHistoryRequest {
                workspace: workspace_at(&app),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned();
        assert_eq!(purged.count, 1);

        // A topic the app does not declare is not found.
        let unknown = pubsub
            .publish(v3::PublishPubSubMessageRequest {
                workspace: workspace_at(&app),
                topic: "nope".into(),
                body: b"{}".to_vec(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(unknown.code, ErrorCode::NotFound, "{unknown}");
    })
    .await;
}

#[tokio::test]
async fn a_pubsub_message_too_large_is_refused_whole() {
    let daemon = Daemon::start().await;
    let (app, _cleanup) = pubsub_app_on_disk("pubsub_large");
    // 11 MiB of JSON string: over the broker's limit, under the API's.
    let body = serde_json::to_vec(&"x".repeat(11 * 1024 * 1024)).unwrap();
    within(async {
        let refused = daemon
            .client
            .pubsub
            .publish(v3::PublishPubSubMessageRequest {
                workspace: workspace_at(&app),
                topic: "signups".into(),
                body,
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::InvalidArgument, "{refused}");
        assert!(refused.to_string().contains("at most"), "{refused}");
    })
    .await;
}

#[tokio::test]
async fn a_pubsub_message_to_an_ordered_topic_needs_an_ordering_key() {
    let daemon = Daemon::start().await;
    let (app, _cleanup) = pubsub_app_on_disk("pubsub_ordered");
    std::fs::write(
        app.join("users").join("api.ts"),
        "import { OrderedTopic, Subscription } from \"@encore.dev/sdk/pubsub\";\n\
         export const signups = new OrderedTopic<{ id: string }>(\"signups\", \
         { deliveryGuarantee: \"at-least-once\" });\n\
         export const welcome = new Subscription(signups, \"send-welcome\", \
         { handler: async () => {} });\n",
    )
    .unwrap();
    let pubsub = &daemon.client.pubsub;
    let publish = |ordering_key: Option<&str>| {
        daemon
            .client
            .pubsub
            .publish(v3::PublishPubSubMessageRequest {
                workspace: workspace_at(&app),
                topic: "signups".into(),
                body: br#"{"id":"u1"}"#.to_vec(),
                attrs: [("region".to_string(), "us".to_string())].into(),
                ordering_key: ordering_key.map(str::to_owned),
                ..Default::default()
            })
    };
    within(async {
        // Without it, or with it empty, the SDK would not publish it either.
        for (key, expected) in [
            (None, "needs an ordering key"),
            (Some(""), "cannot be empty"),
        ] {
            let refused = publish(key).await.unwrap_err();
            assert_eq!(refused.code, ErrorCode::InvalidArgument, "{refused}");
            assert!(refused.to_string().contains(expected), "{refused}");
        }
        let published = publish(Some("eu")).await.unwrap().into_owned();

        // The topic says it is ordered, and its message its key.
        let topics = pubsub
            .list_topics(v3::ListPubSubTopicsRequest {
                workspace: workspace_at(&app),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned()
            .topics;
        assert!(topics[0].ordered);
        let queued = pubsub
            .list_queued(v3::ListQueuedPubSubMessagesRequest {
                workspace: workspace_at(&app),
                topic: "signups".into(),
                subscription: "send-welcome".into(),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned();
        assert_eq!(queued.messages[0].ordering_key.as_deref(), Some("eu"));
        let got = pubsub
            .get_message(v3::GetPubSubMessageRequest {
                workspace: workspace_at(&app),
                id: published.id,
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned();
        assert_eq!(got.summary.ordering_key.as_deref(), Some("eu"));
        // Its attributes are only its own.
        assert_eq!(got.attrs.len(), 1, "{:?}", got.attrs);
        assert_eq!(got.attrs["region"], "us");
        let history = pubsub
            .history(v3::PubSubHistoryRequest {
                workspace: workspace_at(&app),
                topic: "signups".into(),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned();
        assert_eq!(history.messages[0].ordering_key.as_deref(), Some("eu"));
    })
    .await;
}

#[tokio::test]
async fn configs_resolve_validate_and_say_where_values_came_from() {
    let daemon = Daemon::start().await;
    let (app, cleanup) = app_on_disk("configs");
    let root = Path::new(&app);
    let write = |path: &str, text: &str| {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(
        "shop/encore.service.json",
        r#"{ "name": "shop", "lang": "rust", "dev": { "cmd": ["true"] } }"#,
    );
    write(
        "shop/Cargo.toml",
        "[package]\nname = \"shop\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        "shop/src/main.rs",
        "use encore::config::{Config, ConfigType};\n\
         use serde::Deserialize;\n\
         /// How checkout behaves.\n\
         #[derive(Deserialize, ConfigType)]\n\
         struct Checkout {\n\
         \x20   #[config(min = 1)]\n\
         \x20   max_items: u32,\n\
         \x20   #[serde(default)]\n\
         \x20   currencies: Vec<String>,\n\
         }\n\
         static CHECKOUT: Config<Checkout> = Config::new(\"checkout\");\n\
         fn main() { let _ = CHECKOUT.get(); }\n",
    );
    write("shop/checkout.config.toml", "max_items = 50\n");
    write("shop/checkout.production.config.toml", "\nmax_items = 0\n");
    write(
        "shop/checkout.@eu.config.json",
        "{\"currencies\": [\"EUR\"]}",
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let api = Api::new(
        DaemonService::new().with_shutdown_token(daemon.shutdown.clone()),
        None,
    );
    api.serve_http_at(addr);
    serve_http(listener, &api);
    let rpc = |method: &'static str, body: serde_json::Value| async move {
        let res = http()
            .post(format!("http://{addr}/encore.daemon.v3.Configs/{method}"))
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        let status = res.status();
        let text = res.text().await.unwrap();
        let parsed = serde_json::from_str::<serde_json::Value>(&text)
            .unwrap_or_else(|err| panic!("{method}: {status}: {err}: {text:?}"));
        (status.is_success(), parsed)
    };
    let workspace = serde_json::json!({ "appRoot": app });
    let checkout = serde_json::json!({ "name": "shop.checkout" });

    within(async {
        let (ok, listed) = rpc("List", serde_json::json!({ "workspace": workspace })).await;
        assert!(ok, "{listed}");
        assert_eq!(
            listed["configs"][0]["config"]["name"], "checkout",
            "{listed}"
        );
        assert_eq!(
            listed["configs"][0]["config"]["scope"],
            "CONFIG_SCOPE_SERVICE"
        );
        assert_eq!(listed["configs"][0]["config"]["dir"], "shop");
        assert_eq!(
            listed["configs"][0]["config"]["doc"],
            "How checkout behaves."
        );
        assert_eq!(listed["configs"][0]["valid"], true);
        assert_eq!(
            listed["configs"][0]["files"][0],
            native("shop/checkout.config.toml").as_str()
        );

        // What `encore run` gets, with where it came from. The bare name
        // finds the one service's config of that name.
        let (ok, got) = rpc(
            "Get",
            serde_json::json!({ "workspace": workspace, "config": { "name": "checkout" } }),
        )
        .await;
        assert!(ok, "{got}");
        assert_eq!(got["valueJson"], "{\"max_items\":50}");
        assert_eq!(got["environment"]["type"], "local");
        assert_eq!(got["environment"]["userOverrides"], true);
        assert_eq!(got["origins"][0]["pointer"], "/max_items");
        assert_eq!(got["origins"][0]["line"], 1);
        assert_eq!(got["defaulted"][0], "currencies");
        assert_eq!(got["layers"][0]["kind"], "CONFIG_LAYER_KIND_BASE");

        // Production, named eu: three layers, and the production one is wrong.
        let (ok, got) = rpc(
            "Get",
            serde_json::json!({
                "workspace": workspace,
                "config": checkout,
                "environment": { "type": "production", "name": "eu" },
            }),
        )
        .await;
        assert!(ok, "{got}");
        assert_eq!(got["valid"], serde_json::Value::Null, "{got}");
        assert_eq!(got["layers"].as_array().unwrap().len(), 3);
        assert_eq!(got["origins"][0]["pointer"], "/currencies");
        assert_eq!(got["origins"][0]["layer"], 2);
        // Each layer's own values, as the dashboard shows one layer alone.
        let eu = &got["layers"][2];
        assert_eq!(eu["kind"], "CONFIG_LAYER_KIND_ENV_NAME", "{got}");
        assert_eq!(eu["origins"][0]["pointer"], "/currencies");
        assert_eq!(eu["origins"][0]["layer"], 2);
        let own: serde_json::Value =
            serde_json::from_str(eu["valueJson"].as_str().unwrap()).unwrap();
        assert!(own.get("currencies").is_some(), "{own}");
        assert_eq!(
            got["diagnostics"][0]["file"],
            native("shop/checkout.production.config.toml").as_str()
        );
        assert_eq!(got["diagnostics"][0]["line"], 2);
        assert_eq!(
            got["diagnostics"][0]["message"],
            "`max_items`: must be at least 1"
        );

        let (ok, err) = rpc(
            "Get",
            serde_json::json!({ "workspace": workspace, "config": { "name": "cart" } }),
        )
        .await;
        assert!(!ok);
        assert_eq!(err["code"], "not_found");
        assert!(
            err["message"].as_str().unwrap().contains("`shop.checkout`"),
            "{err}"
        );

        let (ok, schema) = rpc(
            "Schema",
            serde_json::json!({ "workspace": workspace, "config": checkout }),
        )
        .await;
        assert!(ok, "{schema}");
        let json_schema: serde_json::Value =
            serde_json::from_str(schema["jsonSchema"].as_str().unwrap()).unwrap();
        assert_eq!(json_schema["properties"]["max_items"]["minimum"], 1);

        // Every environment: only production is wrong.
        let (ok, checked) = rpc("Validate", serde_json::json!({ "workspace": workspace })).await;
        assert!(ok, "{checked}");
        assert_eq!(checked["valid"], serde_json::Value::Null, "{checked}");
        assert_eq!(
            checked["checked"],
            serde_json::json!([
                "local",
                "test",
                "development",
                "preview",
                "production",
                "@eu"
            ])
        );
        assert_eq!(
            checked["diagnostics"].as_array().unwrap().len(),
            1,
            "{checked}"
        );
        assert_eq!(
            checked["diagnostics"][0]["environments"],
            serde_json::json!(["production"])
        );

        // One environment that is fine.
        let (ok, checked) = rpc(
            "Validate",
            serde_json::json!({ "workspace": workspace, "environment": { "type": "development" } }),
        )
        .await;
        assert!(ok, "{checked}");
        assert_eq!(checked["valid"], true, "{checked}");
        assert_eq!(checked["checked"], serde_json::json!(["development"]));

        // A value, checked before it is written anywhere.
        let (ok, checked) = rpc(
            "ValidateValue",
            serde_json::json!({
                "workspace": workspace,
                "config": checkout,
                "valueJson": "{\"max_items\": 0, \"currency\": []}",
            }),
        )
        .await;
        assert!(ok, "{checked}");
        let errors: Vec<(String, String)> = checked["errors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                (
                    e["pointer"].as_str().unwrap().to_string(),
                    e["message"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        // In the order the value has them.
        assert_eq!(
            errors,
            [
                ("/max_items".to_string(), "must be at least 1".to_string()),
                (
                    "/currency".to_string(),
                    "is not a field here; did you mean `currencies`?".to_string()
                ),
            ]
        );
        let (ok, checked) = rpc(
            "ValidateValue",
            serde_json::json!({
                "workspace": workspace,
                "config": checkout,
                "valueJson": "{}",
                "layer": true,
            }),
        )
        .await;
        assert!(ok, "{checked}");
        assert_eq!(checked["valid"], true);
    })
    .await;
    drop(cleanup);
}

#[tokio::test]
async fn config_files_are_linked_to_schemas_the_daemon_serves() {
    let daemon = Daemon::start().await;
    let (app, cleanup) = app_on_disk("config_schemas");
    let root = Path::new(&app);
    let write = |path: &str, text: &str| {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(
        "shop/encore.service.json",
        r#"{ "name": "shop", "lang": "rust", "dev": { "cmd": ["true"] } }"#,
    );
    write(
        "shop/Cargo.toml",
        "[package]\nname = \"shop\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        "shop/src/main.rs",
        "use encore::config::{Config, ConfigType};\n\
         #[derive(serde::Deserialize, ConfigType)]\n\
         struct Checkout {\n\
         \x20   #[config(min = 1)]\n\
         \x20   max_items: u32,\n\
         }\n\
         static CHECKOUT: Config<Checkout> = Config::new(\"checkout\");\n\
         fn main() { let _ = CHECKOUT.get(); }\n",
    );
    write("shop/checkout.config.toml", "max_items = 50\n");
    write("shop/checkout.production.config.toml", "max_items = 200\n");
    write(
        "shop/checkout.@eu.config.json",
        "{\n  \"max_items\": 300\n}\n",
    );
    // No `$schema` key can go in an array.
    write("shop/checkout.@us.config.json", "[{\"max_items\": 5}]\n");
    let identity = daemon.apps.track(root);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let api = Api::new(
        DaemonService::new().with_shutdown_token(daemon.shutdown.clone()),
        Some(daemon.apps.clone()),
    );
    api.serve_http_at(addr);
    serve_http(listener, &api);
    let rpc = |method: &'static str, body: serde_json::Value| async move {
        let res = http()
            .post(format!("http://{addr}/encore.daemon.v3.Configs/{method}"))
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        let ok = res.status().is_success();
        let text = res.text().await.unwrap();
        (
            ok,
            serde_json::from_str::<serde_json::Value>(&text).unwrap(),
        )
    };
    let workspace = serde_json::json!({ "appRoot": app });

    within(async {
        let (ok, schema) = rpc(
            "Schema",
            serde_json::json!({ "workspace": workspace, "config": { "name": "checkout" } }),
        )
        .await;
        assert!(ok, "{schema}");
        let url = schema["config"]["schemaUrl"].as_str().unwrap().to_string();
        assert_eq!(
            url,
            format!(
                "http://{addr}/schemas/{}/shop.checkout.json",
                identity.app_ref()
            )
        );

        // What an editor fetches: nothing required, `$schema` allowed.
        let res = http().get(&url).send().await.unwrap();
        assert_eq!(res.status(), 200);
        assert_eq!(res.headers()["content-type"], "application/schema+json");
        let served: serde_json::Value = serde_json::from_str(&res.text().await.unwrap()).unwrap();
        assert_eq!(served["$id"], url.as_str());
        assert!(served["required"].is_null(), "{served}");
        assert_eq!(served["properties"]["$schema"]["type"], "string");
        assert_eq!(served["properties"]["max_items"]["minimum"], 1);
        // And for a whole value, beside it.
        let whole = http()
            .get(url.replace(".json", ".value.json"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let whole: serde_json::Value = serde_json::from_str(&whole).unwrap();
        assert_eq!(whole["required"], serde_json::json!(["max_items"]));
        let missing = http()
            .get(url.replace("shop.checkout", "shop.cart"))
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), 404);

        // Checking changes nothing.
        let (ok, checked) = rpc(
            "Link",
            serde_json::json!({ "workspace": workspace, "check": true }),
        )
        .await;
        assert!(ok, "{checked}");
        let files = checked["files"].as_array().unwrap();
        assert_eq!(files.len(), 4);
        for f in files {
            if f["file"] == native("shop/checkout.@us.config.json").as_str() {
                assert_eq!(f["notLinked"], "its root is not a JSON object", "{f}");
                assert!(f["changed"].is_null(), "{f}");
            } else {
                assert_eq!(f["changed"], true, "{f}");
            }
        }
        assert_eq!(
            std::fs::read_to_string(root.join("shop/checkout.config.toml")).unwrap(),
            "max_items = 50\n"
        );

        let (ok, linked) = rpc("Link", serde_json::json!({ "workspace": workspace })).await;
        assert!(ok, "{linked}");
        assert_eq!(
            std::fs::read_to_string(root.join("shop/checkout.config.toml")).unwrap(),
            format!("#:schema {url}\nmax_items = 50\n")
        );
        assert_eq!(
            std::fs::read_to_string(root.join("shop/checkout.production.config.toml")).unwrap(),
            format!("#:schema {url}\nmax_items = 200\n")
        );
        assert_eq!(
            std::fs::read_to_string(root.join("shop/checkout.@eu.config.json")).unwrap(),
            format!("{{\n  \"$schema\": \"{url}\",\n  \"max_items\": 300\n}}\n")
        );
        assert_eq!(
            std::fs::read_to_string(root.join("shop/checkout.@us.config.json")).unwrap(),
            "[{\"max_items\": 5}]\n"
        );
        // Each written as a sibling renamed over it, with nothing left beside.
        let mut names: Vec<String> = std::fs::read_dir(root.join("shop"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".config."))
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "checkout.@eu.config.json",
                "checkout.@us.config.json",
                "checkout.config.toml",
                "checkout.production.config.toml",
            ]
        );

        // Linked again, nothing changes.
        let (_, again) = rpc("Link", serde_json::json!({ "workspace": workspace })).await;
        assert!(
            again["files"]
                .as_array()
                .unwrap()
                .iter()
                .all(|f| f["changed"].is_null())
        );

        // A second file of a layer is not read, and is left as it is.
        write(
            "shop/checkout.production.config.json",
            "{\"max_items\": 7}\n",
        );
        let (ok, linked) = rpc("Link", serde_json::json!({ "workspace": workspace })).await;
        assert!(ok, "{linked}");
        let second = linked["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["file"] == native("shop/checkout.production.config.json").as_str())
            .unwrap();
        assert_eq!(
            second["notLinked"],
            format!(
                "{} has the same layer and is read instead; keep one",
                native("shop/checkout.production.config.toml")
            )
            .as_str(),
            "{second}"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("shop/checkout.production.config.json")).unwrap(),
            "{\"max_items\": 7}\n"
        );
        std::fs::remove_file(root.join("shop/checkout.production.config.json")).unwrap();

        // The `$schema` key is not part of the value.
        let (ok, got) = rpc(
            "Get",
            serde_json::json!({
                "workspace": workspace,
                "config": { "name": "checkout" },
                "environment": { "type": "production", "name": "eu" },
            }),
        )
        .await;
        assert!(ok, "{got}");
        assert_eq!(got["valid"], true, "{got}");
        assert_eq!(got["valueJson"], "{\"max_items\":300}");
    })
    .await;
    drop(cleanup);
}

#[tokio::test]
async fn a_schema_url_names_the_workspace_it_is_for() {
    let daemon = Daemon::start().await;
    let (app, cleanup) = app_on_disk("config_schema_workspace");
    let root = Path::new(&app);
    let write = |root: &Path, path: &str, text: &str| {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    let main_rs = |min: u32| {
        format!(
            "use encore::config::{{Config, ConfigType}};\n\
             #[derive(serde::Deserialize, ConfigType)]\n\
             struct Checkout {{\n\
             \x20   #[config(min = {min})]\n\
             \x20   max_items: u32,\n\
             }}\n\
             static CHECKOUT: Config<Checkout> = Config::new(\"checkout\");\n\
             fn main() {{ let _ = CHECKOUT.get(); }}\n"
        )
    };
    write(
        root,
        "shop/encore.service.json",
        r#"{ "name": "shop", "lang": "rust", "dev": { "cmd": ["true"] } }"#,
    );
    write(
        root,
        "shop/Cargo.toml",
        "[package]\nname = \"shop\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(root, "shop/src/main.rs", &main_rs(1));
    write(root, "shop/checkout.config.toml", "max_items = 50\n");
    // Linked, so that its id is the same however the checkout is identified.
    write(root, "encore.app.json", r#"{ "id": "shop-ab12" }"#);
    let git = |dir: &Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=Test", "-c", "user.email=test@encore.dev"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(root, &["init", "--quiet"]);
    git(root, &["add", "--all"]);
    git(root, &["commit", "--quiet", "--message", "commit"]);
    // A second checkout, whose type differs from the default one's.
    let feature = root.with_file_name(format!(
        "{}-feature",
        root.file_name().unwrap().to_str().unwrap()
    ));
    let _ = std::fs::remove_dir_all(&feature);
    git(
        root,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "feature",
            feature.to_str().unwrap(),
        ],
    );
    write(&feature, "shop/src/main.rs", &main_rs(5));
    daemon.apps.track(root);
    let identity = daemon.apps.track(&feature);
    assert_ne!(identity.workspace, "default");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let api = Api::new(
        DaemonService::new().with_shutdown_token(daemon.shutdown.clone()),
        Some(daemon.apps.clone()),
    );
    api.serve_http_at(addr);
    serve_http(listener, &api);

    within(async {
        let res = http()
            .post(format!("http://{addr}/encore.daemon.v3.Configs/Schema"))
            .header("content-type", "application/json")
            .body(
                serde_json::json!({
                    "workspace": { "appRoot": feature },
                    "config": { "name": "checkout" },
                })
                .to_string(),
            )
            .send()
            .await
            .unwrap();
        assert!(res.status().is_success());
        let schema: serde_json::Value = serde_json::from_str(&res.text().await.unwrap()).unwrap();
        let url = schema["config"]["schemaUrl"].as_str().unwrap().to_string();
        assert_eq!(
            url,
            format!(
                "http://{addr}/schemas/{}%23{}/shop.checkout.json",
                identity.app_id(),
                identity.workspace
            )
        );
        // What it serves is the feature checkout's type, not the default's.
        let served: serde_json::Value =
            serde_json::from_str(&http().get(&url).send().await.unwrap().text().await.unwrap())
                .unwrap();
        assert_eq!(served["$id"], url.as_str());
        assert_eq!(served["properties"]["max_items"]["minimum"], 5, "{served}");
    })
    .await;
    git(
        root,
        &["worktree", "remove", "--force", feature.to_str().unwrap()],
    );
    let _ = std::fs::remove_dir_all(&feature);
    drop(cleanup);
}

#[tokio::test]
async fn a_config_name_of_two_scopes_is_neither_set_nor_linked() {
    let daemon = Daemon::start().await;
    let (app, cleanup) = app_on_disk("config_shared_name");
    let root = Path::new(&app);
    let write = |path: &str, text: &str| {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    // A service at the app root, with a config of the name a shared one has,
    // whose files would be in one directory: a config name has one scope
    // across the app, so the app doesn't parse.
    std::fs::remove_dir_all(root.join("users")).unwrap();
    write(
        "encore.service.json",
        r#"{ "name": "web", "lang": "typescript", "dev": { "cmd": ["true"] } }"#,
    );
    write(
        "config.ts",
        "import { config } from \"@encore.dev/sdk/config\";\n\
         interface Flags { beta?: boolean }\n\
         export const own = config<Flags>(\"flags\");\n\
         export const shared = config<Flags>(\"flags\", { scope: \"shared\" });\n",
    );
    write("flags.config.json", "{\"beta\": true}\n");
    daemon.apps.track(root);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let api = Api::new(
        DaemonService::new().with_shutdown_token(daemon.shutdown.clone()),
        Some(daemon.apps.clone()),
    );
    api.serve_http_at(addr);
    serve_http(listener, &api);
    let rpc = |method: &'static str, body: serde_json::Value| async move {
        let res = http()
            .post(format!("http://{addr}/encore.daemon.v3.Configs/{method}"))
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        let ok = res.status().is_success();
        let text = res.text().await.unwrap();
        (
            ok,
            serde_json::from_str::<serde_json::Value>(&text).unwrap(),
        )
    };
    let workspace = serde_json::json!({ "appRoot": app });

    within(async {
        for (config, layer) in [
            (serde_json::json!({ "name": "flags" }), "base"),
            (
                serde_json::json!({ "service": "web", "name": "flags" }),
                "base",
            ),
            // A file it would make would not be read either.
            (serde_json::json!({ "name": "flags" }), "production"),
        ] {
            let (ok, err) = rpc(
                "Set",
                serde_json::json!({
                    "workspace": workspace, "config": config, "layer": layer,
                    "path": "beta", "valueJson": "false",
                }),
            )
            .await;
            assert!(!ok, "{err}");
            assert_eq!(err["code"], "failed_precondition", "{err}");
            // A config name has one scope across the app, so such an app
            // doesn't parse, and nothing is set.
            let message = err["message"].as_str().unwrap();
            assert!(
                message.contains(
                    "config \"flags\" in service \"web\" conflicts with a shared config of the same name"
                ),
                "{err}"
            );
        }
        assert!(!root.join("flags.production.config.toml").exists());

        let (ok, err) = rpc("Link", serde_json::json!({ "workspace": workspace })).await;
        assert!(!ok, "{err}");
        assert_eq!(err["code"], "failed_precondition", "{err}");
        assert_eq!(
            std::fs::read_to_string(root.join("flags.config.json")).unwrap(),
            "{\"beta\": true}\n"
        );
    })
    .await;
    drop(cleanup);
}

#[tokio::test]
async fn a_config_value_is_set_in_its_file_keeping_the_rest() {
    let daemon = Daemon::start().await;
    let (app, cleanup) = app_on_disk("config_set");
    let root = Path::new(&app);
    let write = |path: &str, text: &str| {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    let read = |path: &str| std::fs::read_to_string(root.join(path)).unwrap();
    write(
        "shop/encore.service.json",
        r#"{ "name": "shop", "lang": "rust", "dev": { "cmd": ["true"] } }"#,
    );
    write(
        "shop/Cargo.toml",
        "[package]\nname = \"shop\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        "shop/src/main.rs",
        "use encore::config::{Config, ConfigType};\n\
         use encore::secrets::Secret;\n\
         #[derive(serde::Deserialize, ConfigType)]\n\
         struct Checkout {\n\
         \x20   #[config(min = 1)]\n\
         \x20   max_items: u32,\n\
         \x20   #[serde(default)]\n\
         \x20   currencies: Vec<String>,\n\
         \x20   #[config(secret = \"StripeKey\")]\n\
         \x20   stripe_key: Secret,\n\
         }\n\
         static CHECKOUT: Config<Checkout> = Config::new(\"checkout\");\n\
         static STRIPE_KEY: Secret = Secret::new(\"StripeKey\");\n\
         fn main() { let _ = CHECKOUT.get(); }\n",
    );
    write(
        "shop/checkout.config.toml",
        "# Limits for checkout.\nmax_items = 50 # per order\n",
    );
    write(
        "shop/checkout.@eu.config.json",
        "{\n  \"currencies\": [\"EUR\"]\n}\n",
    );
    daemon.apps.track(root);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let api = Api::new(
        DaemonService::new().with_shutdown_token(daemon.shutdown.clone()),
        Some(daemon.apps.clone()),
    );
    api.serve_http_at(addr);
    serve_http(listener, &api);
    let set = |body: serde_json::Value| async move {
        let res = http()
            .post(format!("http://{addr}/encore.daemon.v3.Configs/Set"))
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        let ok = res.status().is_success();
        let text = res.text().await.unwrap();
        (
            ok,
            serde_json::from_str::<serde_json::Value>(&text).unwrap(),
        )
    };
    let base = serde_json::json!({
        "workspace": { "appRoot": app },
        "config": { "name": "checkout" },
    });
    let with = |extra: serde_json::Value| {
        let mut body = base.clone();
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        body
    };

    within(async {
        // A value in an existing file: its comments stay.
        let (ok, res) = set(with(serde_json::json!({
            "layer": "base", "path": "max_items", "valueJson": "5",
        })))
        .await;
        assert!(ok, "{res}");
        assert_eq!(res["file"], native("shop/checkout.config.toml").as_str());
        assert_eq!(res["changed"], true);
        assert_eq!(
            read("shop/checkout.config.toml"),
            "# Limits for checkout.\nmax_items = 5 # per order\n"
        );

        // The same again changes nothing.
        let (_, res) = set(with(serde_json::json!({
            "layer": "base", "path": "max_items", "valueJson": "5",
        })))
        .await;
        assert!(res["changed"].is_null(), "{res}");

        // A layer with no file yet: made, named after the layer, linked.
        let (ok, res) = set(with(serde_json::json!({
            "layer": "user", "path": "currencies", "valueJson": "[\"SEK\"]",
        })))
        .await;
        assert!(ok, "{res}");
        assert_eq!(
            res["file"],
            native("shop/checkout.user.config.toml").as_str()
        );
        assert_eq!(res["created"], true);
        let user = read("shop/checkout.user.config.toml");
        assert!(user.starts_with("#:schema http://"), "{user}");
        assert!(user.ends_with("currencies = [\"SEK\"]\n"), "{user}");

        // JSON keeps its layout too.
        let (ok, res) = set(with(serde_json::json!({
            "layer": "@eu", "path": "currencies[1]", "valueJson": "\"GBP\"",
        })))
        .await;
        assert!(ok, "{res}");
        assert_eq!(
            read("shop/checkout.@eu.config.json"),
            "{\n  \"currencies\": [\"EUR\", \"GBP\"]\n}\n"
        );

        // A layer in two files has no value to set, and neither is edited.
        write("shop/checkout.@eu.config.toml", "currencies = [\"SEK\"]\n");
        let (ok, err) = set(with(serde_json::json!({
            "layer": "@eu", "path": "currencies[0]", "valueJson": "\"NOK\"",
        })))
        .await;
        assert!(!ok);
        assert_eq!(err["code"], "failed_precondition", "{err}");
        assert!(
            err["message"].as_str().unwrap().contains(&format!(
                "defines this layer in multiple files ({} and {})",
                native("shop/checkout.@eu.config.json"),
                native("shop/checkout.@eu.config.toml")
            )),
            "{err}"
        );
        assert_eq!(
            read("shop/checkout.@eu.config.toml"),
            "currencies = [\"SEK\"]\n"
        );
        std::fs::remove_file(root.join("shop/checkout.@eu.config.toml")).unwrap();

        // What the schema refuses is never written.
        let (ok, err) = set(with(serde_json::json!({
            "layer": "base", "path": "max_items", "valueJson": "0",
        })))
        .await;
        assert!(!ok);
        assert_eq!(err["code"], "invalid_argument");
        assert!(
            err["message"]
                .as_str()
                .unwrap()
                .contains("must be at least 1"),
            "{err}"
        );
        assert!(read("shop/checkout.config.toml").contains("max_items = 5"));
        let (ok, err) = set(with(serde_json::json!({
            "layer": "base", "path": "stripe_key", "valueJson": "\"sk_live\"",
        })))
        .await;
        assert!(!ok);
        assert!(
            err["message"]
                .as_str()
                .unwrap()
                .contains("encore secret set StripeKey")
        );
        let (ok, err) = set(with(serde_json::json!({
            "layer": "prod", "path": "max_items", "valueJson": "3",
        })))
        .await;
        assert!(!ok);
        assert!(
            err["message"].as_str().unwrap().contains("not a layer"),
            "{err}"
        );

        // A symlink where a new layer's file would go is not followed.
        #[cfg(unix)]
        {
            let outside = root.with_file_name(format!(
                "{}-outside",
                root.file_name().unwrap().to_str().unwrap()
            ));
            std::fs::write(&outside, "kept").unwrap();
            std::os::unix::fs::symlink(&outside, root.join("shop/checkout.production.config.toml"))
                .unwrap();
            let (ok, err) = set(with(serde_json::json!({
                "layer": "production", "path": "max_items", "valueJson": "3",
            })))
            .await;
            assert!(!ok);
            assert!(
                err["message"]
                    .as_str()
                    .unwrap()
                    .contains("not a regular file"),
                "{err}"
            );
            assert_eq!(std::fs::read_to_string(&outside).unwrap(), "kept");
            std::fs::remove_file(root.join("shop/checkout.production.config.toml")).unwrap();
            std::fs::remove_file(&outside).unwrap();
        }

        // A secret written into a file by hand is reported, and not shown.
        write(
            "shop/checkout.@leak.config.toml",
            "stripe_key = \"sk_live_123\"\n",
        );
        let got = http()
            .post(format!("http://{addr}/encore.daemon.v3.Configs/Get"))
            .header("content-type", "application/json")
            .body(
                with(serde_json::json!({
                    "environment": { "type": "production", "name": "leak" },
                }))
                .to_string(),
            )
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(!got.contains("sk_live_123"), "{got}");
        let got: serde_json::Value = serde_json::from_str(&got).unwrap();
        assert_eq!(got["valid"], serde_json::Value::Null, "{got}");
        assert!(
            got["valueJson"]
                .as_str()
                .unwrap()
                .contains(r#""stripe_key":"<redacted>""#),
            "{got}"
        );
        std::fs::remove_file(root.join("shop/checkout.@leak.config.toml")).unwrap();

        // Removing a required field is allowed in the file, and reported.
        let (ok, res) = set(with(serde_json::json!({
            "layer": "base", "path": "max_items", "remove": true,
        })))
        .await;
        assert!(ok, "{res}");
        assert_eq!(
            read("shop/checkout.config.toml"),
            "# Limits for checkout.\n"
        );
        assert!(
            res["diagnostics"][0]["message"]
                .as_str()
                .unwrap()
                .contains("`max_items`: is required"),
            "{res}"
        );
    })
    .await;
    drop(cleanup);
}
