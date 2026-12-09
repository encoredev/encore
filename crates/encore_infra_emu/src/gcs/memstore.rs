//! In-memory storage backend (port of `memstore.go`).
//!
//! Go uses `google/btree`; a Rust [`BTreeMap`] is already sorted by key, so it
//! serves the same role with no dependency.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};

use super::error::{Error, Result};
use super::meta::{self, BaseUrl};
use super::store::{CopyMeta, ObjectBody, Staged, Store, WalkEntry, rfc3339, stamp_generation};
use super::types::{Bucket, BucketSettings, Object};

#[derive(Debug)]
struct MemBucket {
    created: DateTime<Utc>,
    /// `None` until set.
    settings: Option<BucketSettings>,
    files: BTreeMap<String, MemObject>,
}

impl MemBucket {
    fn new() -> Self {
        MemBucket {
            created: Utc::now(),
            settings: None,
            files: BTreeMap::new(),
        }
    }

    fn keeps_versions(&self) -> bool {
        self.settings
            .as_ref()
            .is_some_and(BucketSettings::keeps_versions)
    }

    fn default_class(&self) -> String {
        self.settings
            .as_ref()
            .map_or("STANDARD", BucketSettings::default_class)
            .to_string()
    }
}

/// An object's generations: the live one, if any, and the noncurrent ones.
#[derive(Debug, Default)]
struct MemObject {
    live: Option<MemFile>,
    /// Oldest first.
    noncurrent: Vec<MemFile>,
}

impl MemObject {
    /// The generation `generation`; the live one for `None`.
    fn find(&self, generation: Option<i64>) -> Option<&MemFile> {
        match generation {
            None => self.live.as_ref(),
            Some(generation) => self
                .live
                .iter()
                .chain(&self.noncurrent)
                .find(|f| f.meta.generation == generation),
        }
    }

    fn find_mut(&mut self, generation: Option<i64>) -> Option<&mut MemFile> {
        match generation {
            None => self.live.as_mut(),
            Some(generation) => self
                .live
                .iter_mut()
                .chain(&mut self.noncurrent)
                .find(|f| f.meta.generation == generation),
        }
    }

    /// The latest generation the object has had; 0 for none.
    fn last_generation(&self) -> i64 {
        self.live
            .iter()
            .chain(&self.noncurrent)
            .map(|f| f.meta.generation)
            .max()
            .unwrap_or(0)
    }

    /// Makes the live generation a noncurrent one, as of `now`.
    fn archive(&mut self, now: DateTime<Utc>) {
        if let Some(mut live) = self.live.take() {
            live.meta.time_deleted = rfc3339(now);
            self.noncurrent.push(live);
        }
    }

    fn is_empty(&self) -> bool {
        self.live.is_none() && self.noncurrent.is_empty()
    }
}

#[derive(Debug, Clone)]
struct MemFile {
    meta: Object,
    data: Bytes,
}

/// A `Store` that operates purely in memory.
#[derive(Debug, Default)]
pub struct MemStore {
    buckets: Mutex<HashMap<String, MemBucket>>,
}

impl MemStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Store for MemStore {
    async fn create_bucket(&self, bucket: &str) -> Result<()> {
        let mut buckets = self.buckets.lock().unwrap();
        buckets
            .entry(bucket.to_string())
            .or_insert_with(MemBucket::new);
        Ok(())
    }

    async fn bucket_settings(&self, bucket: &str) -> Result<Option<BucketSettings>> {
        let buckets = self.buckets.lock().unwrap();
        Ok(buckets.get(bucket).and_then(|b| b.settings.clone()))
    }

    async fn set_bucket_settings(&self, bucket: &str, settings: BucketSettings) -> Result<()> {
        let mut buckets = self.buckets.lock().unwrap();
        buckets
            .entry(bucket.to_string())
            .or_insert_with(MemBucket::new)
            .settings = Some(settings);
        Ok(())
    }

    async fn list_buckets(&self) -> Result<Vec<String>> {
        let mut names: Vec<String> = self.buckets.lock().unwrap().keys().cloned().collect();
        names.sort();
        Ok(names)
    }

    async fn get_bucket_meta(&self, base: &BaseUrl, bucket: &str) -> Result<Option<Bucket>> {
        let buckets = self.buckets.lock().unwrap();
        Ok(buckets.get(bucket).map(|b| {
            let mut m = meta::bucket_meta(base, bucket);
            m.updated = rfc3339(b.created);
            b.settings.clone().unwrap_or_default().describe(&mut m);
            m
        }))
    }

    async fn get(
        &self,
        _base: &BaseUrl,
        bucket: &str,
        filename: &str,
        generation: Option<i64>,
    ) -> Result<Option<(Object, ObjectBody)>> {
        // Like Go, returns the raw stored (scrubbed) meta; the download path
        // only reads content-type/generation/etc.
        let buckets = self.buckets.lock().unwrap();
        Ok(buckets
            .get(bucket)
            .and_then(|b| b.files.get(filename))
            .and_then(|o| o.find(generation))
            .map(|f| (f.meta.clone(), ObjectBody::from_bytes(f.data.clone()))))
    }

    async fn get_meta(
        &self,
        base: &BaseUrl,
        bucket: &str,
        filename: &str,
        generation: Option<i64>,
    ) -> Result<Option<Object>> {
        let buckets = self.buckets.lock().unwrap();
        Ok(buckets
            .get(bucket)
            .and_then(|b| b.files.get(filename))
            .and_then(|o| o.find(generation))
            .map(|f| {
                let mut m = f.meta.clone();
                meta::init_meta_with_urls(base, &mut m, bucket, filename, f.data.len() as u64);
                m
            }))
    }

    async fn stage(&self) -> Result<Staged> {
        Ok(Staged::in_memory())
    }

    async fn add(
        &self,
        bucket: &str,
        filename: &str,
        contents: Staged,
        m: &mut Object,
    ) -> Result<()> {
        super::ondisk::check_object_name(filename)?;
        let contents = contents.into_bytes().await?;
        let mut buckets = self.buckets.lock().unwrap();
        let b = buckets
            .entry(bucket.to_string())
            .or_insert_with(MemBucket::new);
        let keep = b.keeps_versions();
        let default_class = b.default_class();
        let object = b.files.entry(filename.to_string()).or_default();

        let now = Utc::now();
        stamp_generation(
            m,
            bucket,
            filename,
            now,
            object.last_generation(),
            &default_class,
        );
        if keep {
            object.archive(now);
        }
        object.live = Some(MemFile {
            meta: m.clone(),
            data: contents,
        });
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
        let mut buckets = self.buckets.lock().unwrap();
        let Some(file) = buckets
            .get_mut(bucket)
            .and_then(|b| b.files.get_mut(filename))
            .and_then(|o| o.find_mut(generation))
        else {
            return Err(Error::NotExist);
        };

        meta::init_scrubbed_meta(m, filename);
        m.metageneration = metagen;
        file.meta = m.clone();
        Ok(())
    }

    async fn copy(
        &self,
        src_bucket: &str,
        src_file: &str,
        src_generation: Option<i64>,
        dst_bucket: &str,
        dst_file: &str,
        meta: CopyMeta,
    ) -> Result<bool> {
        let (m, data) = {
            let buckets = self.buckets.lock().unwrap();
            match buckets
                .get(src_bucket)
                .and_then(|b| b.files.get(src_file))
                .and_then(|o| o.find(src_generation))
            {
                Some(f) => (f.meta.clone(), f.data.clone()),
                None => return Ok(false),
            }
        };
        let mut m = meta(m);
        self.add(dst_bucket, dst_file, data.into(), &mut m).await?;
        Ok(true)
    }

    async fn delete(&self, bucket: &str, filename: &str, generation: Option<i64>) -> Result<()> {
        let mut buckets = self.buckets.lock().unwrap();
        if filename.is_empty() {
            if buckets.remove(bucket).is_none() {
                return Err(Error::NotExist);
            }
            return Ok(());
        }
        let Some(b) = buckets.get_mut(bucket) else {
            return Err(Error::NotExist);
        };
        let keep = b.keeps_versions();
        let Some(object) = b.files.get_mut(filename) else {
            return Err(Error::NotExist);
        };
        match generation {
            None if object.live.is_none() => return Err(Error::NotExist),
            None if keep => object.archive(Utc::now()),
            None => object.live = None,
            Some(generation) => {
                if object.find(Some(generation)).is_none() {
                    return Err(Error::NotExist);
                }
                if object
                    .live
                    .as_ref()
                    .is_some_and(|f| f.meta.generation == generation)
                {
                    object.live = None;
                } else {
                    object
                        .noncurrent
                        .retain(|f| f.meta.generation != generation);
                }
            }
        }
        if object.is_empty() {
            b.files.remove(filename);
        }
        Ok(())
    }

    async fn walk(&self, bucket: &str, versions: bool) -> Result<Vec<WalkEntry>> {
        let buckets = self.buckets.lock().unwrap();
        let Some(b) = buckets.get(bucket) else {
            return Err(Error::NotExist);
        };
        let mut out = Vec::new();
        for (name, object) in &b.files {
            let entry = |f: &MemFile, generation| WalkEntry {
                name: name.clone(),
                size: f.data.len() as u64,
                modified: Utc::now(),
                generation,
            };
            if versions {
                for f in &object.noncurrent {
                    out.push(entry(f, Some(f.meta.generation)));
                }
            }
            if let Some(f) = &object.live {
                out.push(entry(f, None));
            }
        }
        Ok(out)
    }

    async fn read_meta(
        &self,
        base: &BaseUrl,
        bucket: &str,
        entry: &WalkEntry,
    ) -> Result<Option<Object>> {
        self.get_meta(base, bucket, &entry.name, entry.generation)
            .await
    }
}
