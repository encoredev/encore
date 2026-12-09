//! The suite's reference server in Rust: the Conformance service served
//! with tonic, as the README's "The servers" describes it.
//!
//! ```sh
//! encore-grpc-conformance-server --stack tonic --listen 127.0.0.1:0 [--cert FILE --key FILE]
//! ```
//!
//! It serves h2c, or TLS with ALPN h2 when given a certificate, and prints
//! `listening <host:port>` on stdout once it does, the port being the one it
//! got when asked for 0.
//!
//! The service is tonic's, but served with hyper rather than with tonic's
//! `transport::Server`, which ends a call past its `grpc-timeout` itself, as
//! CANCELLED "Timeout expired": that answer races the client's own deadline,
//! so that a client would read `cancelled` or `deadline_exceeded` by chance.
//! grpc-go and connect-go end such a call with DEADLINE_EXCEEDED, as the
//! client does.

use std::io::Write as _;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use bytes::{Buf as _, BufMut as _, Bytes};
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::service::TowerToHyperService;
use prost::Message as _;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls;
use tokio_stream::{Stream, StreamExt as _};
use tonic::codec::{Codec, CompressionEncoding, DecodeBuf, Decoder, EncodeBuf, Encoder, Streaming};
use tonic::metadata::MetadataMap;
use tonic::{Code, Request, Response, Status};

// Generated: every message of the protos, some of which only clients use,
// and the service, linted as prost and tonic write them, not as this crate.
#[allow(dead_code, clippy::all)]
mod pb {
    /// `google.protobuf.Empty`, which prost makes `()`, by a name the
    /// service's declaration can use.
    pub type Empty = ();

    include!(concat!(env!("OUT_DIR"), "/conformance.v1.rs"));
    include!(concat!(env!("OUT_DIR"), "/conformance.v1.Conformance.rs"));
}

use pb::conformance_server::{Conformance, ConformanceServer};
use pb::{CountRequest, FailRequest, Item, Seen, StallRequest};

/// What Newer answers: a Values from a newer schema, field by field in
/// number order, as an encoder writes it.
const NEWER: &[u8] = &[
    // 7 (i32), varint: 1.
    0x38, 0x01, // 11 (color), varint: 7, a value Color lacks.
    0x58, 0x07, // 55 (packed), 49 bytes: an Any of a type no client knows.
    0xba, 0x03, 0x31,
    // 1 (type_url), 42 bytes: "type.googleapis.com/conformance.v1.Unknown".
    0x0a, 0x2a, b't', b'y', b'p', b'e', b'.', b'g', b'o', b'o', b'g', b'l', b'e', b'a', b'p', b'i',
    b's', b'.', b'c', b'o', b'm', b'/', b'c', b'o', b'n', b'f', b'o', b'r', b'm', b'a', b'n', b'c',
    b'e', b'.', b'v', b'1', b'.', b'U', b'n', b'k', b'n', b'o', b'w', b'n',
    // 2 (value), 3 bytes: field 1, 1 byte, "x".
    0x12, 0x03, 0x0a, 0x01, b'x', // 99, a field Values lacks, 5 bytes: "added".
    0x9a, 0x06, 0x05, b'a', b'd', b'd', b'e', b'd',
];

/// A message as its bytes, passed through undecoded: how Echo answers what
/// arrived, and Newer bytes no message of this schema encodes to.
#[derive(Debug, Clone, Copy, Default)]
pub struct RawCodec;

impl Codec for RawCodec {
    type Encode = Bytes;
    type Decode = Bytes;
    type Encoder = RawCodec;
    type Decoder = RawCodec;

    fn encoder(&mut self) -> Self::Encoder {
        RawCodec
    }

    fn decoder(&mut self) -> Self::Decoder {
        RawCodec
    }
}

impl Encoder for RawCodec {
    type Item = Bytes;
    type Error = Status;

    fn encode(&mut self, item: Bytes, dst: &mut EncodeBuf<'_>) -> Result<(), Status> {
        dst.put(item);
        Ok(())
    }
}

impl Decoder for RawCodec {
    type Item = Bytes;
    type Error = Status;

    fn decode(&mut self, src: &mut DecodeBuf<'_>) -> Result<Option<Bytes>, Status> {
        Ok(Some(src.copy_to_bytes(src.remaining())))
    }
}

/// `google.rpc.Status`, which a status's details are, encoded.
#[derive(Clone, PartialEq, prost::Message)]
struct RpcStatus {
    #[prost(int32, tag = "1")]
    code: i32,
    #[prost(string, tag = "2")]
    message: String,
    #[prost(message, repeated, tag = "3")]
    details: Vec<prost_types::Any>,
}

struct Service;

type ItemStream = Pin<Box<dyn Stream<Item = Result<Item, Status>> + Send>>;

#[tonic::async_trait]
impl Conformance for Service {
    async fn echo(&self, req: Request<Bytes>) -> Result<Response<Bytes>, Status> {
        Ok(Response::new(req.into_inner()))
    }

    async fn newer(&self, _: Request<Bytes>) -> Result<Response<Bytes>, Status> {
        Ok(Response::new(Bytes::from_static(NEWER)))
    }

    async fn inspect(&self, req: Request<()>) -> Result<Response<Seen>, Status> {
        let md = req.metadata();
        Ok(Response::new(Seen {
            traceparent: header(md, "traceparent").is_some_and(|v| !v.is_empty()),
            plan: header(md, "x-encore-meta-ctx-plan")
                .map(request_context_string)
                .unwrap_or_default(),
            header: header(md, "x-conformance").unwrap_or_default().to_string(),
        }))
    }

    async fn fail(&self, req: Request<FailRequest>) -> Result<Response<()>, Status> {
        let req = req.into_inner();
        if req.code == 0 {
            return Ok(Response::new(()));
        }
        let code = Code::from_i32(req.code);
        if req.reason.is_empty() {
            return Err(Status::new(code, req.message));
        }
        let details = RpcStatus {
            code: req.code,
            message: req.message.clone(),
            details: vec![prost_types::Any {
                type_url: "type.googleapis.com/conformance.v1.Detail".to_string(),
                value: pb::Detail { reason: req.reason }.encode_to_vec(),
            }],
        };
        Err(Status::with_details(
            code,
            req.message,
            details.encode_to_vec().into(),
        ))
    }

    async fn stall(&self, req: Request<StallRequest>) -> Result<Response<()>, Status> {
        stall(req.into_inner().stall_ms).await;
        Ok(Response::new(()))
    }

    type CountStream = ItemStream;

    async fn count(
        &self,
        req: Request<CountRequest>,
    ) -> Result<Response<Self::CountStream>, Status> {
        let req = req.into_inner();
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tokio::spawn(async move {
            for n in 1..=req.n {
                if n > 1 {
                    stall(req.stall_ms).await;
                }
                if tx.send(Ok(Item { n })).await.is_err() {
                    // The call is gone.
                    return;
                }
            }
            if req.fail_code != 0 {
                let status = Status::new(Code::from_i32(req.fail_code), "count failed");
                let _ = tx.send(Err(status)).await;
            }
        });
        Ok(Response::new(Box::pin(
            tokio_stream::wrappers::ReceiverStream::new(rx),
        )))
    }

    async fn sum(&self, req: Request<Streaming<Item>>) -> Result<Response<Item>, Status> {
        let mut items = req.into_inner();
        let mut n = 0;
        while let Some(item) = items.next().await {
            n += item?.n;
        }
        Ok(Response::new(Item { n }))
    }

    type ChatStream = ItemStream;

    async fn chat(
        &self,
        req: Request<Streaming<Item>>,
    ) -> Result<Response<Self::ChatStream>, Status> {
        // Each answer is made as its request is read, and the next request
        // is read only once the answer is taken to be sent.
        let answers = req
            .into_inner()
            .map(|item| item.map(|item| Item { n: item.n * 2 }));
        Ok(Response::new(Box::pin(answers)))
    }
}

/// The value of the header `name`, if it has one that is text.
fn header<'a>(md: &'a MetadataMap, name: &str) -> Option<&'a str> {
    md.get(name).and_then(|v| v.to_str().ok())
}

/// Decodes the string a Request Context field carries: base64url without
/// padding of its JSON. What isn't one is answered as what it is, so that a
/// transcript shows what a client sent.
fn request_context_string(v: &str) -> String {
    let Ok(json) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(v) else {
        return format!("not base64url {v:?}");
    };
    match serde_json::from_slice::<String>(&json) {
        Ok(s) => s,
        Err(_) => format!("not a JSON string {:?}", String::from_utf8_lossy(&json)),
    }
}

async fn stall(ms: i64) {
    if ms > 0 {
        tokio::time::sleep(Duration::from_millis(ms as u64)).await;
    }
}

/// The command line: `--stack tonic --listen ADDR [--cert FILE --key FILE]`.
struct Args {
    listen: String,
    cert: Option<String>,
    key: Option<String>,
}

fn args() -> Result<Args, String> {
    let mut stack = None;
    let mut out = Args {
        listen: "127.0.0.1:0".to_string(),
        cert: None,
        key: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let flag = flag.trim_start_matches('-').to_string();
        let (name, value) = match flag.split_once('=') {
            Some((name, value)) => (name.to_string(), value.to_string()),
            None => {
                let value = it.next().ok_or(format!("--{flag} needs a value"))?;
                (flag, value)
            }
        };
        match name.as_str() {
            "stack" => stack = Some(value),
            "listen" => out.listen = value,
            "cert" => out.cert = Some(value),
            "key" => out.key = Some(value),
            _ => return Err(format!("unknown flag --{name}")),
        }
    }
    if stack.as_deref() != Some("tonic") {
        return Err("--stack is tonic".to_string());
    }
    if out.cert.is_some() != out.key.is_some() {
        return Err("--cert and --key go together".to_string());
    }
    Ok(out)
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("server: {err}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args = args()?;
    let tls = match (&args.cert, &args.key) {
        (Some(cert), Some(key)) => Some(tls_acceptor(cert, key)?),
        _ => None,
    };
    // tonic compresses answers with gzip when a call accepts it, and only
    // with what it is told to.
    let service = ConformanceServer::new(Service)
        .send_compressed(CompressionEncoding::Gzip)
        .accept_compressed(CompressionEncoding::Gzip);

    let listener = tokio::net::TcpListener::bind(&args.listen).await?;
    // Connections made from now on wait in the listener's backlog until
    // served, so the address can be used as soon as it is printed.
    let mut stdout = std::io::stdout();
    writeln!(stdout, "listening {}", listener.local_addr()?)?;
    stdout.flush()?;
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(err) => {
                eprintln!("server: accepting a connection: {err}");
                continue;
            }
        };
        let service = TowerToHyperService::new(service.clone());
        let tls = tls.clone();
        tokio::spawn(async move {
            let http2 = hyper::server::conn::http2::Builder::new(TokioExecutor::new());
            // A connection that fails fails its calls, which the client
            // reports; there is nothing to do about it here.
            let _ = match tls {
                Some(tls) => match tls.accept(stream).await {
                    Ok(stream) => http2.serve_connection(TokioIo::new(stream), service).await,
                    Err(_) => return,
                },
                None => http2.serve_connection(TokioIo::new(stream), service).await,
            };
        });
    }
}

/// TLS with the certificate chain and key of the PEM files `cert` and
/// `key`, offering only HTTP/2.
fn tls_acceptor(cert: &str, key: &str) -> Result<TlsAcceptor, Box<dyn std::error::Error>> {
    use rustls::pki_types::pem::PemObject as _;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};

    let chain = CertificateDer::pem_file_iter(cert)?.collect::<Result<Vec<_>, _>>()?;
    let key = PrivateKeyDer::from_pem_file(key)?;
    // The provider is named rather than left to the process's default,
    // which depends on the features the rest of the build enables.
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(chain, key)?;
    config.alpn_protocols = vec![b"h2".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(config)))
}
