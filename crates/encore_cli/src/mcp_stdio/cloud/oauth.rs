//! The stdio proxy is a public OAuth client of the platform MCP endpoint.
//! Keep its grants separate from the user's general-purpose CLI credentials.
use super::Failure;
use anyhow::{Context, Result, ensure};
use axum::{Router, extract::Query, http::StatusCode, routing::get};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use encore_platform::Secret;
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{net::TcpListener, sync::Mutex, task::JoinHandle};

// Older grant files did not record scopes. mcp.use is the baseline permission.
fn baseline_scopes() -> BTreeSet<String> {
    BTreeSet::from(["mcp.use".to_owned()])
}

#[derive(Serialize, Deserialize)]
struct Grant {
    #[serde(default = "baseline_scopes")]
    scopes: BTreeSet<String>,
    client_id: String,
    token_endpoint: Url,
    access_token: Secret,
    refresh_token: Option<Secret>,
    expiry: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
struct Tokens {
    scope: Option<String>,
    access_token: Secret,
    token_type: String,
    refresh_token: Option<Secret>,
    expiry: Option<DateTime<Utc>>,
    expires_in: Option<u32>,
}

impl Grant {
    fn update(&mut self, tokens: Tokens, file: &Path) -> Result<()> {
        ensure!(
            tokens.token_type.eq_ignore_ascii_case("bearer") && !tokens.access_token.is_empty(),
            "Invalid MCP access token response"
        );
        // OAuth token responses can omit scope when it matches the request.
        if let Some(scope) = tokens.scope {
            self.scopes = scope.split_ascii_whitespace().map(str::to_owned).collect();
        }
        self.access_token = tokens.access_token;
        if tokens.refresh_token.is_some() {
            self.refresh_token = tokens.refresh_token;
        }
        self.expiry = tokens
            .expires_in
            .map(|s| Utc::now() + chrono::Duration::seconds(i64::from(s)))
            .or(tokens.expiry);
        let mut tmp =
            tempfile::NamedTempFile::new_in(file.parent().context("missing grant directory")?)?;
        serde_json::to_writer(&mut tmp, self)?;
        tmp.as_file().sync_all()?;
        tmp.persist(file)?;
        Ok(())
    }
}

struct Pending {
    url: Url,
    listener: JoinHandle<Result<()>>,
}

pub(super) struct OAuth {
    resource: Url,
    file: PathBuf,
    pending: Mutex<Option<Pending>>,
}

impl OAuth {
    pub(super) fn new(resource: &Url, directory: &Path) -> Result<Self> {
        ensure!(
            resource.scheme() == "https"
                || (resource.scheme() == "http"
                    && matches!(
                        resource.host_str(),
                        Some("localhost" | "127.0.0.1" | "[::1]")
                    )),
            "Cloud MCP requires HTTPS or a loopback endpoint"
        );
        let key = hex::encode(Sha256::digest(resource.as_str()));
        Ok(Self {
            resource: resource.clone(),
            file: directory.join(format!("mcp-{key}.json")),
            pending: Mutex::default(),
        })
    }

    fn load(&self) -> Result<Option<Grant>> {
        match File::open(&self.file) {
            Ok(f) => Ok(Some(serde_json::from_reader(f)?)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    // One writer per resource across all editors, including refresh token rotation.
    async fn lock(&self, wait: Duration) -> Result<File> {
        fs::create_dir_all(self.file.parent().context("missing grant directory")?)?;
        let file = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.file.with_extension("lock"))?;
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(fs::TryLockError::WouldBlock) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(fs::TryLockError::WouldBlock) => anyhow::bail!(
                    "Another Encore MCP connection is updating authorization. Retry after it completes"
                ),
                Err(fs::TryLockError::Error(err)) => return Err(err.into()),
            }
        }
    }

    /// The token held, if it needs no refresh, without refreshing it. For
    /// work in the background, which must leave a refresh to the requests
    /// that need it: one takes the lock they wait on, and one given up midway
    /// could lose a refresh token the server has already rotated.
    pub(super) fn fresh_token(&self) -> Option<Secret> {
        let grant = self.load().ok()??;
        let fresh = grant
            .expiry
            .is_none_or(|t| t > Utc::now() + chrono::Duration::seconds(15));
        fresh.then_some(grant.access_token)
    }

    pub(super) async fn token(&self, http: &Client) -> Result<Option<Secret>> {
        let fresh = |g: &Grant| {
            g.expiry
                .is_none_or(|t| t > Utc::now() + chrono::Duration::seconds(15))
        };
        let Some(grant) = self.load()? else {
            return Ok(None);
        };
        if fresh(&grant) {
            return Ok(Some(grant.access_token));
        }
        let _lock = self.lock(Duration::from_secs(12)).await?;
        let Some(mut grant) = self.load()? else {
            return Ok(None);
        };
        if fresh(&grant) {
            return Ok(Some(grant.access_token));
        }
        let Some(refresh) = &grant.refresh_token else {
            return Ok(None);
        };
        let response = http
            .post(grant.token_endpoint.clone())
            .form(&[
                ("grant_type", "refresh_token"),
                ("client_id", &grant.client_id),
                ("resource", self.resource.as_str()),
                ("refresh_token", refresh.expose()),
            ])
            .timeout(Duration::from_secs(10))
            .send()
            .await?;
        if response.status() == StatusCode::BAD_REQUEST {
            let error: serde_json::Value = response.json().await?;
            if error["error"] == "invalid_grant" {
                fs::remove_file(&self.file)?;
                return Ok(None);
            }
            anyhow::bail!("MCP token refresh was rejected");
        }
        grant.update(response.error_for_status()?.json().await?, &self.file)?;
        Ok(Some(grant.access_token))
    }

    pub(super) async fn authorize(&self, http: &Client, scope: &str) -> Result<Failure> {
        let mut pending = self.pending.lock().await;
        if let Some(attempt) = pending.as_ref().filter(|p| !p.listener.is_finished()) {
            return Ok(consent_required(&attempt.url));
        }
        let attempt = self.start(http, scope, false).await?;
        let error = consent_required(&attempt.url);
        *pending = Some(attempt);
        Ok(error)
    }

    pub(super) async fn login(&self, http: &Client) -> Result<()> {
        let attempt = self.start(http, "mcp.use", true).await?;
        eprintln!("Review Encore MCP access in your browser:\n{}", attempt.url);
        attempt.listener.await??;
        eprintln!("Encore MCP authorization saved.");
        Ok(())
    }

    async fn start(&self, http: &Client, scope: &str, login: bool) -> Result<Pending> {
        let lock = self.lock(Duration::ZERO).await?;
        let grant = self.load()?;
        let mut requested_scopes = if login {
            BTreeSet::new()
        } else {
            grant.as_ref().map(|g| g.scopes.clone()).unwrap_or_default()
        };
        requested_scopes.insert("mcp.use".to_owned());
        requested_scopes.extend(scope.split_ascii_whitespace().map(str::to_owned));
        let scope = requested_scopes
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join(" ");
        let server = discover(http, &self.resource).await?;
        let socket = TcpListener::bind("127.0.0.1:0").await?;
        let redirect = format!("http://{}/callback", socket.local_addr()?);
        #[derive(Deserialize)]
        struct Registration {
            client_id: String,
        }
        let client_id = if let Some(grant) = grant {
            grant.client_id
        } else {
            let registration: Registration = http
                .post(server.registration_endpoint)
                .json(&serde_json::json!({
                    "client_name": "Encore MCP", "redirect_uris": [&redirect],
                    "token_endpoint_auth_method": "none", "response_types": ["code"],
                    "grant_types": ["authorization_code", "refresh_token"]
                }))
                .timeout(Duration::from_secs(10))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            registration.client_id
        };
        let verifier = random_secret()?;
        let state = random_secret()?;
        let mut url = server.authorization_endpoint;
        url.query_pairs_mut().extend_pairs([
            ("response_type", "code"),
            ("client_id", &client_id),
            ("redirect_uri", &redirect),
            ("resource", self.resource.as_str()),
            ("scope", scope.as_str()),
            ("state", &state),
            ("code_challenge_method", "S256"),
            (
                "code_challenge",
                &URL_SAFE_NO_PAD.encode(Sha256::digest(&verifier)),
            ),
        ]);
        let callback = Callback {
            requested_scopes,
            http: http.clone(),
            file: self.file.clone(),
            resource: self.resource.clone(),
            issuer: server.issuer,
            require_issuer: server.authorization_response_iss_parameter_supported,
            state,
            verifier,
            redirect,
            token_endpoint: server.token_endpoint,
            client_id,
        };
        let listener = tokio::spawn(callback.listen(socket, lock));
        if !crate::browser::is_ssh_session() {
            let browser_url = url.to_string();
            tokio::task::spawn_blocking(move || crate::browser::open(&browser_url));
        }
        Ok(Pending { url, listener })
    }
}

fn consent_required(url: &Url) -> Failure {
    Failure::Consent(format!(
        "Ask the user to approve Encore MCP access in their browser, then retry this call. Authorization URL: {url}"
    ))
}

fn random_secret() -> Result<String> {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut bytes = [0; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("could not generate OAuth randomness"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

#[derive(Deserialize)]
struct Metadata {
    issuer: String,
    authorization_endpoint: Url,
    registration_endpoint: Url,
    token_endpoint: Url,
    code_challenge_methods_supported: Vec<String>,
    #[serde(default)]
    authorization_response_iss_parameter_supported: bool,
}

// Encore hosts the resource and authorization server on the configured platform.
async fn discover(http: &Client, resource: &Url) -> Result<Metadata> {
    #[derive(Deserialize)]
    struct Resource {
        resource: Url,
        authorization_servers: Vec<Url>,
    }
    let base = resource
        .as_str()
        .strip_suffix("/mcp")
        .context("invalid MCP resource")?;
    let metadata: Resource = http
        .get(format!("{base}/.well-known/oauth-protected-resource/mcp"))
        .timeout(Duration::from_secs(10))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(
        &metadata.resource == resource,
        "MCP resource metadata mismatch"
    );
    let issuer = metadata
        .authorization_servers
        .iter()
        .find(|url| url.as_str().trim_end_matches('/') == base)
        .context("missing Encore OAuth issuer")?;
    let server: Metadata = http
        .get(format!(
            "{}/.well-known/oauth-authorization-server",
            issuer.as_str().trim_end_matches('/')
        ))
        .timeout(Duration::from_secs(10))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(
        Url::parse(&server.issuer)? == *issuer
            && [
                &server.authorization_endpoint,
                &server.registration_endpoint,
                &server.token_endpoint
            ]
            .iter()
            .all(|url| url.origin() == issuer.origin()),
        "invalid Encore OAuth endpoints"
    );
    ensure!(
        server
            .code_challenge_methods_supported
            .iter()
            .any(|m| m == "S256"),
        "Encore OAuth requires PKCE S256"
    );
    Ok(server)
}

#[derive(Deserialize)]
struct Reply {
    state: String,
    code: Option<String>,
    error: Option<String>,
    iss: Option<String>,
}

struct Callback {
    requested_scopes: BTreeSet<String>,
    http: Client,
    file: PathBuf,
    resource: Url,
    issuer: String,
    require_issuer: bool,
    state: String,
    verifier: String,
    redirect: String,
    token_endpoint: Url,
    client_id: String,
}

impl Callback {
    async fn listen(self, socket: TcpListener, lock: File) -> Result<()> {
        let (done, shutdown) = tokio::sync::oneshot::channel();
        let completion = Arc::new(Mutex::new(Some((done, lock))));
        let callback = Arc::new(self);
        let app = Router::new().route(
            "/callback",
            get(move |Query(params): Query<Reply>| {
                let callback = callback.clone();
                let completion = completion.clone();
                async move {
                    if params.state != callback.state
                        || !callback.valid_issuer(params.iss.as_deref())
                    {
                        return (
                            StatusCode::BAD_REQUEST,
                            "Invalid Encore MCP authorization callback.",
                        );
                    }
                    let Some((done, lock)) = completion.lock().await.take() else {
                        return (
                            StatusCode::CONFLICT,
                            "This authorization has already completed.",
                        );
                    };
                    let result = callback.finish(params).await;
                    drop(lock);
                    let _ = done.send(result);
                    result
                }
            }),
        );
        let (report, outcome) = tokio::sync::oneshot::channel();
        axum::serve(socket, app)
            .with_graceful_shutdown(async move {
                if let Ok(Ok(reply)) =
                    tokio::time::timeout(Duration::from_secs(300), shutdown).await
                {
                    let _ = report.send(reply);
                }
            })
            .await?;
        let (status, message) = outcome
            .await
            .context("Encore MCP authorization timed out")?;
        ensure!(status.is_success(), "{message}");
        Ok(())
    }

    async fn finish(&self, params: Reply) -> (StatusCode, &'static str) {
        if params.error.is_some() {
            return (StatusCode::FORBIDDEN, "Encore MCP access was declined.");
        }
        if let Some(code) = params.code
            && self.exchange(&code).await.is_ok()
        {
            return (
                StatusCode::OK,
                "Encore MCP access granted. Return to your editor and retry the cloud call.",
            );
        }
        (
            StatusCode::BAD_GATEWAY,
            "Encore MCP authorization failed. Return to your editor and try again.",
        )
    }

    fn valid_issuer(&self, issuer: Option<&str>) -> bool {
        issuer.map_or(!self.require_issuer, |s| s == self.issuer)
    }

    async fn exchange(&self, code: &str) -> Result<()> {
        let tokens: Tokens = self
            .http
            .post(self.token_endpoint.clone())
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("client_id", &self.client_id),
                ("redirect_uri", &self.redirect),
                ("resource", self.resource.as_str()),
                ("code_verifier", &self.verifier),
            ])
            .timeout(Duration::from_secs(10))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if let Some(scope) = &tokens.scope {
            let granted: BTreeSet<_> = scope.split_ascii_whitespace().collect();
            ensure!(
                self.requested_scopes
                    .iter()
                    .all(|s| granted.contains(s.as_str())),
                "Encore MCP token did not cover the requested permissions"
            );
        }
        Grant {
            scopes: self.requested_scopes.clone(),
            client_id: self.client_id.clone(),
            token_endpoint: self.token_endpoint.clone(),
            access_token: Secret::default(),
            refresh_token: None,
            expiry: None,
        }
        .update(tokens, &self.file)
    }
}
