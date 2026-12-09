use std::sync::Mutex;

use async_trait::async_trait;
use encore_runtimecfg::secretdata;
use pb::process::Role;
use pb::secret_data::{Encoding, SubPath};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;
use crate::spec::VERSION;

const PROVIDER: &str = "vault:1";

fn spec(services: &[&str]) -> pb::ContainerSpec {
    pb::ContainerSpec {
        version: VERSION,
        processes: services
            .iter()
            .map(|name| pb::Process {
                id: name.to_string(),
                command: vec![format!("/app/{name}/{name}")],
                role: Role::Service as i32,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

fn provider_secret(name: &str, id: &str, services: &[&str]) -> pb::AppSecret {
    pb::AppSecret {
        rid: format!("secret:{name}"),
        encore_name: name.to_string(),
        services: services.iter().map(|s| s.to_string()).collect(),
        data: Some(pb::SecretData {
            source: Some(Source::Provider(ProviderRef {
                provider_rid: PROVIDER.into(),
                id: id.into(),
                version: String::new(),
            })),
            encoding: Encoding::None as i32,
            sub_path: None,
        }),
    }
}

/// A runtime config hosting `hosted`, with `secrets` and the GCP provider
/// [`PROVIDER`] in project `proj`.
fn runtime(hosted: &[&str], secrets: Vec<pb::AppSecret>) -> pb::RuntimeConfig {
    pb::RuntimeConfig {
        deployment: Some(pb::Deployment {
            hosted_services: hosted
                .iter()
                .map(|name| pb::HostedService {
                    name: name.to_string(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }),
        infra: Some(pb::Infrastructure {
            resources: Some(pb::infrastructure::Resources {
                app_secrets: secrets,
                secret_providers: vec![pb::SecretProvider {
                    rid: PROVIDER.into(),
                    encore_name: "prod-vault".into(),
                    provider: Some(Provider::GcpSm(pb::secret_provider::GcpSecretManager {
                        project_id: "proj".into(),
                    })),
                }],
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn secrets(runtime: &pb::RuntimeConfig) -> &[pb::AppSecret] {
    &runtime
        .infra
        .as_ref()
        .unwrap()
        .resources
        .as_ref()
        .unwrap()
        .app_secrets
}

/// Resolves `runtime` with a fetcher answering each name with itself, and
/// returns the names it was asked for.
async fn resolve_echo(
    spec: &pb::ContainerSpec,
    runtime: &mut pb::RuntimeConfig,
) -> Result<Vec<String>, SecretsError> {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = asked.clone();
    resolve_with(spec, runtime, move |backend, name| {
        assert_eq!(backend, Backend::Gcp);
        log.lock().unwrap().push(name.clone());
        async move { Ok(name.into_bytes()) }
    })
    .await?;
    let mut asked = asked.lock().unwrap().clone();
    asked.sort();
    Ok(asked)
}

#[tokio::test]
async fn a_hosted_services_secret_is_fetched_into_the_config() {
    let mut secret = provider_secret("ApiKey", "api-key", &["users"]);
    // Fetched bytes are decoded and narrowed as embedded ones are.
    secret.data.as_mut().unwrap().sub_path = Some(SubPath::JsonKey("key".into()));
    let mut runtime = runtime(&["users"], vec![secret]);
    let spec = spec(&["users"]);
    let asked = resolve_with(&spec, &mut runtime, |_, name| async move {
        assert_eq!(name, "projects/proj/secrets/api-key/versions/latest");
        Ok(br#"{"key": "s3cret"}"#.to_vec())
    })
    .await;
    asked.unwrap();
    let data = secrets(&runtime)[0].data.as_ref().unwrap();
    assert!(matches!(data.source, Some(Source::Embedded(_))));
    assert_eq!(secretdata::resolve(data).unwrap(), b"s3cret");
}

#[tokio::test]
async fn a_secret_no_process_is_given_is_left_as_it_is() {
    let mut runtime = runtime(
        &["users"],
        vec![
            provider_secret("Mine", "mine", &["users"]),
            provider_secret("Theirs", "theirs", &["billing"]),
        ],
    );
    let asked = resolve_echo(&spec(&["users", "billing"]), &mut runtime)
        .await
        .unwrap();
    assert_eq!(asked, ["projects/proj/secrets/mine/versions/latest"]);
    let theirs = secrets(&runtime)[1].data.as_ref().unwrap();
    assert!(matches!(theirs.source, Some(Source::Provider(_))));
}

#[tokio::test]
async fn a_secret_for_every_service_is_fetched_only_where_a_service_runs() {
    let every = || vec![provider_secret("Global", "global", &["*"])];

    let mut hosting = runtime(&["users"], every());
    let asked = resolve_echo(&spec(&["users"]), &mut hosting).await.unwrap();
    assert_eq!(asked.len(), 1);

    let mut idle = runtime(&[], every());
    let asked = resolve_echo(&spec(&["users"]), &mut idle).await.unwrap();
    assert!(asked.is_empty());
}

#[tokio::test]
async fn one_version_held_by_several_entries_is_fetched_once() {
    let mut runtime = runtime(
        &["users", "billing"],
        vec![
            provider_secret("Shared", "shared", &["users"]),
            provider_secret("Shared", "shared", &["billing"]),
        ],
    );
    let asked = resolve_echo(&spec(&["users", "billing"]), &mut runtime)
        .await
        .unwrap();
    assert_eq!(asked.len(), 1);
    for secret in secrets(&runtime) {
        let value = secretdata::resolve(secret.data.as_ref().unwrap()).unwrap();
        assert_eq!(value, b"projects/proj/secrets/shared/versions/latest");
    }
}

#[tokio::test]
async fn a_failed_fetch_names_the_secret_and_its_provider() {
    let mut runtime = runtime(&["users"], vec![provider_secret("ApiKey", "k", &["users"])]);
    let err = resolve_with(&spec(&["users"]), &mut runtime, |_, name| async move {
        Err(FetchError::Status {
            name,
            status: 403,
            message: "Permission denied".into(),
        })
    })
    .await
    .unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("ApiKey") && msg.contains("prod-vault"),
        "{msg}"
    );
}

#[tokio::test]
async fn an_undeclared_provider_is_refused() {
    let mut secret = provider_secret("ApiKey", "k", &["users"]);
    if let Some(Source::Provider(r)) = &mut secret.data.as_mut().unwrap().source {
        r.provider_rid = "vault:missing".into();
    }
    let mut runtime = runtime(&["users"], vec![secret]);
    let err = resolve_echo(&spec(&["users"]), &mut runtime)
        .await
        .unwrap_err();
    assert!(matches!(err, SecretsError::UnknownProvider { .. }), "{err}");
}

#[test]
fn gcp_names() {
    let name = |id: &str, version: &str| {
        gcp_version_name(
            "proj",
            &ProviderRef {
                provider_rid: PROVIDER.into(),
                id: id.into(),
                version: version.into(),
            },
        )
    };
    assert_eq!(
        name("db", "").as_deref(),
        Some("projects/proj/secrets/db/versions/latest")
    );
    assert_eq!(
        name("db", "3").as_deref(),
        Some("projects/proj/secrets/db/versions/3")
    );
    assert_eq!(
        name("projects/proj/secrets/db", "2").as_deref(),
        Some("projects/proj/secrets/db/versions/2")
    );
    assert_eq!(
        name("projects/proj/secrets/db/versions/7", "").as_deref(),
        Some("projects/proj/secrets/db/versions/7")
    );
    // Nothing that would not name one version, nor reach another path.
    for (id, version) in [
        ("", ""),
        ("db/versions/1", ""),
        ("db", "1?alt=x"),
        ("../db", ""),
        ("projects/other/db", ""),
        // Another project's, which the deployer granted no access to.
        ("projects/other/secrets/db", ""),
        ("projects/other/secrets/db/versions/7", ""),
        ("db#x", ""),
    ] {
        assert_eq!(name(id, version), None, "{id:?} {version:?}");
    }
}

#[derive(Debug)]
struct FakeTokens;

#[async_trait]
impl gcloud_auth::token_source::TokenSource for FakeTokens {
    async fn token(&self) -> Result<gcloud_auth::token::Token, gcloud_auth::error::Error> {
        Ok(gcloud_auth::token::Token {
            access_token: "tok".into(),
            token_type: "Bearer".into(),
            expiry: None,
        })
    }
}

/// A Secret Manager on loopback answering each request with the next of
/// `responses`, as status and body; and the request heads it was sent.
async fn secret_manager(responses: Vec<(u16, &'static str)>) -> (Gcp, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let seen = heads.clone();
    tokio::spawn(async move {
        for (status, body) in responses {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            let mut buf = [0; 1024];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = conn.read(&mut buf).await.unwrap();
                head.extend_from_slice(&buf[..n]);
            }
            seen.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&head).into_owned());
            let response = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            conn.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let gcp = Gcp::new(format!("http://{addr}"));
    gcp.tokens.set(Box::new(FakeTokens)).unwrap();
    (gcp, heads)
}

const NAME: &str = "projects/proj/secrets/db/versions/latest";

/// A token source that never answers.
#[derive(Debug)]
struct HungTokens;

#[async_trait]
impl gcloud_auth::token_source::TokenSource for HungTokens {
    async fn token(&self) -> Result<gcloud_auth::token::Token, gcloud_auth::error::Error> {
        std::future::pending().await
    }
}

/// A credential source that stops answering fails each attempt in time, and
/// the fetch after its last.
#[tokio::test(start_paused = true)]
async fn gcp_access_gives_up_on_a_hung_token_source() {
    let gcp = Gcp::new("http://127.0.0.1:9".into());
    gcp.tokens.set(Box::new(HungTokens)).unwrap();
    let err = gcp.access(NAME).await.unwrap_err();
    assert!(matches!(err, FetchError::Credentials(_)), "{err}");
}

#[tokio::test]
async fn gcp_access_reads_the_payload_with_the_containers_token() {
    // "aGVsbG8=" is "hello".
    let (gcp, heads) = secret_manager(vec![(
        200,
        r#"{"name":"projects/1/secrets/db/versions/4","payload":{"data":"aGVsbG8="}}"#,
    )])
    .await;
    assert_eq!(gcp.access(NAME).await.unwrap(), b"hello");
    let head = heads.lock().unwrap()[0].to_lowercase();
    assert!(
        head.starts_with(&format!("get /v1/{NAME}:access http/1.1")),
        "{head}"
    );
    assert!(head.contains("authorization: bearer tok"), "{head}");
}

#[tokio::test]
async fn gcp_access_says_why_it_was_refused() {
    let (gcp, _) = secret_manager(vec![(
        403,
        r#"{"error":{"code":403,"message":"Permission 'secretmanager.versions.access' denied","status":"PERMISSION_DENIED"}}"#,
    )])
    .await;
    let err = gcp.access(NAME).await.unwrap_err();
    assert!(!err.transient());
    assert!(
        err.to_string()
            .contains("Permission 'secretmanager.versions.access' denied"),
        "{err}"
    );
}

#[tokio::test]
async fn gcp_access_retries_a_transient_failure() {
    let (gcp, heads) = secret_manager(vec![
        (503, r#"{"error":{"message":"unavailable"}}"#),
        (200, r#"{"payload":{"data":"aGVsbG8="}}"#),
    ])
    .await;
    assert_eq!(gcp.access(NAME).await.unwrap(), b"hello");
    assert_eq!(heads.lock().unwrap().len(), 2);
}
