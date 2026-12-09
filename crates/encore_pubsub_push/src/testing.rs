//! Stand-ins for what a push meets, for the tests of whatever takes pushes:
//! Google, which signs push tokens, here with a key generated at run time,
//! and a process's push socket, which records what it is delivered.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use base64::Engine;
use encore_runtimecfg::push::pub_sub_push_server::{PubSubPush, PubSubPushServer};
use encore_runtimecfg::push::{DeliverRequest, DeliverResponse};
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tonic::Code;

use crate::Pusher;

/// The body of a push of one message, as GCP sends it: message `m-1`, its
/// data `{"user":"ada"}`, the attribute `source: signup-form`, published at
/// 2021-02-26T19:13:55.749Z, on its second delivery.
pub const BODY: &str = r#"{"message":{"attributes":{"source":"signup-form"},"data":"eyJ1c2VyIjoiYWRhIn0=","messageId":"m-1","publishTime":"2021-02-26T19:13:55.749Z"},"subscription":"projects/app/subscriptions/welcome","deliveryAttempt":2}"#;

const KEY_ID: &str = "push-key";

/// Google, as far as push tokens go: a key, and its key set served where a
/// [`Pusher`] can be told to fetch it ([`Google::pusher`]).
pub struct Google {
    pub url: String,
    pkcs8: Vec<u8>,
    fetches: Arc<AtomicUsize>,
}

impl Google {
    /// Generates a key, and serves its key set on loopback.
    pub async fn start() -> Google {
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
            .unwrap()
            .as_ref()
            .to_vec();
        let pair =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &pkcs8, &rng).unwrap();
        // An uncompressed point: 0x04, x, y.
        let point = pair.public_key().as_ref();
        let b64 = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
        let keys = serde_json::json!({"keys": [{
            "kty": "EC",
            "crv": "P-256",
            "alg": "ES256",
            "use": "sig",
            "kid": KEY_ID,
            "x": b64(&point[1..33]),
            "y": b64(&point[33..65]),
        }]})
        .to_string();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/certs", listener.local_addr().unwrap());
        let fetches = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&fetches);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                counted.fetch_add(1, Ordering::SeqCst);
                let keys = keys.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let _ = stream.read(&mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                         cache-control: public, max-age=3600\r\ncontent-length: {}\r\n\
                         connection: close\r\n\r\n{keys}",
                        keys.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });
        Google {
            url,
            pkcs8,
            fetches,
        }
    }

    /// A pusher that verifies tokens with this key set, rather than Google's.
    pub fn pusher(&self) -> Pusher {
        Pusher::with_certs(self.url.clone(), self.url.clone())
    }

    /// How many times the key set has been fetched.
    pub fn fetches(&self) -> usize {
        self.fetches.load(Ordering::SeqCst)
    }

    /// A token for `email` and `audience`, as Google signs one for a push.
    pub fn token(&self, email: &str, audience: &str) -> String {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let claims = serde_json::json!({
            "iss": "https://accounts.google.com",
            "aud": audience,
            "email": email,
            "email_verified": true,
            "iat": now,
            "exp": now + 3600,
        });
        let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::ES256);
        header.kid = Some(KEY_ID.into());
        let key = jsonwebtoken::EncodingKey::from_ec_der(&self.pkcs8);
        jsonwebtoken::encode(&header, &claims, &key).unwrap()
    }
}

type SeenDelivery = (DeliverRequest, Option<String>);

/// A process's push socket: what it is delivered, answered with `answer`,
/// OK when none.
#[derive(Clone)]
pub struct Process {
    answer: Option<Code>,
    /// Whether its handler never returns.
    hangs: bool,
    seen: Arc<Mutex<Vec<SeenDelivery>>>,
}

impl Process {
    /// Listens at `socket`, on the current runtime.
    pub fn start(socket: &Path, answer: Option<Code>) -> Process {
        Self::listen(socket, answer, false)
    }

    /// Like [`start`](Self::start), with a handler that never returns.
    pub fn hung(socket: &Path) -> Process {
        Self::listen(socket, None, true)
    }

    fn listen(socket: &Path, answer: Option<Code>, hangs: bool) -> Process {
        let process = Process {
            answer,
            hangs,
            seen: Arc::default(),
        };
        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        let server = tonic::transport::Server::builder()
            .add_service(PubSubPushServer::new(process.clone()))
            .serve_with_incoming(tokio_stream::wrappers::UnixListenerStream::new(listener));
        tokio::spawn(server);
        process
    }

    /// What it has been delivered.
    pub fn seen(&self) -> Vec<DeliverRequest> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|(req, _)| req.clone())
            .collect()
    }

    /// W3C handoff contexts, in delivery order.
    pub fn traceparents(&self) -> Vec<Option<String>> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|(_, tp)| tp.clone())
            .collect()
    }
}

#[tonic::async_trait]
impl PubSubPush for Process {
    async fn deliver(
        &self,
        request: tonic::Request<DeliverRequest>,
    ) -> Result<tonic::Response<DeliverResponse>, tonic::Status> {
        let traceparent = request
            .metadata()
            .get("traceparent")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        self.seen
            .lock()
            .unwrap()
            .push((request.into_inner(), traceparent));
        if self.hangs {
            std::future::pending::<()>().await;
        }
        match self.answer {
            None => Ok(tonic::Response::new(DeliverResponse {})),
            Some(code) => Err(tonic::Status::new(code, "not handled")),
        }
    }
}
