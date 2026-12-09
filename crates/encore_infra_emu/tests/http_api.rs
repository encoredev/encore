//! Raw-HTTP integration tests driving the emulator over reqwest, against both
//! the in-memory and on-disk backends (port of the behaviors in
//! `gcsemu_test.go` / `raw_http_test.go`).

use std::sync::Arc;

use encore_infra_emu::gcs::{FileStore, MemStore, Options, Server, Store};
use reqwest::StatusCode;
use serde_json::{Value, json};

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

async fn start(store: Arc<dyn Store>) -> Server {
    Server::start(Options {
        store: Some(store),
        ..Default::default()
    })
    .await
    .unwrap()
}

fn enc(name: &str) -> String {
    name.replace('/', "%2F")
}

/// Runs the full happy-path flow against the given endpoint.
async fn full_flow(ep: &str) {
    let c = client();

    // Create a bucket.
    let resp = c
        .post(format!("{ep}/storage/v1/b"))
        .json(&json!({"name": "b1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["name"], "b1");

    // Bucket metadata.
    let resp = c.get(format!("{ep}/storage/v1/b/b1")).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["name"], "b1");
    assert_eq!(body["kind"], "storage#bucket");

    // Simple (media) upload.
    let resp = c
        .post(format!("{ep}/storage/v1/b/b1/o"))
        .query(&[("uploadType", "media"), ("name", "foo/bar.txt")])
        .header("Content-Type", "text/plain")
        .body("hello")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers().contains_key("x-goog-generation"));
    let obj: Value = resp.json().await.unwrap();
    assert_eq!(obj["name"], "foo/bar.txt");
    assert_eq!(obj["bucket"], "b1");
    assert_eq!(obj["size"], "5"); // GCS encodes ints as strings
    assert_eq!(obj["contentType"], "text/plain");
    assert_eq!(obj["metageneration"], "1");
    let gen1 = obj["generation"].as_str().unwrap().to_string();
    assert!(!gen1.is_empty() && gen1 != "0");
    // md5 of "hello"
    assert_eq!(obj["md5Hash"], "XUFAKrxLKna5cZ2REBfFkg==");

    // Download via alt=media.
    let resp = c
        .get(format!("{ep}/storage/v1/b/b1/o/{}", enc("foo/bar.txt")))
        .query(&[("alt", "media")])
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["Content-Type"], "text/plain");
    assert_eq!(resp.text().await.unwrap(), "hello");

    // Download via the public path.
    let resp = c.get(format!("{ep}/b1/foo/bar.txt")).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.text().await.unwrap(), "hello");

    // Object metadata (alt=json default).
    let resp = c
        .get(format!("{ep}/storage/v1/b/b1/o/{}", enc("foo/bar.txt")))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let obj: Value = resp.json().await.unwrap();
    assert_eq!(obj["name"], "foo/bar.txt");
    assert!(
        obj["selfLink"]
            .as_str()
            .unwrap()
            .contains("b1/o/foo/bar.txt")
    );

    // Overwrite -> new generation, metageneration resets to 1.
    let resp = c
        .post(format!("{ep}/storage/v1/b/b1/o"))
        .query(&[("uploadType", "media"), ("name", "foo/bar.txt")])
        .header("Content-Type", "text/plain")
        .body("hello world")
        .send()
        .await
        .unwrap();
    let obj: Value = resp.json().await.unwrap();
    let gen2 = obj["generation"].as_str().unwrap().to_string();
    assert_ne!(gen1, gen2, "generation should change on overwrite");
    assert_eq!(obj["size"], "11");

    // PATCH metadata -> metageneration increments.
    let resp = c
        .patch(format!("{ep}/storage/v1/b/b1/o/{}", enc("foo/bar.txt")))
        .header("Content-Type", "application/json")
        .body(json!({"metadata": {"color": "blue"}}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let obj: Value = resp.json().await.unwrap();
    assert_eq!(obj["metageneration"], "2");
    assert_eq!(obj["metadata"]["color"], "blue");

    // Conditional: ifGenerationMatch=0 on an existing object -> 412.
    let resp = c
        .post(format!("{ep}/storage/v1/b/b1/o"))
        .query(&[
            ("uploadType", "media"),
            ("name", "foo/bar.txt"),
            ("ifGenerationMatch", "0"),
        ])
        .header("Content-Type", "text/plain")
        .body("nope")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);

    // Upload a few more for listing.
    for name in ["foo/a.txt", "foo/sub/b.txt", "other.txt"] {
        c.post(format!("{ep}/storage/v1/b/b1/o"))
            .query(&[("uploadType", "media"), ("name", name)])
            .header("Content-Type", "text/plain")
            .body("x")
            .send()
            .await
            .unwrap();
    }

    // List with prefix.
    let resp = c
        .get(format!("{ep}/storage/v1/b/b1/o"))
        .query(&[("prefix", "foo/")])
        .send()
        .await
        .unwrap();
    let body: Value = resp.json().await.unwrap();
    let names: Vec<&str> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["foo/a.txt", "foo/bar.txt", "foo/sub/b.txt"]);

    // List with prefix + delimiter -> groups "foo/sub/" as a prefix.
    let resp = c
        .get(format!("{ep}/storage/v1/b/b1/o"))
        .query(&[("prefix", "foo/"), ("delimiter", "/")])
        .send()
        .await
        .unwrap();
    let body: Value = resp.json().await.unwrap();
    let names: Vec<&str> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["foo/a.txt", "foo/bar.txt"]);
    let prefixes: Vec<&str> = body["prefixes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p.as_str().unwrap())
        .collect();
    assert_eq!(prefixes, vec!["foo/sub/"]);

    // Pagination: maxResults=1 yields a nextPageToken.
    let resp = c
        .get(format!("{ep}/storage/v1/b/b1/o"))
        .query(&[("prefix", "foo/"), ("maxResults", "1")])
        .send()
        .await
        .unwrap();
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["items"].as_array().unwrap().len(), 1);
    let token = body["nextPageToken"].as_str().unwrap().to_string();
    assert!(!token.is_empty());
    let resp = c
        .get(format!("{ep}/storage/v1/b/b1/o"))
        .query(&[("prefix", "foo/"), ("pageToken", token.as_str())])
        .send()
        .await
        .unwrap();
    let body: Value = resp.json().await.unwrap();
    let names: Vec<&str> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["foo/bar.txt", "foo/sub/b.txt"]);

    // Copy via rewrite.
    let resp = c
        .post(format!(
            "{ep}/storage/v1/b/b1/o/{}/rewriteTo/b/b1/o/{}",
            enc("other.txt"),
            enc("copy.txt")
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["kind"], "storage#rewriteResponse");
    assert_eq!(body["done"], true);
    assert_eq!(body["resource"]["name"], "copy.txt");

    // Compose two objects.
    let resp = c
        .post(format!(
            "{ep}/storage/v1/b/b1/o/{}/compose",
            enc("composed.txt")
        ))
        .header("Content-Type", "application/json")
        .body(
            json!({
                "sourceObjects": [{"name": "other.txt"}, {"name": "copy.txt"}],
                "destination": {"contentType": "text/plain"}
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["name"], "composed.txt");
    // composite objects have no md5
    assert!(body.get("md5Hash").is_none() || body["md5Hash"] == "");
    let resp = c
        .get(format!("{ep}/storage/v1/b/b1/o/{}", enc("composed.txt")))
        .query(&[("alt", "media")])
        .send()
        .await
        .unwrap();
    assert_eq!(resp.text().await.unwrap(), "xx"); // "x" + "x"

    // Delete -> 204, then 404.
    let resp = c
        .delete(format!("{ep}/storage/v1/b/b1/o/{}", enc("other.txt")))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let resp = c
        .get(format!("{ep}/storage/v1/b/b1/o/{}", enc("other.txt")))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn full_flow_memstore() {
    let srv = start(Arc::new(MemStore::new())).await;
    full_flow(&srv.endpoint()).await;
}

#[tokio::test]
async fn full_flow_filestore() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(Arc::new(FileStore::new(dir.path()))).await;
    full_flow(&srv.endpoint()).await;
}

#[tokio::test]
async fn multipart_upload() {
    let srv = start(Arc::new(MemStore::new())).await;
    let ep = srv.endpoint();
    let c = client();

    let boundary = "BOUNDARY";
    let body = format!(
        "--{b}\r\nContent-Type: application/json\r\n\r\n{meta}\r\n--{b}\r\nContent-Type: text/plain\r\n\r\n{data}\r\n--{b}--\r\n",
        b = boundary,
        meta = json!({"name": "mp.txt", "contentType": "text/plain"}),
        data = "multipart-body"
    );
    let resp = c
        .post(format!("{ep}/storage/v1/b/b1/o"))
        .query(&[("uploadType", "multipart")])
        .header(
            "Content-Type",
            format!("multipart/related; boundary={boundary}"),
        )
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let obj: Value = resp.json().await.unwrap();
    assert_eq!(obj["name"], "mp.txt");
    assert_eq!(obj["size"], "14");

    let resp = c
        .get(format!("{ep}/storage/v1/b/b1/o/mp.txt"))
        .query(&[("alt", "media")])
        .send()
        .await
        .unwrap();
    assert_eq!(resp.text().await.unwrap(), "multipart-body");
}

#[tokio::test]
async fn resumable_upload() {
    let srv = start(Arc::new(MemStore::new())).await;
    let ep = srv.endpoint();
    let c = client();

    // Initiate.
    let resp = c
        .post(format!("{ep}/storage/v1/b/b1/o"))
        .query(&[("uploadType", "resumable")])
        .header("Content-Type", "application/json")
        .body(json!({"name": "big.txt", "contentType": "application/octet-stream"}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let location = resp.headers()["Location"].to_str().unwrap().to_string();

    // First chunk (not final): bytes 0-4 of 10.
    let resp = c
        .put(&location)
        .header("Content-Range", "bytes 0-4/10")
        .body("01234")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(resp.headers()["Range"], "bytes=0-4");

    // Final chunk: bytes 5-9 of 10.
    let resp = c
        .put(&location)
        .header("Content-Range", "bytes 5-9/10")
        .body("56789")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let obj: Value = resp.json().await.unwrap();
    assert_eq!(obj["name"], "big.txt");
    assert_eq!(obj["size"], "10");

    let resp = c
        .get(format!("{ep}/storage/v1/b/b1/o/big.txt"))
        .query(&[("alt", "media")])
        .send()
        .await
        .unwrap();
    assert_eq!(resp.text().await.unwrap(), "0123456789");
}

#[tokio::test]
async fn batch_get_metadata() {
    let srv = start(Arc::new(MemStore::new())).await;
    let ep = srv.endpoint();
    let c = client();

    // Seed two objects.
    for (name, body) in [("obj1.txt", "A"), ("obj2.txt", "BB")] {
        c.post(format!("{ep}/storage/v1/b/b1/o"))
            .query(&[("uploadType", "media"), ("name", name)])
            .header("Content-Type", "text/plain")
            .body(body)
            .send()
            .await
            .unwrap();
    }

    // Build a multipart/mixed batch of two GET-metadata sub-requests.
    let boundary = "batch_BOUNDARY";
    let sub = |id: &str, path: &str| {
        format!(
            "--{boundary}\r\nContent-Type: application/http\r\nContent-ID: <{id}>\r\n\r\nGET {path} HTTP/1.1\r\n\r\n\r\n"
        )
    };
    let body = format!(
        "{}{}--{boundary}--\r\n",
        sub("r1", "/storage/v1/b/b1/o/obj1.txt"),
        sub("r2", "/storage/v1/b/b1/o/obj2.txt"),
    );

    let resp = c
        .post(format!("{ep}/batch/storage/v1"))
        .header(
            "Content-Type",
            format!("multipart/mixed; boundary={boundary}"),
        )
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let ct = resp.headers()["Content-Type"].to_str().unwrap().to_string();
    assert!(ct.starts_with("multipart/mixed"));
    let text = resp.text().await.unwrap();
    // Both sub-responses succeeded and carried the object metadata back.
    assert!(text.contains("200 OK"), "body: {text}");
    assert!(text.contains("obj1.txt"), "body: {text}");
    assert!(text.contains("obj2.txt"), "body: {text}");
    assert!(
        text.contains("response-"),
        "expected response Content-IDs: {text}"
    );
}

/// Exercises `Range` request handling on both download paths.
async fn range_reads(ep: &str) {
    let c = client();
    let body = "0123456789";

    c.post(format!("{ep}/storage/v1/b"))
        .json(&json!({"name": "rb"}))
        .send()
        .await
        .unwrap();
    let resp = c
        .post(format!("{ep}/storage/v1/b/rb/o"))
        .query(&[("uploadType", "media"), ("name", "nums.txt")])
        .header("Content-Type", "text/plain")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let media = format!("{ep}/storage/v1/b/rb/o/{}", enc("nums.txt"));
    let public = format!("{ep}/rb/nums.txt");

    // A whole-object download still advertises range support.
    let resp = c
        .get(&media)
        .query(&[("alt", "media")])
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["Accept-Ranges"], "bytes");
    assert!(!resp.headers().contains_key("Content-Range"));
    assert_eq!(resp.text().await.unwrap(), body);

    // Bounded, open-ended and suffix ranges, on both download paths.
    for base in [&media, &public] {
        let alt: &[(&str, &str)] = if base == &media {
            &[("alt", "media")]
        } else {
            &[]
        };

        for (header, want, want_content_range) in [
            ("bytes=0-3", "0123", "bytes 0-3/10"),
            ("bytes=4-6", "456", "bytes 4-6/10"),
            ("bytes=7-", "789", "bytes 7-9/10"),
            ("bytes=-3", "789", "bytes 7-9/10"),
            ("bytes=9-9", "9", "bytes 9-9/10"),
            // A `last` beyond the end is clamped rather than rejected.
            ("bytes=8-99", "89", "bytes 8-9/10"),
        ] {
            let resp = c
                .get(base)
                .query(alt)
                .header("Range", header)
                .send()
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::PARTIAL_CONTENT,
                "range {header} on {base}"
            );
            assert_eq!(resp.headers()["Content-Range"], want_content_range);
            assert_eq!(resp.headers()["Content-Length"], want.len().to_string());
            assert_eq!(resp.text().await.unwrap(), want, "range {header}");
        }

        // A range starting past the end is unsatisfiable.
        let resp = c
            .get(base)
            .query(alt)
            .header("Range", "bytes=10-20")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(resp.headers()["Content-Range"], "bytes */10");
        let err: Value = resp.json().await.unwrap();
        assert_eq!(err["error"]["code"], 416);

        // Unsupported and malformed ranges fall back to the whole object,
        // which is always a valid response.
        for header in ["bytes=0-2,5-7", "items=0-2", "garbage"] {
            let resp = c
                .get(base)
                .query(alt)
                .header("Range", header)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "range {header}");
            assert_eq!(resp.text().await.unwrap(), body, "range {header}");
        }
    }
}

#[tokio::test]
async fn range_reads_memstore() {
    let srv = start(Arc::new(MemStore::new())).await;
    range_reads(&srv.endpoint()).await;
}

#[tokio::test]
async fn range_reads_filestore() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(Arc::new(FileStore::new(dir.path()))).await;
    range_reads(&srv.endpoint()).await;
}

#[tokio::test]
async fn not_found_and_bad_requests() {
    let srv = start(Arc::new(MemStore::new())).await;
    let ep = srv.endpoint();
    let c = client();

    // Missing object metadata -> 404 with a GCS error envelope.
    let resp = c
        .get(format!("{ep}/storage/v1/b/nope/o/missing.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], 404);

    // Unrecognized path -> 400.
    let resp = c.get(format!("{ep}/")).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

async fn upload(c: &reqwest::Client, ep: &str, bucket: &str, name: &str, body: &str) -> String {
    let resp = c
        .post(format!("{ep}/storage/v1/b/{bucket}/o"))
        .query(&[("uploadType", "media"), ("name", name)])
        .header("Content-Type", "text/plain")
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let obj: Value = resp.json().await.unwrap();
    obj["generation"].as_str().unwrap().to_string()
}

async fn download(
    c: &reqwest::Client,
    ep: &str,
    name: &str,
    generation: Option<&str>,
) -> (StatusCode, String) {
    let mut query = vec![("alt", "media")];
    if let Some(generation) = generation {
        query.push(("generation", generation));
    }
    let resp = c
        .get(format!("{ep}/storage/v1/b/v/o/{}", enc(name)))
        .query(&query)
        .send()
        .await
        .unwrap();
    (resp.status(), resp.text().await.unwrap())
}

async fn list_versions(
    c: &reqwest::Client,
    ep: &str,
    page_size: Option<&str>,
) -> Vec<(String, String, bool)> {
    let mut items = Vec::new();
    let mut token = String::new();
    loop {
        let mut query = vec![("versions", "true")];
        if let Some(size) = page_size {
            query.push(("maxResults", size));
        }
        if !token.is_empty() {
            query.push(("pageToken", &token));
        }
        let resp = c
            .get(format!("{ep}/storage/v1/b/v/o"))
            .query(&query)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = resp.json().await.unwrap();
        for item in body["items"].as_array().into_iter().flatten() {
            items.push((
                item["name"].as_str().unwrap().to_string(),
                item["generation"].as_str().unwrap().to_string(),
                item.get("timeDeleted").is_some(),
            ));
        }
        match body["nextPageToken"].as_str() {
            Some(next) => token = next.to_string(),
            None => return items,
        }
    }
}

/// Object versioning, as the JSON API has it.
async fn versioning(ep: &str) {
    let c = client();

    let resp = c
        .post(format!("{ep}/storage/v1/b"))
        .json(&json!({"name": "v", "versioning": {"enabled": true}}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bucket: Value = c
        .get(format!("{ep}/storage/v1/b/v"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(bucket["versioning"]["enabled"], true);

    let gen1 = upload(&c, ep, "v", "a/x.txt", "one").await;
    let gen2 = upload(&c, ep, "v", "a/x.txt", "two").await;
    upload(&c, ep, "v", "b.txt", "b").await;
    assert_eq!(download(&c, ep, "a/x.txt", None).await.1, "two");
    assert_eq!(download(&c, ep, "a/x.txt", Some(&gen1)).await.1, "one");
    assert_eq!(download(&c, ep, "a/x.txt", Some(&gen2)).await.1, "two");
    assert_eq!(
        download(&c, ep, "a/x.txt", Some("12345")).await.0,
        StatusCode::NOT_FOUND
    );
    let resp = c
        .get(format!("{ep}/storage/v1/b/v/o/{}", enc("a/x.txt")))
        .query(&[("generation", "not-a-number")])
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // The metadata of a noncurrent version says when it stopped being live.
    let old: Value = c
        .get(format!("{ep}/storage/v1/b/v/o/{}", enc("a/x.txt")))
        .query(&[("generation", gen1.as_str())])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(old["generation"], gen1.as_str());
    assert!(old["timeDeleted"].is_string());

    // A plain listing has the live objects; one of versions, all of them, a
    // name's in order of generation, the same whatever the page size.
    let resp = c
        .get(format!("{ep}/storage/v1/b/v/o"))
        .send()
        .await
        .unwrap();
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["items"].as_array().unwrap().len(), 2);
    let all = vec![
        ("a/x.txt".to_string(), gen1.clone(), true),
        ("a/x.txt".to_string(), gen2.clone(), false),
        (
            "b.txt".to_string(),
            list_versions(&c, ep, None).await[2].1.clone(),
            false,
        ),
    ];
    assert_eq!(list_versions(&c, ep, None).await, all);
    assert_eq!(list_versions(&c, ep, Some("1")).await, all);

    // A delete keeps the live one; a delete of a generation is for good.
    let resp = c
        .delete(format!("{ep}/storage/v1/b/v/o/{}", enc("a/x.txt")))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        download(&c, ep, "a/x.txt", None).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(download(&c, ep, "a/x.txt", Some(&gen2)).await.1, "two");
    let resp = c
        .delete(format!("{ep}/storage/v1/b/v/o/{}", enc("a/x.txt")))
        .query(&[("generation", gen2.as_str())])
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        download(&c, ep, "a/x.txt", Some(&gen2)).await.0,
        StatusCode::NOT_FOUND
    );

    // Restored by copying a noncurrent version over the name.
    let resp = c
        .post(format!(
            "{ep}/storage/v1/b/v/o/{}/rewriteTo/b/v/o/{}",
            enc("a/x.txt"),
            enc("a/x.txt")
        ))
        .query(&[("sourceGeneration", gen1.as_str())])
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let rewritten: Value = resp.json().await.unwrap();
    assert_ne!(rewritten["resource"]["generation"], gen1.as_str());
    assert_eq!(download(&c, ep, "a/x.txt", None).await.1, "one");

    // Turned off by a patch: an overwrite is no longer kept.
    let resp = c
        .patch(format!("{ep}/storage/v1/b/v"))
        .json(&json!({"versioning": {"enabled": false}}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bucket: Value = resp.json().await.unwrap();
    assert_eq!(bucket["versioning"]["enabled"], false);
    let before = list_versions(&c, ep, None).await.len();
    upload(&c, ep, "v", "b.txt", "b2").await;
    assert_eq!(list_versions(&c, ep, None).await.len(), before);
    let resp = c
        .patch(format!("{ep}/storage/v1/b/missing"))
        .json(&json!({"versioning": {"enabled": true}}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn versioning_memstore() {
    let server = start(Arc::new(MemStore::new())).await;
    versioning(&server.endpoint()).await;
}

#[tokio::test]
async fn versioning_filestore() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(Arc::new(FileStore::new(dir.path()))).await;
    versioning(&server.endpoint()).await;
}

/// An object larger than the chunks it is streamed in, read whole and in
/// part.
#[tokio::test]
async fn large_objects_stream() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(Arc::new(FileStore::new(dir.path()))).await;
    let ep = server.endpoint();
    let c = client();
    let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let resp = c
        .post(format!("{ep}/storage/v1/b/big/o"))
        .query(&[("uploadType", "media"), ("name", "blob")])
        .body(data.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = c
        .get(format!("{ep}/storage/v1/b/big/o/blob"))
        .query(&[("alt", "media")])
        .send()
        .await
        .unwrap();
    assert_eq!(resp.headers()["Content-Length"], "300000");
    assert_eq!(resp.bytes().await.unwrap(), data);

    let resp = c
        .get(format!("{ep}/storage/v1/b/big/o/blob"))
        .query(&[("alt", "media")])
        .header("Range", "bytes=65530-200009")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(resp.headers()["Content-Range"], "bytes 65530-200009/300000");
    assert_eq!(resp.bytes().await.unwrap(), data[65530..=200009]);
}

/// Files under the emulator's staging directory, where uploads arrive.
fn staged_files(root: &std::path::Path) -> Vec<std::fs::Metadata> {
    std::fs::read_dir(root.join(".emustaging"))
        .map(|entries| entries.filter_map(|e| e.ok()?.metadata().ok()).collect())
        .unwrap_or_default()
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..200 {
        if done() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("timed out waiting until {what}");
}

/// An upload is written to disk as it arrives, before its request ends, and
/// one that is cut off leaves nothing behind.
#[tokio::test]
async fn uploads_are_written_as_they_arrive() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(Arc::new(FileStore::new(dir.path()))).await;
    let ep = server.endpoint();

    for cut_off in [false, true] {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(1);
        let body = reqwest::Body::wrap_stream(tokio_stream::wrappers::ReceiverStream::new(rx));
        let request = client()
            .post(format!("{ep}/storage/v1/b/up/o"))
            .query(&[("uploadType", "media"), ("name", "streamed")])
            .body(body)
            .send();
        let request = tokio::spawn(request);

        tx.send(Ok(vec![1; 100_000])).await.unwrap();
        until("the first chunk is on disk", || {
            staged_files(dir.path()).iter().any(|m| m.len() == 100_000)
        })
        .await;
        if cut_off {
            tx.send(Err(std::io::Error::other("cut off")))
                .await
                .unwrap();
            drop(tx);
            assert!(request.await.unwrap().is_err());
            until("the cut-off upload is removed", || {
                staged_files(dir.path()).is_empty()
            })
            .await;
            continue;
        }
        tx.send(Ok(vec![2; 50_000])).await.unwrap();
        drop(tx);
        let resp = request.await.unwrap().unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let obj: Value = resp.json().await.unwrap();
        assert_eq!(obj["size"], "150000");
        // Moved into place, not copied.
        assert!(staged_files(dir.path()).is_empty());
        let got = client()
            .get(format!("{ep}/storage/v1/b/up/o/streamed"))
            .query(&[("alt", "media")])
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(got.len(), 150_000);
        assert!(got[..100_000].iter().all(|&b| b == 1));
        assert!(got[100_000..].iter().all(|&b| b == 2));
    }
    // The object written before is still the one there.
    let resp = client()
        .get(format!("{ep}/storage/v1/b/up/o/streamed"))
        .send()
        .await
        .unwrap();
    let obj: Value = resp.json().await.unwrap();
    assert_eq!(obj["size"], "150000");
}

/// A body sent gzipped is stored gunzipped, as it arrives.
#[tokio::test]
async fn gzipped_uploads_are_gunzipped() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let server = start(Arc::new(FileStore::new(dir.path()))).await;
    let ep = server.endpoint();
    let data: Vec<u8> = (0..200_000u32).map(|i| (i % 97) as u8).collect();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&data).unwrap();
    let gzipped = gz.finish().unwrap();

    let resp = client()
        .post(format!("{ep}/storage/v1/b/gz/o"))
        .query(&[("uploadType", "media"), ("name", "plain")])
        .header("Content-Encoding", "gzip")
        .body(gzipped)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let got = client()
        .get(format!("{ep}/storage/v1/b/gz/o/plain"))
        .query(&[("alt", "media")])
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(got, data);

    let resp = client()
        .post(format!("{ep}/storage/v1/b/gz/o"))
        .query(&[("uploadType", "media"), ("name", "broken")])
        .header("Content-Encoding", "gzip")
        .body("not gzip at all")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

/// A chunk sent again replaces what it covered; one whose length is not
/// what its range says is refused and taken back.
#[tokio::test]
async fn resumable_chunks_can_be_sent_again() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(Arc::new(FileStore::new(dir.path()))).await;
    let ep = server.endpoint();
    let c = client();
    let resp = c
        .post(format!("{ep}/storage/v1/b/r/o"))
        .query(&[("uploadType", "resumable")])
        .json(&json!({"name": "obj", "contentType": "text/plain"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let location = resp.headers()["Location"].to_str().unwrap().to_string();
    let put = |range: &'static str, body: &'static str| {
        c.put(&location)
            .header("Content-Range", range)
            .body(body)
            .send()
    };

    let resp = put("bytes 0-4/*", "hellX").await.unwrap();
    assert_eq!(resp.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(resp.headers()["Range"], "bytes=0-4");
    // Sent again, corrected.
    let resp = put("bytes 0-4/*", "hello").await.unwrap();
    assert_eq!(resp.headers()["Range"], "bytes=0-4");
    // Shorter than it says: refused, and nothing of it kept.
    let resp = put("bytes 5-10/11", " wor").await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let resp = put("bytes 5-10/11", " world").await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let obj: Value = resp.json().await.unwrap();
    assert_eq!(obj["size"], "11");
    // md5("hello world"), worked out again after the chunks taken back.
    assert_eq!(obj["md5Hash"], "XrY7u+Ae7tCTyyK7j1rNww==");
    let got = c
        .get(format!("{ep}/storage/v1/b/r/o/obj"))
        .query(&[("alt", "media")])
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(got, "hello world");
    assert!(staged_files(dir.path()).is_empty());
}

/// Each generation is created when it is written, and keeps that time.
#[tokio::test]
async fn each_generation_has_its_own_creation_time() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(Arc::new(FileStore::new(dir.path()))).await;
    let ep = server.endpoint();
    let c = client();
    c.post(format!("{ep}/storage/v1/b"))
        .json(&json!({"name": "v", "versioning": {"enabled": true}}))
        .send()
        .await
        .unwrap();
    let meta = |generation: Option<String>| {
        let mut req = c.get(format!("{ep}/storage/v1/b/v/o/x"));
        if let Some(generation) = generation {
            req = req.query(&[("generation", generation)]);
        }
        async move { req.send().await.unwrap().json::<Value>().await.unwrap() }
    };
    let gen1 = upload(&c, &ep, "v", "x", "one").await;
    let first = meta(None).await["timeCreated"]
        .as_str()
        .unwrap()
        .to_string();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    upload(&c, &ep, "v", "x", "two").await;
    let second = meta(None).await;
    let second_created = second["timeCreated"].as_str().unwrap();
    assert!(
        second_created > first.as_str(),
        "{second_created} <= {first}"
    );
    assert_eq!(second["timeCreated"], second["updated"]);
    assert_eq!(meta(Some(gen1)).await["timeCreated"], first.as_str());
}

/// A chunk sent again that fails part way leaves what had arrived before it,
/// and an upload that cannot be added ends its session.
#[tokio::test]
async fn failed_resumable_chunks_keep_what_had_arrived() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(Arc::new(FileStore::new(dir.path()))).await;
    let ep = server.endpoint();
    let c = client();
    let begin = |name: &'static str, query: &'static [(&'static str, &'static str)]| {
        let c = &c;
        let ep = &ep;
        async move {
            let resp = c
                .post(format!("{ep}/storage/v1/b/r/o"))
                .query(&[("uploadType", "resumable")])
                .query(query)
                .json(&json!({ "name": name }))
                .send()
                .await
                .unwrap();
            resp.headers()["Location"].to_str().unwrap().to_string()
        }
    };
    let put = |location: &str, range: &'static str, body: &'static str| {
        c.put(location)
            .header("Content-Range", range)
            .body(body)
            .send()
    };

    let location = begin("obj", &[]).await;
    put(&location, "bytes 0-9/*", "0123456789").await.unwrap();
    // Sent again over bytes 5-9, but cut short.
    let resp = put(&location, "bytes 5-9/*", "56").await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let resp = put(&location, "bytes 10-14/15", "abcde").await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let got = c
        .get(format!("{ep}/storage/v1/b/r/o/obj"))
        .query(&[("alt", "media")])
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(got, "0123456789abcde");

    // Refused by its precondition: the session is over, not left empty.
    let location = begin("obj", &[("ifGenerationMatch", "0")]).await;
    let resp = put(&location, "bytes 0-2/3", "new").await.unwrap();
    assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);
    let resp = put(&location, "bytes 0-2/3", "new").await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert!(staged_files(dir.path()).is_empty());
}

/// Every page of a listing with a delimiter, a page at a time.
async fn pages(c: &reqwest::Client, ep: &str, bucket: &str, versions: bool) -> Vec<Vec<String>> {
    let mut pages = Vec::new();
    let mut token = String::new();
    loop {
        let mut query = vec![("delimiter", "/"), ("maxResults", "1")];
        if versions {
            query.push(("versions", "true"));
        }
        if !token.is_empty() {
            query.push(("pageToken", &token));
        }
        let body: Value = c
            .get(format!("{ep}/storage/v1/b/{bucket}/o"))
            .query(&query)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let mut page: Vec<String> = Vec::new();
        for p in body["prefixes"].as_array().into_iter().flatten() {
            page.push(p.as_str().unwrap().to_string());
        }
        for item in body["items"].as_array().into_iter().flatten() {
            page.push(item["name"].as_str().unwrap().to_string());
        }
        pages.push(page);
        match body["nextPageToken"].as_str() {
            Some(next) => token = next.to_string(),
            None => return pages,
        }
    }
}

/// A folder takes one place on a page, however many objects (or versions)
/// it holds, and the listing goes on after it.
#[tokio::test]
async fn listings_page_past_folders() {
    let server = start(Arc::new(MemStore::new())).await;
    let ep = server.endpoint();
    let c = client();
    c.post(format!("{ep}/storage/v1/b"))
        .json(&json!({"name": "v", "versioning": {"enabled": true}}))
        .send()
        .await
        .unwrap();
    for bucket in ["p", "v"] {
        for name in ["a/1", "a/2", "a/3", "b", "c/1", "d"] {
            upload(&c, &ep, bucket, name, "x").await;
        }
    }
    // Versions of a folder's object, and of the object after it.
    for _ in 0..3 {
        upload(&c, &ep, "v", "a/2", "y").await;
        upload(&c, &ep, "v", "b", "y").await;
    }

    let expected = vec![vec!["a/"], vec!["b"], vec!["c/"], vec!["d"]];
    assert_eq!(pages(&c, &ep, "p", false).await, expected);
    let versions = pages(&c, &ep, "v", true).await;
    assert_eq!(
        versions,
        [
            vec!["a/"],
            vec!["b"],
            vec!["b"],
            vec!["b"],
            vec!["b"],
            vec!["c/"],
            vec!["d"]
        ]
    );
}
