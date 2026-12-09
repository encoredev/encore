//! End-to-end test driving the real `gcloud-storage` client against the
//! emulator — the same client the Encore Rust SDK uses — to prove drop-in
//! compatibility. Configured anonymously with an endpoint override, exactly as
//! `encore_sdk_core::objects::gcs` does for local dev.

use std::sync::Arc;

use encore_infra_emu::gcs::{FileStore, MemStore, Options, Server, Store};
use gcloud_storage::client::{Client, ClientConfig};
use gcloud_storage::http::objects::delete::DeleteObjectRequest;
use gcloud_storage::http::objects::download::Range;
use gcloud_storage::http::objects::get::GetObjectRequest;
use gcloud_storage::http::objects::list::ListObjectsRequest;
use gcloud_storage::http::objects::upload::{Media, UploadObjectRequest, UploadType};

async fn start(store: Arc<dyn Store>) -> Server {
    Server::start(Options {
        store: Some(store),
        ..Default::default()
    })
    .await
    .unwrap()
}

fn make_client(endpoint: String) -> Client {
    let mut config = ClientConfig::default().anonymous();
    config.storage_endpoint = endpoint;
    Client::new(config)
}

async fn roundtrip(endpoint: String) {
    let client = make_client(endpoint);
    let bucket = "test-bucket";

    // Upload two objects (simple/media upload, the default for small payloads).
    for (name, body) in [("a/one.txt", "first"), ("a/two.txt", "second")] {
        let uploaded = client
            .upload_object(
                &UploadObjectRequest {
                    bucket: bucket.to_string(),
                    ..Default::default()
                },
                body.as_bytes().to_vec(),
                &UploadType::Simple(Media::new(name.to_string())),
            )
            .await
            .expect("upload");
        assert_eq!(uploaded.name, name);
        assert_eq!(uploaded.size, body.len() as i64);
    }

    // Download and verify.
    let data = client
        .download_object(
            &GetObjectRequest {
                bucket: bucket.to_string(),
                object: "a/one.txt".to_string(),
                ..Default::default()
            },
            &Range::default(),
        )
        .await
        .expect("download");
    assert_eq!(data, b"first");

    // Ranged downloads, driven by the client's own `Range` header encoding.
    // `Range(from, to)` is inclusive on both ends.
    let ranged = |from, to| {
        let client = &client;
        async move {
            client
                .download_object(
                    &GetObjectRequest {
                        bucket: bucket.to_string(),
                        object: "a/one.txt".to_string(),
                        ..Default::default()
                    },
                    &Range(from, to),
                )
                .await
        }
    };
    assert_eq!(ranged(Some(1), Some(3)).await.expect("range"), b"irs");
    assert_eq!(ranged(Some(2), None).await.expect("open range"), b"rst");
    assert_eq!(ranged(Some(0), Some(0)).await.expect("first byte"), b"f");
    // A range past the end of the object is not satisfiable.
    assert!(
        ranged(Some(99), Some(120)).await.is_err(),
        "out-of-bounds range should fail"
    );

    // Get metadata.
    let attrs = client
        .get_object(&GetObjectRequest {
            bucket: bucket.to_string(),
            object: "a/two.txt".to_string(),
            ..Default::default()
        })
        .await
        .expect("get_object");
    assert_eq!(attrs.size, 6);
    assert_eq!(attrs.bucket, bucket);

    // List with a prefix.
    let listed = client
        .list_objects(&ListObjectsRequest {
            bucket: bucket.to_string(),
            prefix: Some("a/".to_string()),
            ..Default::default()
        })
        .await
        .expect("list");
    let names: Vec<String> = listed
        .items
        .unwrap_or_default()
        .into_iter()
        .map(|o| o.name)
        .collect();
    assert_eq!(
        names,
        vec!["a/one.txt".to_string(), "a/two.txt".to_string()]
    );

    // Delete one and confirm it's gone.
    client
        .delete_object(&DeleteObjectRequest {
            bucket: bucket.to_string(),
            object: "a/one.txt".to_string(),
            ..Default::default()
        })
        .await
        .expect("delete");

    let err = client
        .get_object(&GetObjectRequest {
            bucket: bucket.to_string(),
            object: "a/one.txt".to_string(),
            ..Default::default()
        })
        .await;
    assert!(err.is_err(), "deleted object should be gone");
}

#[tokio::test]
async fn gcs_client_roundtrip_memstore() {
    let srv = start(Arc::new(MemStore::new())).await;
    roundtrip(srv.endpoint()).await;
}

#[tokio::test]
async fn gcs_client_roundtrip_filestore() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(Arc::new(FileStore::new(dir.path()))).await;
    roundtrip(srv.endpoint()).await;
}

/// The versions of an object in a bucket that keeps them, read and deleted
/// by generation, as the runtime does for a `version`.
async fn versions(store: Arc<dyn Store>) {
    let bucket = "versioned";
    store.set_versioning(bucket, true).await.unwrap();
    let srv = start(store).await;
    let client = make_client(srv.endpoint());

    let mut generations = Vec::new();
    for body in ["first", "second"] {
        let uploaded = client
            .upload_object(
                &UploadObjectRequest {
                    bucket: bucket.to_string(),
                    ..Default::default()
                },
                body.as_bytes().to_vec(),
                &UploadType::Simple(Media::new("doc.txt")),
            )
            .await
            .expect("upload");
        generations.push(uploaded.generation);
    }
    let get = |generation| GetObjectRequest {
        bucket: bucket.to_string(),
        object: "doc.txt".to_string(),
        generation,
        ..Default::default()
    };
    let download = |generation| {
        let (client, request) = (&client, get(generation));
        async move { client.download_object(&request, &Range::default()).await }
    };
    assert_eq!(download(None).await.unwrap(), b"second");
    assert_eq!(download(Some(generations[0])).await.unwrap(), b"first");
    let old = client.get_object(&get(Some(generations[0]))).await.unwrap();
    assert_eq!(old.generation, generations[0]);
    assert!(old.time_deleted.is_some());

    client
        .delete_object(&DeleteObjectRequest {
            bucket: bucket.to_string(),
            object: "doc.txt".to_string(),
            generation: Some(generations[0]),
            ..Default::default()
        })
        .await
        .expect("delete a generation");
    assert!(download(Some(generations[0])).await.is_err());
    assert_eq!(download(None).await.unwrap(), b"second");
}

#[tokio::test]
async fn gcs_client_versions_memstore() {
    versions(Arc::new(MemStore::new())).await;
}

#[tokio::test]
async fn gcs_client_versions_filestore() {
    let dir = tempfile::tempdir().unwrap();
    versions(Arc::new(FileStore::new(dir.path()))).await;
}

// The same throwaway key as the CLI; reversed to avoid secret-scanner noise.
const LOCAL_KEY: &str = include_str!("fixtures/local-signing-key.reversed");

async fn signed_upload_roundtrip(store: Arc<dyn Store>) {
    use gcloud_storage::sign::{SignBy, SignedURLMethod, SignedURLOptions};
    use std::time::{Duration, SystemTime};
    let server = start(store).await;
    let endpoint = server.endpoint();
    let client = make_client(endpoint.clone());
    let http = reqwest::Client::new();
    let bucket = "signed-bucket";
    let key = "nested/a space+?#é.txt";
    // A checkout with CRLF line ends would put `\n\r` in the PEM: undo it
    // before reversing.
    let pem: String = LOCAL_KEY.replace("\r\n", "\n").chars().rev().collect();
    let sign = |method, start_time| {
        let (client, pem, endpoint) = (&client, pem.clone(), &endpoint);
        async move {
            let url = client
                .signed_url(
                    bucket,
                    key,
                    Some("dummy-sa@encore.local".into()),
                    Some(SignBy::PrivateKey(pem.into_bytes())),
                    SignedURLOptions {
                        method,
                        start_time,
                        expires: Duration::from_secs(60),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            // The runtime replaces the authority with local_sign.base_url,
            // retaining the signed path and query byte-for-byte.
            let url = reqwest::Url::parse(&url).unwrap();
            format!("{endpoint}/objects{}?{}", url.path(), url.query().unwrap())
        }
    };
    let upload = sign(SignedURLMethod::PUT, None).await;
    let download = sign(SignedURLMethod::GET, None).await;
    let public = download.split('?').next().unwrap();
    let preflight = http
        .request(reqwest::Method::OPTIONS, &upload)
        .header("Origin", "http://localhost:3000")
        .header("Access-Control-Request-Method", "PUT")
        .header("Access-Control-Request-Headers", "content-type")
        .send()
        .await
        .unwrap();
    assert!(preflight.status().is_success());
    assert!(
        preflight.headers()["access-control-allow-methods"]
            .to_str()
            .unwrap()
            .contains("PUT")
    );
    assert_eq!(preflight.headers()["access-control-allow-origin"], "*");

    // Bigger than the staging chunk, so the HTTP handler exercises streaming.
    let payload = vec![b'x'; 200_000];
    let response = http
        .put(&upload)
        .header("Content-Type", "text/plain")
        .body(payload.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        reqwest::StatusCode::OK,
        "{}",
        response.text().await.unwrap()
    );
    assert!(response.headers().contains_key("etag"));
    let request = GetObjectRequest {
        bucket: bucket.into(),
        object: key.into(),
        ..Default::default()
    };
    assert_eq!(
        client
            .download_object(&request, &Range::default())
            .await
            .unwrap(),
        payload
    );
    let meta = client.get_object(&request).await.unwrap();
    assert_eq!(meta.content_type.as_deref(), Some("text/plain"));
    for url in [&download, public] {
        let response = http.get(url).send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(response.bytes().await.unwrap().as_ref(), payload);
    }
    let head = http
        .head(sign(SignedURLMethod::HEAD, None).await)
        .send()
        .await
        .unwrap();
    assert_eq!(head.status(), reqwest::StatusCode::OK);
    assert_eq!(head.headers()["content-length"], "200000");
    assert!(head.bytes().await.unwrap().is_empty());
    let range = http
        .get(&download)
        .header("Range", "bytes=2-4")
        .send()
        .await
        .unwrap();
    assert_eq!(range.status(), reqwest::StatusCode::PARTIAL_CONTENT);
    assert_eq!(range.bytes().await.unwrap().as_ref(), b"xxx");

    // Unsigned and expired PUTs must not replace an existing object.
    let expired = sign(
        SignedURLMethod::PUT,
        Some(SystemTime::now() - Duration::from_secs(3600)),
    )
    .await;
    for url in [
        public.to_owned(),
        expired,
        format!("{public}?X-Goog-Signature=malformed"),
    ] {
        let response = http.put(url).body("bad").send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        assert_eq!(response.headers()["access-control-allow-origin"], "*");
    }
    // A literal percent escape must be decoded only once by the public route.
    // Construct this path explicitly: the GCS client's signer preserves literal
    // percent escapes in input keys instead of escaping the percent sign.
    let encoded = format!(
        "{endpoint}/objects/{bucket}/literal%252F.txt?{}",
        upload.split_once('?').unwrap().1
    );
    assert_eq!(
        http.put(&encoded)
            .body("literal percent")
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::OK
    );
    assert_eq!(
        client
            .download_object(
                &GetObjectRequest {
                    bucket: bucket.into(),
                    object: "literal%2F.txt".into(),
                    ..Default::default()
                },
                &Range::default()
            )
            .await
            .unwrap(),
        b"literal percent"
    );

    let expired = sign(
        SignedURLMethod::GET,
        Some(SystemTime::now() - Duration::from_secs(3600)),
    )
    .await;
    assert_eq!(
        http.get(expired).send().await.unwrap().status(),
        reqwest::StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client
            .download_object(&request, &Range::default())
            .await
            .unwrap(),
        payload
    );

    let response = http
        .put(format!("{upload}&ifGenerationMatch=0"))
        .body("overwrite")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::PRECONDITION_FAILED);
    assert_eq!(
        http.delete(public).send().await.unwrap().status(),
        reqwest::StatusCode::METHOD_NOT_ALLOWED
    );
    assert_eq!(
        http.get(format!("{endpoint}/objects/{bucket}/missing"))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn signed_upload_memstore() {
    signed_upload_roundtrip(Arc::new(MemStore::new())).await;
}

#[tokio::test]
async fn signed_upload_filestore() {
    let dir = tempfile::tempdir().unwrap();
    signed_upload_roundtrip(Arc::new(FileStore::new(dir.path()))).await;
}
