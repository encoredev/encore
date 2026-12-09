//! Bucket references: which permission sets type-check, and what code taking
//! the permission traits accepts. Nothing here runs a bucket operation — the
//! futures are made and dropped, never polled — so only the fake needs a
//! runtime.

use std::future::IntoFuture;
use std::time::{Duration, SystemTime};

use encore::objects::{
    AttrsUpdater, Attrser, Bucket, BucketRef, Download, DownloadRequest, Downloader, Error,
    IfMatchRemover, IfMatchUploader, LifecycleRule, Lister, ObjectAttrs, PublicUrler, ReadWriter,
    Retention, Revision, SignedUploader, StorageClass, UploadBody, UploadRequest, Uploader, perms,
};
use tokio::io::AsyncReadExt;

static UPLOADS: Bucket = Bucket::named("uploads");

// Options chain onto the declaration.
static AVATARS_BUCKET: Bucket = Bucket::new("avatars").public().versioned();
static PLAIN: Bucket = Bucket::new("plain");
static ARCHIVE: Bucket = Bucket::new("archive")
    .versioned()
    .storage_class(StorageClass::Infrequent)
    .lifecycle(&[
        LifecycleRule::new().prefix("tmp/").delete_after_days(1),
        LifecycleRule::new()
            .move_to_infrequent_after_days(30)
            .move_to_cold_after_days(90),
        LifecycleRule::new()
            .delete_noncurrent_after_days(30)
            .keep_noncurrent_versions(5),
    ])
    .retention(Retention::days(2555))
    .object_retention();
static MEDIA: Bucket = Bucket::new("media").storage_class(StorageClass::Auto);

// A reference can initialize a `static`.
static AVATARS: BucketRef<(perms::Uploader, perms::Lister)> =
    UPLOADS.reference::<(perms::Uploader, perms::Lister)>();

/// An object's attributes, as a fake has them. A revision has no parts of its
/// own to make one from: it comes from these, or from a download.
fn attrs(version: Option<&str>) -> ObjectAttrs {
    ObjectAttrs {
        name: "a".into(),
        version: version.map(str::to_string),
        size: 5,
        content_type: Some("text/plain".into()),
        etag: "\"1\"".into(),
        cache_control: None,
        content_disposition: None,
        metadata: Default::default(),
        last_modified: None,
        storage_class: None,
        retain_until: None,
    }
}

/// Holds for a request, or a future, whose future crosses threads.
fn assert_send<F: IntoFuture<IntoFuture: Send>>(_: F) {}

/// A stream of the chunks it is given.
struct Chunks<B>(Vec<Result<B, std::io::Error>>);

impl<B: Unpin> futures_core::Stream for Chunks<B> {
    type Item = Result<B, std::io::Error>;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let chunks = &mut self.get_mut().0;
        std::task::Poll::Ready((!chunks.is_empty()).then(|| chunks.remove(0)))
    }
}

#[test]
fn a_declared_bucket_has_the_operations_too() {
    assert_send(AVATARS_BUCKET.upload("a", vec![]));
    assert_send(PLAIN.signed_download_url("a"));
    assert_send(MEDIA.update_attrs("a"));
    assert_send(ARCHIVE.list_versions());
}

#[test]
fn an_operations_options_are_methods_of_its_request() {
    assert_send(
        AVATARS_BUCKET
            .upload("a.pdf", b"%PDF".to_vec())
            .content_type("application/pdf")
            .cache_control("public, max-age=3600")
            .content_disposition(r#"attachment; filename="a.pdf""#)
            .metadata([("owner", "42")])
            .storage_class(StorageClass::Cold)
            .retain_until(SystemTime::now())
            .not_exists(),
    );
    // Any bytes, or a stream of them.
    assert_send(PLAIN.upload("a", bytes::Bytes::from("a")));
    assert_send(PLAIN.upload("a", "a".to_string()));
    assert_send(PLAIN.upload("a", &b"a"[..]));
    assert_send(PLAIN.upload("a", UploadBody::reader(&b"a"[..])));
    assert_send(PLAIN.upload(
        "a",
        UploadBody::chunks(Chunks(vec![Ok(bytes::Bytes::from("a"))])),
    ));
    let seen = attrs(Some("1")).revision();
    assert_send(
        PLAIN
            .upload_if_match("a", vec![], seen.clone())
            .content_type("application/json"),
    );
    assert_send(PLAIN.remove_if_match("a", seen.clone()));
    assert_send(PLAIN.download("a").version("1").range(0..1024));
    assert_send(PLAIN.download("a").range(1024..));
    assert_send(PLAIN.download("a").last(64));
    assert_send(PLAIN.attrs("a").version("1"));
    assert_send(PLAIN.exists("a").version("1"));
    assert_send(PLAIN.remove("a").version("1"));
    assert_send(
        PLAIN
            .update_attrs("a")
            .content_type("text/plain")
            .cache_control("no-store")
            .content_disposition("")
            .metadata([("source", "import")])
            .version("1")
            .if_match(seen),
    );
    assert_send(PLAIN.extend_retention("a", SystemTime::now()).version("1"));
    assert_send(PLAIN.list().prefix("2026/").delimiter("/").limit(100));
    assert_send(PLAIN.list_versions().prefix("2026/").limit(100));
    assert_send(PLAIN.signed_upload_url("a").ttl(Duration::from_secs(60)));
    assert_send(PLAIN.signed_download_url("a").ttl(Duration::from_secs(60)));
}

// Library code, taking the permission traits.
async fn save(bucket: &impl Uploader) -> Result<ObjectAttrs, Error> {
    bucket.upload("a", vec![]).await
}

async fn sync(bucket: &(impl Uploader + Lister)) -> Result<(), Error> {
    bucket.list().prefix("b").await?;
    bucket
        .upload("b", vec![])
        .content_type("text/plain")
        .await?;
    Ok(())
}

async fn admin(bucket: &impl ReadWriter) -> Result<(), Error> {
    bucket.remove("c").await
}

struct Store<B: Uploader> {
    bucket: B,
}

#[test]
fn permission_sets_grant_what_any_member_does() {
    // Order and duplicates do not matter.
    assert_send(sync(&AVATARS));
    assert_send(sync(&UPLOADS.reference::<(
        perms::Lister,
        perms::Uploader,
        perms::Lister,
    )>()));
    // A group, alone or beside single permissions.
    let rw = UPLOADS.reference::<perms::ReadWriter>();
    assert_send(admin(&rw));
    assert_send(save(&rw));
    let all = UPLOADS.reference::<(perms::ReadWriter, perms::PublicUrler)>();
    assert_send(admin(&all));
    fn public(_: &impl PublicUrler) {}
    public(&all);
    // Single permissions spelling out the group are the group.
    assert_send(admin(&UPLOADS.reference::<(
        perms::Uploader,
        perms::SignedUploader,
        perms::Downloader,
        perms::SignedDownloader,
        perms::Attrser,
        perms::Lister,
        perms::Remover,
        perms::AttrsUpdater,
        perms::IfMatchUploader,
        perms::IfMatchRemover,
    )>()));
}

#[test]
fn references_call_their_methods_directly_or_through_traits() {
    let r = UPLOADS.reference::<(perms::Downloader, perms::Attrser)>();
    // Directly, without the traits in scope.
    assert_send(r.download("a"));
    assert_send(r.download("a").version("1"));
    assert_send(r.exists("a"));
    // A download whole, as it arrives or as a reader, with what the provider
    // said of the object; and an upload from a stream of chunks.
    fn chunks<S: futures_core::Stream<Item = Result<bytes::Bytes, Error>> + Send + Unpin>(_: &S) {}
    assert_send(async move {
        let download = r.download("a").await?;
        let _: (Revision, u64) = (download.revision(), download.size());
        let _: (Option<&str>, Option<SystemTime>) =
            (download.content_type(), download.last_modified());
        chunks(&download.bytes_stream());
        let whole: Vec<u8> = r.download("a").await?.bytes().await?;
        let _reader = r.download("a").range(0..10).await?.into_async_read();
        let _tail = r.download("a").last(10).await?.bytes().await?;
        Ok::<_, Error>(whole)
    });
    assert_send(AVATARS.upload(
        "a",
        UploadBody::chunks(Chunks(vec![Ok(bytes::Bytes::from("hello"))])),
    ));
    fn from_chunks(bucket: &impl Uploader) {
        assert_send(bucket.upload("a", UploadBody::chunks(Chunks(vec![Ok(b"hello".to_vec())]))));
    }
    from_chunks(&AVATARS);
    // Listing is a stream too.
    fn stream<S: futures_core::Stream<Item = Result<encore::objects::ListEntry, Error>>>(_: &S) {}
    assert_send(async {
        let entries = AVATARS.list().await?;
        stream(&entries);
        Ok::<_, Error>(())
    });

    // Signed URLs, for the default hour or as long as asked.
    let signer = UPLOADS.reference::<(perms::SignedUploader, perms::SignedDownloader)>();
    assert_send(signer.signed_upload_url("a"));
    assert_send(signer.signed_download_url("a").ttl(Duration::from_secs(60)));
    fn sign(bucket: &impl SignedUploader) {
        assert_send(bucket.signed_upload_url("a").ttl(Duration::from_secs(60)));
    }
    sign(&signer);
    // Through the traits' default methods, options and all.
    fn read(bucket: &(impl Downloader + Attrser)) {
        assert_send(bucket.download("a").range(..10));
        assert_send(bucket.download("a").last(10));
        assert_send(bucket.attrs("a").version("1"));
        assert_send(bucket.exists("a"));
    }
    read(&r);
    // A reference is `Copy`: held in a struct, passed on, and still usable.
    let store = Store { bucket: AVATARS };
    assert_send(save(&store.bucket));
    assert_send(save(&AVATARS));
}

#[test]
fn attributes_and_retention_take_their_own_permission() {
    // Attributes and retention: `AttrsUpdater`.
    let updater = UPLOADS.reference::<perms::AttrsUpdater>();
    assert_send(updater.update_attrs("a").cache_control("no-store"));
    assert_send(updater.extend_retention("a", SystemTime::now()));
    fn update(bucket: &impl AttrsUpdater) {
        assert_send(bucket.update_attrs("a").metadata([("a", "b")]));
        assert_send(bucket.extend_retention("a", SystemTime::now()).version("1"));
    }
    update(&updater);

    // Versions are listed with `Lister`.
    fn versions(bucket: &impl Lister) {
        assert_send(bucket.list_versions().prefix("a/"));
    }
    versions(&AVATARS);

    // `ReadWriter` has them all.
    let rw = UPLOADS.reference::<perms::ReadWriter>();
    update(&rw);
    assert_send(rw.list_versions());
}

#[test]
fn uploading_and_removing_over_a_revision_take_their_own_permissions() {
    let seen = || attrs(None).revision();
    let uploader = UPLOADS.reference::<perms::IfMatchUploader>();
    assert_send(uploader.upload_if_match("a", vec![], seen()));
    let remover = UPLOADS.reference::<perms::IfMatchRemover>();
    assert_send(remover.remove_if_match("a", seen()));
    fn replace(bucket: &(impl IfMatchUploader + IfMatchRemover), seen: Revision) {
        assert_send(
            bucket
                .upload_if_match("a", vec![], seen.clone())
                .cache_control("no-store"),
        );
        assert_send(bucket.remove_if_match("a", seen));
    }
    replace(
        &UPLOADS.reference::<(perms::IfMatchUploader, perms::IfMatchRemover)>(),
        seen(),
    );
    // `ReadWriter` has both.
    replace(&UPLOADS.reference::<perms::ReadWriter>(), seen());
}

// What the module's error lets code tell apart.
async fn remove_if_unchanged(bucket: &(impl Attrser + IfMatchRemover)) -> Result<bool, Error> {
    let attrs = bucket.attrs("lock.json").await?;
    match bucket.remove_if_match("lock.json", attrs.revision()).await {
        Ok(()) => Ok(true),
        Err(Error::PreconditionFailed) => Ok(false),
        Err(err) => Err(err),
    }
}

// Where a function returns `encore::Error`, it converts explicitly.
async fn handler(bucket: &impl Attrser) -> Result<u64, encore::Error> {
    let attrs = bucket
        .attrs("a")
        .await
        .map_err(|e| encore::Error::internal(e.to_string()))?;
    Ok(attrs.size)
}

// Others take it with `?`.
async fn boxed(
    bucket: &impl Downloader,
) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
    Ok(bucket.download("a").await?.bytes().await?.len())
}

#[test]
fn the_error_is_the_modules_own() {
    let r = UPLOADS.reference::<(perms::Attrser, perms::IfMatchRemover, perms::Downloader)>();
    assert_send(remove_if_unchanged(&r));
    assert_send(handler(&r));
    assert_send(boxed(&r));
}

// Library code can be tested against a fake, which sees what was asked.
struct Fake;

impl Uploader for Fake {
    async fn run_upload(&self, request: UploadRequest<'_, Self>) -> Result<ObjectAttrs, Error> {
        let mut data = String::new();
        request
            .data
            .into_async_read()
            .read_to_string(&mut data)
            .await
            .map_err(|e| Error::Other(e.into()))?;
        Err(Error::Other(
            format!(
                "fake: {} {data:?} {:?}",
                request.key,
                request.content_type.as_deref()
            )
            .into(),
        ))
    }
}

// A fake download is an object's attributes and its contents: what was asked
// for is the request's to say.
impl Downloader for Fake {
    async fn run_download(&self, request: DownloadRequest<'_, Self>) -> Result<Download, Error> {
        match request.key.as_str() {
            "a.txt" => Ok(Download::of(&attrs(request.version.as_deref()), "hello")),
            _ => Err(Error::NotFound),
        }
    }
}

// Library code that replaces what it read, if it is still what is there.
async fn read_then_replace(bucket: &(impl Downloader + IfMatchUploader)) -> Result<usize, Error> {
    let read = bucket.download("a.txt").await?;
    let revision = read.revision();
    let seen = read.bytes().await?;
    assert_send(bucket.upload_if_match("a.txt", seen.clone(), revision));
    Ok(seen.len())
}

#[test]
fn a_fake_answers_a_download_with_attributes_and_contents() {
    assert_send(read_then_replace(
        &UPLOADS.reference::<(perms::Downloader, perms::IfMatchUploader)>(),
    ));
    assert_send(boxed(&Fake));
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    rt.block_on(async {
        let read = Fake.download("a.txt").version("7").await.unwrap();
        // The revision is the attributes' own, as a real download's is.
        assert_eq!(read.revision(), attrs(Some("7")).revision());
        assert_ne!(read.revision(), attrs(Some("8")).revision());
        assert_eq!((read.size(), read.content_type()), (5, Some("text/plain")));
        assert_eq!(read.bytes().await.unwrap(), b"hello");
        let mut text = String::new();
        Fake.download("a.txt")
            .await
            .unwrap()
            .into_async_read()
            .read_to_string(&mut text)
            .await
            .unwrap();
        assert_eq!(text, "hello");
        let err = Fake.download("b.txt").await.unwrap_err();
        assert!(matches!(err, Error::NotFound), "{err:?}");
    });
}

#[test]
fn library_code_accepts_a_fake() {
    assert_send(save(&Fake));
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let err = rt.block_on(async {
        Fake.upload("a.txt", "hello".to_string())
            .content_type("text/plain")
            .await
            .unwrap_err()
    });
    assert_eq!(err.to_string(), r#"fake: a.txt "hello" Some("text/plain")"#);
}
