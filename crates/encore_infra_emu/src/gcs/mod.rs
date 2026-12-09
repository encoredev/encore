//! A Google Cloud Storage emulator for local development — a Rust (tokio, async)
//! port of the Go `pkg/emulators/storage/gcsemu` package.
//!
//! [`GcsEmu`] implements the GCS JSON API over a pluggable [`Store`] backend
//! ([`MemStore`] or [`FileStore`]); [`Server`] binds it to a TCP listener and
//! serves it with axum.

mod batch;
mod compose;
mod conds;
mod copy;
mod error;
mod filestore;
mod glob;
mod handler;
mod lifecycle;
mod list;
mod lock;
mod memstore;
mod meta;
mod multipart;
mod ondisk;
mod pagetoken;
mod parse;
mod policy;
mod public;
mod range;
mod signed;
mod store;
mod types;
mod upload;
mod wire;

pub use error::{Error, Result};
pub use filestore::{FileStore, clone_tree};
pub use glob::{GlobError, compile_glob, escape_glob_literal};
pub use lifecycle::SweepReport;
pub use memstore::MemStore;
pub use meta::BaseUrl;
pub use ondisk::check_object_name;
pub use policy::retained_until;
pub use signed::{public_object_url, signed_url};
pub use store::{CopyMeta, ObjectBody, ObjectStream, Staged, Store, WalkEntry, same_meta};
pub use types::{
    Autoclass, Bucket, BucketSettings, Lifecycle, LifecycleAction, LifecycleCondition,
    LifecycleRule, Object, ObjectRetention, ObjectRetentionConfig, Objects, RetentionPolicy,
    Versioning,
};

use std::io::Read;
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::sync::atomic::AtomicI32;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::{Request, State};
use axum::response::Response;
use axum::routing::{any, post};
use bytes::Bytes;
use flate2::read::GzDecoder;
use http::HeaderMap;
use lru::LruCache;

use lock::TransientLockMap;
use upload::UploadData;
use wire::{EmuRequest, RequestBody};

/// Matches Go's `gcache.New(1024).LRU()`.
const UPLOAD_ID_CACHE_SIZE: usize = 1024;

/// Options configuring the emulator (port of `Options`).
#[derive(Default)]
pub struct Options {
    /// Storage backend; defaults to an in-memory store when `None`.
    pub store: Option<Arc<dyn Store>>,
    /// If true, log verbosely.
    pub verbose: bool,
    /// How often a [`Server`] applies its buckets' lifecycle rules, after it
    /// does once as it starts; `None` never does.
    pub lifecycle_sweep: Option<Duration>,
}

/// A Google Cloud Storage emulator (port of `GcsEmu`).
pub struct GcsEmu {
    pub(crate) store: Arc<dyn Store>,
    pub(crate) locks: TransientLockMap,
    pub(crate) upload_ids: Mutex<LruCache<String, Arc<tokio::sync::Mutex<UploadData>>>>,
    pub(crate) id_counter: AtomicI32,
    pub(crate) verbose: bool,
}

impl GcsEmu {
    /// Creates a new emulator (port of `NewGcsEmu`).
    pub fn new(opts: Options) -> Self {
        let store = opts
            .store
            .unwrap_or_else(|| Arc::new(MemStore::new()) as Arc<dyn Store>);
        GcsEmu {
            store,
            locks: TransientLockMap::new(),
            upload_ids: Mutex::new(LruCache::new(
                NonZeroUsize::new(UPLOAD_ID_CACHE_SIZE).unwrap(),
            )),
            id_counter: AtomicI32::new(0),
            verbose: opts.verbose,
        }
    }

    /// Creates the given bucket directly (port of `InitBucket`).
    pub async fn init_bucket(&self, bucket: &str) -> Result<()> {
        let key = lock::lock_name(bucket, "");
        self.locks
            .run(&key, || async {
                self.store
                    .create_bucket(bucket)
                    .await
                    .map_err(|e| Error::Other(format!("could not create bucket {bucket}: {e}")))
            })
            .await
    }

    /// The configured storage backend.
    pub fn store(&self) -> &Arc<dyn Store> {
        &self.store
    }

    /// Builds the axum [`Router`] serving the emulator's HTTP API.
    pub fn router(self: Arc<Self>) -> Router {
        Router::new()
            .route("/batch/storage/v1", post(batch_route))
            .route("/objects/{bucket}/{*key}", any(public::route))
            .fallback(fallback_route)
            .with_state(self)
    }
}

async fn fallback_route(State(emu): State<Arc<GcsEmu>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    // An upload's bytes are written as they arrive; any other body is read
    // whole.
    let query = parts.uri.query().unwrap_or("");
    let body = if wire::carries_object(&parts.method, query) {
        RequestBody::streaming(body, is_gzip(&parts.headers))
    } else {
        RequestBody::Full(read_body(&parts.headers, body).await)
    };
    let emu_req = EmuRequest {
        method: parts.method,
        uri: parts.uri,
        headers: parts.headers,
        body,
    };
    handler::dispatch(&emu, emu_req).await.into_axum()
}

async fn batch_route(State(emu): State<Arc<GcsEmu>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let content_type = parts
        .headers
        .get("Content-Type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let outer_host = parts
        .headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let body = read_body(&parts.headers, body).await;
    batch::handle_batch(&emu, &content_type, body, &outer_host)
        .await
        .into_axum()
}

fn is_gzip(headers: &HeaderMap) -> bool {
    headers
        .get("Content-Encoding")
        .and_then(|v| v.to_str().ok())
        == Some("gzip")
}

/// Reads the full request body, decompressing gzip request bodies (port of
/// `GzipRequestHandler` + `DrainRequestHandler`).
async fn read_body(headers: &HeaderMap, body: axum::body::Body) -> Bytes {
    let raw = axum::body::to_bytes(body, usize::MAX)
        .await
        .unwrap_or_default();
    if is_gzip(headers) {
        let mut decoder = GzDecoder::new(&raw[..]);
        let mut out = Vec::new();
        if decoder.read_to_end(&mut out).is_ok() {
            return Bytes::from(out);
        }
    }
    raw
}

/// An emulator HTTP server bound to a TCP listener (port of `server.go`).
pub struct Server {
    /// The bound local address.
    pub addr: SocketAddr,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    handle: tokio::task::JoinHandle<()>,
    /// Applies the lifecycle rules, when it is asked to.
    sweeper: Option<tokio::task::JoinHandle<()>>,
    emu: Arc<GcsEmu>,
}

impl Server {
    /// Starts a server on an ephemeral port of `127.0.0.1`.
    pub async fn start(opts: Options) -> Result<Server> {
        Self::start_on("127.0.0.1:0", opts).await
    }

    /// Starts a server bound to `addr` (a port of 0 binds an open port).
    pub async fn start_on(addr: &str, opts: Options) -> Result<Server> {
        let sweep_every = opts.lifecycle_sweep;
        let emu = Arc::new(GcsEmu::new(opts));
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .map_err(Error::Io)?;
        let local = listener.local_addr().map_err(Error::Io)?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let router = emu.clone().router();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = rx.await;
                })
                .await;
        });
        let sweeper = sweep_every.map(|every| tokio::spawn(sweep_on_a_timer(emu.clone(), every)));
        Ok(Server {
            addr: local,
            shutdown: Some(tx),
            handle,
            sweeper,
            emu,
        })
    }

    /// The base endpoint URL, e.g. `http://127.0.0.1:54321`.
    pub fn endpoint(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// The underlying emulator (e.g. to pre-create buckets).
    pub fn emu(&self) -> &Arc<GcsEmu> {
        &self.emu
    }

    /// Gracefully shuts the server down.
    pub async fn shutdown(mut self) {
        if let Some(sweeper) = self.sweeper.take() {
            sweeper.abort();
        }
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        let handle = std::mem::replace(&mut self.handle, tokio::spawn(async {}));
        let _ = handle.await;
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(sweeper) = self.sweeper.take() {
            sweeper.abort();
        }
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        self.handle.abort();
    }
}

/// Applies the lifecycle rules of `emu`'s buckets now, and then `every` so
/// often, until it is stopped.
async fn sweep_on_a_timer(emu: Arc<GcsEmu>, every: Duration) {
    loop {
        match emu.sweep_lifecycle(chrono::Utc::now()).await {
            Ok(report) if report != SweepReport::default() => {
                tracing::info!(
                    deleted = report.deleted,
                    moved = report.moved,
                    "applied the buckets' lifecycle rules"
                )
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "could not apply the buckets' lifecycle rules"),
        }
        tokio::time::sleep(every).await;
    }
}
