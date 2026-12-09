//! Fetching the app secrets the runtime config keeps in an external
//! secret-management provider (`Infrastructure.Resources.secret_providers`).
//!
//! A secret held in an external vault reaches the container as a reference,
//! `SecretData.provider`: the deployer never reads its value, and the
//! container's own identity is granted access to it. The supervisor fetches
//! each one a process it runs is given, once, before planning
//! ([`resolve`]), and puts the value in the runtime config in place of the
//! reference, so the rest of the container resolves it as any other: a
//! service's slice holds the values given to it alone, and the env vars the
//! runtime config gives a service are resolved with them. A secret no process
//! is given is left as it is: the container may not be allowed to read it,
//! and no slice holds it.
//!
//! A value that cannot be fetched stops the container from starting, as a
//! missing secret would stop its reader: a provider outage shows on the
//! rollout rather than on whichever request first reads the secret.
//!
//! The one provider is GCP Secret Manager, read with the default credential
//! chain: `GOOGLE_APPLICATION_CREDENTIALS` or the gcloud credentials file if
//! there is one, otherwise the metadata server's service account
//! (`GCE_METADATA_HOST` where it is not Google's). Requests honour
//! `HTTPS_PROXY`, and trust the system's roots as well as webpki's.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use encore_runtimecfg::pb;
use pb::secret_data::{ProviderRef, Source};
use pb::secret_provider::Provider;
use tokio::sync::OnceCell;

use crate::{plan, spec};

/// Where GCP Secret Manager is reached.
const GCP_ENDPOINT: &str = "https://secretmanager.googleapis.com";

/// The scope a GCP access token is asked for.
const GCP_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";

/// How long one request for a value may take, and getting the access token
/// it is sent with.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// How many times a value is asked for when the provider fails transiently,
/// and how long the first retry waits; each after it waits twice as long.
const ATTEMPTS: u32 = 3;
const FIRST_RETRY: Duration = Duration::from_millis(250);

#[derive(Debug, thiserror::Error)]
pub enum SecretsError {
    #[error(
        "secret {secret} names secret provider {provider:?}, which the runtime config does not \
         declare"
    )]
    UnknownProvider { secret: String, provider: String },
    #[error("secret provider {0} names no backend")]
    NoBackend(String),
    #[error("secret {secret} has an invalid reference {id:?} into secret provider {provider}")]
    BadReference {
        secret: String,
        provider: String,
        id: String,
    },
    #[error("failed to fetch secret {secret} from secret provider {provider}: {source}")]
    Fetch {
        secret: String,
        provider: String,
        #[source]
        source: FetchError,
    },
}

/// Why a value could not be fetched from a provider.
#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("no credentials: {0}")]
    Credentials(String),
    #[error("{0}")]
    Http(#[from] reqwest::Error),
    #[error("{name}: HTTP {status}: {message}")]
    Status {
        name: String,
        status: u16,
        message: String,
    },
    #[error("{name}: unexpected response: {what}")]
    Response { name: String, what: &'static str },
}

impl FetchError {
    fn transient(&self) -> bool {
        match self {
            FetchError::Http(e) => e.is_timeout() || e.is_connect() || e.is_request(),
            FetchError::Status { status, .. } => matches!(status, 408 | 429 | 500..=599),
            // The metadata server may not be up yet as the container starts.
            FetchError::Credentials(_) => true,
            FetchError::Response { .. } => false,
        }
    }
}

/// Fetches every provider-backed app secret a process this container runs is
/// given, and puts its value in `runtime` in place of the reference.
pub async fn resolve(
    spec: &pb::ContainerSpec,
    runtime: &mut pb::RuntimeConfig,
) -> Result<(), SecretsError> {
    let gcp = Arc::new(Gcp::new(GCP_ENDPOINT.to_string()));
    resolve_with(spec, runtime, |backend, name| {
        let gcp = gcp.clone();
        async move {
            match backend {
                Backend::Gcp => gcp.access(&name).await,
            }
        }
    })
    .await
}

/// A provider's backend, with what fetching from it needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Backend {
    Gcp,
}

/// [`resolve`], fetching each value, by its backend and its name there,
/// with `fetch`.
async fn resolve_with<F, Fut>(
    spec: &pb::ContainerSpec,
    runtime: &mut pb::RuntimeConfig,
    fetch: F,
) -> Result<(), SecretsError>
where
    F: Fn(Backend, String) -> Fut,
    Fut: Future<Output = Result<Vec<u8>, FetchError>> + Send + 'static,
{
    let hosted = plan::hosted(spec, runtime);
    let services: BTreeSet<String> = hosted
        .processes
        .iter()
        .filter_map(spec::service_of)
        .map(str::to_string)
        .collect();
    let Some(resources) = runtime.infra.as_mut().and_then(|i| i.resources.as_mut()) else {
        return Ok(());
    };
    let providers: BTreeMap<&str, &pb::SecretProvider> = resources
        .secret_providers
        .iter()
        .map(|p| (p.rid.as_str(), p))
        .collect();

    // What each secret given to a process is fetched as, by the index of its
    // entry, and the provider it is in, as logs name it.
    let mut wanted: BTreeMap<usize, ((Backend, String), String)> = BTreeMap::new();
    for (i, secret) in resources.app_secrets.iter().enumerate() {
        let Some(Source::Provider(reference)) =
            secret.data.as_ref().and_then(|d| d.source.as_ref())
        else {
            continue;
        };
        let given = secret.services.iter().any(|s| {
            s == encore_runtimecfg::EVERY_SERVICE && !services.is_empty() || services.contains(s)
        });
        if !given {
            continue;
        }
        let provider = providers
            .get(reference.provider_rid.as_str())
            .ok_or_else(|| SecretsError::UnknownProvider {
                secret: secret.encore_name.clone(),
                provider: reference.provider_rid.clone(),
            })?;
        let key = match &provider.provider {
            Some(Provider::GcpSm(gcp)) => {
                let name = gcp_version_name(&gcp.project_id, reference).ok_or_else(|| {
                    SecretsError::BadReference {
                        secret: secret.encore_name.clone(),
                        provider: label(provider),
                        id: reference.id.clone(),
                    }
                })?;
                (Backend::Gcp, name)
            }
            None => return Err(SecretsError::NoBackend(label(provider))),
        };
        wanted.insert(i, (key, label(provider)));
    }

    // Each name once, however many entries hold it, all at once.
    let mut fetches = tokio::task::JoinSet::new();
    let unique: BTreeSet<&(Backend, String)> = wanted.values().map(|(key, _)| key).collect();
    for key in unique {
        let fut = fetch(key.0, key.1.clone());
        let key = key.clone();
        fetches.spawn(async move { (key, fut.await) });
    }
    let mut values = BTreeMap::new();
    while let Some(joined) = fetches.join_next().await {
        let (key, value) = joined.expect("a secret fetch does not panic");
        values.insert(key, value);
    }

    // An error names the first secret, in the config's order, that failed.
    for (i, (key, provider)) in &wanted {
        if values[key].is_err() {
            let Some(Err(source)) = values.remove(key) else {
                unreachable!("the fetch failed");
            };
            return Err(SecretsError::Fetch {
                secret: resources.app_secrets[*i].encore_name.clone(),
                provider: provider.clone(),
                source,
            });
        }
    }
    for (i, (key, _)) in wanted {
        let Some(Ok(value)) = values.get(&key) else {
            unreachable!("every fetch succeeded");
        };
        if let Some(data) = resources.app_secrets[i].data.as_mut() {
            // Decoded and narrowed to its sub-path as an embedded value is.
            data.source = Some(Source::Embedded(value.clone()));
        }
    }
    Ok(())
}

/// A provider as logs name it.
fn label(provider: &pb::SecretProvider) -> String {
    if provider.encore_name.is_empty() {
        provider.rid.clone()
    } else {
        provider.encore_name.clone()
    }
}

/// The GCP resource name of the secret version `reference` names, in the
/// provider's `project`: `projects/<p>/secrets/<s>/versions/<v>`. Its id is
/// the secret's name in the project, or a resource name of its own, of a
/// secret or of one of its versions; a version left out is the latest.
/// `None` for anything else, which would not name a version, and for a
/// resource name in another project: the deployer grants the container access
/// to the provider's secrets, so a reference reaches no further than its
/// project, whatever else the container's identity may read.
fn gcp_version_name(project: &str, reference: &ProviderRef) -> Option<String> {
    let version = match reference.version.as_str() {
        "" => "latest",
        v => v,
    };
    let id = reference.id.as_str();
    let name = if id.starts_with("projects/") {
        if id.contains("/versions/") {
            id.to_string()
        } else {
            format!("{id}/versions/{version}")
        }
    } else {
        format!("projects/{project}/secrets/{id}/versions/{version}")
    };
    let parts: Vec<&str> = name.split('/').collect();
    let segment = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
    };
    let valid = matches!(
        parts.as_slice(),
        ["projects", p, "secrets", s, "versions", v]
            if *p == project && segment(p) && segment(s) && segment(v)
    );
    valid.then_some(name)
}

/// GCP Secret Manager, reached at `endpoint`, with one access token source
/// for every provider: they differ in project, not identity.
struct Gcp {
    endpoint: String,
    http: OnceCell<reqwest::Client>,
    tokens: OnceCell<Box<dyn gcloud_auth::token_source::TokenSource>>,
}

impl Gcp {
    fn new(endpoint: String) -> Self {
        Self {
            endpoint,
            http: OnceCell::new(),
            tokens: OnceCell::new(),
        }
    }

    /// The value of the secret version `name`, asked for again while the
    /// failure is transient.
    async fn access(&self, name: &str) -> Result<Vec<u8>, FetchError> {
        let mut wait = FIRST_RETRY;
        let mut attempt = 1;
        loop {
            match self.access_once(name).await {
                Err(err) if err.transient() && attempt < ATTEMPTS => {
                    tracing::warn!(secret = name, "fetching a secret failed, retrying: {err}");
                    tokio::time::sleep(wait).await;
                    wait *= 2;
                    attempt += 1;
                }
                result => return result,
            }
        }
    }

    async fn access_once(&self, name: &str) -> Result<Vec<u8>, FetchError> {
        // Bounded here, whatever the credential source's own timeouts: a
        // token endpoint that stops answering fails the attempt, and the
        // container's start, rather than holding PID 1.
        let token = tokio::time::timeout(REQUEST_TIMEOUT, self.token())
            .await
            .map_err(|_| FetchError::Credentials("timed out getting an access token".into()))??;
        let http = self.http().await?;
        let response = http
            .get(format!("{}/v1/{name}:access", self.endpoint))
            .bearer_auth(token)
            .send()
            .await?;
        let status = response.status();
        let body = response.bytes().await?;
        let json: Option<serde_json::Value> = serde_json::from_slice(&body).ok();
        if !status.is_success() {
            // Google's error body says why, without the value: e.g. that the
            // container's service account lacks access.
            let message = json
                .as_ref()
                .and_then(|j| j.pointer("/error/message"))
                .and_then(|m| m.as_str())
                .unwrap_or_else(|| status.canonical_reason().unwrap_or("request failed"))
                .to_string();
            return Err(FetchError::Status {
                name: name.to_string(),
                status: status.as_u16(),
                message,
            });
        }
        let response = |what| FetchError::Response {
            name: name.to_string(),
            what,
        };
        let data = json
            .as_ref()
            .ok_or_else(|| response("not JSON"))?
            .pointer("/payload/data")
            .ok_or_else(|| response("no payload"))?
            .as_str()
            .ok_or_else(|| response("payload is not a string"))?;
        base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|_| response("payload is not base64"))
    }

    async fn http(&self) -> Result<&reqwest::Client, FetchError> {
        self.http
            .get_or_try_init(|| async {
                Ok(reqwest::Client::builder()
                    .tls_backend_preconfigured(tls_config())
                    .timeout(REQUEST_TIMEOUT)
                    .build()?)
            })
            .await
    }

    async fn token(&self) -> Result<String, FetchError> {
        use gcloud_auth::credentials::CredentialsFile;
        use gcloud_auth::error::Error;
        use gcloud_auth::project::{Config, Project, ProjectInfo};

        let credentials = |e: Error| FetchError::Credentials(e.to_string());
        let source = self
            .tokens
            .get_or_try_init(|| async {
                // gcloud-auth builds its HTTP clients with reqwest's own TLS
                // and unwraps them. That TLS verifies with the system's CA
                // certificates, and a client of it does not build where there
                // are none: an error here, in place of that panic.
                reqwest::Client::builder().build().map_err(|e| {
                    use std::error::Error as _;
                    let why = e.source().map_or_else(|| e.to_string(), |s| s.to_string());
                    FetchError::Credentials(format!(
                        "Google's credentials need the system's CA certificates: {why}"
                    ))
                })?;
                // A credentials file if there is one; otherwise the metadata
                // server, without first probing whether there is one.
                let project = match CredentialsFile::new().await {
                    Ok(file) => Project::FromFile(Box::new(file)),
                    Err(error) => {
                        let absent = match &error {
                            Error::CredentialsIOError(e) => {
                                e.kind() == std::io::ErrorKind::NotFound
                            }
                            Error::NoHomeDirectoryFound => true,
                            _ => false,
                        };
                        if !absent
                            || std::env::var_os("GOOGLE_APPLICATION_CREDENTIALS").is_some()
                            || std::env::var_os("GOOGLE_APPLICATION_CREDENTIALS_JSON").is_some()
                        {
                            return Err(credentials(error));
                        }
                        Project::FromMetadataServer(ProjectInfo { project_id: None })
                    }
                };
                gcloud_auth::project::create_token_source_from_project(
                    &project,
                    Config::default().with_scopes(&[GCP_SCOPE]),
                )
                .await
                .map_err(credentials)
            })
            .await?;
        let token = source.token().await.map_err(credentials)?;
        Ok(token.access_token)
    }
}

/// rustls with `aws-lc-rs`, trusting the webpki roots and the system's, named here
/// so the client depends on no process-wide provider. The webpki roots keep an
/// image without a CA bundle working; the system's (`SSL_CERT_FILE`,
/// `SSL_CERT_DIR` or the distribution's bundle) a network that re-signs TLS
/// with a root it installed.
fn tls_config() -> rustls::ClientConfig {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let system = rustls_native_certs::load_native_certs();
    for err in &system.errors {
        tracing::debug!(%err, "reading the system's trusted roots");
    }
    roots.add_parsable_certificates(system.certs);
    rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("aws-lc-rs supports rustls's default protocol versions")
    .with_root_certificates(roots)
    .with_no_client_auth()
}

#[cfg(test)]
mod tests;
