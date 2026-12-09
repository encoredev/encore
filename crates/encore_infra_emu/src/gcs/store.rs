//! The storage backend abstraction (port of `store.go`).

use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, SecondsFormat, Utc};
use md5::{Digest, Md5};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio_stream::{Stream, StreamExt};
use tokio_util::io::ReaderStream;

use super::error::Result;
use super::meta::{self, BaseUrl};
use super::types::{Bucket, BucketSettings, Object};

/// An object discovered while walking a bucket. The Go `Walk` yields a
/// filename plus `os.FileInfo`; we carry the bits the listing actually needs
/// (size and mod time), objects only — no directory entries.
#[derive(Debug, Clone)]
pub struct WalkEntry {
    /// The object name, relative to the bucket.
    pub name: String,
    pub size: u64,
    pub modified: DateTime<Utc>,
    /// The generation of a noncurrent version; `None` for the live one.
    pub generation: Option<i64>,
}

/// An interface to either on-disk or in-memory storage (port of the `Store`
/// interface). `None` returns model Go's nil-object "not found" sentinel.
///
/// An object has at most one live generation and, in a bucket that keeps
/// versions, any number of noncurrent ones. A `generation` of `None` means the
/// live one; `Some` names any generation, live or not.
#[async_trait]
pub trait Store: Send + Sync + std::fmt::Debug {
    /// Creates a bucket; no error if the bucket already exists.
    async fn create_bucket(&self, bucket: &str) -> Result<()>;

    /// Sets whether the bucket keeps an object it overwrites or deletes, as a
    /// noncurrent version; creates the bucket if it does not exist. Versions
    /// already kept stay when it is turned off. Its other settings stay as
    /// they are.
    async fn set_versioning(&self, bucket: &str, enabled: bool) -> Result<()> {
        let mut settings = self.bucket_settings(bucket).await?.unwrap_or_default();
        settings.versioning = Some(enabled);
        self.set_bucket_settings(bucket, settings).await
    }

    /// The bucket's settings; `None` if none were ever set (or there is no
    /// such bucket).
    async fn bucket_settings(&self, bucket: &str) -> Result<Option<BucketSettings>>;

    /// Replaces the bucket's settings; creates the bucket if it does not
    /// exist.
    async fn set_bucket_settings(&self, bucket: &str, settings: BucketSettings) -> Result<()>;

    /// The names of the buckets, sorted.
    async fn list_buckets(&self) -> Result<Vec<String>>;

    /// Returns a bucket's metadata, or `None` if it does not exist.
    async fn get_bucket_meta(&self, base: &BaseUrl, bucket: &str) -> Result<Option<Bucket>>;

    /// Returns an object's metadata and contents, or `None` if it does not exist.
    async fn get(
        &self,
        base: &BaseUrl,
        bucket: &str,
        filename: &str,
        generation: Option<i64>,
    ) -> Result<Option<(Object, ObjectBody)>>;

    /// Returns an object's metadata, or `None` if it does not exist.
    async fn get_meta(
        &self,
        base: &BaseUrl,
        bucket: &str,
        filename: &str,
        generation: Option<i64>,
    ) -> Result<Option<Object>>;

    /// A place to write a new object's bytes as they arrive, to
    /// [`add`](Store::add) once they all have: in a file of the store's own
    /// for a store on disk, so that adding it moves no bytes.
    async fn stage(&self) -> Result<Staged>;

    /// Creates (or replaces) the specified object, stamping `meta` with the new
    /// generation/etag/timestamps in place. The object it replaces is kept as
    /// a noncurrent version if the bucket keeps versions.
    async fn add(
        &self,
        bucket: &str,
        filename: &str,
        contents: Staged,
        meta: &mut Object,
    ) -> Result<()>;

    /// Updates the given generation's metadata.
    async fn update_meta(
        &self,
        bucket: &str,
        filename: &str,
        generation: Option<i64>,
        meta: &mut Object,
        metagen: i64,
    ) -> Result<()>;

    /// Copies the object (as [`add`](Store::add) would write it, without
    /// reading it through memory where the store can help it); returns
    /// `false` if the source does not exist. `meta` makes the copy's
    /// metadata from the source's; [`same_meta`] keeps it.
    async fn copy(
        &self,
        src_bucket: &str,
        src_file: &str,
        src_generation: Option<i64>,
        dst_bucket: &str,
        dst_file: &str,
        meta: CopyMeta,
    ) -> Result<bool>;

    /// Deletes the object (or, with an empty filename, the bucket). Returns
    /// [`Error::NotExist`](super::error::Error::NotExist) if it doesn't exist.
    ///
    /// Without a generation the live object goes, kept as a noncurrent version
    /// if the bucket keeps versions; with one, that generation goes for good.
    async fn delete(&self, bucket: &str, filename: &str, generation: Option<i64>) -> Result<()>;

    /// Lists the live objects in the bucket, sorted lexically by name; with
    /// `versions`, the noncurrent versions as well, each name's in order of
    /// generation before its live one.
    async fn walk(&self, bucket: &str, versions: bool) -> Result<Vec<WalkEntry>>;

    /// Builds object metadata for a known file (used while listing).
    async fn read_meta(
        &self,
        base: &BaseUrl,
        bucket: &str,
        entry: &WalkEntry,
    ) -> Result<Option<Object>>;
}

/// Makes a copy's metadata from its source's, as [`Store::copy`] takes it.
pub type CopyMeta = Box<dyn FnOnce(Object) -> Object + Send>;

/// A copy's metadata is its source's.
pub fn same_meta() -> CopyMeta {
    Box::new(|meta| meta)
}

/// The size of the chunks an object is streamed in.
const CHUNK: usize = 64 * 1024;

/// An object's contents as read: in memory, or an open file that is read as
/// it is sent. The file was opened when the object was read, so it holds that
/// generation's bytes whatever is written after.
#[derive(Debug)]
pub struct ObjectBody(Contents);

#[derive(Debug)]
enum Contents {
    Bytes(Bytes),
    File { file: std::fs::File, len: u64 },
}

/// A stream of an object's contents.
pub type ObjectStream = Pin<Box<dyn Stream<Item = std::io::Result<Bytes>> + Send>>;

impl ObjectBody {
    pub fn from_bytes(bytes: Bytes) -> Self {
        ObjectBody(Contents::Bytes(bytes))
    }

    /// The contents of `file`, which holds `len` bytes.
    pub(crate) fn from_file(file: std::fs::File, len: u64) -> Self {
        ObjectBody(Contents::File { file, len })
    }

    /// The size of the contents, in bytes.
    pub fn len(&self) -> u64 {
        match &self.0 {
            Contents::Bytes(bytes) => bytes.len() as u64,
            Contents::File { len, .. } => *len,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Reads the whole of the contents into memory.
    pub async fn into_bytes(self) -> std::io::Result<Bytes> {
        match self.0 {
            Contents::Bytes(bytes) => Ok(bytes),
            Contents::File { file, len } => tokio::task::spawn_blocking(move || {
                let mut out = Vec::with_capacity(len as usize);
                file.take(len).read_to_end(&mut out)?;
                Ok(Bytes::from(out))
            })
            .await
            .map_err(std::io::Error::other)?,
        }
    }

    /// Streams `len` bytes of the contents, starting `offset` bytes in.
    pub fn into_stream(self, offset: u64, len: u64) -> std::io::Result<ObjectStream> {
        match self.0 {
            Contents::Bytes(bytes) => {
                let end = bytes.len().min((offset + len) as usize);
                let start = (offset as usize).min(end);
                Ok(Box::pin(tokio_stream::once(Ok(bytes.slice(start..end)))))
            }
            Contents::File { mut file, .. } => {
                file.seek(SeekFrom::Start(offset))?;
                let reader = tokio::fs::File::from_std(file).take(len);
                Ok(Box::pin(ReaderStream::with_capacity(reader, CHUNK)))
            }
        }
    }
}

/// Formats a timestamp the way the Go emulator does (RFC3339 with nanoseconds).
pub(crate) fn rfc3339(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

/// A new object's bytes, written as they arrive: in memory, or in a file
/// that [`Store::add`] moves into place. A file that is never added is
/// removed when this is dropped.
pub struct Staged {
    contents: StagedContents,
    len: u64,
    /// The MD5 of what is written, as it is written; `None` once some of it
    /// is taken back, when it is worked out from what is left instead.
    md5: Option<Md5>,
}

enum StagedContents {
    Memory(Vec<Bytes>),
    File {
        /// `None` once it is handed over.
        path: Option<PathBuf>,
        file: tokio::fs::File,
    },
}

/// What a [`Staged`] holds, once it is all written.
pub(crate) enum Finished {
    Bytes(Bytes),
    /// A file of the store's, which is now the caller's to move or remove.
    File(PathBuf),
}

impl Staged {
    /// Bytes kept in memory.
    pub fn in_memory() -> Self {
        Staged {
            contents: StagedContents::Memory(Vec::new()),
            len: 0,
            md5: Some(Md5::new()),
        }
    }

    /// Bytes written to a new file at `path`.
    pub(crate) async fn in_file(path: PathBuf) -> std::io::Result<Self> {
        // Read too, to hash it again once some of it is taken back.
        let file = tokio::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .await?;
        Ok(Staged {
            contents: StagedContents::File {
                path: Some(path),
                file,
            },
            len: 0,
            md5: Some(Md5::new()),
        })
    }

    /// How many bytes are written.
    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Writes `chunk` after what is written.
    pub async fn write(&mut self, chunk: Bytes) -> std::io::Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        match &mut self.contents {
            StagedContents::Memory(chunks) => chunks.push(chunk.clone()),
            StagedContents::File { file, .. } => file.write_all(&chunk).await?,
        }
        if let Some(md5) = &mut self.md5 {
            md5.update(&chunk);
        }
        self.len += chunk.len() as u64;
        Ok(())
    }

    /// Writes all of `stream` after what is written; returns how many bytes
    /// it held.
    pub async fn write_all<S, E>(&mut self, mut stream: S) -> std::io::Result<u64>
    where
        S: Stream<Item = std::result::Result<Bytes, E>> + Unpin,
        E: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let before = self.len;
        while let Some(chunk) = stream.next().await {
            self.write(chunk.map_err(std::io::Error::other)?).await?;
        }
        Ok(self.len - before)
    }

    /// Keeps only the first `len` bytes written.
    pub(crate) async fn truncate(&mut self, len: u64) -> std::io::Result<()> {
        if len >= self.len {
            return Ok(());
        }
        match &mut self.contents {
            StagedContents::Memory(chunks) => {
                let mut kept = 0u64;
                chunks.retain_mut(|chunk| {
                    let keep = (len - kept).min(chunk.len() as u64);
                    chunk.truncate(keep as usize);
                    kept += keep;
                    keep > 0
                });
            }
            StagedContents::File { file, .. } => {
                file.flush().await?;
                file.set_len(len).await?;
                file.seek(SeekFrom::Start(len)).await?;
            }
        }
        self.len = len;
        self.md5 = None;
        Ok(())
    }

    /// The MD5 hash of what is written.
    pub(crate) async fn md5(&mut self) -> std::io::Result<[u8; 16]> {
        if let Some(md5) = &self.md5 {
            return Ok(md5.clone().finalize().into());
        }
        let mut md5 = Md5::new();
        match &mut self.contents {
            StagedContents::Memory(chunks) => chunks.iter().for_each(|c| md5.update(c)),
            StagedContents::File { file, .. } => {
                file.flush().await?;
                file.seek(SeekFrom::Start(0)).await?;
                let mut buf = vec![0; CHUNK];
                loop {
                    let n = file.read(&mut buf).await?;
                    if n == 0 {
                        break;
                    }
                    md5.update(&buf[..n]);
                }
            }
        }
        let digest = md5.clone().finalize().into();
        self.md5 = Some(md5);
        Ok(digest)
    }

    /// Writes what `other` holds after what is written.
    pub(crate) async fn append(&mut self, other: Staged) -> std::io::Result<()> {
        match other.finish().await? {
            Finished::Bytes(bytes) => self.write(bytes).await,
            Finished::File(path) => {
                let appended = async {
                    let mut file = tokio::fs::File::open(&path).await?;
                    let mut buf = vec![0; CHUNK];
                    loop {
                        let n = file.read(&mut buf).await?;
                        if n == 0 {
                            return Ok(());
                        }
                        self.write(Bytes::copy_from_slice(&buf[..n])).await?;
                    }
                }
                .await;
                let _ = tokio::fs::remove_file(&path).await;
                appended
            }
        }
    }

    /// What is written, now that all of it is.
    pub(crate) async fn finish(mut self) -> std::io::Result<Finished> {
        match &mut self.contents {
            StagedContents::Memory(chunks) => Ok(Finished::Bytes(concat(std::mem::take(chunks)))),
            StagedContents::File { path, file } => {
                file.flush().await?;
                Ok(Finished::File(path.take().expect("handed over only once")))
            }
        }
    }

    /// What is written, in memory.
    pub async fn into_bytes(self) -> std::io::Result<Bytes> {
        match self.finish().await? {
            Finished::Bytes(bytes) => Ok(bytes),
            Finished::File(path) => {
                let read = tokio::fs::read(&path).await;
                let _ = tokio::fs::remove_file(&path).await;
                Ok(Bytes::from(read?))
            }
        }
    }
}

impl From<Bytes> for Staged {
    fn from(bytes: Bytes) -> Self {
        let mut md5 = Md5::new();
        md5.update(&bytes);
        Staged {
            len: bytes.len() as u64,
            contents: StagedContents::Memory(vec![bytes]),
            md5: Some(md5),
        }
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if let StagedContents::File {
            path: Some(path), ..
        } = &self.contents
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl std::fmt::Debug for Staged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let place = match &self.contents {
            StagedContents::Memory(_) => "memory",
            StagedContents::File { .. } => "file",
        };
        f.debug_struct("Staged")
            .field("in", &place)
            .field("len", &self.len)
            .finish()
    }
}

fn concat(mut chunks: Vec<Bytes>) -> Bytes {
    match chunks.len() {
        0 => Bytes::new(),
        1 => chunks.remove(0),
        _ => {
            let mut all = Vec::with_capacity(chunks.iter().map(Bytes::len).sum());
            chunks.iter().for_each(|c| all.extend_from_slice(c));
            Bytes::from(all)
        }
    }
}

/// How long a resumable upload may go on, from when it began: as long as
/// Cloud Storage lets one. A store may take a staged file older than this for
/// one a write left behind.
pub(crate) const RESUMABLE_SESSION_LIFETIME: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// The generation number for a write: nanoseconds since the Unix epoch, like
/// Go's `time.Now().UnixNano()`, but always after `last`, the object's latest
/// generation so far (0 for none). A clock that ticks in microseconds, or goes
/// back, would otherwise give two writes one generation.
fn generation_from(t: DateTime<Utc>, last: i64) -> i64 {
    t.timestamp_nanos_opt().unwrap_or(0).max(last + 1)
}

/// Stamps `m` as the metadata of a new live generation of `filename`, written
/// `now`, after the generation `last`. One that names no class gets
/// `default_class`, the bucket's.
pub(crate) fn stamp_generation(
    m: &mut Object,
    bucket: &str,
    filename: &str,
    now: DateTime<Utc>,
    last: i64,
    default_class: &str,
) {
    meta::init_scrubbed_meta(m, filename);
    if m.storage_class.is_empty() {
        m.storage_class = default_class.to_string();
    }
    m.time_storage_class_updated = rfc3339(now);
    m.metageneration = 1;
    m.generation = generation_from(now, last);
    // Each generation is an object of its own, created now.
    m.time_created = rfc3339(now);
    // Stored (unlike Go, which derives `updated` from the file mtime) so the
    // reported `updated` is consistent with `generation` without us having
    // to force the file's mod-time.
    m.updated = rfc3339(now);
    m.time_deleted = String::new();
    m.id = format!("{bucket}/{filename}/{}", m.generation);
    m.etag = m.generation.to_string();
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn staged(file: bool) -> (Staged, Option<tempfile::TempDir>) {
        if !file {
            return (Staged::in_memory(), None);
        }
        let dir = tempfile::tempdir().unwrap();
        let staged = Staged::in_file(dir.path().join("staged")).await.unwrap();
        (staged, Some(dir))
    }

    #[tokio::test]
    async fn what_is_taken_back_is_gone_from_the_bytes_and_the_hash() {
        for file in [false, true] {
            let (mut s, _dir) = staged(file).await;
            for chunk in ["hello", " wor", "ld!!"] {
                s.write(Bytes::from(chunk)).await.unwrap();
            }
            s.truncate(11).await.unwrap();
            s.truncate(20).await.unwrap(); // no longer than it is: nothing
            assert_eq!(s.len(), 11);
            let expected: [u8; 16] = Md5::digest(b"hello world").into();
            assert_eq!(s.md5().await.unwrap(), expected);
            s.write(Bytes::from("?")).await.unwrap();
            let expected: [u8; 16] = Md5::digest(b"hello world?").into();
            assert_eq!(s.md5().await.unwrap(), expected, "file: {file}");
            assert_eq!(&s.into_bytes().await.unwrap()[..], b"hello world?");
        }
    }

    #[tokio::test]
    async fn a_file_never_added_is_removed() {
        let (mut s, dir) = staged(true).await;
        s.write(Bytes::from("x")).await.unwrap();
        let path = dir.as_ref().unwrap().path().join("staged");
        assert!(path.exists());
        drop(s);
        assert!(!path.exists());

        // Handed over, it is the taker's.
        let (s, dir) = staged(true).await;
        let Finished::File(path) = s.finish().await.unwrap() else {
            panic!("staged in a file")
        };
        let dir = dir.unwrap();
        assert_eq!(path, dir.path().join("staged"));
        assert!(path.exists());
    }
}
