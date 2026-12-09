//! On-disk storage backend (port of `filestore.go`).
//!
//! Object bytes live at `<dir>/<bucket>/<object>`; object metadata lives in a
//! sibling `<object>.emumeta` JSON sidecar. A folder placeholder object ("a/")
//! lives at `<dir>/<bucket>/a/.emufolder`. The object's key is escaped on the
//! way to a path, a segment at a time, so that every key is a file of its own
//! inside its bucket's directory (see [`ondisk`](super::ondisk)).
//!
//! A bucket written before keys were escaped is moved over to escaped names
//! the first time it is used, and from then on carries a marker saying so.
//!
//! A file the store has written is never written again: what replaces it is
//! written beside the store's buckets, in [`STAGING`], and renamed into its
//! place. So a reader that has a file open reads one generation to the end,
//! and a file can be shared, by a hard link, between buckets and their forks
//! ([`clone_tree`]) or between an object and its copies.
//!
//! In a bucket that keeps versions ([`BUCKET_SETTINGS`]), the live generation
//! an object's write or delete replaces is moved, with its metadata, into the
//! directory beside it that holds its noncurrent versions
//! ([`VERSIONS_EXTENSION`]), named by its generation.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use tokio::fs;
use walkdir::WalkDir;

use super::error::{Error, Result};
use super::meta::{self, BaseUrl};
use super::ondisk::{
    self, BUCKET_SETTINGS, LAYOUT_MARKER, META_EXTENSION, VERSIONS_EXTENSION, check_bucket_name,
    check_object_name,
};
use super::store::{
    CopyMeta, Finished, ObjectBody, RESUMABLE_SESSION_LIFETIME, Staged, Store, WalkEntry, rfc3339,
    stamp_generation,
};
use super::types::{Bucket, BucketSettings, Object};

/// A `Store` that writes to the given directory.
#[derive(Debug, Clone)]
pub struct FileStore {
    gcs_dir: PathBuf,
}

impl FileStore {
    pub fn new(gcs_dir: impl Into<PathBuf>) -> Self {
        Self {
            gcs_dir: gcs_dir.into(),
        }
    }

    /// The bucket's directory, ready to be used: moved over to escaped names
    /// first if it was written before them, and made (marker and all) when it
    /// is not there and `create`.
    async fn bucket_dir(&self, bucket: &str, create: bool) -> Result<PathBuf> {
        check_bucket_name(bucket)?;
        let dir = self.gcs_dir.join(bucket);
        let known = PREPARED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&dir);
        if known && (!create || fs::try_exists(&dir).await.unwrap_or(false)) {
            return Ok(dir);
        }
        let prepared = dir.clone();
        tokio::task::spawn_blocking(move || prepare(&prepared, create))
            .await
            .map_err(|e| Error::Other(format!("prepare bucket directory: {e}")))??;
        Ok(dir)
    }

    /// Where on disk the bucket keeps an object (its file), a folder (a key
    /// ending in "/": its directory) or, for the empty key, itself (its
    /// directory). For handing to the desktop, which shows files and
    /// directories rather than placeholders. Nothing is created.
    pub async fn local_path(&self, bucket: &str, key: &str) -> Result<PathBuf> {
        let path = self.path(bucket, key, false).await?;
        Ok(match key.ends_with('/') {
            // The folder's placeholder lives in the folder.
            true => path.parent().map(Path::to_path_buf).unwrap_or(path),
            false => path,
        })
    }

    /// Path of an object's content file (or the bucket dir for an empty name).
    async fn path(&self, bucket: &str, filename: &str, create: bool) -> Result<PathBuf> {
        let relative = ondisk::object_path(filename)?;
        Ok(self.bucket_dir(bucket, create).await?.join(relative))
    }

    /// Builds object metadata from the sidecar plus the file's size/mod-time.
    async fn read_meta_at(
        &self,
        base: &BaseUrl,
        bucket: &str,
        filename: &str,
        size: u64,
        modified: DateTime<Utc>,
    ) -> Result<Object> {
        let meta_path = meta_filename(&self.path(bucket, filename, false).await?);
        let obj = blocking(move || Ok(read_meta_file(&meta_path)?.unwrap_or_default())).await?;
        Ok(finish_meta(base, obj, bucket, filename, size, modified))
    }

    /// Where files are written before they are renamed into their place.
    fn staging_dir(&self) -> PathBuf {
        self.gcs_dir.join(STAGING)
    }

    /// The bucket's settings; the defaults if it has none.
    async fn settings(&self, bucket: &str) -> Result<BucketSettings> {
        Ok(self.settings_if_set(bucket).await?.unwrap_or_default())
    }

    /// The bucket's settings, if any were ever set.
    async fn settings_if_set(&self, bucket: &str) -> Result<Option<BucketSettings>> {
        let path = self.bucket_dir(bucket, false).await?.join(BUCKET_SETTINGS);
        blocking(move || match std::fs::read(&path) {
            Ok(buf) => Ok(Some(serde_json::from_slice(&buf)?)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::Io(e)),
        })
        .await
    }

    /// The files the object `filename` is kept in.
    async fn files(&self, bucket: &str, filename: &str, create: bool) -> Result<Files> {
        Ok(Files::new(self.path(bucket, filename, create).await?))
    }

    /// The buckets the store has, sorted: each directory of it the store
    /// made a bucket of, which it marks as one, and each one written before
    /// buckets were marked (see [`is_legacy_bucket`]), which is moved over
    /// when it is next used. Not the staging directory, nor anything else
    /// beside the buckets: `encore test` keeps a store of its own inside a
    /// run's.
    pub async fn buckets(&self) -> Result<Vec<String>> {
        let dir = self.gcs_dir.clone();
        blocking(move || {
            let entries = match std::fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(e) => return Err(Error::Io(e)),
            };
            let mut buckets = Vec::new();
            for entry in entries {
                let entry = entry?;
                if !entry.file_type()?.is_dir() {
                    continue;
                }
                match entry.file_name().into_string() {
                    Ok(name) if check_bucket_name(&name).is_ok() => {
                        let path = entry.path();
                        if path.join(LAYOUT_MARKER).exists() || is_legacy_bucket(&path) {
                            buckets.push(name)
                        }
                    }
                    _ => {}
                }
            }
            buckets.sort();
            Ok(buckets)
        })
        .await
    }

    /// Makes `as_bucket`, in the store `into`, a copy of `bucket` as it is
    /// now: its objects, their noncurrent versions and its settings. The copy
    /// shares the bucket's files rather than copying them, where the
    /// filesystem allows (see [`clone_tree`]), so it takes as long as
    /// linking that many files does, however large they are, and takes no
    /// room until one of the two is written to.
    pub async fn fork_bucket(&self, bucket: &str, into: &FileStore, as_bucket: &str) -> Result<()> {
        let from = self.bucket_dir(bucket, false).await?;
        check_bucket_name(as_bucket)?;
        let to = into.gcs_dir.join(as_bucket);
        let staging = into.staging_dir();
        let as_bucket = as_bucket.to_string();
        blocking(move || {
            if !from.is_dir() {
                return Err(Error::NotExist);
            }
            if to.exists() {
                return Err(Error::http(
                    http::StatusCode::CONFLICT,
                    format!("bucket {as_bucket} already exists"),
                ));
            }
            // Made beside it and moved into place, so that the bucket is
            // never seen half made.
            let staged = staging_path(&staging)?;
            let made = clone_tree(&from, &staged).and_then(|()| std::fs::rename(&staged, &to));
            if made.is_err() {
                let _ = std::fs::remove_dir_all(&staged);
            }
            Ok(made?)
        })
        .await
    }
}

fn meta_filename(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(META_EXTENSION);
    PathBuf::from(s)
}

fn system_time_to_utc(t: std::time::SystemTime) -> DateTime<Utc> {
    DateTime::<Utc>::from(t)
}

/// The bucket directories this process has found, or made, in the escaped
/// layout: they need no looking at again.
static PREPARED: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);

/// Held while a bucket directory is looked at, made or moved over, so that
/// two stores over one directory never do it at once.
static LAYOUT: Mutex<()> = Mutex::new(());

/// What the layout marker says.
const LAYOUT_VERSION: &str = "escaped-keys 1\n";

/// Readies the bucket directory `dir`; see [`FileStore::bucket_dir`].
fn prepare(dir: &Path, create: bool) -> std::io::Result<()> {
    let _held = LAYOUT.lock().unwrap_or_else(|e| e.into_inner());
    let staging = beside(dir, "escaping");
    if !dir.exists() && staging.exists() {
        // A move to escaped names stopped after the old directory was gone.
        std::fs::rename(&staging, dir)?;
    }
    if dir.exists() {
        if !dir.join(LAYOUT_MARKER).exists() {
            escape_legacy(dir, &staging)?;
        }
    } else if create {
        std::fs::create_dir_all(dir)?;
        std::fs::write(dir.join(LAYOUT_MARKER), LAYOUT_VERSION)?;
    } else {
        // Nothing there yet: whatever makes it will mark it.
        return Ok(());
    }
    PREPARED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(dir.to_path_buf());
    Ok(())
}

/// Whether `dir`, a directory beside a store's buckets that carries no
/// layout marker, is a bucket written before buckets were marked: one that
/// holds a file, and no marked bucket. One that does is a directory of stores
/// of their own, as `encore test` keeps; one that holds nothing has nothing
/// to lose by being left out.
fn is_legacy_bucket(dir: &Path) -> bool {
    let mut holds_a_file = false;
    for entry in WalkDir::new(dir).into_iter().filter_map(|entry| entry.ok()) {
        if !entry.file_type().is_file() {
            continue;
        }
        if entry.file_name() == LAYOUT_MARKER {
            return false;
        }
        holds_a_file = true;
    }
    holds_a_file
}

/// Moves a bucket directory written before keys were escaped over to escaped
/// names. The files are moved into `staging` one at a time, which then takes
/// the directory's place: a move that stops part way is finished the next
/// time, since what was moved is no longer where it was. A file whose key
/// cannot be escaped (a segment too long once escaped) is kept, unchanged,
/// in a directory beside the bucket's.
fn escape_legacy(dir: &Path, staging: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(staging)?;
    let files: Vec<PathBuf> = WalkDir::new(dir)
        .into_iter()
        .filter_map(|entry| entry.ok())
        .filter(|entry| !entry.file_type().is_dir())
        .map(|entry| entry.into_path())
        .collect();
    let kept_aside = beside(dir, "unescaped");
    let mut aside = 0;
    for file in &files {
        let Ok(relative) = file.strip_prefix(dir) else {
            continue;
        };
        let to = match escaped_path_of_legacy(relative) {
            Some(escaped) => staging.join(escaped),
            None => {
                aside += 1;
                kept_aside.join(relative)
            }
        };
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(file, &to)?;
    }
    std::fs::write(staging.join(LAYOUT_MARKER), LAYOUT_VERSION)?;
    std::fs::remove_dir_all(dir)?;
    std::fs::rename(staging, dir)?;
    if aside > 0 {
        tracing::warn!(
            bucket = %dir.display(),
            kept = %kept_aside.display(),
            files = aside,
            "some objects have keys the local store cannot hold once escaped; they were kept aside"
        );
    }
    Ok(())
}

/// Where, under escaped names, the file at `relative` in a bucket written
/// before them goes. `None` when it holds no object of a key that can be
/// escaped.
fn escaped_path_of_legacy(relative: &Path) -> Option<PathBuf> {
    let name = relative.file_name()?.to_str()?;
    if let Some(object) = name.strip_suffix(META_EXTENSION) {
        let key = ondisk::legacy_key_of(&relative.with_file_name(object))?;
        return Some(meta_filename(&ondisk::object_path(&key).ok()?));
    }
    let key = ondisk::legacy_key_of(relative)?;
    ondisk::object_path(&key).ok()
}

/// The directory beside the bucket directory `dir`, for `purpose`. Its name
/// starts with a dot, which no bucket's can.
fn beside(dir: &Path, purpose: &str) -> PathBuf {
    let name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    dir.with_file_name(format!(".{name}.{purpose}"))
}

#[async_trait]
impl Store for FileStore {
    async fn create_bucket(&self, bucket: &str) -> Result<()> {
        self.bucket_dir(bucket, true).await?;
        Ok(())
    }

    async fn bucket_settings(&self, bucket: &str) -> Result<Option<BucketSettings>> {
        self.settings_if_set(bucket).await
    }

    async fn set_bucket_settings(&self, bucket: &str, settings: BucketSettings) -> Result<()> {
        let path = self.bucket_dir(bucket, true).await?.join(BUCKET_SETTINGS);
        if self.settings_if_set(bucket).await?.as_ref() == Some(&settings) {
            return Ok(());
        }
        let staging = self.staging_dir();
        blocking(move || {
            let staged = stage(&staging, &serde_json::to_vec_pretty(&settings)?)?;
            Ok(place(&staged, &path)?)
        })
        .await
    }

    async fn get_bucket_meta(&self, base: &BaseUrl, bucket: &str) -> Result<Option<Bucket>> {
        match fs::metadata(self.bucket_dir(bucket, false).await?).await {
            Ok(info) => {
                let mut m = meta::bucket_meta(base, bucket);
                if let Ok(modified) = info.modified() {
                    m.updated = rfc3339(system_time_to_utc(modified));
                }
                self.settings(bucket).await?.describe(&mut m);
                Ok(Some(m))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::Io(e)),
        }
    }

    async fn list_buckets(&self) -> Result<Vec<String>> {
        self.buckets().await
    }

    async fn get(
        &self,
        base: &BaseUrl,
        bucket: &str,
        filename: &str,
        generation: Option<i64>,
    ) -> Result<Option<(Object, ObjectBody)>> {
        let files = self.files(bucket, filename, false).await?;
        let Some(open) = blocking(move || files.open(generation)).await? else {
            return Ok(None);
        };
        let obj = finish_meta(base, open.meta, bucket, filename, open.len, open.modified);
        Ok(Some((obj, ObjectBody::from_file(open.file, open.len))))
    }

    async fn get_meta(
        &self,
        base: &BaseUrl,
        bucket: &str,
        filename: &str,
        generation: Option<i64>,
    ) -> Result<Option<Object>> {
        Ok(self
            .get(base, bucket, filename, generation)
            .await?
            .map(|(obj, _)| obj))
    }

    async fn stage(&self) -> Result<Staged> {
        let staging = self.staging_dir();
        let path = blocking(move || Ok(staging_path(&staging)?)).await?;
        Ok(Staged::in_file(path).await?)
    }

    async fn add(
        &self,
        bucket: &str,
        filename: &str,
        contents: Staged,
        m: &mut Object,
    ) -> Result<()> {
        check_object_name(filename)?;
        let files = self.files(bucket, filename, true).await?;
        let settings = self.settings(bucket).await?;
        let keep = settings.keeps_versions();
        let class = settings.default_class().to_string();
        let staging = self.staging_dir();
        let (bucket, filename, mut meta) = (bucket.to_string(), filename.to_string(), m.clone());
        let contents = contents.finish().await?;
        *m = blocking(move || {
            let staged = match contents {
                // Staged by this store, or another over the same directory:
                // moved into place as it is.
                Finished::File(path) if path.parent() == Some(staging.as_path()) => path,
                Finished::File(path) => {
                    let copied = std::fs::read(&path).and_then(|bytes| stage(&staging, &bytes));
                    let _ = std::fs::remove_file(&path);
                    copied?
                }
                Finished::Bytes(bytes) => stage(&staging, &bytes)?,
            };
            let into = CommitTo {
                bucket: &bucket,
                filename: &filename,
                keep,
                default_class: &class,
            };
            files.commit(&staging, &staged, into, &mut meta)?;
            Ok(meta)
        })
        .await?;
        Ok(())
    }

    async fn update_meta(
        &self,
        bucket: &str,
        filename: &str,
        generation: Option<i64>,
        m: &mut Object,
        metagen: i64,
    ) -> Result<()> {
        let files = self.files(bucket, filename, false).await?;
        let staging = self.staging_dir();
        meta::init_scrubbed_meta(m, filename);
        m.metageneration = metagen;
        let json = serde_json::to_vec_pretty(&*m)?;
        blocking(move || {
            let _held = lock_object(&files.content);
            let Some(found) = files.find(generation)? else {
                return Err(Error::NotExist);
            };
            let staged = stage(&staging, &json)?;
            Ok(place(&staged, &found.meta_path)?)
        })
        .await
    }

    async fn copy(
        &self,
        src_bucket: &str,
        src_file: &str,
        src_generation: Option<i64>,
        dst_bucket: &str,
        dst_file: &str,
        make_meta: CopyMeta,
    ) -> Result<bool> {
        check_object_name(dst_file)?;
        let src = self.files(src_bucket, src_file, false).await?;
        let dst = self.files(dst_bucket, dst_file, true).await?;
        let settings = self.settings(dst_bucket).await?;
        let keep = settings.keeps_versions();
        let class = settings.default_class().to_string();
        let staging = self.staging_dir();
        let (dst_bucket, dst_file) = (dst_bucket.to_string(), dst_file.to_string());
        blocking(move || {
            let staged = staging_path(&staging)?;
            // Linked where it can be: the source's file is never written to
            // again, so the copy can share it.
            let (meta, unlinked) = {
                let _held = lock_object(&src.content);
                let Some(found) = src.find(src_generation)? else {
                    return Ok(false);
                };
                match std::fs::hard_link(&found.content, &staged) {
                    Ok(()) => (found.meta, None),
                    Err(_) => (found.meta, Some(std::fs::File::open(&found.content)?)),
                }
            };
            if let Some(mut from) = unlinked {
                let copied =
                    std::fs::File::create(&staged).and_then(|mut to| io::copy(&mut from, &mut to));
                if let Err(e) = copied {
                    let _ = std::fs::remove_file(&staged);
                    return Err(Error::Io(e));
                }
            }
            let mut meta = make_meta(meta);
            let into = CommitTo {
                bucket: &dst_bucket,
                filename: &dst_file,
                keep,
                default_class: &class,
            };
            dst.commit(&staging, &staged, into, &mut meta)?;
            Ok(true)
        })
        .await
    }

    async fn delete(&self, bucket: &str, filename: &str, generation: Option<i64>) -> Result<()> {
        if filename.is_empty() {
            // Remove the whole bucket.
            let path = self.bucket_dir(bucket, false).await?;
            match fs::metadata(&path).await {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Error::NotExist),
                Err(e) => return Err(Error::Io(e)),
            }
            fs::remove_dir_all(&path).await?;
            PREPARED
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&path);
            return Ok(());
        }

        let files = self.files(bucket, filename, false).await?;
        let root = self.bucket_dir(bucket, false).await?;
        let keep = generation.is_none() && self.settings(bucket).await?.keeps_versions();
        let staging = self.staging_dir();
        blocking(move || {
            {
                let _held = lock_object(&files.content);
                let Some(found) = files.find(generation)? else {
                    return Err(Error::NotExist);
                };
                if found.live && keep {
                    files.archive(&staging, found.meta, Utc::now())?;
                } else {
                    // The sidecar may be absent on legacy files.
                    std::fs::remove_file(&found.content)?;
                    remove_if_there(&found.meta_path)?;
                    // Gone with the last version it held.
                    let _ = std::fs::remove_dir(&files.versions);
                }
            }
            remove_empty_parents(&files.content, &root);
            Ok(())
        })
        .await
    }

    async fn walk(&self, bucket: &str, versions: bool) -> Result<Vec<WalkEntry>> {
        let root = self.bucket_dir(bucket, false).await?;
        if !root.exists() {
            return Err(Error::NotExist);
        }

        blocking(move || {
            let mut out = Vec::new();
            // A directory of versions is not a folder: it is walked only for
            // the versions in it.
            let walker = WalkDir::new(&root).into_iter().filter_entry(|entry| {
                versions || !(entry.file_type().is_dir() && is_versions_dir(entry.path()))
            });
            for entry in walker {
                // What is removed while the walk is under way, as a test's
                // instance (a prefix) is when it ends, is not listed.
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(e) if is_not_found(&e) && e.depth() == 0 => return Err(Error::NotExist),
                    Err(e) if is_not_found(&e) => continue,
                    Err(e) => return Err(Error::Other(format!("walk error: {e}"))),
                };
                if entry.file_type().is_dir() {
                    continue;
                }
                let rel = entry
                    .path()
                    .strip_prefix(&root)
                    .map_err(|e| Error::Other(format!("strip prefix: {e}")))?;
                // Metadata sidecars and the store's own files hold no object;
                // a placeholder is reported as the folder it stands for.
                let (name, generation) = match ondisk::version_of(rel) {
                    Some((name, generation)) => (name, Some(generation)),
                    None => match ondisk::key_of(rel) {
                        Some(name) => (name, None),
                        None => continue,
                    },
                };
                let md = match entry.metadata() {
                    Ok(md) => md,
                    Err(e) if is_not_found(&e) => continue,
                    Err(e) => return Err(Error::Other(e.to_string())),
                };
                let modified = md
                    .modified()
                    .map(system_time_to_utc)
                    .unwrap_or_else(|_| Utc::now());
                out.push(WalkEntry {
                    name,
                    size: md.len(),
                    modified,
                    generation,
                });
            }
            // Guarantee lexical order by object name (the listing algorithm
            // relies on it to terminate early), and a name's live generation,
            // its latest, after its noncurrent ones.
            out.sort_by(|a, b| {
                (&a.name, a.generation.unwrap_or(i64::MAX))
                    .cmp(&(&b.name, b.generation.unwrap_or(i64::MAX)))
            });
            Ok(out)
        })
        .await
    }

    async fn read_meta(
        &self,
        base: &BaseUrl,
        bucket: &str,
        entry: &WalkEntry,
    ) -> Result<Option<Object>> {
        let Some(generation) = entry.generation else {
            return Ok(Some(
                self.read_meta_at(base, bucket, &entry.name, entry.size, entry.modified)
                    .await?,
            ));
        };
        let (_, meta_path) = self
            .files(bucket, &entry.name, false)
            .await?
            .version(generation);
        let obj = blocking(move || Ok(read_meta_file(&meta_path)?.unwrap_or_default())).await?;
        Ok(Some(finish_meta(
            base,
            obj,
            bucket,
            &entry.name,
            entry.size,
            entry.modified,
        )))
    }
}

/// Where [`Files::commit`] makes a generation live.
struct CommitTo<'a> {
    bucket: &'a str,
    filename: &'a str,
    /// Whether the live generation it replaces is kept.
    keep: bool,
    /// The class the generation gets when it names none.
    default_class: &'a str,
}

/// The directory, in the store's, that files are written in before they are
/// renamed into their place. Its name starts with a dot, which no bucket's
/// can.
const STAGING: &str = ".emustaging";

/// The files an object is kept in.
#[derive(Debug)]
struct Files {
    /// The live generation's bytes.
    content: PathBuf,
    /// The live generation's metadata.
    meta: PathBuf,
    /// The directory its noncurrent versions are kept in.
    versions: PathBuf,
}

/// One of an object's generations, found.
struct Found {
    content: PathBuf,
    meta_path: PathBuf,
    meta: Object,
    /// Whether it is the live generation.
    live: bool,
}

/// One of an object's generations, open for reading.
struct Open {
    meta: Object,
    file: std::fs::File,
    len: u64,
    modified: DateTime<Utc>,
}

impl Files {
    fn new(content: PathBuf) -> Self {
        Files {
            meta: meta_filename(&content),
            versions: ondisk::versions_dir(&content),
            content,
        }
    }

    /// The bytes and metadata of the noncurrent version `generation`.
    fn version(&self, generation: i64) -> (PathBuf, PathBuf) {
        let content = self.versions.join(generation.to_string());
        let meta = meta_filename(&content);
        (content, meta)
    }

    /// The live generation's metadata, or `None` if there is no live object.
    /// One written before metadata was kept has the defaults.
    fn live_meta(&self) -> Result<Option<Object>> {
        match std::fs::metadata(&self.content) {
            Ok(info) if info.is_file() => {}
            Ok(_) => return Ok(None),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::Io(e)),
        }
        Ok(Some(read_meta_file(&self.meta)?.unwrap_or_default()))
    }

    /// The generations of the noncurrent versions, in no order.
    fn noncurrent(&self) -> Result<Vec<i64>> {
        let entries = match std::fs::read_dir(&self.versions) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(Error::Io(e)),
        };
        let mut generations = Vec::new();
        for entry in entries {
            let name = entry?.file_name();
            if let Some(generation) = name.to_str().and_then(|n| n.parse().ok()) {
                generations.push(generation);
            }
        }
        Ok(generations)
    }

    /// Finds the generation `generation`; the live one for `None`.
    fn find(&self, generation: Option<i64>) -> Result<Option<Found>> {
        let live = self.live_meta()?;
        match (generation, live) {
            (None, None) => Ok(None),
            (None, Some(meta)) => Ok(Some(self.found_live(meta))),
            (Some(generation), Some(meta)) if meta.generation == generation => {
                Ok(Some(self.found_live(meta)))
            }
            (Some(generation), _) => {
                let (content, meta_path) = self.version(generation);
                if !content.is_file() {
                    return Ok(None);
                }
                Ok(Some(Found {
                    meta: read_meta_file(&meta_path)?.unwrap_or_default(),
                    content,
                    meta_path,
                    live: false,
                }))
            }
        }
    }

    fn found_live(&self, meta: Object) -> Found {
        Found {
            content: self.content.clone(),
            meta_path: self.meta.clone(),
            meta,
            live: true,
        }
    }

    /// Opens the generation `generation`, the live one for `None`, to read
    /// with the metadata it was written with.
    fn open(&self, generation: Option<i64>) -> Result<Option<Open>> {
        let _held = lock_object(&self.content);
        let Some(found) = self.find(generation)? else {
            return Ok(None);
        };
        let file = match std::fs::File::open(&found.content) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::Io(e)),
        };
        let info = file.metadata()?;
        let modified = info
            .modified()
            .map(system_time_to_utc)
            .unwrap_or_else(|_| Utc::now());
        Ok(Some(Open {
            meta: found.meta,
            file,
            len: info.len(),
            modified,
        }))
    }

    /// Makes the bytes staged at `staged` the live generation, stamping `m`
    /// as its metadata. The live generation it replaces is kept as a
    /// noncurrent version if `into.keep`; otherwise it is gone, but for the
    /// links other buckets or objects have to its file.
    fn commit(
        &self,
        staging: &Path,
        staged: &Path,
        into: CommitTo<'_>,
        m: &mut Object,
    ) -> Result<()> {
        let CommitTo {
            bucket,
            filename,
            keep,
            default_class,
        } = into;
        let committed = (|| -> Result<()> {
            let _held = lock_object(&self.content);
            let live = self.live_meta()?;
            let last = match &live {
                Some(live) => live.generation,
                None => self.noncurrent()?.into_iter().max().unwrap_or(0),
            };
            let now = Utc::now();
            stamp_generation(m, bucket, filename, now, last, default_class);
            let staged_meta = stage(staging, &serde_json::to_vec_pretty(&*m)?)?;
            let placed = (|| -> Result<()> {
                if let Some(live) = live.filter(|_| keep) {
                    self.archive(staging, live, now)?;
                }
                place(staged, &self.content)?;
                Ok(place(&staged_meta, &self.meta)?)
            })();
            if placed.is_err() {
                let _ = std::fs::remove_file(&staged_meta);
            }
            placed
        })();
        if committed.is_err() {
            let _ = std::fs::remove_file(staged);
        }
        committed
    }

    /// Moves the live generation, whose metadata is `live`, to the noncurrent
    /// versions, as no longer live from `now`. The object's lock is held.
    fn archive(&self, staging: &Path, mut live: Object, now: DateTime<Utc>) -> Result<()> {
        let (content, meta) = self.version(live.generation);
        live.time_deleted = rfc3339(now);
        let staged = stage(staging, &serde_json::to_vec_pretty(&live)?)?;
        std::fs::create_dir_all(&self.versions)?;
        std::fs::rename(&self.content, &content)?;
        place(&staged, &meta)?;
        remove_if_there(&self.meta)?;
        Ok(())
    }
}

/// Held while an object's files are read or changed, so that its bytes are
/// never read with another generation's metadata, nor its generations moved
/// by two writers at once. One of a fixed set, by the path of the object's
/// bytes: objects that share one wait on each other only as long as that
/// takes, which is a few renames, not a read or write of their bytes.
static OBJECT_LOCKS: [Mutex<()>; 64] = [const { Mutex::new(()) }; 64];

/// Takes the lock of the object whose live bytes are at `content`.
fn lock_object(content: &Path) -> MutexGuard<'static, ()> {
    let mut hasher = DefaultHasher::new();
    content.hash(&mut hasher);
    let stripe = (hasher.finish() % OBJECT_LOCKS.len() as u64) as usize;
    OBJECT_LOCKS[stripe]
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// A path in `staging` no other file has, which is made if need be.
fn staging_path(staging: &Path) -> io::Result<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    // With when this process started: one that died may have left files
    // under its process id, which a later one can be given.
    static STARTED: LazyLock<u128> = LazyLock::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    });
    sweep_if_due(staging);
    std::fs::create_dir_all(staging)?;
    Ok(staging.join(format!(
        "{}-{:x}-{}",
        std::process::id(),
        *STARTED,
        NEXT.fetch_add(1, Ordering::Relaxed)
    )))
}

/// How long a file in the staging directory may go unwritten before it is
/// taken for one a write left when it never finished (a crash, say), and
/// removed. As long as a resumable upload may go on: a file is made when its
/// upload begins, so one older than this belongs to no upload that has not
/// expired.
const STAGED_MAX_AGE: Duration = RESUMABLE_SESSION_LIFETIME;

/// How often a staging directory is looked through for such files.
const SWEEP_EVERY: Duration = Duration::from_secs(60 * 60);

/// When each staging directory was last looked through, by this process.
static SWEPT: LazyLock<Mutex<HashMap<PathBuf, Instant>>> = LazyLock::new(Default::default);

/// Removes what writes that never finished left in `staging`, if it has not
/// been looked through for [`SWEEP_EVERY`].
fn sweep_if_due(staging: &Path) {
    {
        let mut swept = SWEPT.lock().unwrap_or_else(|e| e.into_inner());
        if swept
            .get(staging)
            .is_some_and(|at| at.elapsed() < SWEEP_EVERY)
        {
            return;
        }
        swept.insert(staging.to_path_buf(), Instant::now());
    }
    if let Some(cutoff) = SystemTime::now().checked_sub(STAGED_MAX_AGE) {
        sweep(staging, cutoff);
    }
}

/// Removes the files (and the directories, from a fork that never finished)
/// in `staging` last written before `cutoff`. Best effort: what cannot be
/// removed is left for the next time.
fn sweep(staging: &Path, cutoff: SystemTime) {
    let Ok(entries) = std::fs::read_dir(staging) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(info) = entry.metadata() else {
            continue;
        };
        if !info.modified().is_ok_and(|modified| modified < cutoff) {
            continue;
        }
        let removed = if info.is_dir() {
            std::fs::remove_dir_all(entry.path())
        } else {
            std::fs::remove_file(entry.path())
        };
        match removed {
            Ok(()) => {
                tracing::debug!(path = %entry.path().display(), "removed a stale staged file")
            }
            Err(e) => {
                tracing::debug!(path = %entry.path().display(), error = %e, "could not remove a stale staged file")
            }
        }
    }
}

/// Writes `contents` to a new file in `staging`, to be [`place`]d.
fn stage(staging: &Path, contents: &[u8]) -> io::Result<PathBuf> {
    let path = staging_path(staging)?;
    if let Err(e) = std::fs::write(&path, contents) {
        let _ = std::fs::remove_file(&path);
        return Err(e);
    }
    Ok(path)
}

/// Renames the staged file `from` to `to`, in place of whatever is there.
fn place(from: &Path, to: &Path) -> io::Result<()> {
    let mut retried = false;
    loop {
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match std::fs::rename(from, to) {
            // A delete took the emptied directory away in between: once more.
            Err(e) if e.kind() == io::ErrorKind::NotFound && !retried => retried = true,
            placed => return placed,
        }
    }
}

fn remove_if_there(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Removes the now-empty directories above `path`, up to the bucket's
/// directory `root`.
fn remove_empty_parents(path: &Path, root: &Path) {
    let mut dir = path.parent();
    while let Some(d) = dir {
        if d.as_os_str().len() <= root.as_os_str().len() {
            break;
        }
        // Fails, and stops here, if it is not empty.
        if std::fs::remove_dir(d).is_err() {
            break;
        }
        dir = d.parent();
    }
}

/// Whether `path` is a directory of an object's noncurrent versions.
/// Whether a walk failed on something that is no longer there.
fn is_not_found(e: &walkdir::Error) -> bool {
    e.io_error()
        .is_some_and(|e| e.kind() == io::ErrorKind::NotFound)
}

fn is_versions_dir(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(VERSIONS_EXTENSION))
}

/// Reads the metadata file at `path`; `None` if there is none (as for a file
/// written before metadata was kept).
fn read_meta_file(path: &Path) -> Result<Option<Object>> {
    match std::fs::read(path) {
        Ok(buf) if buf.is_empty() => Ok(Some(Object::default())),
        Ok(buf) => Ok(Some(serde_json::from_slice(&buf).map_err(|e| {
            Error::Other(format!(
                "could not parse file attributes in {}: {e}",
                path.display()
            ))
        })?)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::Io(e)),
    }
}

/// Stored metadata, completed with what is not stored.
fn finish_meta(
    base: &BaseUrl,
    mut obj: Object,
    bucket: &str,
    filename: &str,
    size: u64,
    modified: DateTime<Utc>,
) -> Object {
    meta::init_meta_with_urls(base, &mut obj, bucket, filename, size);
    if obj.updated.is_empty() {
        obj.updated = rfc3339(modified);
    }
    obj
}

/// Runs blocking file work off the async threads.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| Error::Other(format!("store task failed: {e}")))?
}

/// Makes `dst` a copy of the directory `src`: a bucket's directory, or the
/// part of one that holds the objects under a prefix. A `src` that does not
/// exist copies as an empty directory.
///
/// The store writes a file only once (see the module docs), so the copy
/// shares the files: hard links, where the filesystem has them, and copies
/// where it does not. Each object is copied as one of its generations, bytes
/// and metadata together, even if it is written meanwhile; whether a write
/// made while the copy is made is in it is not said.
///
/// The store makes no symbolic links, so one is not its own: it is left out,
/// rather than copied, or followed to what it points at outside the store.
pub fn clone_tree(src: &Path, dst: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dst)?;
    let entries = match std::fs::read_dir(src) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    // A noncurrent version's files are moved there under its object's lock.
    let lock_path = src
        .to_str()
        .and_then(|s| s.strip_suffix(VERSIONS_EXTENSION))
        .map(PathBuf::from);
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            clone_tree(&entry.path(), &dst.join(&name))?;
            continue;
        }
        // A sidecar is copied with the file it describes.
        if name.to_str().is_some_and(|n| n.ends_with(META_EXTENSION)) {
            continue;
        }
        let from = entry.path();
        let from_meta = meta_filename(&from);
        let (to, to_meta) = (dst.join(&name), meta_filename(&dst.join(&name)));
        let unlinked = {
            let _held = lock_object(lock_path.as_deref().unwrap_or(&from));
            match link(&from, &to) {
                Ok(()) => match not_a_symlink(&from_meta).and_then(|()| link(&from_meta, &to_meta))
                {
                    Ok(()) => None,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                    Err(_) => Some((None, std::fs::read(&from_meta)?)),
                },
                // Deleted since it was listed.
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(_) => {
                    let file = std::fs::File::open(&from)?;
                    let meta =
                        match not_a_symlink(&from_meta).and_then(|()| std::fs::read(&from_meta)) {
                            Ok(meta) => meta,
                            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
                            Err(e) => return Err(e),
                        };
                    Some((Some(file), meta))
                }
            }
        };
        // No links here: copied, outside the lock.
        if let Some((file, meta)) = unlinked {
            if let Some(mut file) = file {
                io::copy(&mut file, &mut std::fs::File::create(&to)?)?;
            }
            if !meta.is_empty() {
                std::fs::write(&to_meta, meta)?;
            }
        }
    }
    Ok(())
}

/// Fails, as if there were nothing there, if `path` is a symbolic link: the
/// store makes none.
fn not_a_symlink(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(info) if info.file_type().is_symlink() => Err(io::ErrorKind::NotFound.into()),
        _ => Ok(()),
    }
}

/// Links `to` to the file at `from`, in place of any file there.
fn link(from: &Path, to: &Path) -> io::Result<()> {
    match std::fs::hard_link(from, to) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            std::fs::remove_file(to)?;
            std::fs::hard_link(from, to)
        }
        linked => linked,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gcs::ondisk::FOLDER_MARKER;
    use crate::gcs::store::same_meta;
    use crate::gcs::types::Versioning;
    use bytes::Bytes;

    async fn keys(store: &FileStore, bucket: &str) -> Vec<String> {
        store
            .walk(bucket, false)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect()
    }

    /// Every file under `dir`, relative to it.
    fn files(dir: &Path) -> Vec<String> {
        let mut files: Vec<String> = WalkDir::new(dir)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
            .map(|e| {
                e.path()
                    .strip_prefix(dir)
                    .unwrap()
                    .to_string_lossy()
                    .replace(std::path::MAIN_SEPARATOR, "/")
            })
            .collect();
        files.sort();
        files
    }

    #[tokio::test]
    async fn an_object_a_folder_and_the_bucket_each_have_a_place_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("objects");
        let store = FileStore::new(&root);
        store
            .add(
                "b",
                "docs/guide.md",
                Bytes::from_static(b"x").into(),
                &mut Object::default(),
            )
            .await
            .unwrap();
        store
            .add("b", "empty/", Bytes::new().into(), &mut Object::default())
            .await
            .unwrap();

        let object = store.local_path("b", "docs/guide.md").await.unwrap();
        assert!(object.is_file(), "{}", object.display());
        assert_eq!(object, root.join("b/docs/guide.md"));
        // A folder is its directory, not its placeholder, whether or not it has one.
        assert_eq!(
            store.local_path("b", "empty/").await.unwrap(),
            root.join("b/empty")
        );
        assert_eq!(
            store.local_path("b", "docs/").await.unwrap(),
            root.join("b/docs")
        );
        assert_eq!(store.local_path("b", "").await.unwrap(), root.join("b"));
        // And no key reaches outside the bucket.
        let outside = store.local_path("b", "../outside.txt").await.unwrap();
        assert!(outside.starts_with(root.join("b")), "{}", outside.display());
    }

    #[tokio::test]
    async fn a_key_never_leaves_its_bucket() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("objects");
        let store = FileStore::new(&root);
        let outside = dir.path().join("outside.txt");
        let absolute = outside.to_str().unwrap().to_string();
        let keys_in = [
            "../outside.txt",
            "../../outside.txt",
            absolute.as_str(),
            "a/../../b",
            "/",
        ];
        for key in keys_in {
            store
                .add(
                    "b",
                    key,
                    Bytes::from_static(b"x").into(),
                    &mut Object::default(),
                )
                .await
                .unwrap();
        }
        assert!(!outside.exists());
        // Everything is in the bucket's directory, and nothing beside it.
        let stored = files(dir.path());
        assert!(
            stored.iter().all(|f| f.starts_with("objects/b/")),
            "{stored:?}"
        );
        let mut expected: Vec<String> = keys_in.iter().map(|k| k.to_string()).collect();
        expected.sort();
        assert_eq!(keys(&store, "b").await, expected);
        for key in keys_in {
            let (_, body) = store
                .get(&BaseUrl::none(), "b", key, None)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&body.into_bytes().await.unwrap()[..], b"x");
            store.delete("b", key, None).await.unwrap();
        }
        assert!(keys(&store, "b").await.is_empty());
        // A bucket's name is one directory's, too.
        for bucket in ["..", "../x", ""] {
            assert!(store.create_bucket(bucket).await.is_err(), "{bucket:?}");
        }
    }

    #[tokio::test]
    async fn keys_that_differ_in_case_are_objects_of_their_own() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileStore::new(dir.path());
        for (key, contents) in [
            ("Docs/a.txt", "upper"),
            ("docs/a.txt", "lower"),
            ("\u{e9}", "nfc"),
            ("e\u{301}", "nfd"),
        ] {
            store
                .add(
                    "b",
                    key,
                    Bytes::from(contents).into(),
                    &mut Object::default(),
                )
                .await
                .unwrap();
        }
        assert_eq!(
            keys(&store, "b").await,
            ["Docs/a.txt", "docs/a.txt", "e\u{301}", "\u{e9}"]
        );
        let (_, upper) = store
            .get(&BaseUrl::none(), "b", "Docs/a.txt", None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&upper.into_bytes().await.unwrap()[..], b"upper");
    }

    #[tokio::test]
    async fn names_cloud_storage_refuses_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileStore::new(dir.path());
        for key in ["", ".", "..", "a\nb"] {
            let refused = store
                .add("b", key, Bytes::new().into(), &mut Object::default())
                .await
                .unwrap_err();
            assert_eq!(refused.status(), http::StatusCode::BAD_REQUEST, "{key:?}");
        }
    }

    /// A bucket as the store wrote it before keys were escaped.
    fn legacy_bucket(root: &Path) {
        let bucket = root.join("b");
        std::fs::create_dir_all(bucket.join("Docs")).unwrap();
        std::fs::create_dir_all(bucket.join("empty")).unwrap();
        std::fs::write(bucket.join("Docs/Photo.png"), "photo").unwrap();
        std::fs::write(
            bucket.join("Docs/Photo.png.emumeta"),
            r#"{"contentType":"image/png"}"#,
        )
        .unwrap();
        std::fs::write(bucket.join("plain.txt"), "plain").unwrap();
        std::fs::write(bucket.join("empty").join(FOLDER_MARKER), "").unwrap();
        std::fs::write(bucket.join("100%!.txt"), "odd").unwrap();
    }

    #[tokio::test]
    async fn a_bucket_written_before_escaping_is_moved_over_once() {
        let dir = tempfile::tempdir().unwrap();
        legacy_bucket(dir.path());
        let store = FileStore::new(dir.path());

        assert_eq!(
            keys(&store, "b").await,
            ["100%!.txt", "Docs/Photo.png", "empty/", "plain.txt"]
        );
        let photo = store
            .get_meta(&BaseUrl::none(), "b", "Docs/Photo.png", None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(photo.content_type, "image/png");
        assert_eq!(
            files(&dir.path().join("b")),
            [
                "!docs/!photo.png",
                "!docs/!photo.png.emumeta",
                ".emulayout",
                "100%25%21.txt",
                "empty/.emufolder",
                "plain.txt",
            ]
        );
        // Nothing is left beside the bucket.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        // Another store over the directory, as after a restart, reads it as
        // it is now rather than moving it again.
        PREPARED.lock().unwrap().clear();
        let again = FileStore::new(dir.path());
        assert_eq!(keys(&again, "b").await.len(), 4);
        assert!(dir.path().join("b/!docs/!photo.png").is_file());
    }

    #[tokio::test]
    async fn a_bucket_written_before_escaping_is_forked() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("one");
        legacy_bucket(&root);
        // Nor a directory that holds nothing, nor one of stores with marked
        // buckets, as `encore test` keeps, is one.
        std::fs::create_dir_all(root.join("nothing/in/here")).unwrap();
        for store in ["test/run", "test/fixtures"] {
            write(&FileStore::new(root.join(store)), "t", "a", "test").await;
        }
        let store = FileStore::new(&root);
        assert_eq!(store.buckets().await.unwrap(), ["b"]);

        let other = FileStore::new(dir.path().join("two"));
        store.fork_bucket("b", &other, "b").await.unwrap();
        // Moved over in the parent as well, and marked in both.
        for (store, bucket) in [(&store, "one/b"), (&other, "two/b")] {
            assert_eq!(
                keys(store, "b").await,
                ["100%!.txt", "Docs/Photo.png", "empty/", "plain.txt"]
            );
            assert!(dir.path().join(bucket).join(LAYOUT_MARKER).exists());
        }
        assert_eq!(store.buckets().await.unwrap(), ["b"]);
    }

    #[tokio::test]
    async fn a_move_that_stopped_part_way_is_finished() {
        let dir = tempfile::tempdir().unwrap();
        legacy_bucket(dir.path());
        let bucket = dir.path().join("b");
        // Stopped after one file had moved.
        let staging = dir.path().join(".b.escaping");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::rename(bucket.join("plain.txt"), staging.join("plain.txt")).unwrap();
        let store = FileStore::new(dir.path());
        assert_eq!(
            keys(&store, "b").await,
            ["100%!.txt", "Docs/Photo.png", "empty/", "plain.txt"]
        );

        // Stopped after the old directory was gone, before the new one took
        // its place.
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join(".b.escaping");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("!a.txt"), "a").unwrap();
        std::fs::write(staging.join(LAYOUT_MARKER), LAYOUT_VERSION).unwrap();
        let store = FileStore::new(dir.path());
        assert_eq!(keys(&store, "b").await, ["A.txt"]);
    }

    #[tokio::test]
    async fn folder_placeholders_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileStore::new(dir.path());
        store.create_bucket("b").await.unwrap();
        for name in ["a/", "a/x.txt", "empty/"] {
            store
                .add("b", name, Bytes::new().into(), &mut Object::default())
                .await
                .unwrap();
        }

        let names: Vec<String> = store
            .walk("b", false)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, ["a/", "a/x.txt", "empty/"]);
        assert!(dir.path().join("b/empty").join(FOLDER_MARKER).is_file());

        let meta = store
            .get_meta(&BaseUrl::none(), "b", "empty/", None)
            .await
            .unwrap();
        assert_eq!(meta.map(|o| o.size), Some(0));

        // Deleting the placeholder removes the folder it kept alive.
        store.delete("b", "empty/", None).await.unwrap();
        assert!(!dir.path().join("b/empty").exists());
        assert!(
            store
                .get_meta(&BaseUrl::none(), "b", "empty/", None)
                .await
                .unwrap()
                .is_none()
        );
    }

    async fn read(store: &FileStore, bucket: &str, key: &str, generation: Option<i64>) -> String {
        let (_, body) = store
            .get(&BaseUrl::none(), bucket, key, generation)
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("{bucket}/{key} at {generation:?} not found"));
        String::from_utf8(body.into_bytes().await.unwrap().to_vec()).unwrap()
    }

    async fn write(store: &FileStore, bucket: &str, key: &str, contents: &str) -> Object {
        let mut meta = Object::default();
        store
            .add(
                bucket,
                key,
                Bytes::from(contents.to_string()).into(),
                &mut meta,
            )
            .await
            .unwrap();
        meta
    }

    #[tokio::test]
    async fn a_write_replaces_a_file_rather_than_writing_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileStore::new(dir.path());
        write(&store, "b", "a.txt", "first").await;
        let (_, open) = store
            .get(&BaseUrl::none(), "b", "a.txt", None)
            .await
            .unwrap()
            .unwrap();
        let linked = dir.path().join("linked");
        std::fs::hard_link(dir.path().join("b/a.txt"), &linked).unwrap();

        let second = write(&store, "b", "a.txt", "second, longer").await;

        assert_eq!(read(&store, "b", "a.txt", None).await, "second, longer");
        assert_eq!(&open.into_bytes().await.unwrap()[..], b"first");
        assert_eq!(std::fs::read_to_string(&linked).unwrap(), "first");
        // Nothing is left where it was written first.
        assert_eq!(files(&dir.path().join(STAGING)), Vec::<String>::new());
        // Not kept: the bucket does not keep versions.
        let all = store.walk("b", true).await.unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].generation, None);
        let meta = store
            .get_meta(&BaseUrl::none(), "b", "a.txt", Some(second.generation))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(meta.size, 14);
    }

    #[tokio::test]
    async fn a_bucket_that_keeps_versions_keeps_what_is_overwritten_and_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileStore::new(dir.path());
        store.set_versioning("b", true).await.unwrap();
        let bucket = store.get_bucket_meta(&BaseUrl::none(), "b").await.unwrap();
        assert_eq!(
            bucket.unwrap().versioning,
            Some(Versioning { enabled: true })
        );

        let first = write(&store, "b", "Docs/a.txt", "first").await;
        let second = write(&store, "b", "Docs/a.txt", "second").await;
        assert!(second.generation > first.generation);
        assert_eq!(read(&store, "b", "Docs/a.txt", None).await, "second");
        assert_eq!(
            read(&store, "b", "Docs/a.txt", Some(first.generation)).await,
            "first"
        );
        assert_eq!(
            read(&store, "b", "Docs/a.txt", Some(second.generation)).await,
            "second"
        );
        let old = store
            .get_meta(&BaseUrl::none(), "b", "Docs/a.txt", Some(first.generation))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(old.generation, first.generation);
        assert_eq!(old.size, 5);
        assert!(!old.time_deleted.is_empty());

        // Deleted, the live one is kept too.
        store.delete("b", "Docs/a.txt", None).await.unwrap();
        assert!(
            store
                .get_meta(&BaseUrl::none(), "b", "Docs/a.txt", None)
                .await
                .unwrap()
                .is_none()
        );
        assert!(keys(&store, "b").await.is_empty());
        let versions: Vec<(String, Option<i64>)> = store
            .walk("b", true)
            .await
            .unwrap()
            .into_iter()
            .map(|e| (e.name, e.generation))
            .collect();
        assert_eq!(
            versions,
            [
                ("Docs/a.txt".to_string(), Some(first.generation)),
                ("Docs/a.txt".to_string(), Some(second.generation)),
            ]
        );
        assert_eq!(
            files(&dir.path().join("b")),
            [
                format!("!docs/a.txt.emugens/{}", first.generation),
                format!("!docs/a.txt.emugens/{}.emumeta", first.generation),
                format!("!docs/a.txt.emugens/{}", second.generation),
                format!("!docs/a.txt.emugens/{}.emumeta", second.generation),
                ".emubucket".to_string(),
                ".emulayout".to_string(),
            ]
        );
        // A write after the delete comes after every generation before it.
        let third = write(&store, "b", "Docs/a.txt", "third").await;
        assert!(third.generation > second.generation);

        // A generation deleted is gone for good.
        store
            .delete("b", "Docs/a.txt", Some(first.generation))
            .await
            .unwrap();
        assert!(matches!(
            store
                .delete("b", "Docs/a.txt", Some(first.generation))
                .await,
            Err(Error::NotExist)
        ));
        store
            .delete("b", "Docs/a.txt", Some(second.generation))
            .await
            .unwrap();
        store
            .delete("b", "Docs/a.txt", Some(third.generation))
            .await
            .unwrap();
        assert!(store.walk("b", true).await.unwrap().is_empty());
        assert!(!dir.path().join("b/!docs").exists());

        // Turned off, an overwrite is not kept, but what was kept stays.
        let kept = write(&store, "b", "x", "kept").await;
        write(&store, "b", "x", "live").await;
        store.set_versioning("b", false).await.unwrap();
        write(&store, "b", "x", "replaced").await;
        let generations: Vec<Option<i64>> = store
            .walk("b", true)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.generation)
            .collect();
        assert_eq!(generations, [Some(kept.generation), None]);
        assert_eq!(read(&store, "b", "x", None).await, "replaced");
    }

    #[tokio::test]
    async fn the_metadata_of_a_noncurrent_version_can_be_changed() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileStore::new(dir.path());
        store.set_versioning("b", true).await.unwrap();
        let first = write(&store, "b", "a", "first").await;
        write(&store, "b", "a", "second").await;

        let mut meta = store
            .get_meta(&BaseUrl::none(), "b", "a", Some(first.generation))
            .await
            .unwrap()
            .unwrap();
        meta.metadata.insert("k".into(), "v".into());
        store
            .update_meta("b", "a", Some(first.generation), &mut meta, 2)
            .await
            .unwrap();
        let changed = store
            .get_meta(&BaseUrl::none(), "b", "a", Some(first.generation))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(changed.metadata.get("k").map(String::as_str), Some("v"));
        assert_eq!(changed.metageneration, 2);
        assert!(!changed.time_deleted.is_empty());
        let live = store
            .get_meta(&BaseUrl::none(), "b", "a", None)
            .await
            .unwrap()
            .unwrap();
        assert!(live.metadata.is_empty());
    }

    #[tokio::test]
    async fn a_copy_shares_its_source_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileStore::new(dir.path());
        store.set_versioning("b", true).await.unwrap();
        let first = write(&store, "b", "a", "first").await;
        write(&store, "b", "a", "second").await;

        assert!(
            store
                .copy("b", "a", None, "c", "copy", same_meta())
                .await
                .unwrap()
        );
        assert!(
            store
                .copy(
                    "b",
                    "a",
                    Some(first.generation),
                    "c",
                    "restored",
                    same_meta()
                )
                .await
                .unwrap()
        );
        assert!(
            !store
                .copy("b", "missing", None, "c", "x", same_meta())
                .await
                .unwrap()
        );
        assert_eq!(read(&store, "c", "copy", None).await, "second");
        let restored = store
            .get_meta(&BaseUrl::none(), "c", "restored", None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(read(&store, "c", "restored", None).await, "first");
        // A copy of a noncurrent version is a live object of its own.
        assert!(restored.time_deleted.is_empty());
        assert_ne!(restored.generation, first.generation);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let ino = |p: &str| std::fs::metadata(dir.path().join(p)).unwrap().ino();
            assert_eq!(ino("b/a"), ino("c/copy"));
        }
        // And the source's next write leaves it as it is.
        write(&store, "b", "a", "third").await;
        assert_eq!(read(&store, "c", "copy", None).await, "second");
    }

    #[tokio::test]
    async fn a_fork_shares_files_until_either_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileStore::new(dir.path().join("one"));
        let other = FileStore::new(dir.path().join("two"));
        store.set_versioning("b", true).await.unwrap();
        let first = write(&store, "b", "Docs/a.txt", "first").await;
        write(&store, "b", "Docs/a.txt", "second").await;
        write(&store, "b", "empty/", "").await;

        store.fork_bucket("b", &other, "f").await.unwrap();
        store.fork_bucket("b", &store, "g").await.unwrap();
        assert_eq!(
            store
                .fork_bucket("b", &store, "g")
                .await
                .unwrap_err()
                .status(),
            http::StatusCode::CONFLICT
        );
        assert!(matches!(
            store.fork_bucket("missing", &store, "h").await,
            Err(Error::NotExist)
        ));
        // The staging directory forking wrote through is no bucket.
        assert!(dir.path().join("one").join(STAGING).exists());
        assert_eq!(store.buckets().await.unwrap(), ["b", "g"]);
        assert_eq!(other.buckets().await.unwrap(), ["f"]);
        // Nor is a directory of buckets beside them, as `encore test` keeps.
        let tests = FileStore::new(dir.path().join("one").join("test"));
        write(&tests, "t", "a", "test").await;
        assert_eq!(store.buckets().await.unwrap(), ["b", "g"]);
        let none = FileStore::new(dir.path().join("none"));
        assert_eq!(none.buckets().await.unwrap(), Vec::<String>::new());

        for (store, bucket) in [(&other, "f"), (&store, "g")] {
            assert_eq!(keys(store, bucket).await, ["Docs/a.txt", "empty/"]);
            assert_eq!(read(store, bucket, "Docs/a.txt", None).await, "second");
            assert_eq!(
                read(store, bucket, "Docs/a.txt", Some(first.generation)).await,
                "first"
            );
            // The settings came along.
            let meta = store.get_bucket_meta(&BaseUrl::none(), bucket).await;
            assert!(meta.unwrap().unwrap().versioning.is_some());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let ino = |p: &str| std::fs::metadata(dir.path().join(p)).unwrap().ino();
            assert_eq!(ino("one/b/!docs/a.txt"), ino("two/f/!docs/a.txt"));
        }

        // Each goes its own way from here.
        write(&other, "f", "Docs/a.txt", "forked").await;
        other.delete("f", "empty/", None).await.unwrap();
        assert_eq!(read(&store, "b", "Docs/a.txt", None).await, "second");
        assert_eq!(keys(&store, "b").await, ["Docs/a.txt", "empty/"]);
        write(&store, "b", "Docs/a.txt", "original").await;
        assert_eq!(read(&other, "f", "Docs/a.txt", None).await, "forked");
        assert_eq!(read(&store, "g", "Docs/a.txt", None).await, "second");
    }

    #[tokio::test]
    async fn a_prefix_is_cloned_with_its_versions() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileStore::new(dir.path());
        store.set_versioning("b", true).await.unwrap();
        let first = write(&store, "b", "run1/a", "first").await;
        write(&store, "b", "run1/a", "second").await;
        write(&store, "b", "other/a", "other").await;

        clone_tree(&dir.path().join("b/run1"), &dir.path().join("b/run2")).unwrap();
        assert_eq!(keys(&store, "b").await, ["other/a", "run1/a", "run2/a"]);
        assert_eq!(read(&store, "b", "run2/a", None).await, "second");
        assert_eq!(
            read(&store, "b", "run2/a", Some(first.generation)).await,
            "first"
        );
        // Nothing there clones as an empty directory.
        clone_tree(&dir.path().join("b/none"), &dir.path().join("b/run3")).unwrap();
        assert!(dir.path().join("b/run3").is_dir());
    }

    #[tokio::test]
    async fn what_writes_left_unfinished_long_ago_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileStore::new(dir.path());
        let staging = dir.path().join(STAGING);
        let long_ago = SystemTime::now() - STAGED_MAX_AGE - Duration::from_secs(60);
        std::fs::create_dir_all(staging.join("fork/b")).unwrap();
        for (name, old) in [("crashed", true), ("paused", false), ("fork/b/x", true)] {
            let file = std::fs::File::create(staging.join(name)).unwrap();
            if old {
                file.set_modified(long_ago).unwrap();
            }
        }
        std::fs::File::open(staging.join("fork"))
            .unwrap()
            .set_modified(long_ago)
            .unwrap();

        // Looked through when the store next stages something.
        let staged = store.stage().await.unwrap();
        let left: Vec<String> = std::fs::read_dir(&staging)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left.len(), 2, "{left:?}");
        assert!(left.contains(&"paused".to_string()), "{left:?}");
        let pid = format!("{}-", std::process::id());
        assert!(left.iter().any(|name| name.starts_with(&pid)), "{left:?}");

        // Not again within the hour: one left now stays until then.
        drop(staged);
        let file = std::fs::File::create(staging.join("crashed")).unwrap();
        file.set_modified(long_ago).unwrap();
        store.stage().await.unwrap();
        assert!(staging.join("crashed").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_clone_leaves_out_symbolic_links() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let store = FileStore::new(dir.path().join("store"));
        write(&store, "b", "a.txt", "a").await;
        write(&store, "b", "b.txt", "b").await;
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret"), "secret").unwrap();
        let bucket = dir.path().join("store/b");
        symlink(outside.join("secret"), bucket.join("linked.txt")).unwrap();
        symlink(&outside, bucket.join("linked-dir")).unwrap();
        // A sidecar that is a link is left out too, and its object kept.
        std::fs::remove_file(bucket.join("b.txt.emumeta")).unwrap();
        symlink(outside.join("secret"), bucket.join("b.txt.emumeta")).unwrap();

        let fork = dir.path().join("fork");
        clone_tree(&bucket, &fork).unwrap();
        assert_eq!(
            files(&fork),
            [".emulayout", "a.txt", "a.txt.emumeta", "b.txt"]
        );
        assert_eq!(std::fs::read_to_string(fork.join("b.txt")).unwrap(), "b");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_walk_leaves_out_what_is_removed_under_it() {
        // A test's instance of a bucket is a prefix of it, removed whole when
        // the test ends, while other tests list theirs.
        let dir = tempfile::tempdir().unwrap();
        let store = FileStore::new(dir.path());
        write(&store, "b", "mine/a.txt", "a").await;
        let theirs = dir.path().join("b/theirs");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let churn = std::thread::spawn({
            let stop = stop.clone();
            move || {
                while !stop.load(Ordering::Relaxed) {
                    for i in 0..20 {
                        let sub = theirs.join(format!("d{i}"));
                        std::fs::create_dir_all(&sub).unwrap();
                        std::fs::write(sub.join("x.txt"), "x").unwrap();
                    }
                    std::fs::remove_dir_all(&theirs).unwrap();
                }
            }
        });

        for _ in 0..500 {
            let names: Vec<String> = store
                .walk("b", false)
                .await
                .unwrap()
                .into_iter()
                .map(|e| e.name)
                .filter(|name| name.starts_with("mine/"))
                .collect();
            assert_eq!(names, ["mine/a.txt"]);
        }
        stop.store(true, Ordering::Relaxed);
        churn.join().unwrap();
    }
}
