//! Workload credential sources and bounded, single-flight refresh.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use aws_credential_types::Credentials;
use aws_credential_types::provider::ProvideCredentials;
use reqwest::header::{HeaderMap, HeaderValue};
use tokio::sync::{Mutex, OnceCell};

use super::{AuthError, RequestAuth, RequestContext, invalid};
use crate::otlp::export::DestinationConfigError;

const AUTH_TIMEOUT: Duration = Duration::from_secs(5);
const REFRESH_SLACK: Duration = Duration::from_secs(10);
const MIN_REMAINING_LIFETIME: Duration = Duration::from_secs(2);
const FAILURE_BACKOFF: Duration = Duration::from_secs(1);

type Clock = Arc<dyn Fn() -> SystemTime + Send + Sync>;

#[derive(Clone)]
enum Material {
    Aws(Credentials),
    Google(HeaderValue),
}

#[derive(Clone)]
struct Credential {
    material: Material,
    expires: Option<SystemTime>,
}

impl Credential {
    fn valid(&self, now: SystemTime) -> bool {
        self.expires
            .is_none_or(|expiry| expiry > now + MIN_REMAINING_LIFETIME)
    }
    fn fresh(&self, now: SystemTime) -> bool {
        self.expires
            .is_none_or(|expiry| expiry > now + REFRESH_SLACK)
    }
}

#[async_trait]
trait Source: Send + Sync {
    async fn fetch(&self) -> Result<Credential, AuthError>;
}

#[derive(Default)]
struct State {
    credential: Option<Credential>,
    failure: Option<(SystemTime, AuthError)>,
    refresh_after: Option<SystemTime>,
}

struct Cache {
    source: Box<dyn Source>,
    clock: Clock,
    state: Mutex<State>,
}

impl Cache {
    fn new(source: impl Source + 'static) -> Self {
        Self {
            source: Box::new(source),
            clock: Arc::new(SystemTime::now),
            state: Mutex::new(State::default()),
        }
    }

    async fn get(&self) -> Result<Material, AuthError> {
        let mut state = tokio::time::timeout(AUTH_TIMEOUT, self.state.lock())
            .await
            .map_err(|_| AuthError::Transient)?;
        let now = (self.clock)();
        if let Some(c) = &state.credential
            && c.valid(now)
            && (c.fresh(now) || state.refresh_after.is_some_and(|t| now < t))
        {
            return Ok(c.material.clone());
        }
        if let Some((until, error)) = state.failure
            && now < until
        {
            return match &state.credential {
                Some(c) if c.valid(now) => Ok(c.material.clone()),
                _ => Err(error),
            };
        }
        let result = tokio::time::timeout(AUTH_TIMEOUT, self.source.fetch())
            .await
            .unwrap_or(Err(AuthError::Transient));
        let now = (self.clock)();
        match result {
            Ok(credential) if credential.valid(now) => {
                let material = credential.material.clone();
                state.refresh_after = Some(now + FAILURE_BACKOFF);
                state.credential = Some(credential);
                state.failure = None;
                Ok(material)
            }
            result => {
                let error = result.err().unwrap_or(AuthError::Transient);
                state.failure = Some((now + FAILURE_BACKOFF, error));
                match &state.credential {
                    Some(c) if c.valid(now) => Ok(c.material.clone()),
                    _ => Err(error),
                }
            }
        }
    }
}

enum Method {
    Aws { region: String, service: String },
    Google,
}

pub(in crate::otlp::export) struct CloudAuth {
    method: Method,
    cache: Cache,
}

impl CloudAuth {
    pub fn new(
        auth: RequestAuth,
        url: &reqwest::Url,
        headers: &HeaderMap,
        grpc: bool,
    ) -> Result<Self, DestinationConfigError> {
        let host = url.host_str().unwrap_or_default();
        let (method, cache) = match auth {
            RequestAuth::AwsSigV4 { region, service } => {
                if grpc {
                    return Err(invalid("SigV4 is not supported over gRPC"));
                }
                if !aws_endpoint(host, &region, &service) {
                    return Err(invalid("AWS endpoint does not match region and service"));
                }
                let cache = Cache::new(AwsSource {
                    region: region.clone(),
                    provider: OnceCell::new(),
                });
                (Method::Aws { region, service }, cache)
            }
            RequestAuth::GoogleAccessToken => {
                if host != "telemetry.googleapis.com" {
                    return Err(invalid(
                        "Google access tokens require an approved Google telemetry endpoint",
                    ));
                }
                (
                    Method::Google,
                    Cache::new(GoogleSource {
                        source: OnceCell::new(),
                    }),
                )
            }
            RequestAuth::Header { .. } | RequestAuth::Headers(_) => unreachable!(),
        };
        for name in headers.keys() {
            if name == "authorization"
                || matches!(method, Method::Aws { .. }) && name.as_str().starts_with("x-amz-")
            {
                return Err(invalid("static header collides with workload auth"));
            }
        }
        Ok(Self { method, cache })
    }

    pub async fn authorize(&self, context: RequestContext<'_>) -> Result<HeaderMap, AuthError> {
        match (&self.method, self.cache.get().await?) {
            (Method::Google, Material::Google(value)) => {
                Ok([("authorization".parse().unwrap(), value)]
                    .into_iter()
                    .collect())
            }
            (Method::Aws { region, service }, Material::Aws(credentials)) => {
                sign(context, credentials, region, service, (self.cache.clock)())
            }
            _ => Err(AuthError::Permanent),
        }
    }
}

fn aws_endpoint(host: &str, region: &str, service: &str) -> bool {
    if !matches!(service, "logs" | "monitoring" | "xray" | "aps") {
        return false;
    }
    let parts: Vec<_> = region.split('-').collect();
    if !(parts.len() == 3 || parts.len() == 4 && parts[0] == "us" && parts[1] == "gov")
        || parts[parts.len() - 2].is_empty()
        || !parts[parts.len() - 2]
            .bytes()
            .all(|b| b.is_ascii_lowercase())
        || !matches!(
            parts[0],
            "us" | "eu" | "ap" | "sa" | "ca" | "me" | "af" | "il" | "mx" | "cn"
        )
        || parts
            .last()
            .is_none_or(|n| n.parse::<u16>().map_or(true, |n| n == 0))
        || !region
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        || service.is_empty()
        || service.starts_with('-')
        || service.ends_with('-')
        || !service
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return false;
    }
    let suffix = if region.starts_with("cn-") {
        "amazonaws.com.cn"
    } else {
        "amazonaws.com"
    };
    let endpoint_service = match service {
        "aps" => "aps-workspaces",
        _ => service,
    };
    host == format!("{endpoint_service}.{region}.{suffix}")
        || service == "xray" && host == format!("otlp.{region}.{suffix}")
}

fn sign(
    context: RequestContext<'_>,
    credentials: Credentials,
    region: &str,
    service: &str,
    now: SystemTime,
) -> Result<HeaderMap, AuthError> {
    use aws_sigv4::http_request::{SignableBody, SignableRequest, SigningSettings, sign};
    let identity = credentials.into();
    let settings = SigningSettings::default();
    let params = aws_sigv4::sign::v4::SigningParams::builder()
        .identity(&identity)
        .region(region)
        .name(service)
        .time(now)
        .settings(settings)
        .build()
        .map_err(|_| AuthError::Signing)?
        .into();
    let headers = context
        .headers
        .iter()
        // Only adapter-generated transport headers enter SDK traces.
        .filter(|(k, _)| matches!(k.as_str(), "content-type" | "content-length"))
        .map(|(k, v)| v.to_str().map(|v| (k.as_str(), v)))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| AuthError::Signing)?;
    let request = SignableRequest::new(
        context.method,
        context.url.as_str(),
        headers.into_iter(),
        // Prehash even when LOG_SIGNABLE_BODY enables SDK payload logging.
        SignableBody::Precomputed({
            use sha2::{Digest, Sha256};
            format!("{:x}", Sha256::digest(context.body))
        }),
    )
    .map_err(|_| AuthError::Signing)?;
    let (instructions, _) = sign(request, &params)
        .map_err(|_| AuthError::Signing)?
        .into_parts();
    let mut headers = HeaderMap::new();
    for (name, value) in instructions.headers() {
        let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| AuthError::Signing)?;
        let mut value = HeaderValue::try_from(value).map_err(|_| AuthError::Signing)?;
        value.set_sensitive(true);
        headers.insert(name, value);
    }
    Ok(headers)
}

struct AwsSource {
    region: String,
    provider: OnceCell<aws_credential_types::provider::SharedCredentialsProvider>,
}

#[async_trait]
impl Source for AwsSource {
    async fn fetch(&self) -> Result<Credential, AuthError> {
        use aws_smithy_http_client::tls::{Provider, rustls_provider::CryptoMode};
        let provider = self
            .provider
            .get_or_try_init(|| async {
                let config = aws_config::defaults(aws_config::BehaviorVersion::v2026_01_12())
                    .region(aws_config::Region::new(self.region.clone()))
                    .http_client(
                        aws_smithy_http_client::Builder::new()
                            .tls_provider(Provider::Rustls(CryptoMode::AwsLc))
                            .build_https(),
                    )
                    .retry_config(aws_config::retry::RetryConfig::standard().with_max_attempts(1))
                    .load()
                    .await;
                config.credentials_provider().ok_or(AuthError::Permanent)
            })
            .await?;
        let credentials = provider.provide_credentials().await.map_err(aws_error)?;
        if credentials.access_key_id().is_empty() || credentials.secret_access_key().is_empty() {
            return Err(AuthError::Permanent);
        }
        Ok(Credential {
            expires: credentials.expiry(),
            material: Material::Aws(credentials),
        })
    }
}

fn aws_error(e: aws_credential_types::provider::error::CredentialsError) -> AuthError {
    use aws_credential_types::provider::error::CredentialsError;
    match e {
        // The default chain wraps transient ECS/IMDS failures in NotLoaded.
        CredentialsError::CredentialsNotLoaded(_)
        | CredentialsError::ProviderTimedOut(_)
        | CredentialsError::ProviderError(_) => AuthError::Transient,
        _ => AuthError::Permanent,
    }
}

struct GoogleSource {
    source: OnceCell<Box<dyn gcloud_auth::token_source::TokenSource>>,
}

#[async_trait]
impl Source for GoogleSource {
    async fn fetch(&self) -> Result<Credential, AuthError> {
        // This SDK constructs reqwest clients without an explicit provider.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let source = self
            .source
            .get_or_try_init(|| async {
                // And with reqwest's own TLS, unwrapped. That TLS verifies
                // with the system's CA certificates, and a client of it does
                // not build where there are none: an error here, in place of
                // that panic.
                if reqwest::Client::builder().build().is_err() {
                    return Err(AuthError::Permanent);
                }
                use gcloud_auth::credentials::CredentialsFile;
                use gcloud_auth::error::Error;
                use gcloud_auth::project::{Project, ProjectInfo};

                let project = match CredentialsFile::new().await {
                    Ok(credentials) => Project::FromFile(Box::new(credentials)),
                    Err(error) => {
                        let default_absent = match &error {
                            Error::CredentialsIOError(e) => {
                                e.kind() == std::io::ErrorKind::NotFound
                            }
                            Error::NoHomeDirectoryFound => true,
                            _ => false,
                        };
                        if !default_absent
                            || std::env::var_os("GOOGLE_APPLICATION_CREDENTIALS").is_some()
                            || std::env::var_os("GOOGLE_APPLICATION_CREDENTIALS_JSON").is_some()
                        {
                            return Err(google_error(error));
                        }
                        // Token acquisition retries without sticky GCE discovery or project probes.
                        Project::FromMetadataServer(ProjectInfo { project_id: None })
                    }
                };
                gcloud_auth::project::create_token_source_from_project(
                    &project,
                    gcloud_auth::project::Config::default()
                        .with_scopes(&["https://www.googleapis.com/auth/cloud-platform"]),
                )
                .await
                .map_err(google_error)
            })
            .await?;
        let token = source.token().await.map_err(google_error)?;
        if token.access_token.is_empty() || !token.token_type.eq_ignore_ascii_case("Bearer") {
            return Err(AuthError::Permanent);
        }
        let expiry = token.expiry.ok_or(AuthError::Permanent)?;
        let expires = Some({
            if expiry.unix_timestamp() < 0 {
                SystemTime::UNIX_EPOCH
            } else {
                SystemTime::UNIX_EPOCH
                    + Duration::new(expiry.unix_timestamp() as u64, expiry.nanosecond())
            }
        });
        let mut value = HeaderValue::try_from(format!("Bearer {}", token.access_token))
            .map_err(|_| AuthError::Permanent)?;
        value.set_sensitive(true);
        Ok(Credential {
            material: Material::Google(value),
            expires,
        })
    }
}

fn google_error(error: gcloud_auth::error::Error) -> AuthError {
    use gcloud_auth::error::Error;
    let transient_status = |status: u16| matches!(status, 408 | 429 | 500..=599);
    let transient = match error {
        Error::HttpError(e) => {
            e.is_timeout()
                || e.is_connect()
                || e.is_decode()
                || e.status().is_some_and(|s| transient_status(s.as_u16()))
        }
        Error::TokenErrorResponse { status, .. }
        | Error::UnexpectedImpersonateTokenResponse(status, _) => transient_status(status),
        Error::ExternalAccountSource(e) => {
            use gcloud_auth::token_source::external_account_source::error::Error as E;
            match e {
                E::HttpError(e) => {
                    e.is_timeout()
                        || e.is_connect()
                        || e.is_decode()
                        || e.status().is_some_and(|s| transient_status(s.as_u16()))
                }
                E::UnexpectedStatusOnGetRoleName(s)
                | E::UnexpectedStatusOnGetSessionToken(s)
                | E::UnexpectedStatusOnGetCredentials(s)
                | E::UnexpectedStatusOnGetRegion(s)
                | E::UnexpectedStatusOnGetSubjectToken(s, _) => transient_status(s),
                _ => false,
            }
        }
        _ => false,
    };
    if transient {
        AuthError::Transient
    } else {
        AuthError::Permanent
    }
}

#[cfg(test)]
impl super::Authorizer {
    pub(in crate::otlp::export) fn set_clock(&mut self, clock: Clock) {
        let Self::Cloud(auth) = self else {
            panic!("not cloud auth")
        };
        auth.cache.clock = clock;
    }
}

/// Injected sources bypass cloud acquisition, not production endpoint validation.
#[cfg(test)]
pub(in crate::otlp::export) fn fake_authorizer(
    aws: bool,
    clock: Clock,
    calls: Arc<std::sync::atomic::AtomicUsize>,
) -> super::Authorizer {
    struct Fake {
        aws: bool,
        clock: Clock,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }
    #[async_trait]
    impl Source for Fake {
        async fn fetch(&self) -> Result<Credential, AuthError> {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            let expires = Some((self.clock)() + Duration::from_secs(60));
            let material = if self.aws {
                Material::Aws(Credentials::new(
                    format!("KEY{n}"),
                    "private-signing-key",
                    Some(format!("session-{n}")),
                    expires,
                    "test",
                ))
            } else {
                let mut value = HeaderValue::try_from(format!("Bearer token-{n}")).unwrap();
                value.set_sensitive(true);
                Material::Google(value)
            };
            Ok(Credential { material, expires })
        }
    }
    let mut cache = Cache::new(Fake {
        aws,
        clock: clock.clone(),
        calls,
    });
    cache.clock = clock;
    super::Authorizer::Cloud(CloudAuth {
        method: if aws {
            Method::Aws {
                region: "us-east-1".into(),
                service: "xray".into(),
            }
        } else {
            Method::Google
        },
        cache,
    })
}

#[cfg(test)]
#[path = "cloud/production_tests.rs"]
mod production_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct QueueSource {
        values: StdMutex<VecDeque<Result<Credential, AuthError>>>,
        calls: Arc<AtomicUsize>,
    }
    #[async_trait]
    impl Source for QueueSource {
        async fn fetch(&self) -> Result<Credential, AuthError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            tokio::task::yield_now().await;
            self.values
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected refresh")
        }
    }

    fn clock() -> Clock {
        let started = tokio::time::Instant::now();
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_440_938_160);
        Arc::new(move || base + started.elapsed())
    }
    fn token(value: &str, expires: SystemTime) -> Credential {
        let mut value = HeaderValue::try_from(format!("Bearer {value}")).unwrap();
        value.set_sensitive(true);
        Credential {
            material: Material::Google(value),
            expires: Some(expires),
        }
    }
    fn cache(
        clock: Clock,
        values: Vec<Result<Credential, AuthError>>,
    ) -> (Arc<Cache>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut cache = Cache::new(QueueSource {
            values: StdMutex::new(values.into()),
            calls: calls.clone(),
        });
        cache.clock = clock;
        (Arc::new(cache), calls)
    }
    async fn value(cache: &Cache) -> String {
        match cache.get().await.unwrap() {
            Material::Google(v) => v.to_str().unwrap().into(),
            _ => panic!("not a Google token"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn google_cache_refresh_is_single_flight() {
        let clock = clock();
        let now = clock();
        let (cache, calls) = cache(
            clock,
            vec![
                Ok(token("first", now + Duration::from_secs(60))),
                Ok(token("second", now + Duration::from_secs(120))),
            ],
        );
        for expected in ["Bearer first", "Bearer second"] {
            let mut tasks = Vec::new();
            for _ in 0..32 {
                let cache = cache.clone();
                tasks.push(tokio::spawn(async move { value(&cache).await }));
            }
            for task in tasks {
                assert_eq!(task.await.unwrap(), expected);
            }
            tokio::time::advance(Duration::from_secs(51)).await;
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn refresh_failure_uses_only_unexpired_tokens_and_coalesces_failures() {
        let clock = clock();
        let now = clock();
        let (cache, calls) = cache(
            clock,
            vec![
                Ok(token("valid", now + Duration::from_secs(60))),
                Err(AuthError::Transient),
                Err(AuthError::Permanent),
            ],
        );
        assert_eq!(value(&cache).await, "Bearer valid");
        tokio::time::advance(Duration::from_secs(51)).await;
        for _ in 0..32 {
            assert_eq!(value(&cache).await, "Bearer valid");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        tokio::time::advance(Duration::from_secs(9)).await;
        assert!(matches!(cache.get().await, Err(AuthError::Permanent)));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert!(matches!(cache.get().await, Err(AuthError::Permanent)));
    }

    #[tokio::test(start_paused = true)]
    async fn expired_source_results_are_never_returned() {
        let clock = clock();
        let now = clock();
        let (cache, _) = cache(clock, vec![Ok(token("expired", now))]);
        assert!(matches!(cache.get().await, Err(AuthError::Transient)));
    }

    fn expiring_credential(aws: bool, expires: SystemTime) -> Credential {
        if aws {
            Credential {
                material: Material::Aws(Credentials::new(
                    "offline-key",
                    "offline-secret",
                    None,
                    Some(expires),
                    "test",
                )),
                expires: Some(expires),
            }
        } else {
            token("short-lived", expires)
        }
    }

    #[tokio::test(start_paused = true)]
    async fn source_results_inside_safety_margin_are_never_returned() {
        for aws in [false, true] {
            for millis in [0, 1, 1999, 2000] {
                let clock = clock();
                let credential = expiring_credential(aws, clock() + Duration::from_millis(millis));
                let (cache, calls) = cache(clock, vec![Ok(credential)]);
                for _ in 0..2 {
                    assert!(
                        matches!(cache.get().await, Err(AuthError::Transient)),
                        "aws={aws}, remaining={millis}ms"
                    );
                }
                assert_eq!(calls.load(Ordering::SeqCst), 1);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn refresh_failure_fallback_stops_at_safety_margin() {
        for aws in [false, true] {
            let clock = clock();
            let credential = expiring_credential(aws, clock() + Duration::from_millis(3500));
            let (cache, calls) = cache(clock, vec![Ok(credential), Err(AuthError::Transient)]);
            assert!(cache.get().await.is_ok());
            tokio::time::advance(Duration::from_secs(1)).await;
            assert!(cache.get().await.is_ok());
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            tokio::time::advance(Duration::from_millis(501)).await;
            assert!(
                matches!(cache.get().await, Err(AuthError::Transient)),
                "aws={aws}"
            );
            assert_eq!(calls.load(Ordering::SeqCst), 2);
        }
    }

    struct Hanging;
    #[async_trait]
    impl Source for Hanging {
        async fn fetch(&self) -> Result<Credential, AuthError> {
            std::future::pending().await
        }
    }

    #[tokio::test(start_paused = true)]
    async fn acquisition_is_bounded_and_falls_back_to_valid_token() {
        let clock = clock();
        let mut cache = Cache::new(Hanging);
        cache.clock = clock.clone();
        cache.state.get_mut().credential = Some(token("valid", clock() + Duration::from_secs(9)));
        let start = tokio::time::Instant::now();
        assert_eq!(value(&cache).await, "Bearer valid");
        assert_eq!(start.elapsed(), AUTH_TIMEOUT);
        tokio::time::advance(Duration::from_secs(4)).await;
        assert!(matches!(cache.get().await, Err(AuthError::Transient)));
    }

    fn credentials(session: Option<String>) -> Credentials {
        Credentials::new(
            "AKIDEXAMPLE",
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            session,
            None,
            "test",
        )
    }

    #[test]
    fn review_endpoint_restrictions() {
        for region in ["us-east-1", "us-gov-west-1", "cn-north-1"] {
            let suffix = if region.starts_with("cn-") {
                "amazonaws.com.cn"
            } else {
                "amazonaws.com"
            };
            for (service, host) in [
                ("logs", "logs"),
                ("monitoring", "monitoring"),
                ("xray", "xray"),
                ("xray", "otlp"),
                ("aps", "aps-workspaces"),
            ] {
                assert!(aws_endpoint(
                    &format!("{host}.{region}.{suffix}"),
                    region,
                    service
                ));
            }
            assert!(!aws_endpoint(
                &format!("lambda.{region}.{suffix}"),
                region,
                "lambda"
            ));
        }
        for host in [
            "monitoring.googleapis.com",
            "logging.googleapis.com",
            "cloudtrace.googleapis.com",
            "telemetry.us-central1.rep.googleapis.com.evil.example",
        ] {
            assert!(
                CloudAuth::new(
                    RequestAuth::GoogleAccessToken,
                    &reqwest::Url::parse(&format!("https://{host}")).unwrap(),
                    &HeaderMap::new(),
                    false
                )
                .is_err(),
                "{host}"
            );
        }
    }

    #[test]
    fn review_not_loaded_is_retryable() {
        use aws_credential_types::provider::error::CredentialsError as E;
        for e in [
            E::not_loaded("IMDS unavailable"),
            E::not_loaded_no_source(),
            E::provider_error("ECS unavailable"),
            E::provider_timed_out(Duration::from_secs(1)),
        ] {
            assert!(matches!(aws_error(e), AuthError::Transient));
        }
        assert!(matches!(
            aws_error(E::invalid_configuration("private details")),
            AuthError::Permanent
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn review_near_expiry_refresh_is_bounded_and_singleflight() {
        let clock = clock();
        let now = clock();
        let (cache, calls) = cache(
            clock,
            vec![
                Ok(token("first", now + Duration::from_millis(3500))),
                Ok(token("second", now + Duration::from_millis(4500))),
                Err(AuthError::Transient),
            ],
        );
        for expected in ["Bearer first", "Bearer second"] {
            let mut tasks = Vec::new();
            for _ in 0..32 {
                let cache = cache.clone();
                tasks.push(tokio::spawn(async move { value(&cache).await }));
            }
            for task in tasks {
                assert_eq!(task.await.unwrap(), expected);
            }
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(value(&cache).await, "Bearer second");
        tokio::time::advance(Duration::from_millis(500)).await;
        assert!(matches!(cache.get().await, Err(AuthError::Transient)));
    }

    #[test]
    fn review_obs_text_routing_is_not_a_signing_input() {
        let url = reqwest::Url::parse("https://logs.eu-west-1.amazonaws.com/v1/logs").unwrap();
        let headers = [(
            "x-routing".parse().unwrap(),
            HeaderValue::from_bytes(b"\xff").unwrap(),
        )]
        .into_iter()
        .collect();
        assert!(
            sign(
                RequestContext {
                    method: "POST",
                    url: &url,
                    headers: &headers,
                    body: b"bytes"
                },
                credentials(None),
                "eu-west-1",
                "logs",
                SystemTime::now()
            )
            .is_ok()
        );
        let headers = [("x-amz-custom".parse().unwrap(), "routing".parse().unwrap())]
            .into_iter()
            .collect();
        assert!(
            CloudAuth::new(
                RequestAuth::AwsSigV4 {
                    region: "eu-west-1".into(),
                    service: "logs".into()
                },
                &url,
                &headers,
                false
            )
            .is_err()
        );
    }

    #[test]
    fn signing_preserves_the_application_logger() {
        if !crate::otlp::export::test_support::subprocess(
            "otlp::export::auth::cloud::tests::signing_preserves_the_application_logger",
            "logger",
            &[],
        ) {
            return;
        }
        struct Logger(AtomicUsize);
        impl log::Log for Logger {
            fn enabled(&self, _: &log::Metadata<'_>) -> bool {
                true
            }
            fn log(&self, r: &log::Record<'_>) {
                if r.args().to_string().contains("logger-marker") {
                    self.0.fetch_add(1, Ordering::SeqCst);
                }
            }
            fn flush(&self) {}
        }
        static LOGGER: Logger = Logger(AtomicUsize::new(0));
        log::set_logger(&LOGGER).unwrap();
        log::set_max_level(log::LevelFilter::Trace);
        log::warn!("logger-marker before");
        assert_eq!(LOGGER.0.load(Ordering::SeqCst), 1);
        let url = reqwest::Url::parse("https://logs.eu-west-1.amazonaws.com/v1/logs").unwrap();
        sign(
            RequestContext {
                method: "POST",
                url: &url,
                headers: &HeaderMap::new(),
                body: b"bytes",
            },
            credentials(None),
            "eu-west-1",
            "logs",
            SystemTime::now(),
        )
        .unwrap();
        log::warn!("logger-marker after");
        assert_eq!(LOGGER.0.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn aws_rejects_malformed_region_and_service_labels() {
        for (region, service) in [
            ("us-east-0", "xray"),
            ("us-east-1", "-"),
            ("us-east-1", "-xray"),
            ("us-east-1", "xray-"),
        ] {
            assert!(!aws_endpoint(
                &format!("{service}.{region}.amazonaws.com"),
                region,
                service
            ));
        }
    }

    #[test]
    fn aws_published_get_vanilla_vector() {
        // aws-signing-test-suite/v4/get-vanilla, 2015-08-30T12:36:00Z.
        let url = reqwest::Url::parse("https://example.amazonaws.com/").unwrap();
        let headers = sign(
            RequestContext {
                method: "GET",
                url: &url,
                headers: &HeaderMap::new(),
                body: &[],
            },
            credentials(None),
            "us-east-1",
            "service",
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_440_938_160),
        )
        .unwrap();
        assert_eq!(
            headers["authorization"],
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date, Signature=5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
        );
    }

    #[test]
    fn aws_signs_body_url_headers_and_session_token_without_logging_secrets() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_440_938_160);
        let url = reqwest::Url::parse("https://otlp.us-east-1.amazonaws.com/v1/traces").unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            "content-type",
            HeaderValue::from_static("application/x-protobuf"),
        );
        let run = |url: &reqwest::Url, headers: &HeaderMap, body: &[u8], now| {
            sign(
                RequestContext {
                    method: "POST",
                    url,
                    headers,
                    body,
                },
                credentials(Some("private-session-token".into())),
                "us-east-1",
                "xray",
                now,
            )
            .unwrap()
        };
        let first = run(&url, &headers, b"exact protobuf bytes", now);
        assert_eq!(first["x-amz-security-token"], "private-session-token");
        assert!(first.values().all(HeaderValue::is_sensitive));
        assert!(!format!("{first:?}").contains("private-session-token"));
        assert_ne!(
            first["authorization"],
            run(&url, &headers, b"different", now)["authorization"]
        );
        assert_ne!(
            first["authorization"],
            run(
                &reqwest::Url::parse("https://otlp.us-east-1.amazonaws.com/v1/logs").unwrap(),
                &headers,
                b"exact protobuf bytes",
                now
            )["authorization"]
        );
        headers.insert("x-team", "routing".parse().unwrap());
        assert_eq!(
            first["authorization"],
            run(&url, &headers, b"exact protobuf bytes", now)["authorization"]
        );
        assert_ne!(
            first["authorization"],
            run(
                &url,
                &headers,
                b"exact protobuf bytes",
                now + Duration::from_secs(1)
            )["authorization"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn aws_refreshes_temporary_credentials_and_resigns_each_attempt() {
        let clock = clock();
        let now = clock();
        let second = Credentials::new(
            "AKIDEXAMPLE",
            "test-secret",
            Some("new-session".into()),
            Some(now + Duration::from_secs(120)),
            "test",
        );
        let (cache, calls) = cache(
            clock,
            vec![
                Ok(Credential {
                    material: Material::Aws(credentials(Some("first-session".into()))),
                    expires: Some(now + Duration::from_secs(60)),
                }),
                Ok(Credential {
                    material: Material::Aws(second),
                    expires: Some(now + Duration::from_secs(120)),
                }),
            ],
        );
        let auth = CloudAuth {
            method: Method::Aws {
                region: "us-east-1".into(),
                service: "xray".into(),
            },
            cache: Arc::try_unwrap(cache).ok().unwrap(),
        };
        let url = reqwest::Url::parse("https://otlp.us-east-1.amazonaws.com/v1/logs").unwrap();
        let headers = HeaderMap::new();
        let run = || {
            auth.authorize(RequestContext {
                method: "POST",
                url: &url,
                headers: &headers,
                body: b"protobuf",
            })
        };
        let first = run().await.unwrap();
        tokio::time::advance(Duration::from_secs(1)).await;
        let retry = run().await.unwrap();
        assert_ne!(first["authorization"], retry["authorization"]);
        tokio::time::advance(Duration::from_secs(50)).await;
        let refreshed = run().await.unwrap();
        assert_eq!(refreshed["x-amz-security-token"], "new-session");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
    #[tokio::test(start_paused = true)]
    async fn export_deadline_cancels_credential_acquisition() {
        use crate::otlp::export::{Batch, Destination, ExportConfig, ExportError, Exporter};
        struct Items(usize);
        impl Batch for Items {
            fn len(&self) -> usize {
                self.0
            }
            fn append(&mut self, other: Self) {
                self.0 += other.0;
            }
        }
        struct AuthDestination(Arc<Cache>);
        #[async_trait]
        impl Destination<Items> for AuthDestination {
            fn name(&self) -> &str {
                "auth-deadline"
            }
            async fn export(&self, _: &mut Items) -> Result<(), ExportError> {
                self.0.get().await?;
                Ok(())
            }
        }
        let cache = Arc::new(Cache::new(Hanging));
        let exporter = Exporter::spawn(
            Arc::new(AuthDestination(cache.clone())),
            ExportConfig {
                deadline: Some(Duration::from_secs(1)),
                ..Default::default()
            },
            Arc::default(),
        );
        let start = tokio::time::Instant::now();
        exporter.send(Items(1));
        exporter.flush().await;
        assert_eq!(start.elapsed(), Duration::from_secs(1));
        assert_eq!(exporter.stats().retries, 0);
        assert_eq!(exporter.stats().dropped, 1);
        assert!(
            cache.state.try_lock().is_ok(),
            "acquisition survived cancellation"
        );
    }

    #[test]
    fn provider_error_details_are_redacted_and_statuses_are_classified() {
        for status in [400, 401, 403, 429, 500, 503] {
            let error = google_error(gcloud_auth::error::Error::TokenErrorResponse {
                status,
                error: "private-token".into(),
                error_description: "private-credential".into(),
            });
            assert_eq!(
                matches!(error, AuthError::Transient),
                matches!(status, 429 | 500 | 503)
            );
            assert!(!format!("{error:?}: {error}").contains("private"));
        }
    }

    #[test]
    fn sdk_signing_logs_cannot_expose_static_headers() {
        if !crate::otlp::export::test_support::subprocess(
            "otlp::export::auth::cloud::tests::sdk_signing_logs_cannot_expose_static_headers",
            "sdk-logging",
            &[("LOG_SIGNABLE_BODY", "true")],
        ) {
            return;
        }
        #[derive(Default)]
        struct Events(StdMutex<Vec<String>>);
        impl tracing::Subscriber for Events {
            fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
                true
            }
            fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
            fn event(&self, event: &tracing::Event<'_>) {
                struct Visitor(String);
                impl tracing::field::Visit for Visitor {
                    fn record_debug(
                        &mut self,
                        _: &tracing::field::Field,
                        value: &dyn std::fmt::Debug,
                    ) {
                        use std::fmt::Write;
                        write!(&mut self.0, "{value:?}").unwrap();
                    }
                }
                let mut visitor = Visitor(String::new());
                event.record(&mut visitor);
                self.0.lock().unwrap().push(visitor.0);
            }
            fn enter(&self, _: &tracing::span::Id) {}
            fn exit(&self, _: &tracing::span::Id) {}
        }
        let events = Arc::new(Events::default());
        tracing::subscriber::with_default(events.clone(), || {
            let url = reqwest::Url::parse("https://otlp.us-east-1.amazonaws.com/v1/logs").unwrap();
            let headers = [(
                "x-routing-secret".parse().unwrap(),
                "private-static-credential".parse().unwrap(),
            )]
            .into_iter()
            .collect();
            sign(
                RequestContext {
                    method: "POST",
                    url: &url,
                    headers: &headers,
                    body: b"private-payload",
                },
                credentials(Some("private-session".into())),
                "us-east-1",
                "xray",
                SystemTime::now(),
            )
            .unwrap();
        });
        let logs = events.0.lock().unwrap().join("\n");
        assert!(
            logs.contains("signing request"),
            "signer must use caller's dispatcher"
        );
        assert!(
            logs.contains("Precomputed"),
            "raw payload must not reach SDK logging"
        );
        for secret in [
            "private-static-credential",
            "private-session",
            "private-payload",
            "wJalrXUtnFEMI",
        ] {
            assert!(!logs.contains(secret), "SDK logged a secret");
        }
    }
}
