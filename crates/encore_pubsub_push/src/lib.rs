//! Taking a GCP Pub/Sub push in a container.
//!
//! A push subscription's messages arrive as HTTP POSTs to
//! [`PUSH_PREFIX`]`<rid>`, at the container's gateway or, in a container
//! that runs none, at its supervisor. Whichever takes them does it with a
//! [`Pusher`], so they verify and answer alike ([`Pusher::take`]):
//!
//! 1. A push is a POST, or it is answered 405.
//! 2. Its token is verified before its body is read: a Google-signed OIDC
//!    token for the subscription's push service account, and for its
//!    audience when one is configured. A subscription with no push service
//!    account takes no pushes. A refused token is answered 401.
//! 3. The process of the subscription's service must have a push socket, or
//!    the push is answered 503.
//! 4. Its body, up to [`MAX_BODY_SIZE`], is read as GCP sends it, or the push
//!    is answered 400; within [`BODY_DEADLINE`], or it is answered 408.
//! 5. Its message is delivered over the push socket
//!    (`encore.runtime.push.v1.PubSubPush.Deliver`). OK is answered 204, and
//!    every other status with an error, so the provider redelivers: 503 when
//!    the process is not listening, has not subscribed or is shutting down,
//!    500 when the handler failed.
//!
//! A push is answered within the subscription's ack deadline, at most
//! [`MAX_ACK_DEADLINE`], counted from when it is taken: GCP stops waiting for
//! it then and redelivers it. Verifying, reading and delivering it all count.
//! Past the deadline it is answered 504, a delivery under way is cancelled,
//! and one not yet made is not made.
//!
//! The subscriptions and their push config are the runtime config's
//! ([`subscriptions`]).

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use anyhow::Context;
use encore_runtimecfg::pb;
use encore_runtimecfg::push::DeliverRequest;
use encore_runtimecfg::push::pub_sub_push_client::PubSubPushClient;
use encore_telemetry::Tracer;
use serde::Deserialize;
use tokio::time::Instant;
use tonic::Code;
use tonic::transport::{Channel, Endpoint};

mod jwk;
#[cfg(feature = "testing")]
pub mod testing;
mod trace;

/// The path a push for the subscription `<rid>` is sent to:
/// `/__encore/pubsub/push/<rid>`.
pub const PUSH_PREFIX: &str = "/__encore/pubsub/push/";

/// The largest push body taken: GCP messages are up to 10 MiB, base64
/// encoded in a JSON envelope.
pub const MAX_BODY_SIZE: usize = 15 * 1024 * 1024;

/// How long a push's body may take to read, in all: a deadline on the
/// whole body, so a client trickling it cannot hold its connection forever.
/// As long as the gateway gives each read of it (pingora's default), which
/// is ample for 15 MiB from GCP.
pub const BODY_DEADLINE: Duration = Duration::from_secs(60);

/// The longest a push is waited for: the longest ack deadline GCP gives a
/// subscription, and the deadline of one whose runtime config has none.
pub const MAX_ACK_DEADLINE: Duration = Duration::from_secs(600);

/// The key sets Google signs push tokens with: RSA keys, and the others.
const GOOGLE_SA_CERTS_URL: &str = "https://www.googleapis.com/oauth2/v3/certs";
const GOOGLE_IAP_CERTS_URL: &str = "https://www.gstatic.com/iap/verify/public_key-jwk";

/// A push subscription: whose its messages are, and who may push them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subscription {
    /// Declared topic and subscription names, used for sampling and attribution.
    pub topic: String,
    pub name: String,
    /// The service handling its messages.
    pub service: String,
    /// The Worker of that service that consumes it (parser ADR 0014); `None`
    /// for its main process.
    pub worker: Option<String>,
    /// The service account a push's token must be for. None refuses every
    /// push.
    pub service_account: Option<String>,
    /// The audience a push's token must be for. None takes any.
    pub audience: Option<String>,
    /// How long its handler has to take a message, if the runtime config
    /// says: a delivery is given this long, at most [`MAX_ACK_DEADLINE`].
    pub ack_deadline: Option<Duration>,
}

impl Subscription {
    /// The id of the process that consumes it, which its push socket is
    /// keyed by: its service's name for the main process, or its Worker's
    /// id, `<service>.<worker>`.
    pub fn process(&self) -> String {
        match &self.worker {
            Some(worker) => format!("{}.{worker}", self.service),
            None => self.service.clone(),
        }
    }

    /// How long a push has to be answered in, from when it is taken.
    fn ack_budget(&self) -> Duration {
        self.ack_deadline
            .map_or(MAX_ACK_DEADLINE, |d| d.min(MAX_ACK_DEADLINE))
    }
}

/// The push subscriptions of `cfg`, by rid: those marked `push_only`, with
/// their GCP push config.
pub fn subscriptions(cfg: &pb::RuntimeConfig) -> HashMap<String, Subscription> {
    use pb::pub_sub_subscription::ProviderConfig;
    cfg.infra
        .iter()
        .flat_map(|i| &i.resources)
        .flat_map(|r| &r.pubsub_clusters)
        .flat_map(|c| &c.subscriptions)
        .filter(|s| s.push_only)
        .map(|s| {
            let gcp = s
                .provider_config
                .as_ref()
                .map(|ProviderConfig::GcpConfig(gcp)| gcp);
            let sub = Subscription {
                topic: s.topic_encore_name.clone(),
                name: s.subscription_encore_name.clone(),
                service: s.service_name.clone(),
                worker: s.worker.clone().filter(|w| !w.is_empty()),
                service_account: gcp.and_then(|g| g.push_service_account.clone()),
                audience: gcp.and_then(|g| g.push_jwt_audience.clone()),
                ack_deadline: s.ack_deadline.and_then(|d| Duration::try_from(d).ok()),
            };
            (s.rid.clone(), sub)
        })
        .collect()
}

/// The HTTP request for a configured push subscription.
pub struct PushRequest<'a> {
    pub method: &'a http::Method,
    pub headers: &'a http::HeaderMap,
    pub rid: &'a str,
    /// The receiving process's runtime tracer, with Pub/Sub head sampling rules.
    pub tracer: Option<&'a Tracer>,
}

/// Takes pushes: verifies them with Google's keys, cached as Google says,
/// and delivers them over the push sockets.
pub struct Pusher {
    keys: jwk::CachingClient,
    /// Where the RSA keys, and the others, are fetched from.
    certs: (String, String),
    /// A channel to each push socket, connected on first use and again
    /// whenever its connection is lost.
    clients: Mutex<HashMap<PathBuf, PubSubPushClient<Channel>>>,
    /// How long a push's body may take to read: [`BODY_DEADLINE`].
    body_deadline: Duration,
}

/// What a push is answered with.
#[derive(Debug, PartialEq, Eq)]
pub enum Answer {
    /// The message was handled: 204.
    Acked,
    /// It was not, and is redelivered.
    Refused {
        status: u16,
        code: &'static str,
        message: &'static str,
        /// Why, for the request log.
        why: String,
    },
}

impl Answer {
    pub fn refused(status: u16, code: &'static str, message: &'static str, why: String) -> Self {
        Answer::Refused {
            status,
            code,
            message,
            why,
        }
    }

    /// The answer to a push for a subscription the runtime config has no
    /// push subscription by, or none whose messages are handled here.
    pub fn no_subscription(why: String) -> Self {
        Answer::refused(404, "not_found", "no push subscription with this id", why)
    }

    /// The HTTP status it is answered with.
    pub fn status(&self) -> u16 {
        match self {
            Answer::Acked => 204,
            Answer::Refused { status, .. } => *status,
        }
    }
}

/// An error in Encore's JSON form, with its fields in the order the SDK
/// writes them, as the gateway answers every error.
pub fn error_body(code: &str, message: &str) -> Vec<u8> {
    let string = |s: &str| serde_json::Value::from(s).to_string();
    format!(
        r#"{{"code":{},"message":{},"details":null}}"#,
        string(code),
        string(message)
    )
    .into_bytes()
}

impl Default for Pusher {
    fn default() -> Self {
        Self::new()
    }
}

impl Pusher {
    pub fn new() -> Self {
        Self::with_certs(GOOGLE_SA_CERTS_URL.into(), GOOGLE_IAP_CERTS_URL.into())
    }

    /// Verifies tokens with the keys at `rsa` and `other`.
    pub fn with_certs(rsa: String, other: String) -> Self {
        Self {
            keys: jwk::CachingClient::new(),
            certs: (rsa, other),
            clients: Mutex::default(),
            body_deadline: BODY_DEADLINE,
        }
    }

    /// Gives a push's body `deadline` to be read, rather than
    /// [`BODY_DEADLINE`].
    pub fn with_body_deadline(mut self, deadline: Duration) -> Self {
        self.body_deadline = deadline;
        self
    }

    /// Takes a push for a local subscription and delivers it over `socket`,
    /// the service process's push socket, if it has one.
    /// `body` reads the push's body, up to [`MAX_BODY_SIZE`]; it is read
    /// only once the token is verified, and given [`BODY_DEADLINE`] to
    /// finish. All of it is within the subscription's ack deadline, from
    /// now: a handler that never returns holds the push no longer than that.
    pub async fn take<B>(
        &self,
        request: PushRequest<'_>,
        sub: &Subscription,
        socket: Option<&Path>,
        body: B,
    ) -> Answer
    where
        B: Future<Output = Result<Vec<u8>, String>>,
    {
        let deadline = Instant::now() + sub.ack_budget();
        let received = SystemTime::now();
        let prepared = self.prepare(&request, sub, socket, body, deadline).await;
        let mut receipt = request.tracer.map(|tracer| {
            trace::Receipt::start(
                tracer,
                &request,
                sub,
                received,
                prepared.as_ref().ok().map(|(_, delivery)| delivery),
            )
        });
        let answer = match prepared {
            Ok((socket, delivery)) if Instant::now() < deadline => {
                self.deliver(socket, sub, delivery, deadline, receipt.as_ref())
                    .await
            }
            Ok(_) => past_deadline(sub, "verifying and reading the push"),
            Err(answer) => answer,
        };
        if let Some(receipt) = &mut receipt {
            receipt.finish(answer.status());
        }
        answer
    }

    async fn prepare<'a, B>(
        &self,
        request: &PushRequest<'_>,
        sub: &Subscription,
        socket: Option<&'a Path>,
        body: B,
        deadline: Instant,
    ) -> Result<(&'a Path, DeliverRequest), Answer>
    where
        B: Future<Output = Result<Vec<u8>, String>>,
    {
        if request.method != http::Method::POST {
            return Err(Answer::refused(
                405,
                "invalid_argument",
                "method not allowed",
                "a push is a POST".into(),
            ));
        }
        // Before the body is read, which is up to 15 MiB.
        if let Err(err) = self.verify(request.headers, sub).await {
            return Err(Answer::refused(
                401,
                "unauthenticated",
                "the push's credentials were refused",
                format!("{err:#}"),
            ));
        }
        let Some(socket) = socket else {
            tracing::error!(
                service = %sub.service,
                "a push is for a service this container gives no push socket"
            );
            return Err(Answer::refused(
                503,
                "unavailable",
                "the service is currently unavailable",
                "the service has no push socket".into(),
            ));
        };
        let body_by = Instant::now() + self.body_deadline;
        let body = match tokio::time::timeout_at(body_by.min(deadline), body).await {
            Ok(Ok(body)) => body,
            Ok(Err(why)) => {
                return Err(Answer::refused(
                    400,
                    "invalid_argument",
                    "the push is invalid",
                    why,
                ));
            }
            Err(_) if deadline <= body_by => return Err(past_deadline(sub, "reading the body")),
            Err(_) => {
                return Err(Answer::refused(
                    408,
                    "deadline_exceeded",
                    "the push's body took too long",
                    format!("the body was not read within {:?}", self.body_deadline),
                ));
            }
        };
        let delivery = parse(request.rid, &body).map_err(|err| {
            Answer::refused(
                400,
                "invalid_argument",
                "the push is invalid",
                format!("{err:#}"),
            )
        })?;
        Ok((socket, delivery))
    }

    async fn deliver(
        &self,
        socket: &Path,
        sub: &Subscription,
        delivery: DeliverRequest,
        deadline: Instant,
        receipt: Option<&trace::Receipt<'_>>,
    ) -> Answer {
        let mut request = tonic::Request::new(delivery);
        let mut handoff = receipt.map(|receipt| receipt.handoff(sub, &mut request));
        // Dropped past the deadline, which cancels the call.
        let mut client = self.client(socket);
        let result = tokio::time::timeout_at(deadline, client.deliver(request)).await;
        let code = match &result {
            Ok(Ok(_)) => Code::Ok,
            Ok(Err(status)) => status.code(),
            Err(_) => Code::DeadlineExceeded,
        };
        if let Some(span) = &mut handoff {
            trace::finish_handoff(span, code);
        }
        match result {
            Ok(Ok(_)) => Answer::Acked,
            Ok(Err(status)) => refusal(status),
            Err(_) => past_deadline(sub, "the handler"),
        }
    }

    /// A client for the push socket at `socket`.
    fn client(&self, socket: &Path) -> PubSubPushClient<Channel> {
        let mut clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        clients
            .entry(socket.to_path_buf())
            .or_insert_with(|| {
                let path = socket.to_path_buf();
                // The URI is not dialled: every connection is to the socket.
                let channel = Endpoint::from_static("http://push.socket")
                    .connect_with_connector_lazy(tower::service_fn(move |_| {
                        let path = path.clone();
                        async move {
                            let stream = encore_os::ipc::UnixStream::connect(path).await?;
                            Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(stream))
                        }
                    }));
                PubSubPushClient::new(channel)
            })
            .clone()
    }

    /// Verifies a push's token, from its `Authorization` header, for `sub`.
    async fn verify(&self, headers: &http::HeaderMap, sub: &Subscription) -> anyhow::Result<()> {
        let Some(service_account) = &sub.service_account else {
            anyhow::bail!("the subscription has no push service account, so takes no pushes");
        };
        let token = headers
            .get(http::header::AUTHORIZATION)
            .context("missing auth header")?
            .to_str()
            .ok()
            .and_then(|v| v.strip_prefix("Bearer "))
            .context("invalid auth header")?;

        let token_header = jsonwebtoken::decode_header(token)?;
        let Some(token_key_id) = token_header.kid.as_ref() else {
            anyhow::bail!("missing kid in token header");
        };

        let url = match token_header.alg {
            jsonwebtoken::Algorithm::RS256
            | jsonwebtoken::Algorithm::RS384
            | jsonwebtoken::Algorithm::RS512 => &self.certs.0,
            _ => &self.certs.1,
        };

        // Get the JWK set to validate the token against.
        let jwks = self
            .keys
            .get(url)
            .await
            .context("unable to fetch JWK keys")?;

        // Find the key that matches the token.
        let jwk_key = jwks
            .find(token_key_id)
            .with_context(|| format!("unable to find JWK key for token: {token_key_id:?}"))?;

        // Decode all the claims.
        #[derive(Deserialize)]
        struct Claims {
            // Custom claims from GCP
            email: String,
            email_verified: bool,
        }

        let decoding_key = jsonwebtoken::DecodingKey::from_jwk(jwk_key)
            .context("unable to create JWT decoding key")?;

        // Per the Go GCP library, the only supported algorithms are RS256 and ES256.
        let alg = match token_header.alg {
            jsonwebtoken::Algorithm::RS256 | jsonwebtoken::Algorithm::ES256 => token_header.alg,
            _ => anyhow::bail!("unexpected algorithm: {:?}", token_header.alg),
        };

        let mut validation = jsonwebtoken::Validation::new(alg);
        match &sub.audience {
            Some(aud) => validation.set_audience(&[aud]),
            None => validation.validate_aud = false,
        }
        validation.set_issuer(&["accounts.google.com", "https://accounts.google.com"]);
        validation.set_required_spec_claims(&["exp", "iss", "aud"]);

        let jwt = jsonwebtoken::decode::<Claims>(token, &decoding_key, &validation)
            .context("unable to decode JWT claims")?;
        anyhow::ensure!(&jwt.claims.email == service_account, "invalid email");
        anyhow::ensure!(jwt.claims.email_verified, "email not verified");
        Ok(())
    }
}

/// Payload of a push message from GCP Pub/Sub.
/// This is documented in https://cloud.google.com/pubsub/docs/push
#[derive(Debug, Deserialize)]
struct PushPayload {
    message: PushMessage,
    #[serde(rename = "deliveryAttempt")]
    delivery_attempt: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct PushMessage {
    #[serde(default)]
    attributes: HashMap<String, String>,
    #[serde(default)]
    data: String,
    #[serde(rename = "messageId")]
    message_id: String,
    #[serde(rename = "publishTime")]
    publish_time: String,
    /// Empty, or absent, for a message published without one.
    #[serde(rename = "orderingKey", default)]
    ordering_key: String,
}

/// The delivery a push's body describes, for the subscription `rid`.
fn parse(rid: &str, body: &[u8]) -> anyhow::Result<DeliverRequest> {
    use base64::Engine;
    let payload: PushPayload = serde_json::from_slice(body).context("the body is not a push")?;
    let msg = payload.message;
    let data = base64::engine::general_purpose::STANDARD
        .decode(msg.data.as_bytes())
        .context("the message's data is not base64")?;
    let publish_time = prost_types::Timestamp::from_str(&msg.publish_time)
        .context("the message's publishTime is not a time")?;
    Ok(DeliverRequest {
        subscription_rid: rid.to_string(),
        message_id: msg.message_id,
        data,
        attributes: msg.attributes,
        publish_time: Some(publish_time),
        delivery_attempt: payload.delivery_attempt.unwrap_or(0),
        ordering_key: msg.ordering_key,
    })
}

/// What the provider is told of a delivery the process did not acknowledge.
/// Every answer is an error, so the message is redelivered.
/// The answer to a push not answered within `sub`'s ack deadline, which ran
/// out during `what`.
fn past_deadline(sub: &Subscription, what: &str) -> Answer {
    Answer::refused(
        504,
        "deadline_exceeded",
        "the push was not handled within its ack deadline",
        format!("{what} used up the ack deadline of {:?}", sub.ack_budget()),
    )
}

fn refusal(status: tonic::Status) -> Answer {
    let why = format!("{:?}: {}", status.code(), status.message());
    match status.code() {
        Code::Aborted => Answer::refused(500, "internal", "the subscription's handler failed", why),
        Code::NotFound => Answer::no_subscription(why),
        Code::InvalidArgument => {
            Answer::refused(400, "invalid_argument", "the push is invalid", why)
        }
        // Not ready, shutting down, or not reachable: a process not
        // listening yet, or restarting.
        _ => Answer::refused(
            503,
            "unavailable",
            "the service is currently unavailable",
            why,
        ),
    }
}

#[cfg(test)]
mod tests;
