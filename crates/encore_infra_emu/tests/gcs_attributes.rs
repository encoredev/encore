//! Object attributes, storage classes, rewrites, retention and lifecycle
//! rules, over HTTP, against both the in-memory and on-disk stores.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use encore_infra_emu::gcs::{
    BucketSettings, FileStore, Lifecycle, LifecycleAction, LifecycleCondition, LifecycleRule,
    MemStore, Options, Server, Store,
};
use reqwest::StatusCode;
use serde_json::{Value, json};

async fn start(store: Arc<dyn Store>) -> Server {
    Server::start(Options {
        store: Some(store),
        ..Default::default()
    })
    .await
    .unwrap()
}

/// Runs `check` against a server over each kind of store.
async fn each_store<F, Fut>(check: F)
where
    F: Fn(Server) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    check(start(Arc::new(MemStore::new())).await).await;
    let dir = tempfile::tempdir().unwrap();
    check(start(Arc::new(FileStore::new(dir.path()))).await).await;
}

fn enc(name: &str) -> String {
    name.replace('/', "%2F")
}

fn object_url(ep: &str, bucket: &str, name: &str) -> String {
    format!("{ep}/storage/v1/b/{bucket}/o/{}", enc(name))
}

async fn create_bucket(ep: &str, bucket: Value) {
    let resp = reqwest::Client::new()
        .post(format!("{ep}/storage/v1/b"))
        .json(&bucket)
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "{}",
        resp.text().await.unwrap()
    );
}

/// A multipart upload of `data` with the object resource `meta`.
async fn upload(
    ep: &str,
    bucket: &str,
    meta: Value,
    data: &str,
    query: &[(&str, &str)],
) -> reqwest::Response {
    let body = format!(
        "--B\r\nContent-Type: application/json\r\n\r\n{meta}\r\n--B\r\nContent-Type: text/plain\r\n\r\n{data}\r\n--B--\r\n"
    );
    let mut q = vec![("uploadType", "multipart")];
    q.extend_from_slice(query);
    reqwest::Client::new()
        .post(format!("{ep}/upload/storage/v1/b/{bucket}/o"))
        .query(&q)
        .header("Content-Type", "multipart/related; boundary=B")
        .body(body)
        .send()
        .await
        .unwrap()
}

async fn uploaded(ep: &str, bucket: &str, meta: Value, data: &str) -> Value {
    let resp = upload(ep, bucket, meta, data, &[]).await;
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "{}",
        resp.text().await.unwrap()
    );
    resp.json().await.unwrap()
}

async fn get(ep: &str, bucket: &str, name: &str) -> reqwest::Response {
    reqwest::Client::new()
        .get(object_url(ep, bucket, name))
        .send()
        .await
        .unwrap()
}

async fn patch(
    ep: &str,
    bucket: &str,
    name: &str,
    query: &[(&str, &str)],
    body: Value,
) -> reqwest::Response {
    reqwest::Client::new()
        .patch(object_url(ep, bucket, name))
        .query(query)
        .json(&body)
        .send()
        .await
        .unwrap()
}

async fn rewrite(
    ep: &str,
    src: (&str, &str),
    dst: (&str, &str),
    query: &[(&str, &str)],
    body: Option<Value>,
) -> reqwest::Response {
    let url = format!(
        "{}/rewriteTo/b/{}/o/{}",
        object_url(ep, src.0, src.1),
        dst.0,
        enc(dst.1)
    );
    let req = reqwest::Client::new().post(url).query(query);
    let req = match body {
        Some(body) => req.json(&body),
        None => req.header("Content-Length", "0"),
    };
    req.send().await.unwrap()
}

async fn delete(ep: &str, bucket: &str, name: &str, query: &[(&str, &str)]) -> reqwest::Response {
    reqwest::Client::new()
        .delete(object_url(ep, bucket, name))
        .query(query)
        .send()
        .await
        .unwrap()
}

/// The reason GCS gives for an error response.
async fn reason(resp: reqwest::Response) -> String {
    let body: Value = resp.json().await.unwrap();
    body["error"]["errors"][0]["reason"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

#[tokio::test]
async fn an_upload_keeps_its_attributes_and_class() {
    each_store(|server| async move {
        let ep = server.endpoint();
        create_bucket(&ep, json!({"name": "b", "storageClass": "NEARLINE"})).await;

        let obj = uploaded(
            &ep,
            "b",
            json!({
                "name": "a.txt",
                "contentType": "text/plain",
                "cacheControl": "public, max-age=60",
                "contentDisposition": "attachment; filename=\"a.txt\"",
                "metadata": {"owner": "42"},
                "storageClass": "COLDLINE",
            }),
            "hello",
        )
        .await;
        assert_eq!(obj["cacheControl"], "public, max-age=60");
        assert_eq!(obj["storageClass"], "COLDLINE");

        let got: Value = get(&ep, "b", "a.txt").await.json().await.unwrap();
        assert_eq!(got["contentType"], "text/plain");
        assert_eq!(got["cacheControl"], "public, max-age=60");
        assert_eq!(got["contentDisposition"], "attachment; filename=\"a.txt\"");
        assert_eq!(got["metadata"], json!({"owner": "42"}));
        assert_eq!(got["storageClass"], "COLDLINE");
        assert!(got["timeCreated"].is_string());
        assert!(got["timeStorageClassUpdated"].is_string());

        // Served with its headers.
        let media = reqwest::Client::new()
            .get(object_url(&ep, "b", "a.txt"))
            .query(&[("alt", "media")])
            .send()
            .await
            .unwrap();
        assert_eq!(media.headers()["cache-control"], "public, max-age=60");
        assert_eq!(
            media.headers()["content-disposition"],
            "attachment; filename=\"a.txt\""
        );

        // One that names no class gets the bucket's.
        let obj = uploaded(&ep, "b", json!({"name": "plain.txt"}), "x").await;
        assert_eq!(obj["storageClass"], "NEARLINE");

        // A class that is none is refused.
        let resp = upload(
            &ep,
            "b",
            json!({"name": "c.txt", "storageClass": "WARM"}),
            "x",
            &[],
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // The bucket says its class.
        let bucket: Value = reqwest::get(format!("{ep}/storage/v1/b/b"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(bucket["storageClass"], "NEARLINE");
    })
    .await;
}

#[tokio::test]
async fn an_autoclass_bucket_starts_every_object_in_standard() {
    each_store(|server| async move {
        let ep = server.endpoint();
        create_bucket(&ep, json!({"name": "auto", "autoclass": {"enabled": true}})).await;
        let obj = uploaded(
            &ep,
            "auto",
            json!({"name": "a", "storageClass": "COLDLINE"}),
            "x",
        )
        .await;
        assert_eq!(obj["storageClass"], "STANDARD");
        let bucket: Value = reqwest::get(format!("{ep}/storage/v1/b/auto"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(bucket["autoclass"]["enabled"], true);

        // No transitions in an Autoclass bucket.
        let resp = reqwest::Client::new()
            .patch(format!("{ep}/storage/v1/b/auto"))
            .json(&json!({"lifecycle": {"rule": [{
                "action": {"type": "SetStorageClass", "storageClass": "NEARLINE"},
                "condition": {"age": 30},
            }]}}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    })
    .await;
}

#[tokio::test]
async fn a_patch_sets_clears_and_removes_with_its_preconditions() {
    each_store(|server| async move {
        let ep = server.endpoint();
        create_bucket(&ep, json!({"name": "b"})).await;
        let obj = uploaded(
            &ep,
            "b",
            json!({
                "name": "a",
                "contentType": "text/plain",
                "cacheControl": "no-cache",
                "metadata": {"keep": "1", "drop": "2"},
                "storageClass": "NEARLINE",
            }),
            "x",
        )
        .await;
        let generation = obj["generation"].as_str().unwrap().to_string();

        // A stale metageneration fails.
        let resp = patch(
            &ep,
            "b",
            "a",
            &[("ifMetagenerationMatch", "7")],
            json!({"cacheControl": "x"}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);
        // So does another generation.
        let resp = patch(
            &ep,
            "b",
            "a",
            &[("ifGenerationMatch", "1")],
            json!({"cacheControl": "x"}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);

        let resp = patch(
            &ep,
            "b",
            "a",
            &[
                ("ifMetagenerationMatch", "1"),
                ("ifGenerationMatch", &generation),
            ],
            json!({
                "contentType": null,
                "cacheControl": "private",
                "contentDisposition": "inline",
                "metadata": {"drop": null, "new": "3"},
                // A class takes a rewrite: a patch leaves it.
                "storageClass": "COLDLINE",
                "generation": "1",
            }),
        )
        .await;
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "{}",
            resp.text().await.unwrap()
        );
        let obj: Value = resp.json().await.unwrap();
        assert_eq!(obj["metageneration"], "2");
        assert_eq!(obj["generation"], generation.as_str());
        assert!(obj.get("contentType").is_none_or(|t| t != "text/plain"));
        assert_eq!(obj["cacheControl"], "private");
        assert_eq!(obj["contentDisposition"], "inline");
        assert_eq!(obj["metadata"], json!({"keep": "1", "new": "3"}));
        assert_eq!(obj["storageClass"], "NEARLINE");

        // Null metadata clears all of it.
        let obj: Value = patch(&ep, "b", "a", &[], json!({"metadata": null}))
            .await
            .json()
            .await
            .unwrap();
        assert!(obj.get("metadata").is_none());
        assert_eq!(obj["metageneration"], "3");
    })
    .await;
}

#[tokio::test]
async fn a_rewrite_takes_its_body_as_the_destination_s_attributes() {
    each_store(|server| async move {
        let ep = server.endpoint();
        create_bucket(&ep, json!({"name": "src", "versioning": {"enabled": true}})).await;
        create_bucket(&ep, json!({"name": "dst", "storageClass": "COLDLINE"})).await;
        let first = uploaded(
            &ep,
            "src",
            json!({"name": "a", "contentType": "text/plain", "cacheControl": "no-cache", "metadata": {"k": "v"}, "storageClass": "NEARLINE"}),
            "first",
        )
        .await;
        uploaded(&ep, "src", json!({"name": "a", "contentType": "text/plain"}), "second").await;

        // Without a body: the source's attributes, the destination's class.
        let resp = rewrite(&ep, ("src", "a"), ("dst", "copy"), &[], None).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let done: Value = resp.json().await.unwrap();
        assert_eq!(done["done"], true);
        assert_eq!(done["resource"]["contentType"], "text/plain");
        assert_eq!(done["resource"]["storageClass"], "COLDLINE");

        // An old generation of the source, with a body: exactly the body's.
        let source_generation = first["generation"].as_str().unwrap();
        let resp = rewrite(
            &ep,
            ("src", "a"),
            ("dst", "old"),
            &[("sourceGeneration", source_generation)],
            Some(json!({"cacheControl": "private", "metadata": {"x": "y"}, "storageClass": "NEARLINE"})),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let obj = &resp.json::<Value>().await.unwrap()["resource"];
        assert_eq!(obj["size"], "5");
        assert_eq!(obj["cacheControl"], "private");
        assert_eq!(obj["metadata"], json!({"x": "y"}));
        assert_eq!(obj["storageClass"], "NEARLINE");
        assert!(obj.get("contentType").is_none_or(|t| t != "text/plain"));
        let media = reqwest::Client::new()
            .get(object_url(&ep, "dst", "old"))
            .query(&[("alt", "media")])
            .send()
            .await
            .unwrap();
        assert_eq!(media.text().await.unwrap(), "first");

        // The destination's preconditions.
        let resp = rewrite(&ep, ("src", "a"), ("dst", "old"), &[("ifGenerationMatch", "0")], None).await;
        assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);
        let old: Value = get(&ep, "dst", "old").await.json().await.unwrap();
        let resp = rewrite(
            &ep,
            ("src", "a"),
            ("dst", "old"),
            &[("ifGenerationMatch", old["generation"].as_str().unwrap())],
            None,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let resp = rewrite(&ep, ("src", "a"), ("dst", "new"), &[("ifGenerationMatch", "0")], None).await;
        assert_eq!(resp.status(), StatusCode::OK);

        // A missing source.
        let resp = rewrite(&ep, ("src", "missing"), ("dst", "x"), &[], None).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    })
    .await;
}

#[tokio::test]
async fn a_retention_policy_keeps_objects_from_deletes_and_overwrites() {
    each_store(|server| async move {
        let ep = server.endpoint();
        create_bucket(
            &ep,
            json!({"name": "kept", "retentionPolicy": {"retentionPeriod": "3600"}}),
        )
        .await;
        let bucket: Value = reqwest::get(format!("{ep}/storage/v1/b/kept"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(bucket["retentionPolicy"]["retentionPeriod"], "3600");

        uploaded(&ep, "kept", json!({"name": "a"}), "x").await;
        let obj: Value = get(&ep, "kept", "a").await.json().await.unwrap();
        assert!(obj["retentionExpirationTime"].is_string());

        let resp = delete(&ep, "kept", "a", &[]).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(reason(resp).await, "retentionPolicyNotMet");
        let resp = upload(&ep, "kept", json!({"name": "a"}), "y", &[]).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(reason(resp).await, "retentionPolicyNotMet");
        let resp = rewrite(&ep, ("kept", "a"), ("kept", "a"), &[], None).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        // Its metadata may change.
        let resp = patch(&ep, "kept", "a", &[], json!({"metadata": {"k": "v"}})).await;
        assert_eq!(resp.status(), StatusCode::OK);

        // Once the policy is gone, so is what it kept.
        let resp = reqwest::Client::new()
            .patch(format!("{ep}/storage/v1/b/kept"))
            .json(&json!({"retentionPolicy": {"retentionPeriod": "0"}}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            delete(&ep, "kept", "a", &[]).await.status(),
            StatusCode::NO_CONTENT
        );
    })
    .await;
}

#[tokio::test]
async fn an_object_retention_needs_the_bucket_to_allow_it_and_keeps_the_object() {
    each_store(|server| async move {
        let ep = server.endpoint();
        create_bucket(&ep, json!({"name": "plain"})).await;
        create_bucket(&ep, json!({"name": "held", "objectRetention": {"mode": "Enabled"}})).await;
        let until = |days: i64| (Utc::now() + chrono::Duration::days(days)).to_rfc3339();

        let retained = |name: &str, until: String| json!({"name": name, "retention": {"mode": "Unlocked", "retainUntilTime": until}});
        let resp = upload(&ep, "plain", retained("a", until(1)), "x", &[]).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let obj = uploaded(&ep, "held", retained("a", until(1)), "x").await;
        assert_eq!(obj["retention"]["mode"], "Unlocked");
        let resp = delete(&ep, "held", "a", &[]).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(reason(resp).await, "retentionPolicyNotMet");

        // Extended freely; shortened or removed only with the override.
        let resp = patch(&ep, "held", "a", &[], json!({"retention": {"retainUntilTime": until(2)}})).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let resp = patch(&ep, "held", "a", &[], json!({"retention": {"retainUntilTime": until(1)}})).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let resp = patch(&ep, "held", "a", &[], json!({"retention": null})).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let resp = patch(&ep, "held", "a", &[("overrideUnlockedRetention", "true")], json!({"retention": null})).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(delete(&ep, "held", "a", &[]).await.status(), StatusCode::NO_CONTENT);

        // A retention on an object of a bucket that allows none.
        uploaded(&ep, "plain", json!({"name": "b"}), "x").await;
        let resp = patch(&ep, "plain", "b", &[], json!({"retention": {"mode": "Unlocked", "retainUntilTime": until(1)}})).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    })
    .await;
}

#[tokio::test]
async fn a_locked_retention_policy_can_be_extended_but_not_shortened() {
    each_store(|server| async move {
        let ep = server.endpoint();
        create_bucket(
            &ep,
            json!({"name": "b", "retentionPolicy": {"retentionPeriod": "3600", "isLocked": true}}),
        )
        .await;
        let patch = |period: &'static str| {
            let ep = ep.clone();
            async move {
                reqwest::Client::new()
                    .patch(format!("{ep}/storage/v1/b/b"))
                    .json(&json!({"retentionPolicy": {"retentionPeriod": period}}))
                    .send()
                    .await
                    .unwrap()
            }
        };
        for shorter in ["0", "60"] {
            assert_eq!(
                patch(shorter).await.status(),
                StatusCode::BAD_REQUEST,
                "{shorter}"
            );
        }
        assert!(patch("7200").await.status().is_success());
        let bucket: Value = reqwest::get(format!("{ep}/storage/v1/b/b"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(bucket["retentionPolicy"]["retentionPeriod"], "7200");
        // Still locked, though the patch didn't say so.
        assert_eq!(bucket["retentionPolicy"]["isLocked"], true);
    })
    .await;
}

#[tokio::test]
async fn a_bucket_with_settings_that_are_refused_is_not_created() {
    each_store(|server| async move {
        let ep = server.endpoint();
        let resp = reqwest::Client::new()
            .post(format!("{ep}/storage/v1/b"))
            .json(&json!({"name": "b", "storageClass": "GLACIER"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let resp = reqwest::get(format!("{ep}/storage/v1/b/b")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    })
    .await;
}

#[tokio::test]
async fn every_object_resource_says_when_the_retention_policy_lets_it_go() {
    each_store(|server| async move {
        let ep = server.endpoint();
        create_bucket(
            &ep,
            json!({"name": "b", "retentionPolicy": {"retentionPeriod": "3600"}}),
        )
        .await;
        let uploaded = uploaded(&ep, "b", json!({"name": "a"}), "x").await;
        let expiration = uploaded["retentionExpirationTime"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(!expiration.is_empty());

        let got: Value = get(&ep, "b", "a").await.json().await.unwrap();
        assert_eq!(got["retentionExpirationTime"], expiration.as_str());
        let list: Value = reqwest::get(format!("{ep}/storage/v1/b/b/o"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            list["items"][0]["retentionExpirationTime"],
            expiration.as_str()
        );
    })
    .await;
}

#[tokio::test]
async fn object_retention_cant_be_disabled_once_enabled() {
    each_store(|server| async move {
        let ep = server.endpoint();
        let client = reqwest::Client::new();
        let resp = client
            .post(format!("{ep}/storage/v1/b"))
            .query(&[("enableObjectRetention", "true")])
            .json(&json!({"name": "b"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        for mode in ["Disabled", ""] {
            let resp = client
                .patch(format!("{ep}/storage/v1/b/b"))
                .json(&json!({"objectRetention": {"mode": mode}}))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{mode:?}");
        }
        let bucket: Value = reqwest::get(format!("{ep}/storage/v1/b/b"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(bucket["objectRetention"]["mode"], "Enabled");
    })
    .await;
}

#[tokio::test]
async fn a_bucket_serves_its_lifecycle_rules() {
    each_store(|server| async move {
        let ep = server.endpoint();
        let lifecycle = json!({"rule": [
            {"action": {"type": "Delete"}, "condition": {"age": 1, "isLive": true, "matchesPrefix": ["tmp/"]}},
            {"action": {"type": "SetStorageClass", "storageClass": "NEARLINE"}, "condition": {"age": 30, "isLive": true}},
            {"action": {"type": "Delete"}, "condition": {"isLive": false, "numNewerVersions": 6}},
        ]});
        create_bucket(&ep, json!({"name": "b", "lifecycle": lifecycle})).await;
        let bucket: Value = reqwest::get(format!("{ep}/storage/v1/b/b")).await.unwrap().json().await.unwrap();
        assert_eq!(bucket["lifecycle"], lifecycle);

        // A rule must have a condition and an action there is.
        for rule in [
            json!({"action": {"type": "Delete"}, "condition": {}}),
            json!({"action": {"type": "Archive"}, "condition": {"age": 1}}),
            json!({"action": {"type": "SetStorageClass", "storageClass": "WARM"}, "condition": {"age": 1}}),
            // Negative thresholds would match every generation.
            json!({"action": {"type": "Delete"}, "condition": {"age": -1}}),
            json!({"action": {"type": "Delete"}, "condition": {"isLive": false, "numNewerVersions": -1}}),
            json!({"action": {"type": "Delete"}, "condition": {"daysSinceNoncurrentTime": -5}}),
        ] {
            let resp = reqwest::Client::new()
                .patch(format!("{ep}/storage/v1/b/b"))
                .json(&json!({"lifecycle": {"rule": [rule]}}))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        }
    })
    .await;
}

fn rule(action: &str, class: &str, condition: LifecycleCondition) -> LifecycleRule {
    LifecycleRule {
        action: LifecycleAction {
            kind: action.to_string(),
            storage_class: class.to_string(),
        },
        condition,
    }
}

async fn live_class(ep: &str, bucket: &str, name: &str) -> Option<String> {
    let resp = get(ep, bucket, name).await;
    if resp.status() == StatusCode::NOT_FOUND {
        return None;
    }
    let obj: Value = resp.json().await.unwrap();
    Some(obj["storageClass"].as_str().unwrap().to_string())
}

async fn generations(ep: &str, bucket: &str, name: &str) -> usize {
    let list: Value = reqwest::Client::new()
        .get(format!("{ep}/storage/v1/b/{bucket}/o"))
        .query(&[("versions", "true"), ("prefix", name)])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    list["items"].as_array().map_or(0, |items| {
        items.iter().filter(|o| o["name"] == name).count()
    })
}

#[tokio::test]
async fn a_sweep_deletes_and_moves_what_is_due() {
    each_store(|server| async move {
        let ep = server.endpoint();
        let store = server.emu().store().clone();
        store
            .set_bucket_settings(
                "b",
                BucketSettings {
                    versioning: Some(true),
                    lifecycle: Some(Lifecycle {
                        rule: vec![
                            rule(
                                "Delete",
                                "",
                                LifecycleCondition {
                                    age: Some(1),
                                    is_live: Some(true),
                                    matches_prefix: vec!["tmp/".into()],
                                    ..Default::default()
                                },
                            ),
                            rule(
                                "SetStorageClass",
                                "NEARLINE",
                                LifecycleCondition {
                                    age: Some(30),
                                    is_live: Some(true),
                                    ..Default::default()
                                },
                            ),
                            rule(
                                "SetStorageClass",
                                "COLDLINE",
                                LifecycleCondition {
                                    age: Some(90),
                                    is_live: Some(true),
                                    ..Default::default()
                                },
                            ),
                            // Keep one noncurrent version.
                            rule(
                                "Delete",
                                "",
                                LifecycleCondition {
                                    is_live: Some(false),
                                    num_newer_versions: Some(2),
                                    ..Default::default()
                                },
                            ),
                            rule(
                                "Delete",
                                "",
                                LifecycleCondition {
                                    is_live: Some(false),
                                    days_since_noncurrent_time: Some(10),
                                    ..Default::default()
                                },
                            ),
                        ],
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        uploaded(&ep, "b", json!({"name": "tmp/a"}), "x").await;
        uploaded(&ep, "b", json!({"name": "logs/b"}), "x").await;
        uploaded(
            &ep,
            "b",
            json!({"name": "cold", "storageClass": "COLDLINE"}),
            "x",
        )
        .await;
        for n in 0..3 {
            uploaded(&ep, "b", json!({"name": "c"}), &n.to_string()).await;
        }
        assert_eq!(generations(&ep, "b", "c").await, 3);

        let now = Utc::now();
        let report = server.emu().sweep_bucket("b", now).await.unwrap();
        // The oldest noncurrent version of c, with two newer.
        assert_eq!((report.deleted, report.moved), (1, 0));
        assert_eq!(generations(&ep, "b", "c").await, 2);

        let report = server
            .emu()
            .sweep_bucket("b", now + chrono::Duration::days(2))
            .await
            .unwrap();
        assert_eq!((report.deleted, report.moved), (1, 0));
        assert_eq!(live_class(&ep, "b", "tmp/a").await, None);
        // Kept, as a noncurrent version: the bucket keeps versions.
        assert_eq!(generations(&ep, "b", "tmp/a").await, 1);

        let report = server
            .emu()
            .sweep_bucket("b", now + chrono::Duration::days(31))
            .await
            .unwrap();
        assert_eq!(
            live_class(&ep, "b", "logs/b").await.as_deref(),
            Some("NEARLINE")
        );
        assert_eq!(live_class(&ep, "b", "c").await.as_deref(), Some("NEARLINE"));
        // Only colder: what is already cold stays.
        assert_eq!(
            live_class(&ep, "b", "cold").await.as_deref(),
            Some("COLDLINE")
        );
        // Noncurrent for ten days and more: gone.
        assert_eq!(generations(&ep, "b", "tmp/a").await, 0);
        assert_eq!(generations(&ep, "b", "c").await, 1);
        assert_eq!((report.deleted, report.moved), (2, 2));

        let report = server
            .emu()
            .sweep_bucket("b", now + chrono::Duration::days(91))
            .await
            .unwrap();
        assert_eq!(
            live_class(&ep, "b", "logs/b").await.as_deref(),
            Some("COLDLINE")
        );
        assert_eq!((report.deleted, report.moved), (0, 2));

        // Nothing more is due.
        let report = server
            .emu()
            .sweep_bucket("b", now + chrono::Duration::days(92))
            .await
            .unwrap();
        assert_eq!((report.deleted, report.moved), (0, 0));
    })
    .await;
}

#[tokio::test]
async fn a_lifecycle_transition_advances_the_metageneration() {
    each_store(|server| async move {
        let ep = server.endpoint();
        create_bucket(
            &ep,
            json!({"name": "b", "lifecycle": {"rule": [
                {"action": {"type": "SetStorageClass", "storageClass": "NEARLINE"}, "condition": {"age": 1}},
            ]}}),
        )
        .await;
        uploaded(&ep, "b", json!({"name": "a"}), "x").await;
        let metageneration = |obj: Value| obj["metageneration"].as_str().unwrap().to_string();
        let get = || async {
            reqwest::get(format!("{ep}/storage/v1/b/b/o/a"))
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        };
        let before = metageneration(get().await);

        let report = server
            .emu()
            .sweep_bucket("b", Utc::now() + chrono::Duration::days(2))
            .await
            .unwrap();
        assert_eq!(report.moved, 1);
        let after = get().await;
        assert_eq!(after["storageClass"], "NEARLINE");
        // A patch conditioned on the metadata read before the move must fail.
        assert_ne!(metageneration(after), before);
        let resp = reqwest::Client::new()
            .patch(format!("{ep}/storage/v1/b/b/o/a?ifMetagenerationMatch={before}"))
            .json(&json!({"cacheControl": "no-cache"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);
    })
    .await;
}

#[tokio::test]
async fn a_lifecycle_deletion_waits_for_retention() {
    each_store(|server| async move {
        let ep = server.endpoint();
        create_bucket(
            &ep,
            json!({
                "name": "b",
                "retentionPolicy": {"retentionPeriod": (5 * 86400).to_string()},
                "lifecycle": {"rule": [{"action": {"type": "Delete"}, "condition": {"age": 1}}]},
            }),
        )
        .await;
        uploaded(&ep, "b", json!({"name": "a"}), "x").await;
        let now = Utc::now();
        let report = server
            .emu()
            .sweep_bucket("b", now + chrono::Duration::days(2))
            .await
            .unwrap();
        assert_eq!(report.deleted, 0);
        assert!(live_class(&ep, "b", "a").await.is_some());
        let report = server
            .emu()
            .sweep_bucket("b", now + chrono::Duration::days(6))
            .await
            .unwrap();
        assert_eq!(report.deleted, 1);
        assert!(live_class(&ep, "b", "a").await.is_none());
    })
    .await;
}

#[tokio::test]
async fn a_server_sweeps_as_it_starts() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(FileStore::new(dir.path()));
    store
        .set_bucket_settings(
            "b",
            BucketSettings {
                lifecycle: Some(Lifecycle {
                    rule: vec![rule(
                        "Delete",
                        "",
                        LifecycleCondition {
                            age: Some(0),
                            matches_prefix: vec!["tmp/".into()],
                            ..Default::default()
                        },
                    )],
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    {
        let server = start(store.clone()).await;
        uploaded(&server.endpoint(), "b", json!({"name": "tmp/a"}), "x").await;
        uploaded(&server.endpoint(), "b", json!({"name": "keep"}), "x").await;
    }

    // Not swept by a server that is not asked to.
    let server = start(store.clone()).await;
    let ep = server.endpoint();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(live_class(&ep, "b", "tmp/a").await.is_some());
    drop(server);

    let server = Server::start(Options {
        store: Some(store),
        lifecycle_sweep: Some(Duration::from_secs(3600)),
        ..Default::default()
    })
    .await
    .unwrap();
    let ep = server.endpoint();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while live_class(&ep, "b", "tmp/a").await.is_some() {
        assert!(std::time::Instant::now() < deadline, "not swept");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(live_class(&ep, "b", "keep").await.is_some());
}

#[tokio::test]
async fn bucket_settings_outlive_the_store() {
    let dir = tempfile::tempdir().unwrap();
    // As written before buckets had more settings than versioning.
    let bucket_dir = dir.path().join("old");
    std::fs::create_dir_all(&bucket_dir).unwrap();
    std::fs::write(bucket_dir.join(".emulayout"), "escaped-keys 1\n").unwrap();
    std::fs::write(bucket_dir.join(".emubucket"), r#"{"versioning": true}"#).unwrap();
    let store = FileStore::new(dir.path());
    let old = store.bucket_settings("old").await.unwrap().unwrap();
    assert!(old.keeps_versions());

    let settings = BucketSettings {
        versioning: Some(false),
        storage_class: "NEARLINE".into(),
        lifecycle: Some(Lifecycle {
            rule: vec![rule(
                "SetStorageClass",
                "COLDLINE",
                LifecycleCondition {
                    age: Some(90),
                    ..Default::default()
                },
            )],
        }),
        retention_policy: Some(encore_infra_emu::gcs::RetentionPolicy {
            retention_period: 86400,
            ..Default::default()
        }),
        object_retention: Some(encore_infra_emu::gcs::ObjectRetentionConfig::enabled()),
        autoclass: None,
    };
    store
        .set_bucket_settings("b", settings.clone())
        .await
        .unwrap();
    // Versioning alone changes only versioning.
    store.set_versioning("b", true).await.unwrap();

    let reopened = FileStore::new(dir.path());
    let read = reopened.bucket_settings("b").await.unwrap().unwrap();
    assert_eq!(
        read,
        BucketSettings {
            versioning: Some(true),
            ..settings
        }
    );
}

#[tokio::test]
async fn a_bucket_is_deleted_only_once_empty() {
    each_store(|server| async move {
        let ep = server.endpoint();
        let client = reqwest::Client::new();
        let bucket_url = format!("{ep}/storage/v1/b/b");
        uploaded(&ep, "b", json!({"name": "a"}), "x").await;

        let resp = client.delete(&bucket_url).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert_eq!(get(&ep, "b", "a").await.status(), StatusCode::OK);

        let resp = client
            .delete(object_url(&ep, "b", "a"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        let resp = client.delete(&bucket_url).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        let resp = client.delete(&bucket_url).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    })
    .await;
}
