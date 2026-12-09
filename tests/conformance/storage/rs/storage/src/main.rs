//! `storage`, the app's one service: object storage, Postgres and Redis,
//! beyond the reads and writes `basics` covers.

use std::collections::BTreeMap;

use axum::body::Bytes;
use axum::extract::{Path, Query};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use encore::clients::reqwest;
use encore::objects::{self, Bucket, UploadBody};
use encore::storage::postgres::{self, Database, DatabaseError, ErrorCode};
use encore::storage::redis;

static FILES: Bucket = Bucket::new("files").versioned();

static PUBLIC_FILES: Bucket = Bucket::new("public-files").public();

static DB: Database = Database::new("storage").migrations("./migrations");

static CACHE: redis::Database = redis::Database::new("cache");

/// A response that went wrong, as JSON saying what.
struct Failure(Response);

type Result<T = Response> = std::result::Result<T, Failure>;

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        self.0
    }
}

fn error(status: StatusCode, message: impl std::fmt::Display) -> Failure {
    Failure((status, Json(json!({ "error": message.to_string() }))).into_response())
}

fn internal(e: impl std::fmt::Display) -> Failure {
    error(StatusCode::INTERNAL_SERVER_ERROR, e)
}

impl From<objects::Error> for Failure {
    fn from(e: objects::Error) -> Self {
        match e {
            objects::Error::NotFound => error(StatusCode::NOT_FOUND, "object not found"),
            objects::Error::PreconditionFailed => {
                error(StatusCode::PRECONDITION_FAILED, "precondition failed")
            }
            e => internal(e),
        }
    }
}

impl From<postgres::Error> for Failure {
    fn from(e: postgres::Error) -> Self {
        internal(e)
    }
}

impl From<encore::Error> for Failure {
    fn from(e: encore::Error) -> Self {
        internal(e)
    }
}

impl From<reqwest::Error> for Failure {
    fn from(e: reqwest::Error) -> Self {
        internal(e)
    }
}

fn ok(body: serde_json::Value) -> Result {
    Ok(Json(body).into_response())
}

// Object storage.

#[derive(Deserialize)]
struct PutParams {
    #[serde(default)]
    if_not_exists: bool,
}

/// `PUT /objects/{name}` uploads the body, answering its attributes.
async fn put_object(
    Path(name): Path<String>,
    Query(params): Query<PutParams>,
    headers: HeaderMap,
    body: Bytes,
) -> Result {
    let mut upload = FILES.upload(&name, body.to_vec());
    if let Some(ct) = headers.get(header::CONTENT_TYPE) {
        upload = upload.content_type(ct.to_str().map_err(internal)?);
    }
    if params.if_not_exists {
        upload = upload.not_exists();
    }
    upload.await?;
    let attrs = FILES.attrs(&name).await?;
    ok(json!({
        "name": attrs.name,
        "size": attrs.size,
        "content_type": attrs.content_type,
        "etag": attrs.etag,
        "version": attrs.version,
    }))
}

/// `GET /objects/{name}`, and its `/exists` and `/signed-download`.
async fn get_object(Path(path): Path<String>) -> Result {
    if let Some(name) = path.strip_suffix("/exists") {
        return ok(json!({ "exists": FILES.exists(name).await? }));
    }
    if let Some(name) = path.strip_suffix("/signed-download") {
        let signed = FILES.signed_download_url(name).await?;
        let content = reqwest::get(&signed.url)
            .await?
            .error_for_status()?
            .text()
            .await?;
        return ok(json!({ "content": content }));
    }
    Ok(FILES.download(&path).await?.bytes().await?.into_response())
}

/// `POST /objects/{name}/replace`, `/replace-stale`, `/aborted-upload`,
/// `/every-byte`, `/large` and `/signed-upload`.
async fn post_object(Path(path): Path<String>, body: Bytes) -> Result {
    if let Some(name) = path.strip_suffix("/replace") {
        let seen = FILES.attrs(name).await?;
        FILES
            .upload_if_match(name, body.to_vec(), seen.revision())
            .await?;
        return ok(json!({ "replaced": true }));
    }
    if let Some(name) = path.strip_suffix("/replace-stale") {
        let seen = FILES.attrs(name).await?;
        FILES.upload(name, b"changed".to_vec()).await?;
        FILES
            .upload_if_match(name, body.to_vec(), seen.revision())
            .await?;
        return ok(json!({ "replaced": true }));
    }
    if let Some(name) = path.strip_suffix("/aborted-upload") {
        // partial 10 000 times, more than an upload holds before it sends,
        // then an error, which aborts the upload and leaves the object as it
        // was.
        let chunks = futures::stream::iter([
            Ok(Bytes::from("partial".repeat(10_000))),
            Err(std::io::Error::other("aborted on purpose")),
        ]);
        return match FILES.upload(name, UploadBody::chunks(chunks)).await {
            Ok(_) => Err(internal("the aborted upload succeeded")),
            Err(e) if e.to_string().contains("aborted on purpose") => {
                ok(json!({ "aborted": true }))
            }
            Err(e) => Err(e.into()),
        };
    }
    if let Some(name) = path.strip_suffix("/every-byte") {
        // Each byte value once, 0 to 255.
        let content: Vec<u8> = (0..=255).collect();
        FILES.upload(name, content.clone()).await?;
        return read_back(name, &content).await;
    }
    if let Some(name) = path.strip_suffix("/large") {
        // 9 MiB and 17 bytes, 64 KiB at a time: more than one part of an
        // upload made in parts (8 MiB each, on S3). Byte i is i % 251, so
        // that no part repeats another.
        let content: Vec<u8> = (0..9 * 1024 * 1024 + 17).map(|i| (i % 251) as u8).collect();
        let chunks: Vec<std::io::Result<Bytes>> = content
            .chunks(64 * 1024)
            .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
            .collect();
        FILES
            .upload(name, UploadBody::chunks(futures::stream::iter(chunks)))
            .await?;
        return read_back(name, &content).await;
    }
    if let Some(name) = path.strip_suffix("/signed-upload") {
        let signed = FILES.signed_upload_url(name).await?;
        reqwest::Client::new()
            .put(&signed.url)
            .body(body)
            .send()
            .await?
            .error_for_status()?;
        let content = FILES.download(name).await?.bytes().await?;
        return ok(json!({ "content": String::from_utf8_lossy(&content) }));
    }
    Err(error(StatusCode::NOT_FOUND, "not found"))
}

/// Downloads the object, answering its size and whether it holds `content`.
async fn read_back(name: &str, content: &[u8]) -> Result {
    let got = FILES.download(name).await?.bytes().await?;
    ok(json!({ "size": got.len(), "same": got[..] == *content }))
}

/// `DELETE /objects/{name}` removes the object if it is still as it was read.
async fn delete_object(Path(name): Path<String>) -> Result {
    let seen = FILES.attrs(&name).await?;
    FILES.remove_if_match(&name, seen.revision()).await?;
    ok(json!({ "removed": name }))
}

#[derive(Deserialize)]
struct ListParams {
    #[serde(default)]
    prefix: String,
}

/// `GET /objects?prefix={p}` lists the objects under the prefix, by name.
async fn list_objects(Query(params): Query<ListParams>) -> Result {
    let mut entries = FILES.list().prefix(params.prefix).await?;
    let mut objects = Vec::new();
    while let Some(entry) = entries.next().await {
        let entry = entry?;
        objects.push((entry.name, entry.size));
    }
    objects.sort();
    let objects: Vec<_> = objects
        .into_iter()
        .map(|(name, size)| json!({ "name": name, "size": size }))
        .collect();
    ok(json!({ "objects": objects }))
}

/// `POST /versions/{name}` reads back the first of two uploads by its version.
async fn versions(Path(name): Path<String>) -> Result {
    let first = FILES.upload(&name, b"first".to_vec()).await?;
    let version = first
        .version
        .ok_or_else(|| internal("the upload has no version"))?;
    FILES.upload(&name, b"second".to_vec()).await?;
    let current = FILES.download(&name).await?.bytes().await?;
    let kept = FILES
        .download(&name)
        .version(version)
        .await?
        .bytes()
        .await?;
    ok(json!({
        "current": String::from_utf8_lossy(&current),
        "first": String::from_utf8_lossy(&kept),
    }))
}

/// `POST /public/{name}` uploads to the public bucket and fetches its URL.
async fn public(Path(name): Path<String>, body: Bytes) -> Result {
    PUBLIC_FILES.upload(&name, body.to_vec()).await?;
    let url = PUBLIC_FILES.public_url(&name)?;
    let content = reqwest::get(&url).await?.error_for_status()?.text().await?;
    ok(json!({ "content": content }))
}

// Postgres.

/// `POST /items/{name}` adds an item, telling a duplicate by its error code.
async fn add_item(Path(name): Path<String>) -> Result {
    match DB
        .execute("INSERT INTO items (name) VALUES ($1)", &[&name])
        .await
    {
        Ok(_) => ok(json!({ "added": name })),
        Err(postgres::Error::Database(DatabaseError {
            code: ErrorCode::UniqueViolation,
            ..
        })) => Err(error(StatusCode::CONFLICT, "already exists")),
        Err(e) => Err(e.into()),
    }
}

/// `GET /items/{name}` reads an item back.
async fn get_item(Path(name): Path<String>) -> Result {
    match DB
        .query_opt("SELECT name FROM items WHERE name = $1", &[&name])
        .await?
    {
        Some(row) => ok(json!({ "name": row.get::<_, String>("name") })),
        None => Err(error(StatusCode::NOT_FOUND, "item not found")),
    }
}

/// `POST /items/{name}/commit` adds two items in a transaction.
async fn commit(Path(name): Path<String>) -> Result {
    let tx = DB.transaction().await?;
    for n in 1..=2 {
        tx.execute(
            "INSERT INTO items (name) VALUES ($1)",
            &[&format!("{name}-{n}")],
        )
        .await?;
    }
    tx.commit().await?;
    ok(json!({ "committed": 2 }))
}

/// `POST /items/{name}/rollback` adds an item in a transaction, and rolls back.
async fn rollback(Path(name): Path<String>) -> Result {
    let tx = DB.transaction().await?;
    tx.execute("INSERT INTO items (name) VALUES ($1)", &[&name])
        .await?;
    tx.rollback().await?;
    ok(json!({ "rolled_back": true }))
}

/// `POST /items/{name}/read-only` writes through a read handle, answering the
/// error's code.
async fn read_only(Path(name): Path<String>) -> Result {
    match DB
        .read()
        .execute("INSERT INTO items (name) VALUES ($1)", &[&name])
        .await
    {
        Ok(_) => Err(internal("a read handle wrote")),
        Err(postgres::Error::Database(e)) => ok(json!({ "code": e.code.as_str() })),
        Err(e) => Err(e.into()),
    }
}

// Redis.

/// `POST /redis/string`
async fn redis_string() -> Result {
    CACHE.string().set("s", "hello").await?;
    let value: Option<String> = CACHE.string().get("s").await?;
    let missing: Option<String> = CACHE.string().get("missing-key").await?;
    ok(json!({ "value": value, "missing": missing }))
}

/// `POST /redis/set-nx`
async fn redis_set_nx() -> Result {
    let first = CACHE.string().set_nx("nx", "1").await?;
    let second = CACHE.string().set_nx("nx", "2").await?;
    ok(json!({ "first": first, "second": second }))
}

/// `POST /redis/ttl`
async fn redis_ttl() -> Result {
    CACHE.string().set_ex("t", "v", 100).await?;
    CACHE.string().set("p", "v").await?;
    let expiring = CACHE.generic().ttl("t").await?;
    ok(json!({
        "expiring": (1..=100).contains(&expiring),
        "persistent": CACHE.generic().ttl("p").await?,
        "missing": CACHE.generic().ttl("missing-key").await?,
    }))
}

/// `POST /redis/list`
async fn redis_list() -> Result {
    CACHE.list().lpush("l", &["a", "b", "c"]).await?;
    let list: Vec<String> = CACHE.list().lrange("l", 0, -1).await?;
    ok(json!({ "list": list }))
}

/// `POST /redis/hash`
async fn redis_hash() -> Result {
    CACHE.hash().hset("h", "f1", "v1").await?;
    CACHE.hash().hset("h", "f2", "v2").await?;
    let hash: BTreeMap<String, String> = CACHE.hash().hgetall("h").await?;
    ok(json!({ "hash": hash }))
}

/// `POST /redis/set`
async fn redis_set() -> Result {
    CACHE.set().sadd("st", &["x", "y", "x"]).await?;
    ok(json!({
        "members": CACHE.set().scard("st").await?,
        "has_x": CACHE.set().sismember("st", "x").await?,
        "has_z": CACHE.set().sismember("st", "z").await?,
    }))
}

/// `POST /redis/sorted-set`
async fn redis_sorted_set() -> Result {
    for (member, score) in [("a", 2.0), ("b", 1.0), ("c", 3.0)] {
        CACHE.sorted_set().zadd("z", member, score).await?;
    }
    let ranked: Vec<String> = CACHE.sorted_set().zrange("z", 0, -1).await?;
    let score = CACHE.sorted_set().zscore("z", "a").await?;
    ok(json!({ "ranked": ranked, "score_of_a": score.map(|s| s as i64) }))
}

/// `POST /redis/transaction`
async fn redis_transaction() -> Result {
    let mut tx = CACHE.transaction();
    tx.string().incr("tx", 1);
    tx.string().incr("tx", 2);
    let results: Vec<i64> = tx.exec().await?;
    ok(json!({ "results": results }))
}

#[tokio::main]
async fn main() {
    encore::initialize();

    let app = Router::new()
        .route("/objects", get(list_objects))
        .route(
            "/objects/{*name}",
            get(get_object)
                .put(put_object)
                .post(post_object)
                .delete(delete_object),
        )
        .route("/versions/{name}", post(versions))
        .route("/public/{name}", post(public))
        .route("/items/{name}", post(add_item).get(get_item))
        .route("/items/{name}/commit", post(commit))
        .route("/items/{name}/rollback", post(rollback))
        .route("/items/{name}/read-only", post(read_only))
        .route("/redis/string", post(redis_string))
        .route("/redis/set-nx", post(redis_set_nx))
        .route("/redis/ttl", post(redis_ttl))
        .route("/redis/list", post(redis_list))
        .route("/redis/hash", post(redis_hash))
        .route("/redis/set", post(redis_set))
        .route("/redis/sorted-set", post(redis_sorted_set))
        .route("/redis/transaction", post(redis_transaction));

    let addr = std::env::var("ENCORE_LISTEN_ADDR").unwrap_or_else(|_| "127.0.0.1:8080".into());
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .expect("bind listener");
    axum::serve(listener, app)
        .with_graceful_shutdown(encore::shutdown::signal())
        .await
        .expect("serve");
    std::process::exit(encore::shutdown::drained().await.code());
}
