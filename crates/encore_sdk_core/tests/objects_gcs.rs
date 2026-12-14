//! The core's GCS provider against the local GCS emulator, as `encore run`
//! sets it up: an anonymous client pointed at the emulator, with local
//! signing.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use encore_infra_emu::gcs::{
    BucketSettings, FileStore, ObjectRetentionConfig, Options, RetentionPolicy, Server,
};
use encore_sdk_core::encore::runtime::v1 as pb;
use encore_sdk_core::objects::{
    AttrsOptions, Bucket, ByteRange, DeleteOptions, Download, DownloadOptions, DownloadUrlOptions,
    Error, ExtendRetentionOptions, ListOptions, Manager, ObjectAttrs, Revision, StorageClass,
    UpdateAttrs, UpdateAttrsOptions, UploadOptions, UploadPreconditions, UploadUrlOptions,
};
use encore_sdk_core::resolver::InstanceStrategy;
use encore_sdk_core::{secrets, telemetry};

/// A bucket as the runtime config declares it.
struct Declared {
    name: &'static str,
    versioned: bool,
    class: pb::bucket::StorageClass,
    /// What the daemon sets on the emulator's bucket beyond versioning.
    settings: BucketSettings,
    key_prefix: Option<&'static str>,
    /// The public base URL's path on the emulator, for a public bucket.
    public_path: Option<&'static str>,
}

impl Declared {
    fn new(name: &'static str) -> Self {
        Declared {
            name,
            versioned: false,
            class: pb::bucket::StorageClass::Unspecified,
            settings: BucketSettings::default(),
            key_prefix: None,
            public_path: None,
        }
    }

    /// A public bucket whose objects are under `key_prefix`, as `encore
    /// test` gives each test one, reachable at the emulator's `public_path`.
    fn public_prefixed(mut self, key_prefix: &'static str, public_path: &'static str) -> Self {
        self.key_prefix = Some(key_prefix);
        self.public_path = Some(public_path);
        self
    }

    fn versioned(mut self) -> Self {
        self.versioned = true;
        self
    }

    fn class(mut self, class: pb::bucket::StorageClass) -> Self {
        self.class = class;
        self
    }

    fn settings(mut self, settings: BucketSettings) -> Self {
        self.settings = settings;
        self
    }
}

struct Env {
    manager: Manager,
    /// Where the emulator listens, for what a test does to it directly.
    endpoint: String,
    _server: Server,
    _dir: tempfile::TempDir,
}

impl Env {
    async fn start(buckets: Vec<Declared>) -> Env {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(FileStore::new(dir.path()));
        let server = Server::start(Options {
            store: Some(store),
            ..Default::default()
        })
        .await
        .unwrap();
        let endpoint = server.endpoint();

        let mut entries = Vec::new();
        for b in buckets {
            let mut settings = b.settings;
            settings.versioning = Some(b.versioned);
            server.emu().init_bucket(b.name).await.unwrap();
            server
                .emu()
                .store()
                .set_bucket_settings(b.name, settings)
                .await
                .unwrap();
            entries.push(pb::Bucket {
                rid: format!("bucket:{}", b.name),
                encore_name: b.name.to_string(),
                cloud_name: b.name.to_string(),
                versioned: Some(b.versioned),
                default_storage_class: b.class as i32,
                key_prefix: b.key_prefix.map(str::to_string),
                public_base_url: b.public_path.map(|path| format!("{endpoint}{path}")),
            });
        }
        let cluster = pb::BucketCluster {
            rid: "bucket-cluster:local".into(),
            buckets: entries,
            provider: Some(pb::bucket_cluster::Provider::Gcs(pb::bucket_cluster::Gcs {
                endpoint: Some(endpoint.clone()),
                anonymous: true,
                local_sign: Some(pb::bucket_cluster::gcs::LocalSignOptions {
                    base_url: format!("{endpoint}/objects"),
                    access_id: "dummy-sa@encore.local".into(),
                    private_key: local_key(),
                }),
            })),
        };
        let manager = Manager::new(
            &secrets::Manager::new(vec![], &[]),
            telemetry::Pipeline::noop(),
            vec![cluster],
            None,
            InstanceStrategy::SharedDefault,
        );
        Env {
            manager,
            endpoint,
            _server: server,
            _dir: dir,
        }
    }

    fn bucket(&self, name: &str) -> Bucket {
        self.manager.bucket(name.into()).expect("declared")
    }
}

/// The throwaway key `encore run` signs URLs with, as the emulator's tests
/// keep it: reversed, to keep secret scanners quiet.
fn local_key() -> String {
    const REVERSED: &str =
        include_str!("../../encore_infra_emu/tests/fixtures/local-signing-key.reversed");
    // A checkout with CRLF line ends would put `\n\r` in the PEM: undo it
    // before reversing.
    REVERSED.replace("\r\n", "\n").chars().rev().collect()
}

fn data(s: &str) -> Box<dyn tokio::io::AsyncRead + Unpin + Send + Sync + 'static> {
    Box::new(std::io::Cursor::new(s.as_bytes().to_vec()))
}

async fn put(
    bucket: &Bucket,
    name: &str,
    contents: &str,
    options: UploadOptions,
) -> Result<ObjectAttrs, Error> {
    bucket
        .object(name.into())
        .upload(data(contents), options)
        .await
}

async fn read(bucket: &Bucket, name: &str, version: Option<String>) -> String {
    let download = download(bucket, name, version, None).await.unwrap();
    String::from_utf8(download.bytes().await.unwrap()).unwrap()
}

async fn download(
    bucket: &Bucket,
    name: &str,
    version: Option<String>,
    range: Option<ByteRange>,
) -> Result<Download, Error> {
    bucket
        .object(name.into())
        .download(DownloadOptions { version, range })
        .await
}

async fn attrs(bucket: &Bucket, name: &str) -> Result<ObjectAttrs, Error> {
    bucket
        .object(name.into())
        .attrs(AttrsOptions::default())
        .await
}

fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn not_exists() -> Option<UploadPreconditions> {
    Some(UploadPreconditions {
        not_exists: Some(true),
        if_match: None,
    })
}

fn if_match(attrs: &ObjectAttrs) -> Option<UploadPreconditions> {
    Some(UploadPreconditions {
        not_exists: None,
        if_match: Some(attrs.revision()),
    })
}

fn is_invalid<T: std::fmt::Debug>(res: Result<T, Error>) -> bool {
    matches!(res, Err(Error::InvalidArgument(_)))
}

#[tokio::test]
async fn an_upload_keeps_its_attributes_and_class() {
    let env = Env::start(vec![
        Declared::new("files").class(pb::bucket::StorageClass::Infrequent),
    ])
    .await;
    let files = env.bucket("files");

    let written = put(
        &files,
        "a.txt",
        "hello",
        UploadOptions {
            content_type: Some("text/plain".into()),
            cache_control: Some("public, max-age=60".into()),
            content_disposition: Some("attachment; filename=\"a.txt\"".into()),
            metadata: map(&[("owner", "42"), ("source", "import")]),
            storage_class: Some(StorageClass::Cold),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(written.size, 5);
    assert_eq!(written.storage_class, Some(StorageClass::Cold));

    let got = attrs(&files, "a.txt").await.unwrap();
    assert_eq!(got.name, "a.txt");
    assert_eq!(got.content_type.as_deref(), Some("text/plain"));
    assert_eq!(got.cache_control.as_deref(), Some("public, max-age=60"));
    assert_eq!(
        got.content_disposition.as_deref(),
        Some("attachment; filename=\"a.txt\"")
    );
    assert_eq!(got.metadata, map(&[("owner", "42"), ("source", "import")]));
    assert_eq!(got.storage_class, Some(StorageClass::Cold));
    assert_eq!(got.version, written.version);
    assert!(got.last_modified.is_some());
    assert_eq!(got.retain_until, None);
    assert_eq!(read(&files, "a.txt", None).await, "hello");

    // The bucket's class, when the upload names none.
    let plain = put(&files, "b.txt", "x", UploadOptions::default())
        .await
        .unwrap();
    assert_eq!(plain.storage_class, Some(StorageClass::Infrequent));
    assert!(plain.metadata.is_empty());
    assert_eq!(plain.cache_control, None);
}

#[tokio::test]
async fn data_that_looks_like_a_multipart_boundary_is_stored_whole() {
    let env = Env::start(vec![Declared::new("files")]).await;
    let files = env.bucket("files");

    // An upload's multipart body isn't scanned for its boundary, so data
    // shaped like one (the old fixed boundary, or any other) must not end it.
    let data = "before\r\n--encore_object_upload_boundary--\r\n--encore_0123\r\nafter";
    put(&files, "tricky", data, UploadOptions::default())
        .await
        .unwrap();
    assert_eq!(read(&files, "tricky", None).await, data);

    let err = put(
        &files,
        "bad-type",
        "x",
        UploadOptions {
            content_type: Some("text/plain\r\nX-Injected: 1".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err, Error::InvalidArgument(_)), "{err:?}");
}

#[tokio::test]
async fn shutdown_stops_partially_buffered_listings() {
    let env = Env::start(vec![Declared::new("files").versioned()]).await;
    let files = env.bucket("files");
    for name in ["a", "b", "c"] {
        put(&files, name, "x", UploadOptions::default())
            .await
            .unwrap();
    }

    let mut list = files.list(ListOptions::default()).await.unwrap();
    let mut versions = files.list_versions(ListOptions::default()).await.unwrap();
    assert_eq!(list.next().await.unwrap().unwrap().name, "a");
    assert_eq!(versions.next().await.unwrap().unwrap().name, "a");
    assert_eq!(list.next_buffered().unwrap().name, "b");
    assert_eq!(versions.next_buffered().unwrap().name, "b");

    env.manager.shutdown().await;
    assert!(list.next_buffered().is_none());
    assert!(versions.next_buffered().is_none());
    assert!(list.next().await.unwrap().is_err());
    assert!(versions.next().await.unwrap().is_err());
    assert!(list.next().await.is_none());
    assert!(versions.next().await.is_none());
}

#[tokio::test]
async fn a_delimited_listing_rolls_names_up_into_prefixes() {
    let env = Env::start(vec![Declared::new("files")]).await;
    let files = env.bucket("files");
    for name in ["a/1", "a/2", "a/b/3", "b/1", "c"] {
        put(&files, name, "x", UploadOptions::default())
            .await
            .unwrap();
    }

    let list = |prefix: Option<&str>, delimiter: Option<&str>| {
        let files = &files;
        let options = ListOptions {
            prefix: prefix.map(str::to_string),
            limit: None,
            delimiter: delimiter.map(str::to_string),
        };
        async move {
            let mut iter = files.list(options).await.unwrap();
            let mut out = Vec::new();
            while let Some(entry) = iter.next().await {
                let entry = entry.unwrap();
                out.push(format!(
                    "{}{}",
                    entry.name,
                    if entry.is_prefix { " (prefix)" } else { "" }
                ));
            }
            out
        }
    };
    assert_eq!(
        list(None, Some("/")).await,
        ["a/ (prefix)", "b/ (prefix)", "c"]
    );
    assert_eq!(
        list(Some("a/"), Some("/")).await,
        ["a/1", "a/2", "a/b/ (prefix)"]
    );
    assert_eq!(list(Some("a/"), None).await, ["a/1", "a/2", "a/b/3"]);
    // An empty delimiter is none.
    assert_eq!(list(Some("a/"), Some("")).await, ["a/1", "a/2", "a/b/3"]);
}

/// Every version listed, as `name version-index latest`.
async fn versions(bucket: &Bucket, prefix: Option<&str>) -> Vec<(String, Option<String>, bool)> {
    let mut iter = bucket
        .list_versions(ListOptions {
            prefix: prefix.map(str::to_string),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut out = Vec::new();
    while let Some(v) = iter.next().await {
        let v = v.unwrap();
        assert!(v.last_modified.is_some());
        out.push((v.name, v.version, v.latest));
    }
    out
}

#[tokio::test]
async fn versions_are_listed_newest_first() {
    let env = Env::start(vec![
        Declared::new("kept").versioned(),
        Declared::new("plain"),
    ])
    .await;
    let kept = env.bucket("kept");
    let mut written = Vec::new();
    for n in 0..3 {
        let attrs = put(&kept, "a", &n.to_string(), UploadOptions::default())
            .await
            .unwrap();
        written.push(attrs.version.unwrap());
    }
    put(&kept, "b", "x", UploadOptions::default())
        .await
        .unwrap();
    kept.object("b".into())
        .delete(DeleteOptions::default())
        .await
        .unwrap();

    let listed = versions(&kept, None).await;
    let a: Vec<_> = listed.iter().filter(|v| v.0 == "a").collect();
    assert_eq!(a.len(), 3);
    assert_eq!(a[0].1.as_deref(), Some(written[2].as_str()));
    assert!(a[0].2, "the live version is latest");
    assert_eq!(a[2].1.as_deref(), Some(written[0].as_str()));
    assert!(!a[1].2 && !a[2].2);
    // A removed object has no latest version.
    let b: Vec<_> = listed.iter().filter(|v| v.0 == "b").collect();
    assert_eq!(b.len(), 1);
    assert!(!b[0].2);
    // Each is there to read.
    assert_eq!(read(&kept, "a", Some(written[0].clone())).await, "0");

    // An unversioned bucket lists its objects, each its latest.
    let plain = env.bucket("plain");
    put(&plain, "a", "1", UploadOptions::default())
        .await
        .unwrap();
    put(&plain, "a", "2", UploadOptions::default())
        .await
        .unwrap();
    let listed = versions(&plain, None).await;
    assert_eq!(listed.len(), 1);
    assert!(listed[0].2);

    // No delimiter for versions.
    let res = kept
        .list_versions(ListOptions {
            delimiter: Some("/".into()),
            ..Default::default()
        })
        .await;
    assert!(matches!(res, Err(Error::InvalidArgument(_))));
}

#[tokio::test]
async fn update_attrs_sets_clears_and_replaces_metadata() {
    let env = Env::start(vec![Declared::new("files").versioned()]).await;
    let files = env.bucket("files");
    let first = put(
        &files,
        "a",
        "x",
        UploadOptions {
            content_type: Some("text/plain".into()),
            content_disposition: Some("inline".into()),
            metadata: map(&[("keep", "1"), ("drop", "2")]),
            storage_class: Some(StorageClass::Infrequent),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let updated = files
        .object("a".into())
        .update_attrs(
            UpdateAttrs {
                cache_control: Some("no-store".into()),
                content_disposition: Some(String::new()),
                metadata: Some(map(&[("keep", "1"), ("new", "3")])),
                ..Default::default()
            },
            UpdateAttrsOptions {
                if_match: Some(first.revision()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        updated.version, first.version,
        "a patch keeps the generation"
    );
    assert_eq!(updated.cache_control.as_deref(), Some("no-store"));
    assert_eq!(updated.content_disposition, None);
    assert_eq!(updated.content_type.as_deref(), Some("text/plain"));
    assert_eq!(updated.metadata, map(&[("keep", "1"), ("new", "3")]));
    assert_eq!(updated.storage_class, Some(StorageClass::Infrequent));
    assert_eq!(attrs(&files, "a").await.unwrap().metadata, updated.metadata);

    // An empty map clears it. A cleared content type is the one every
    // provider serves an object without one as, as S3 can't keep none.
    let cleared = files
        .object("a".into())
        .update_attrs(
            UpdateAttrs {
                content_type: Some(String::new()),
                metadata: Some(BTreeMap::new()),
                ..Default::default()
            },
            UpdateAttrsOptions::default(),
        )
        .await
        .unwrap();
    assert!(cleared.metadata.is_empty());
    assert_eq!(
        cleared.content_type.as_deref(),
        Some(encore_sdk_core::objects::DEFAULT_CONTENT_TYPE)
    );

    // A revision that is no longer current.
    let second = put(&files, "a", "y", UploadOptions::default())
        .await
        .unwrap();
    let res = files
        .object("a".into())
        .update_attrs(
            UpdateAttrs {
                cache_control: Some("x".into()),
                ..Default::default()
            },
            UpdateAttrsOptions {
                if_match: Some(first.revision()),
                ..Default::default()
            },
        )
        .await;
    assert!(matches!(res, Err(Error::PreconditionFailed)), "{res:?}");

    // A noncurrent version's attributes.
    let old = files
        .object("a".into())
        .update_attrs(
            UpdateAttrs {
                cache_control: Some("old".into()),
                ..Default::default()
            },
            UpdateAttrsOptions {
                version: first.version.clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(old.version, first.version);
    assert_eq!(old.cache_control.as_deref(), Some("old"));
    assert_eq!(
        attrs(&files, "a").await.unwrap().version,
        second.version,
        "the live version is the second"
    );

    let res = files
        .object("missing".into())
        .update_attrs(UpdateAttrs::default(), UpdateAttrsOptions::default())
        .await;
    assert!(matches!(res, Err(Error::NotFound)), "{res:?}");
}

#[tokio::test]
async fn if_match_guards_uploads_and_deletes() {
    let env = Env::start(vec![Declared::new("files")]).await;
    let files = env.bucket("files");
    let first = put(&files, "a", "1", UploadOptions::default())
        .await
        .unwrap();
    let second = put(
        &files,
        "a",
        "2",
        UploadOptions {
            preconditions: if_match(&first),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let res = put(
        &files,
        "a",
        "3",
        UploadOptions {
            preconditions: if_match(&first),
            ..Default::default()
        },
    )
    .await;
    assert!(matches!(res, Err(Error::PreconditionFailed)), "{res:?}");
    let res = put(
        &files,
        "a",
        "3",
        UploadOptions {
            preconditions: not_exists(),
            ..Default::default()
        },
    )
    .await;
    assert!(matches!(res, Err(Error::PreconditionFailed)), "{res:?}");
    assert_eq!(read(&files, "a", None).await, "2");

    // Both preconditions, or a revision without a version, are refused.
    let res = put(
        &files,
        "a",
        "3",
        UploadOptions {
            preconditions: Some(UploadPreconditions {
                not_exists: Some(true),
                if_match: Some(second.revision()),
            }),
            ..Default::default()
        },
    )
    .await;
    assert!(is_invalid(res));
    let unversioned = Revision::from_parts(second.etag.clone(), None);
    let res = put(
        &files,
        "a",
        "3",
        UploadOptions {
            preconditions: Some(UploadPreconditions {
                not_exists: None,
                if_match: Some(unversioned),
            }),
            ..Default::default()
        },
    )
    .await;
    assert!(is_invalid(res));

    let object = files.object("a".into());
    let res = object
        .delete(DeleteOptions {
            version: None,
            if_match: Some(first.revision()),
        })
        .await;
    assert!(matches!(res, Err(Error::PreconditionFailed)), "{res:?}");
    let res = object
        .delete(DeleteOptions {
            version: second.version.clone(),
            if_match: Some(second.revision()),
        })
        .await;
    assert!(is_invalid(res));
    object
        .delete(DeleteOptions {
            version: None,
            if_match: Some(second.revision()),
        })
        .await
        .unwrap();
    assert!(matches!(attrs(&files, "a").await, Err(Error::NotFound)));
    let res = object.delete(DeleteOptions::default()).await;
    assert!(matches!(res, Err(Error::NotFound)), "{res:?}");
}

#[tokio::test]
async fn a_download_says_what_it_reads_before_its_bytes() {
    let env = Env::start(vec![
        Declared::new("files"),
        Declared::new("kept").versioned(),
    ])
    .await;
    for name in ["files", "kept"] {
        let bucket = env.bucket(name);
        let written = put(
            &bucket,
            "state.json",
            "0123456789",
            UploadOptions {
                content_type: Some("application/json".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // The revision is the one the object's attributes give, whichever
        // way it was learned, and the rest is the object's own.
        let read = download(&bucket, "state.json", None, None).await.unwrap();
        assert_eq!(read.info.revision, written.revision(), "{name}");
        let seen = attrs(&bucket, "state.json").await.unwrap();
        assert_eq!(read.info.revision, seen.revision(), "{name}");
        assert_eq!((read.info.size, read.length), (10, 10));
        assert_eq!(read.info.content_type.as_deref(), Some("application/json"));
        let since = read.info.last_modified.expect("the emulator says when");
        assert!(since.elapsed().unwrap() < Duration::from_secs(60));
        let revision = read.info.revision.clone();
        assert_eq!(read.bytes().await.unwrap(), b"0123456789");

        // It is what a write takes to replace only what was read...
        let next = put(
            &bucket,
            "state.json",
            "abcdefghijklmno",
            UploadOptions {
                preconditions: Some(UploadPreconditions {
                    not_exists: None,
                    if_match: Some(revision.clone()),
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_ne!(next.revision(), revision);
        // ...and what a second writer, who read the same, is refused by.
        let lost = put(
            &bucket,
            "state.json",
            "late",
            UploadOptions {
                preconditions: Some(UploadPreconditions {
                    not_exists: None,
                    if_match: Some(revision),
                }),
                ..Default::default()
            },
        )
        .await;
        assert!(matches!(lost, Err(Error::PreconditionFailed)), "{lost:?}");

        // A range is read of the object as it is: the size is the whole
        // object's, the length the range's.
        let part = download(
            &bucket,
            "state.json",
            None,
            Some(ByteRange::from(2, Some(3))),
        )
        .await
        .unwrap();
        assert_eq!((part.info.size, part.length), (15, 3));
        assert_eq!(part.info.revision, next.revision());
        assert_eq!(part.bytes().await.unwrap(), b"cde");
        let rest = download(&bucket, "state.json", None, Some(ByteRange::from(12, None)))
            .await
            .unwrap();
        assert_eq!((rest.info.size, rest.length), (15, 3));
        assert_eq!(rest.bytes().await.unwrap(), b"mno");

        // The last bytes, without knowing how many there are; all of them,
        // asked for more.
        let tail = download(&bucket, "state.json", None, Some(ByteRange::last(4)))
            .await
            .unwrap();
        assert_eq!((tail.info.size, tail.length), (15, 4));
        assert_eq!(tail.bytes().await.unwrap(), b"lmno");
        let all = download(&bucket, "state.json", None, Some(ByteRange::last(100)))
            .await
            .unwrap();
        assert_eq!((all.info.size, all.length), (15, 15));
        assert_eq!(all.bytes().await.unwrap(), b"abcdefghijklmno");

        // A download left unread is no trouble for the next one.
        drop(download(&bucket, "state.json", None, None).await.unwrap());
        assert_eq!(read_str(&bucket, "state.json").await, "abcdefghijklmno");

        // What is not there is known before any byte.
        let missing = download(&bucket, "nothing", None, None).await;
        assert!(matches!(missing, Err(Error::NotFound)), "{name}");
        let beyond = download(&bucket, "state.json", None, Some(ByteRange::from(15, None))).await;
        assert!(is_invalid(beyond));
        let empty = download(&bucket, "state.json", None, Some(ByteRange::last(0))).await;
        assert!(is_invalid(empty));
    }

    // In a versioned bucket, an older version is read with its own revision.
    let kept = env.bucket("kept");
    let listed = versions(&kept, None).await;
    let oldest = listed.last().unwrap().1.clone();
    let old = download(&kept, "state.json", oldest, None).await.unwrap();
    assert_eq!(old.info.size, 10);
    assert_ne!(
        old.info.revision,
        attrs(&kept, "state.json").await.unwrap().revision()
    );
    assert_eq!(old.bytes().await.unwrap(), b"0123456789");
}

/// An object stored gzipped (`contentEncoding: gzip`), which a client that
/// does not ask for gzip is served uncompressed. Encore's own uploads never
/// make one; what is put in a bucket some other way can be.
#[tokio::test]
async fn an_object_stored_compressed_has_one_size_however_it_is_read() {
    let env = Env::start(vec![Declared::new("files")]).await;
    let files = env.bucket("files");
    // "0123456789" twenty times over, gzipped: 200 bytes stored as 33.
    let plain = "0123456789".repeat(20);
    let gzipped: [u8; 33] = [
        31, 139, 8, 0, 0, 0, 0, 0, 2, 255, 51, 48, 52, 50, 54, 49, 53, 51, 183, 176, 52, 24, 210,
        44, 0, 64, 163, 41, 65, 200, 0, 0, 0,
    ];
    let boundary = "encore_test_boundary";
    let mut body = format!(
        "--{boundary}\r\nContent-Type: application/json\r\n\r\n\
         {{\"name\":\"z\",\"contentEncoding\":\"gzip\",\"contentType\":\"text/plain\"}}\r\n\
         --{boundary}\r\nContent-Type: text/plain\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(&gzipped);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let resp = reqwest::Client::new()
        .post(format!(
            "{}/upload/storage/v1/b/files/o?uploadType=multipart",
            env.endpoint
        ))
        .header(
            "Content-Type",
            format!("multipart/related; boundary={boundary}"),
        )
        .body(body)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "{}", resp.status());

    // The object's size is what is stored, as its attributes say, whether
    // all of it is read or a range: not sometimes that and sometimes the
    // length it is served at.
    let stored = attrs(&files, "z").await.unwrap();
    assert_eq!(stored.size, 33);
    let whole = download(&files, "z", None, None).await.unwrap();
    assert_eq!(whole.info.size, 33);
    assert_eq!(whole.info.revision, stored.revision());
    assert_eq!(whole.bytes().await.unwrap(), plain.as_bytes());
    for range in [ByteRange::from(10, Some(5)), ByteRange::last(5)] {
        let part = download(&files, "z", None, Some(range)).await.unwrap();
        assert_eq!(part.info.size, 33, "{range:?}");
    }
}

async fn read_str(bucket: &Bucket, name: &str) -> String {
    read(bucket, name, None).await
}

#[tokio::test]
async fn a_listing_says_when_each_object_was_written() {
    let env = Env::start(vec![Declared::new("files")]).await;
    let files = env.bucket("files");
    for name in ["a/1", "b"] {
        put(&files, name, "x", UploadOptions::default())
            .await
            .unwrap();
    }
    let mut iter = files
        .list(ListOptions {
            prefix: None,
            limit: None,
            delimiter: Some("/".into()),
        })
        .await
        .unwrap();
    let mut seen = Vec::new();
    while let Some(entry) = iter.next().await {
        let entry = entry.unwrap();
        if let Some(at) = entry.last_modified {
            assert!(at.elapsed().unwrap() < Duration::from_secs(60));
            // The same moment the object's attributes give.
            let attrs = attrs(&files, &entry.name).await.unwrap();
            assert_eq!(attrs.last_modified, Some(at));
        }
        seen.push((entry.name, entry.is_prefix, entry.last_modified.is_some()));
    }
    assert_eq!(
        seen,
        [
            ("a/".to_string(), true, false),
            ("b".to_string(), false, true)
        ]
    );
}

#[tokio::test]
async fn a_bucket_retention_policy_keeps_objects() {
    let env = Env::start(vec![Declared::new("invoices").settings(BucketSettings {
        retention_policy: Some(RetentionPolicy {
            retention_period: 3600,
            ..Default::default()
        }),
        ..Default::default()
    })])
    .await;
    let invoices = env.bucket("invoices");
    put(&invoices, "a", "1", UploadOptions::default())
        .await
        .unwrap();

    let res = invoices
        .object("a".into())
        .delete(DeleteOptions::default())
        .await;
    assert!(matches!(res, Err(Error::Retained)), "{res:?}");
    let res = put(&invoices, "a", "2", UploadOptions::default()).await;
    assert!(matches!(res, Err(Error::Retained)), "{res:?}");
    assert_eq!(read(&invoices, "a", None).await, "1");

    // Its attributes may change.
    invoices
        .object("a".into())
        .update_attrs(
            UpdateAttrs {
                cache_control: Some("private".into()),
                ..Default::default()
            },
            UpdateAttrsOptions::default(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn an_object_retention_is_set_extended_and_kept() {
    let env = Env::start(vec![
        Declared::new("evidence").settings(BucketSettings {
            object_retention: Some(ObjectRetentionConfig::enabled()),
            ..Default::default()
        }),
        Declared::new("plain"),
    ])
    .await;
    let evidence = env.bucket("evidence");
    let day = Duration::from_secs(86400);
    let until = SystemTime::now() + day;

    let written = put(
        &evidence,
        "case-42.pdf",
        "x",
        UploadOptions {
            retain_until: Some(until),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let retained = written.retain_until.expect("a retain-until time");
    let close = |a: SystemTime, b: SystemTime| {
        a.duration_since(b)
            .or_else(|_| b.duration_since(a))
            .unwrap()
            < Duration::from_secs(1)
    };
    assert!(close(retained, until));
    assert!(close(
        attrs(&evidence, "case-42.pdf")
            .await
            .unwrap()
            .retain_until
            .unwrap(),
        until
    ));

    let object = evidence.object("case-42.pdf".into());
    let res = object.delete(DeleteOptions::default()).await;
    assert!(matches!(res, Err(Error::Retained)), "{res:?}");
    let res = put(&evidence, "case-42.pdf", "y", UploadOptions::default()).await;
    assert!(matches!(res, Err(Error::Retained)), "{res:?}");

    let extended = object
        .extend_retention(until + day, ExtendRetentionOptions::default())
        .await
        .unwrap();
    assert!(close(extended.retain_until.unwrap(), until + day));
    // Only extended.
    let res = object
        .extend_retention(until, ExtendRetentionOptions::default())
        .await;
    assert!(is_invalid(res));
    // The same time again changes nothing.
    object
        .extend_retention(until + day, ExtendRetentionOptions::default())
        .await
        .unwrap();

    // A bucket that doesn't allow object retention refuses it.
    let res = put(
        &env.bucket("plain"),
        "a",
        "x",
        UploadOptions {
            retain_until: Some(until),
            ..Default::default()
        },
    )
    .await;
    assert!(is_invalid(res));
}

#[tokio::test]
async fn invalid_arguments_are_refused_before_any_request() {
    let env = Env::start(vec![
        Declared::new("files"),
        Declared::new("media").class(pb::bucket::StorageClass::Auto),
    ])
    .await;
    let files = env.bucket("files");
    for key in ["Owner", "a.b", ""] {
        let res = put(
            &files,
            "a",
            "x",
            UploadOptions {
                metadata: map(&[(key, "v")]),
                ..Default::default()
            },
        )
        .await;
        assert!(is_invalid(res), "{key:?}");
    }
    let res = put(
        &files,
        "a",
        "x",
        UploadOptions {
            metadata: map(&[("big", &"x".repeat(9 * 1024))]),
            ..Default::default()
        },
    )
    .await;
    assert!(is_invalid(res));
    let res = put(
        &files,
        "a",
        "x",
        UploadOptions {
            storage_class: Some(StorageClass::Auto),
            ..Default::default()
        },
    )
    .await;
    assert!(is_invalid(res));
    let res = files
        .object("a".into())
        .update_attrs(
            UpdateAttrs {
                metadata: Some(map(&[("Bad", "v")])),
                ..Default::default()
            },
            UpdateAttrsOptions::default(),
        )
        .await;
    assert!(is_invalid(res));
    assert!(matches!(attrs(&files, "a").await, Err(Error::NotFound)));

    // An auto bucket picks classes itself, and reads as auto.
    let media = env.bucket("media");
    let res = put(
        &media,
        "a",
        "x",
        UploadOptions {
            storage_class: Some(StorageClass::Cold),
            ..Default::default()
        },
    )
    .await;
    assert!(is_invalid(res));
    let written = put(&media, "a", "x", UploadOptions::default())
        .await
        .unwrap();
    assert_eq!(written.storage_class, Some(StorageClass::Auto));
}

#[tokio::test]
async fn a_stream_upload_dropped_unfinished_stores_nothing() {
    use tokio::io::AsyncWriteExt;
    let env = Env::start(vec![Declared::new("files")]).await;
    let files = env.bucket("files");
    put(&files, "kept", "original", UploadOptions::default())
        .await
        .unwrap();

    // The upload goes on after its writer is gone, as one does when the task
    // a host aborts is not the one reading (the provider's, or the HTTP
    // connection's, is): the end of the pipe is not the end of the data.
    let (mut writer, reader) = encore_sdk_core::objects::upload_pipe(1024);
    let upload = tokio::spawn(
        files
            .object("kept".into())
            .upload(Box::new(reader), UploadOptions::default()),
    );
    writer.write_all(&b"partial".repeat(100)).await.unwrap();
    drop(writer);
    assert!(upload.await.unwrap().is_err());
    assert_eq!(read(&files, "kept", None).await, "original");

    // Finished, it stores the data.
    let (mut writer, reader) = encore_sdk_core::objects::upload_pipe(1024);
    let upload = tokio::spawn(
        files
            .object("kept".into())
            .upload(Box::new(reader), UploadOptions::default()),
    );
    writer.write_all(b"replaced").await.unwrap();
    writer.finish();
    upload.await.unwrap().unwrap();
    assert_eq!(read(&files, "kept", None).await, "replaced");
}

/// A public URL reaches the object a prefixed bucket stored, on either of the
/// emulator's public paths: the base URL addresses the objects under the
/// prefix, and the runtime appends only the key.
#[tokio::test]
async fn a_prefixed_public_bucket_serves_its_objects_at_their_public_urls() {
    let env = Env::start(vec![
        Declared::new("files").public_prefixed("inst/", "/files/inst"),
        Declared::new("served").public_prefixed("inst/", "/objects/served/inst"),
    ])
    .await;
    for name in ["files", "served"] {
        let bucket = env.bucket(name);
        put(&bucket, "a/b c.txt", name, UploadOptions::default())
            .await
            .unwrap();
        let url = bucket.object("a/b c.txt".into()).public_url().unwrap();
        let res = reqwest::get(&url).await.unwrap();
        assert_eq!(res.status(), 200, "{url}");
        assert_eq!(res.text().await.unwrap(), name, "{url}");
    }
}

/// A signed URL names its object in its path as the V4 signature's canonical
/// request does, with every byte but an unreserved one and `/` escaped, so a
/// `%` or `+` in the name reads as itself: each URL reaches its object, an
/// upload's as a download's.
#[tokio::test]
async fn a_signed_url_names_its_object_as_it_signs_it() {
    let env = Env::start(vec![Declared::new("files")]).await;
    let bucket = env.bucket("files");
    let http = reqwest::Client::new();
    for (name, path) in [
        ("odd/100%.txt", "/objects/files/odd/100%25.txt"),
        ("odd/a+b.txt", "/objects/files/odd/a%2Bb.txt"),
        ("odd/with space.txt", "/objects/files/odd/with%20space.txt"),
        ("odd/åäö.txt", "/objects/files/odd/%C3%A5%C3%A4%C3%B6.txt"),
        ("odd/a~b-c_d.txt", "/objects/files/odd/a~b-c_d.txt"),
    ] {
        let object = bucket.object(name.into());
        let ttl = Duration::from_secs(60);

        let upload = object
            .signed_upload_url(UploadUrlOptions { ttl })
            .await
            .unwrap();
        assert_eq!(
            reqwest::Url::parse(&upload).unwrap().path(),
            path,
            "{upload}"
        );
        let res = http.put(&upload).body(name).send().await.unwrap();
        assert!(res.status().is_success(), "{upload}: {}", res.status());
        assert_eq!(read(&bucket, name, None).await, name);

        let download = object
            .signed_download_url(DownloadUrlOptions { ttl })
            .await
            .unwrap();
        assert_eq!(
            reqwest::Url::parse(&download).unwrap().path(),
            path,
            "{download}"
        );
        let res = http.get(&download).send().await.unwrap();
        assert_eq!(res.status(), 200, "{download}");
        assert_eq!(res.text().await.unwrap(), name, "{download}");
    }
}
