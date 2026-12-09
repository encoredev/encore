//! Offline coverage of SDK-backed workload sources.

use super::*;
use crate::otlp::export::test_support::subprocess;
use axum::{
    Router,
    http::StatusCode,
    routing::{get, post},
};
use std::sync::atomic::{AtomicUsize, Ordering};

fn aws() -> AwsSource {
    AwsSource {
        region: "eu-west-1".into(),
        provider: OnceCell::new(),
    }
}
fn google() -> GoogleSource {
    GoogleSource {
        source: OnceCell::new(),
    }
}
fn case() -> String {
    std::env::var("OTLP_AUTH_TEST_CASE").unwrap_or_default()
}

async fn serve(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    (
        url,
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() }),
    )
}

#[tokio::test]
async fn offline_aws_env_source() {
    if !subprocess(
        "otlp::export::auth::cloud::production_tests::offline_aws_env_source",
        "aws-env",
        &[
            ("AWS_ACCESS_KEY_ID", "offline-key"),
            ("AWS_SECRET_ACCESS_KEY", "offline-secret"),
            ("AWS_SESSION_TOKEN", "offline-session"),
        ],
    ) {
        return;
    }
    let source = aws();
    for _ in 0..2 {
        let credential = source.fetch().await.unwrap();
        assert!(credential.expires.is_none());
        let Material::Aws(c) = credential.material else {
            panic!("not AWS")
        };
        assert_eq!(c.access_key_id(), "offline-key");
        assert_eq!(c.secret_access_key(), "offline-secret");
        assert_eq!(c.session_token(), Some("offline-session"));
    }
    assert!(source.provider.get().is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_aws_ecs_source() {
    let case = case();
    if case.starts_with("ecs-") {
        let source = aws();
        if case != "ecs-valid" {
            let error = source.fetch().await.err().expect("invalid ECS response");
            if case == "ecs-error" {
                assert!(matches!(error, AuthError::Transient));
            }
            assert!(!format!("{error:?}: {error}").contains("private-provider-details"));
            return;
        }
        let now = Arc::new(std::sync::Mutex::new(SystemTime::now()));
        let mut cache = Cache::new(source);
        cache.clock = {
            let now = now.clone();
            Arc::new(move || *now.lock().unwrap())
        };
        let Material::Aws(first) = cache.get().await.unwrap() else {
            panic!("not AWS")
        };
        assert_eq!(first.access_key_id(), "ecs-key-1");
        assert_eq!(first.session_token(), Some("ecs-session"));
        let expiry = first.expiry().expect("ECS expiration");
        assert!(expiry > SystemTime::now());
        *now.lock().unwrap() = expiry - REFRESH_SLACK + Duration::from_secs(1);
        let Material::Aws(second) = cache.get().await.unwrap() else {
            panic!("not AWS")
        };
        assert_eq!(second.access_key_id(), "ecs-key-2");
        assert!(second.expiry().unwrap() > expiry);
        assert!(
            matches!(cache.get().await, Ok(Material::Aws(c)) if c.access_key_id() == "ecs-key-2")
        );
        return;
    }
    for case in [
        "ecs-valid",
        "ecs-empty-key",
        "ecs-empty-secret",
        "ecs-no-expiry",
        "ecs-error",
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new().route("/credentials", get({
            let calls = calls.clone();
            move || { let n = calls.fetch_add(1, Ordering::SeqCst) + 1; async move {
                if case == "ecs-error" { return (StatusCode::SERVICE_UNAVAILABLE, "private-provider-details".into()); }
                let mut value = serde_json::json!({
                    "AccessKeyId": if case == "ecs-empty-key" { String::new() } else { format!("ecs-key-{n}") },
                    "SecretAccessKey": if case == "ecs-empty-secret" { "" } else { "ecs-secret" },
                    "Token": "ecs-session",
                    "Expiration": (chrono::Utc::now() + chrono::Duration::seconds((n * 60) as i64)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
                });
                if case == "ecs-no-expiry" { value.as_object_mut().unwrap().remove("Expiration"); }
                (StatusCode::OK, value.to_string())
            }}
        }));
        let (url, task) = serve(app).await;
        let endpoint = format!("{url}/credentials");
        subprocess(
            "otlp::export::auth::cloud::production_tests::offline_aws_ecs_source",
            case,
            &[("AWS_CONTAINER_CREDENTIALS_FULL_URI", &endpoint)],
        );
        if case == "ecs-valid" {
            assert_eq!(calls.load(Ordering::SeqCst), 2);
        }
        assert!(calls.load(Ordering::SeqCst) >= 1);
        task.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_google_adc_external_account_source() {
    let case = case();
    if case.starts_with("google-") {
        let source = google();
        if case != "google-valid" {
            assert!(source.fetch().await.is_err());
            return;
        }
        let first = source.fetch().await.unwrap();
        assert!(source.source.get().is_some());
        assert!(first.expires.unwrap() > SystemTime::now());
        assert!(matches!(first.material, Material::Google(v) if v == "Bearer offline-token-1"));
        // The SDK uses wall time and a ten-second refresh margin.
        tokio::time::sleep(Duration::from_secs(3)).await;
        let second = source.fetch().await.unwrap();
        assert!(second.expires.unwrap() > first.expires.unwrap());
        assert!(matches!(second.material, Material::Google(v) if v == "Bearer offline-token-2"));
        let third = source.fetch().await.unwrap();
        assert!(matches!(third.material, Material::Google(v) if v == "Bearer offline-token-2"));
        return;
    }
    for case in [
        "google-valid",
        "google-no-expiry",
        "google-no-type",
        "google-wrong-type",
        "google-empty-token",
        "google-error",
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route("/subject", get(|| async { "offline-subject" }))
            .route("/token", post({
                let calls = calls.clone();
                move |body: String| { let n = calls.fetch_add(1, Ordering::SeqCst) + 1; async move {
                    assert!(body.contains("subject_token=offline-subject"));
                    assert!(body.contains("cloud-platform"));
                    if case == "google-error" { return (StatusCode::SERVICE_UNAVAILABLE, "private-provider-details".into()); }
                    let mut value = serde_json::json!({"access_token": format!("offline-token-{n}"), "token_type":"Bearer", "expires_in": if n == 1 { 12 } else { 120 }});
                    match case {
                        "google-no-expiry" => { value.as_object_mut().unwrap().remove("expires_in"); }
                        "google-no-type" => { value.as_object_mut().unwrap().remove("token_type"); }
                        "google-wrong-type" => value["token_type"] = "Basic".into(),
                        "google-empty-token" => value["access_token"] = "".into(),
                        _ => {}
                    }
                    (StatusCode::OK, value.to_string())
                }}
            }));
        let (url, task) = serve(app).await;
        let adc = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(adc.path(), serde_json::json!({
            "type":"external_account", "audience":"offline-audience", "subject_token_type":"urn:ietf:params:oauth:token-type:jwt", "token_url":format!("{url}/token"), "credential_source":{"url":format!("{url}/subject"),"headers":{},"format":{"type":"text","subject_token_field_name":""}}
        }).to_string()).unwrap();
        subprocess(
            "otlp::export::auth::cloud::production_tests::offline_google_adc_external_account_source",
            case,
            &[(
                "GOOGLE_APPLICATION_CREDENTIALS",
                adc.path().to_str().unwrap(),
            )],
        );
        if case == "google-valid" {
            assert_eq!(calls.load(Ordering::SeqCst), 2);
        }
        assert!(calls.load(Ordering::SeqCst) >= 1);
        task.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_google_metadata_source() {
    let case = case();
    if case.starts_with("metadata-") {
        let cache = Cache::new(google());
        if case == "metadata-network" {
            assert!(matches!(cache.get().await, Err(AuthError::Transient)));
            return;
        }
        if !matches!(case.as_str(), "metadata-valid" | "metadata-recovery") {
            let error = cache.get().await.err().expect("invalid ADC");
            assert!(matches!(error, AuthError::Permanent));
            assert!(!format!("{error:?}: {error}").contains("private-provider-details"));
            return;
        }
        if case == "metadata-recovery" {
            let error = cache.get().await.err().expect("metadata outage");
            assert!(matches!(error, AuthError::Transient));
            assert!(!format!("{error:?}: {error}").contains("private-provider-details"));
            assert!(matches!(cache.get().await, Err(AuthError::Transient)));
            tokio::time::sleep(Duration::from_millis(1100)).await;
        }
        let Material::Google(first) = cache.get().await.unwrap() else {
            panic!("not Google")
        };
        assert_eq!(first, "Bearer metadata-token-1");
        assert!(first.is_sensitive());
        let expiry = cache
            .state
            .lock()
            .await
            .credential
            .as_ref()
            .unwrap()
            .expires
            .unwrap();
        assert!(expiry > SystemTime::now() + Duration::from_secs(10));
        assert!(matches!(cache.get().await, Ok(Material::Google(v)) if v == first));
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(
            matches!(cache.get().await, Ok(Material::Google(v)) if v == "Bearer metadata-token-2")
        );
        assert!(
            cache
                .state
                .lock()
                .await
                .credential
                .as_ref()
                .unwrap()
                .expires
                .unwrap()
                > expiry
        );
        return;
    }
    for case in [
        "metadata-valid",
        "metadata-recovery",
        "metadata-missing-file",
        "metadata-invalid-file",
        "metadata-invalid-json",
        "metadata-default-invalid",
        "metadata-default-permission",
        "metadata-network",
    ] {
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new().fallback({
            let requests = requests.clone();
            let calls = calls.clone();
            move |uri: axum::http::Uri, headers: axum::http::HeaderMap| {
                requests.lock().unwrap().push(uri.path().to_owned());
                let calls = calls.clone();
                async move {
                    if uri.path() != "/computeMetadata/v1/instance/service-accounts/default/token" {
                        return (
                            StatusCode::NOT_FOUND,
                            "unexpected metadata probe".to_owned(),
                        );
                    }
                    assert_eq!(headers["metadata-flavor"], "Google");
                    assert!(uri.query().unwrap().contains("cloud-platform"));
                    let n = calls.fetch_add(1, Ordering::SeqCst);
                    if case == "metadata-recovery" && n == 0 {
                        return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            "private-provider-details".to_owned(),
                        );
                    }
                    let n = if case == "metadata-recovery" {
                        n
                    } else {
                        n + 1
                    };
                    (
                        StatusCode::OK,
                        serde_json::json!({
                            "access_token": format!("metadata-token-{n}"),
                            "token_type": "Bearer", "expires_in": if n == 1 { 12 } else { 120 }
                        })
                        .to_string(),
                    )
                }
            }
        });
        let (url, task) = serve(app).await;
        let host = url.strip_prefix("http://").unwrap();
        let home = tempfile::tempdir().unwrap();
        let default = home
            .path()
            .join(".config/gcloud/application_default_credentials.json");
        let explicit = home.path().join("explicit.json");
        std::fs::write(&explicit, "private-provider-details").unwrap();
        let missing = home.path().join("missing.json");
        let mut env = vec![
            ("HOME", home.path().to_str().unwrap()),
            ("GCE_METADATA_HOST", host),
        ];
        match case {
            "metadata-missing-file" => {
                env.push(("GOOGLE_APPLICATION_CREDENTIALS", missing.to_str().unwrap()))
            }
            "metadata-invalid-file" => {
                env.push(("GOOGLE_APPLICATION_CREDENTIALS", explicit.to_str().unwrap()))
            }
            "metadata-invalid-json" => env.push((
                "GOOGLE_APPLICATION_CREDENTIALS_JSON",
                "private-provider-details",
            )),
            "metadata-default-invalid" | "metadata-default-permission" => {
                std::fs::create_dir_all(default.parent().unwrap()).unwrap();
                std::fs::write(&default, "private-provider-details").unwrap();
                #[cfg(unix)]
                if case == "metadata-default-permission" {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&default, std::fs::Permissions::from_mode(0o0))
                        .unwrap();
                }
            }
            "metadata-network" => env.push(("GCE_METADATA_HOST", "127.0.0.1:9")),
            _ => {}
        }
        subprocess(
            "otlp::export::auth::cloud::production_tests::offline_google_metadata_source",
            case,
            &env,
        );
        let expected = match case {
            "metadata-valid" => 2,
            "metadata-recovery" => 3,
            _ => 0,
        };
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), expected, "{case}: {requests:?}");
        assert!(
            requests
                .iter()
                .all(|path| path == "/computeMetadata/v1/instance/service-accounts/default/token")
        );
        task.abort();
    }
}
