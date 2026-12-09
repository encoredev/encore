//! The server and the client, over a real socket, with real keys.

use std::collections::HashMap;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use encore_reqauth::meta::{MetaKey, MetaMap};
use encore_reqauth::platform;
use encore_reqauth::svcauth::{self, ServiceAuthMethod};
use encore_runtimecfg::pb;
use encore_runtimecfg::pb::secret_data::{Encoding, Source};
use encore_runtimecfg::pb::service_auth::{AuthMethod, EncoreAuth, NoopAuth};
use http::HeaderMap;
use tokio::sync::oneshot;
use tonic::Code;

use crate::{Call, Client, Clients, Error, SigningClient, SigningServer, Verdict, gateway_caller};

const KEY: &[u8] = b"billing secret";

/// The key the platform signs its requests with.
const PLATFORM_KEY_ID: u32 = 7;
const PLATFORM_KEY: &[u8] = b"platform secret";

fn keyed(id: u32, key: &[u8]) -> pb::ServiceAuth {
    pb::ServiceAuth {
        auth_method: Some(AuthMethod::EncoreAuth(EncoreAuth {
            auth_keys: vec![pb::EncoreAuthKey {
                id,
                data: Some(pb::SecretData {
                    source: Some(Source::Embedded(key.to_vec())),
                    sub_path: None,
                    encoding: Encoding::None as i32,
                }),
            }],
        })),
    }
}

fn noop() -> pb::ServiceAuth {
    pb::ServiceAuth {
        auth_method: Some(AuthMethod::Noop(NoopAuth {})),
    }
}

fn unreadable() -> pb::ServiceAuth {
    pb::ServiceAuth {
        auth_method: Some(AuthMethod::EncoreAuth(EncoreAuth {
            auth_keys: vec![pb::EncoreAuthKey {
                id: 1,
                data: Some(pb::SecretData {
                    source: Some(Source::Env("ENCORE_CALL_SIGNING_TEST_UNSET".into())),
                    sub_path: None,
                    encoding: Encoding::None as i32,
                }),
            }],
        })),
    }
}

/// The supervisor's slice: `billing` and `users` in other containers, signed
/// with a key; `broken`, whose key cannot be read; and the gateway `web`,
/// whose one route is to `users`. Calls in are verified with `inbound`.
fn config(inbound: Vec<pb::ServiceAuth>) -> pb::RuntimeConfig {
    let location = |auth: pb::ServiceAuth| pb::service_discovery::Location {
        base_url: "http://other:8080".into(),
        auth_methods: vec![auth],
    };
    let services = HashMap::from([
        ("billing".to_string(), location(keyed(1, KEY))),
        ("users".to_string(), location(keyed(1, KEY))),
        ("broken".to_string(), location(unreadable())),
    ]);
    pb::RuntimeConfig {
        environment: Some(pb::Environment {
            app_slug: "app".into(),
            env_name: "prod".into(),
            ..Default::default()
        }),
        deployment: Some(pb::Deployment {
            auth_methods: inbound,
            service_discovery: Some(pb::ServiceDiscovery {
                services,
                ..Default::default()
            }),
            ..Default::default()
        }),
        infra: Some(pb::Infrastructure {
            resources: Some(pb::infrastructure::Resources {
                gateways: vec![pb::Gateway {
                    rid: "gw-web".into(),
                    encore_name: "web".into(),
                    routes: vec![pb::gateway::Route {
                        path: "/users/{id}".into(),
                        methods: vec![],
                        service: "users".into(),
                        service_path: String::new(),
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// `cfg`, with the platform's key.
fn with_platform_key(mut cfg: pb::RuntimeConfig) -> pb::RuntimeConfig {
    cfg.encore_platform = Some(pb::EncorePlatform {
        platform_signing_keys: vec![pb::EncoreAuthKey {
            id: PLATFORM_KEY_ID,
            data: Some(pb::SecretData {
                source: Some(Source::Embedded(PLATFORM_KEY.to_vec())),
                sub_path: None,
                encoding: Encoding::None as i32,
            }),
        }],
        encore_cloud: None,
    });
    cfg
}

/// What a cron job's request from the platform, dated `date`, signs.
fn cleanup(date: &str) -> platform::Signed<'_> {
    platform::Signed {
        date,
        method: "POST",
        service: Some("users"),
        path: "/internal/cleanup",
        query: Some("all=1"),
    }
}

fn web() -> Client {
    Client {
        gateway: "web".into(),
        service: "web".into(),
    }
}

/// The key, as the service called verifies with it.
fn billing_key() -> svcauth::EncoreAuth {
    svcauth::EncoreAuth::for_environment(
        "app".into(),
        "prod".into(),
        vec![svcauth::EncoreAuthKey {
            key_id: 1,
            data: Box::new(KEY.to_vec()),
        }],
    )
}

/// A server listening in a fresh directory.
struct Server {
    _dir: tempfile::TempDir,
    socket: PathBuf,
    clients: Clients,
    stop: Option<oneshot::Sender<()>>,
    served: tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
}

impl Server {
    async fn start(inbound: Vec<pb::ServiceAuth>) -> Server {
        Server::start_with(config(inbound)).await
    }

    /// A server built from `cfg`, a [`config`].
    async fn start_with(cfg: pb::RuntimeConfig) -> Server {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = dir.path().join("signing.sock");
        let clients = Clients::new();
        let (server, warnings) = SigningServer::new(&cfg, clients.clone());
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings[0].contains("\"broken\""), "{warnings:?}");
        let (stop, stopped) = oneshot::channel::<()>();
        let serve = server
            .bind(socket.clone(), async {
                let _ = stopped.await;
            })
            .unwrap();
        let served = tokio::spawn(serve);
        Server {
            _dir: dir,
            socket,
            clients,
            stop: Some(stop),
            served,
        }
    }

    fn client(&self) -> SigningClient {
        SigningClient::new(&self.socket)
    }

    async fn stop(mut self) {
        let _ = self.stop.take().unwrap().send(());
        self.served.await.unwrap().unwrap();
    }
}

/// A call's headers as a gateway program has them, before it is signed:
/// metadata it set, a caller and a signature it may not choose, and headers
/// that are not metadata.
fn request() -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in [
        ("content-type", "application/json"),
        (
            "traceparent",
            "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
        ),
        ("x-correlation-id", "corr-1"),
        ("x-encore-meta-userid", "user-1"),
        ("x-encore-meta-ctx-tenant", "ImFjbWUi"),
        ("x-encore-meta-caller", "api:admin.Root"),
        ("x-encore-service", "admin"),
        ("x-encore-meta-svc-auth", "ENCORE1-HMAC-SHA3-256 stale"),
        ("x-encore-meta-date", "Fri, 13 Feb 2009 23:31:30 GMT"),
    ] {
        headers.insert(name, value.parse().unwrap());
    }
    headers
}

fn refused(result: Result<impl std::fmt::Debug, Error>) -> (Code, String) {
    match result {
        Err(Error::Refused { code, message }) => (code, message),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_own_call_is_signed_as_the_gateways_service_and_verifies() {
    let server = Server::start(vec![keyed(1, KEY)]).await;
    server.clients.register(std::process::id(), web());
    let client = server.client();

    let mut headers = request();
    let signed = client
        .sign(Call::Own { service: "billing" }, &headers)
        .await
        .unwrap();
    signed.apply(&mut headers);

    assert_eq!(
        headers.get_meta(MetaKey::Caller),
        Some(gateway_caller("web").as_str()),
        "the caller is the server's to set"
    );
    assert_eq!(gateway_caller("web"), "api:web.__encore/gateway");
    assert_eq!(headers.get_meta(MetaKey::Service), Some("billing"));
    assert_eq!(
        headers.get_meta(MetaKey::SvcAuthMethod),
        Some("encore-auth")
    );
    assert_eq!(headers.get_meta(MetaKey::UserId), Some("user-1"));
    assert_eq!(headers.get_meta(MetaKey::XCorrelationId), Some("corr-1"));
    assert_eq!(headers["x-encore-meta-ctx-tenant"], "ImFjbWUi");
    assert_eq!(headers["content-type"], "application/json", "not metadata");
    assert!(headers.contains_key("traceparent"), "not signed, kept");
    assert_eq!(headers.get_all("x-encore-meta-svc-auth").iter().count(), 1);

    // As the service called verifies it, and as the signing service does.
    billing_key()
        .verify(&headers, SystemTime::now())
        .expect("signed with billing's key");
    assert_eq!(client.verify(&headers).await.unwrap(), Verdict::Verified);

    let mut tampered = headers.clone();
    tampered.insert("x-encore-meta-ctx-tenant", "ImV2aWwi".parse().unwrap());
    assert!(matches!(
        client.verify(&tampered).await.unwrap(),
        Verdict::Refused(reason) if reason.contains("invalid")
    ));

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forwarded_request_is_signed_only_for_its_gateways_routes_and_names_no_caller() {
    let server = Server::start(vec![keyed(1, KEY)]).await;
    server.clients.register(std::process::id(), web());
    let client = server.client();

    let mut headers = request();
    let signed = client
        .sign(Call::Forwarded { service: "users" }, &headers)
        .await
        .unwrap();
    signed.apply(&mut headers);
    assert_eq!(headers.get_meta(MetaKey::Caller), None);
    assert_eq!(headers.get_meta(MetaKey::Service), Some("users"));
    billing_key().verify(&headers, SystemTime::now()).unwrap();

    let (code, message) = refused(
        client
            .sign(Call::Forwarded { service: "billing" }, &request())
            .await,
    );
    assert_eq!(code, Code::PermissionDenied);
    assert!(message.contains("no route"), "{message}");

    // Its own calls may go anywhere.
    client
        .sign(Call::Own { service: "billing" }, &request())
        .await
        .unwrap();

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_to_a_service_that_cannot_be_signed_for_is_refused() {
    let server = Server::start(vec![keyed(1, KEY)]).await;
    server.clients.register(std::process::id(), web());
    let client = server.client();

    let (code, _) = refused(
        client
            .sign(Call::Own { service: "nowhere" }, &request())
            .await,
    );
    assert_eq!(code, Code::NotFound);
    let (code, message) = refused(
        client
            .sign(Call::Own { service: "broken" }, &request())
            .await,
    );
    assert_eq!(code, Code::FailedPrecondition);
    assert!(message.contains("no usable keys"), "{message}");
    let (code, _) = refused(client.sign(Call::Own { service: "" }, &request()).await);
    assert_eq!(code, Code::InvalidArgument);

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_process_that_is_no_gateway_program_is_refused() {
    let server = Server::start(vec![keyed(1, KEY)]).await;
    // Another process is the gateway program; this one does not descend
    // from it.
    #[cfg(unix)]
    let mut other = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    #[cfg(windows)]
    let mut other = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", "Start-Sleep -Seconds 30"])
        .spawn()
        .unwrap();
    server.clients.register(other.id(), web());
    let client = server.client();

    let (code, message) = refused(
        client
            .sign(Call::Own { service: "billing" }, &request())
            .await,
    );
    assert_eq!(code, Code::PermissionDenied);
    assert!(
        message.contains(&format!("process {}", std::process::id())),
        "{message}"
    );
    let (code, _) = refused(client.verify(&request()).await);
    assert_eq!(code, Code::PermissionDenied);
    let date = httpdate::fmt_http_date(SystemTime::now());
    let (code, _) = refused(client.verify_platform("v2.AAAA", &cleanup(&date)).await);
    assert_eq!(code, Code::PermissionDenied);

    // Registered late, as a program may connect before the supervisor has
    // registered it, on the connection it already has.
    server.clients.register(std::process::id(), web());
    client
        .sign(Call::Own { service: "billing" }, &request())
        .await
        .unwrap();

    // And refused again once unregistered, on that connection too.
    assert_eq!(server.clients.unregister(std::process::id()), Some(web()));
    let (code, message) = refused(
        client
            .sign(Call::Own { service: "billing" }, &request())
            .await,
    );
    assert_eq!(code, Code::PermissionDenied);
    assert!(message.contains("since stopped"), "{message}");

    let _ = other.kill();
    let _ = other.wait();
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_from_the_platform_is_verified_with_the_platforms_keys() {
    let server = Server::start_with(with_platform_key(config(vec![keyed(1, KEY)]))).await;
    server.clients.register(std::process::id(), web());
    let client = server.client();

    let date = httpdate::fmt_http_date(SystemTime::now());
    let signed = cleanup(&date);
    let mac = platform::sign(PLATFORM_KEY_ID, PLATFORM_KEY, &signed);
    assert_eq!(client.verify_platform(&mac, &signed).await.unwrap(), Ok(()));
    // What the MAC covers is checked: the request was not sent elsewhere.
    for elsewhere in [
        platform::Signed {
            path: "/internal/purge",
            ..signed
        },
        platform::Signed {
            service: Some("billing"),
            ..signed
        },
        platform::Signed {
            query: None,
            ..signed
        },
    ] {
        assert!(
            matches!(
                client.verify_platform(&mac, &elsewhere).await.unwrap(),
                Err(reason) if reason.contains("invalid")
            ),
            "{elsewhere:?}"
        );
    }
    server.stop().await;

    // Without the platform's keys, none is.
    let server = Server::start(vec![keyed(1, KEY)]).await;
    server.clients.register(std::process::id(), web());
    assert!(matches!(
        server.client().verify_platform(&mac, &signed).await.unwrap(),
        Err(reason) if reason.contains("no platform keys")
    ));
    server.stop().await;
}

/// The test runs as a descendant of the process that started it, which
/// stands in for a gateway program whose launcher runs it in a child.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test(flavor = "multi_thread")]
async fn a_descendant_of_a_gateway_program_calls_as_it() {
    let server = Server::start(vec![keyed(1, KEY)]).await;
    server
        .clients
        .register(std::os::unix::process::parent_id(), web());
    let mut headers = request();
    server
        .client()
        .sign(Call::Own { service: "billing" }, &headers)
        .await
        .unwrap()
        .apply(&mut headers);
    assert_eq!(
        headers.get_meta(MetaKey::Caller),
        Some(gateway_caller("web").as_str())
    );
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn verifying_follows_the_deployments_methods() {
    let mut signed = HeaderMap::new();
    signed.insert("x-encore-meta-caller", "api:checkout.Pay".parse().unwrap());
    billing_key().sign(&mut signed, SystemTime::now()).unwrap();
    signed.insert(
        "x-encore-meta-svc-auth-method",
        "encore-auth".parse().unwrap(),
    );
    let unsigned = {
        let mut h = HeaderMap::new();
        h.insert("x-encore-meta-caller", "api:checkout.Pay".parse().unwrap());
        h
    };

    let with_noop = Server::start(vec![keyed(1, KEY), noop()]).await;
    with_noop.clients.register(std::process::id(), web());
    let client = with_noop.client();
    assert_eq!(client.verify(&signed).await.unwrap(), Verdict::Verified);
    assert_eq!(client.verify(&unsigned).await.unwrap(), Verdict::Unsigned);
    with_noop.stop().await;

    let keyed_only = Server::start(vec![keyed(1, KEY)]).await;
    keyed_only.clients.register(std::process::id(), web());
    let client = keyed_only.client();
    assert!(matches!(
        client.verify(&unsigned).await.unwrap(),
        Verdict::Refused(reason) if reason.contains("not signed")
    ));
    keyed_only.stop().await;

    let none = Server::start(vec![]).await;
    none.clients.register(std::process::id(), web());
    assert!(matches!(
        none.client().verify(&signed).await.unwrap(),
        Verdict::Refused(reason) if reason.contains("no auth methods")
    ));
    none.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_socket_is_the_users_alone_replaces_a_stale_one_and_is_removed_on_stop() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("signing.sock");
    // One an earlier run left.
    drop(encore_os::ipc::UnixListener::bind(&socket).unwrap());
    assert!(socket.exists());

    let (server, _) = SigningServer::new(&config(vec![]), Clients::new());
    let (stop, stopped) = oneshot::channel::<()>();
    let serve = server
        .bind(socket.clone(), async {
            let _ = stopped.await;
        })
        .unwrap();
    #[cfg(unix)]
    {
        let mode = std::fs::metadata(&socket).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let served = tokio::spawn(serve);
    stop.send(()).unwrap();
    served.await.unwrap().unwrap();
    assert!(!socket.exists(), "removed once it stops serving");

    let file = dir.path().join("not-a-socket");
    std::fs::write(&file, "data").unwrap();
    let (server, _) = SigningServer::new(&config(vec![]), Clients::new());
    let err = server
        .bind(file.clone(), std::future::pending())
        .err()
        .expect("a file that is not a socket is not replaced");
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "data");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_service_not_listening_is_unreachable_in_time() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("nobody.sock");
    let client = SigningClient::with_timeout(&socket, Duration::from_millis(500));
    let started = std::time::Instant::now();
    let err = client
        .sign(Call::Own { service: "billing" }, &request())
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Unreachable { .. }), "{err:?}");
    assert!(err.to_string().contains("nobody.sock"), "{err}");
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_signature_applies_to_pingoras_request_headers() {
    let server = Server::start(vec![keyed(1, KEY)]).await;
    server.clients.register(std::process::id(), web());

    let mut req = pingora_http::RequestHeader::build("POST", b"/users/1", None).unwrap();
    for (name, value) in request().iter() {
        req.append_header(name.clone(), value.clone()).unwrap();
    }
    let signed = server
        .client()
        .sign(Call::Forwarded { service: "users" }, &req.headers)
        .await
        .unwrap();
    signed.apply_to_request(&mut req).unwrap();
    assert_eq!(req.get_meta(MetaKey::Caller), None);
    assert_eq!(req.get_meta(MetaKey::Service), Some("users"));
    billing_key().verify(&req, SystemTime::now()).unwrap();
    assert_eq!(req.headers["content-type"], "application/json");

    server.stop().await;
}
