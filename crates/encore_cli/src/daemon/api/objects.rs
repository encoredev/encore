//! `Objects`: the objects in an app's local buckets, read from the store on
//! disk.

use std::collections::HashSet;
use std::time::Duration;

use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};
use encore_daemon_api as v3;
use encore_infra_emu::gcs::{
    BaseUrl, BucketSettings, Error as GcsError, FileStore, Object, Staged, Store, WalkEntry,
    check_object_name, compile_glob, escape_glob_literal, public_object_url, retained_until,
};
use encore_lib::metapb;
use prost::bytes::Bytes;
use v3::SearchMode;

use super::signed::{Grant, expiry};
use super::{Api, status};
use crate::daemon::infra::postgres::ClusterId;

/// The most items a page of a listing or a search holds, and the most keys
/// one delete may name: Cloud Storage's caps, and the v1 daemon's.
const MAX_PAGE: usize = 1000;
const MAX_DELETE_KEYS: usize = 1000;
/// The largest object an object URL moves, either way.
pub const MAX_TRANSFER_BYTES: u64 = 1 << 30;

/// How long an object URL is good for when the client does not say.
const DEFAULT_TTL: Duration = Duration::from_secs(15 * 60);
/// The longest an object URL is good for, whatever the client says.
const MAX_TTL: Duration = Duration::from_secs(60 * 60);

#[allow(refining_impl_trait)]
impl v3::Objects for Api {
    async fn list_buckets(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ListBucketsRequest>,
    ) -> ServiceResult<v3::ListBucketsResponse> {
        Response::ok(
            self.objects_list_buckets(request.to_owned_message())
                .await?,
        )
    }

    async fn list(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ListObjectsRequest>,
    ) -> ServiceResult<v3::ListObjectsResponse> {
        Response::ok(self.objects_list(request.to_owned_message()).await?)
    }

    async fn search(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::SearchObjectsRequest>,
    ) -> ServiceResult<v3::SearchObjectsResponse> {
        Response::ok(self.objects_search(request.to_owned_message()).await?)
    }

    async fn stat(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::StatObjectRequest>,
    ) -> ServiceResult<v3::StatObjectResponse> {
        Response::ok(self.objects_stat(request.to_owned_message()).await?)
    }

    async fn delete(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::DeleteObjectsRequest>,
    ) -> ServiceResult<v3::DeleteObjectsResponse> {
        Response::ok(self.objects_delete(request.to_owned_message()).await?)
    }

    async fn create_folder(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::CreateFolderRequest>,
    ) -> ServiceResult<v3::CreateFolderResponse> {
        let request = request.to_owned_message();
        let bucket = self.bucket(&request.workspace, &request.bucket).await?;
        if !is_placeholder(&request.prefix) {
            return Err(ConnectError::invalid_argument(
                "a folder's prefix must end with \"/\"",
            ));
        }
        require_key(&request.prefix)?;
        put(
            &bucket.store,
            &bucket.name,
            &request.prefix,
            Staged::in_memory(),
            "",
        )
        .await
        .map_err(status)?;
        Response::ok(v3::CreateFolderResponse::default())
    }

    async fn download_url(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::DownloadUrlRequest>,
    ) -> ServiceResult<v3::ObjectUrl> {
        let request = request.to_owned_message();
        let bucket = self.bucket(&request.workspace, &request.bucket).await?;
        require_key(&request.key)?;
        // Said now rather than by a URL that turns out to lead nowhere.
        let object = bucket.meta(&request.key).await?;
        if object.size > MAX_TRANSFER_BYTES {
            return Err(ConnectError::failed_precondition(too_large(object.size)));
        }
        let grant = bucket.grant(request.key, false, request.attachment, request.ttl_seconds);
        Response::ok(self.urls.issue(&grant)?)
    }

    async fn upload_url(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::UploadUrlRequest>,
    ) -> ServiceResult<v3::ObjectUrl> {
        let request = request.to_owned_message();
        let bucket = self.bucket(&request.workspace, &request.bucket).await?;
        require_key(&request.key)?;
        if is_placeholder(&request.key) {
            return Err(ConnectError::invalid_argument(
                "keys ending in \"/\" represent folders; use CreateFolder instead",
            ));
        }
        let grant = bucket.grant(request.key, true, false, request.ttl_seconds);
        Response::ok(self.urls.issue(&grant)?)
    }

    async fn usage(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ObjectUsageRequest>,
    ) -> ServiceResult<v3::ObjectUsageResponse> {
        let request = request.to_owned_message();
        let bucket = self.bucket(&request.workspace, &request.bucket).await?;
        let entries = bucket.walk().await?;
        let matching = entries
            .iter()
            .filter(|e| e.name.starts_with(request.prefix.as_str()) && !is_placeholder(&e.name));
        Response::ok(v3::ObjectUsageResponse {
            object_count: matching.clone().count() as u64,
            total_size: matching.map(|e| e.size).sum(),
            ..Default::default()
        })
    }

    async fn open(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::OpenObjectRequest>,
    ) -> ServiceResult<v3::OpenObjectResponse> {
        let request = request.to_owned_message();
        let bucket = self.bucket(&request.workspace, &request.bucket).await?;
        let path = bucket.local_path(&request.key).await?;
        crate::desktop::open(&path).map_err(|err| desktop_error(err, &bucket, &request.key))?;
        Response::ok(v3::OpenObjectResponse::default())
    }

    async fn reveal(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::RevealObjectRequest>,
    ) -> ServiceResult<v3::RevealObjectResponse> {
        let request = request.to_owned_message();
        let bucket = self.bucket(&request.workspace, &request.bucket).await?;
        let path = bucket.local_path(&request.key).await?;
        crate::desktop::reveal(&path).map_err(|err| desktop_error(err, &bucket, &request.key))?;
        Response::ok(v3::RevealObjectResponse::default())
    }
}

/// What a failure to hand something to the desktop is, to a client.
fn desktop_error(err: crate::desktop::DesktopError, bucket: &Bucket, key: &str) -> ConnectError {
    use crate::desktop::DesktopError;
    match err {
        DesktopError::NoDesktop => ConnectError::failed_precondition(err.to_string()),
        DesktopError::Missing { .. } if key.is_empty() => {
            ConnectError::not_found(format!("bucket {:?} has nothing on disk yet", bucket.name))
        }
        DesktopError::Missing { .. } => no_such_object(key, &bucket.name),
        DesktopError::NotAbsolute(_) | DesktopError::Launch { .. } => {
            ConnectError::internal(err.to_string())
        }
    }
}

/// The handlers' work, for callers in the daemon that are not clients of
/// the API over the wire: the MCP server.
impl Api {
    pub(crate) async fn objects_list_buckets(
        &self,
        request: v3::ListBucketsRequest,
    ) -> Result<v3::ListBucketsResponse, ConnectError> {
        let target = self.target(&request.workspace)?;
        let app = crate::daemon::app_meta(&self.daemon.workspaces, &target.app_root)
            .await
            .map_err(status)?;
        let store =
            crate::daemon::objects_store(&target.app_root, target.namespace.as_deref()).await;
        let data_dir = crate::daemon::objects_data_dir(
            &crate::daemon::run::namespace::cluster_id_with_namespace(
                &target.app_root,
                target.namespace.as_deref(),
            ),
        );
        let declared = app.data.resources.as_ref().map(|r| &r.buckets);
        let mut buckets = Vec::new();
        for name in crate::daemon::bucket_names(&app) {
            let decl = declared.and_then(|buckets| buckets.get(&name));
            let entries = crate::daemon::walk_bucket(&store, &name)
                .await
                .map_err(status)?;
            let objects = entries.iter().filter(|e| !is_placeholder(&e.name));
            buckets.push(v3::BucketInfo {
                versioned: decl.is_some_and(|b| b.versioned),
                public: decl.is_some_and(|b| b.public),
                storage_class: decl.map(storage_class_name).unwrap_or_default().to_string(),
                lifecycle: decl
                    .map(|b| b.lifecycle.iter().map(lifecycle_rule).collect())
                    .unwrap_or_default(),
                retention_days: decl.and_then(|b| b.retention_days),
                object_retention: decl.is_some_and(|b| b.object_retention),
                object_count: objects.clone().count() as u64,
                total_size: objects.map(|e| e.size).sum(),
                doc: decl
                    .and_then(|b| b.def.as_ref())
                    .and_then(|def| def.doc.clone())
                    .unwrap_or_default(),
                local_dir: data_dir.join(&name).to_string_lossy().into_owned(),
                name,
                ..Default::default()
            });
        }
        Ok(v3::ListBucketsResponse {
            buckets,
            ..Default::default()
        })
    }

    pub(crate) async fn objects_list(
        &self,
        request: v3::ListObjectsRequest,
    ) -> Result<v3::ListObjectsResponse, ConnectError> {
        let bucket = self.bucket(&request.workspace, &request.bucket).await?;
        let entries = bucket.walk().await?;
        let listing = listing(
            &entries,
            &request.prefix,
            request.recursive,
            &request.page_token,
            page_size(request.page_size),
        );
        Ok(v3::ListObjectsResponse {
            objects: bucket.attrs_of(listing.objects).await,
            prefixes: listing.prefixes,
            next_page_token: listing.next_page_token,
            ..Default::default()
        })
    }

    pub(crate) async fn objects_search(
        &self,
        request: v3::SearchObjectsRequest,
    ) -> Result<v3::SearchObjectsResponse, ConnectError> {
        let bucket = self.bucket(&request.workspace, &request.bucket).await?;
        let matches = matcher(&request)?;
        let entries = bucket.walk().await?;
        let (found, next_page_token) = search(
            &entries,
            matches,
            &request.page_token,
            page_size(request.page_size),
        );
        Ok(v3::SearchObjectsResponse {
            objects: bucket.attrs_of(found).await,
            next_page_token,
            ..Default::default()
        })
    }

    pub(crate) async fn objects_stat(
        &self,
        request: v3::StatObjectRequest,
    ) -> Result<v3::StatObjectResponse, ConnectError> {
        let bucket = self.bucket(&request.workspace, &request.bucket).await?;
        require_key(&request.key)?;
        let object = bucket.meta(&request.key).await?;
        let mut attrs: v3::ObjectAttrs = object_attrs(&request.key, &object, &bucket.settings);
        attrs.public_url = bucket.public_url(&request.key);
        Ok(v3::StatObjectResponse {
            attrs: Some(attrs).into(),
            ..Default::default()
        })
    }

    /// The object at `key` of `bucket`: its metadata, and its bytes when
    /// there are at most `max_bytes` of them (`None` when there are more).
    pub(crate) async fn objects_read(
        &self,
        workspace: &buffa::MessageField<v3::WorkspaceRef>,
        bucket: &str,
        key: &str,
        max_bytes: u64,
    ) -> Result<(v3::ObjectAttrs, Option<Bytes>), ConnectError> {
        let bucket = self.bucket(workspace, bucket).await?;
        require_key(key)?;
        let object = bucket.meta(key).await?;
        let mut attrs: v3::ObjectAttrs = object_attrs(key, &object, &bucket.settings);
        attrs.public_url = bucket.public_url(key);
        if object.size > max_bytes {
            return Ok((attrs, None));
        }
        let read = |err| status(crate::daemon::objects_status("read object", err));
        let (_, body) = bucket
            .store
            .get(&BaseUrl::none(), &bucket.name, key, None)
            .await
            .map_err(read)?
            .ok_or_else(|| no_such_object(key, &bucket.name))?;
        let bytes = body
            .into_bytes()
            .await
            .map_err(|err| read(encore_infra_emu::gcs::Error::Io(err)))?;
        Ok((attrs, Some(bytes)))
    }

    /// Writes `contents` as the object at `key` of `bucket`, replacing any
    /// there is.
    pub(crate) async fn objects_write(
        &self,
        workspace: &buffa::MessageField<v3::WorkspaceRef>,
        bucket: &str,
        key: &str,
        contents: Bytes,
        content_type: &str,
    ) -> Result<v3::ObjectAttrs, ConnectError> {
        let bucket = self.bucket(workspace, bucket).await?;
        require_key(key)?;
        if is_placeholder(key) {
            return Err(ConnectError::invalid_argument(
                "keys ending in \"/\" represent folders; use CreateFolder instead",
            ));
        }
        if contents.len() as u64 > MAX_TRANSFER_BYTES {
            return Err(ConnectError::invalid_argument(too_large(
                contents.len() as u64
            )));
        }
        put(
            &bucket.store,
            &bucket.name,
            key,
            contents.into(),
            content_type,
        )
        .await
        .map_err(status)
    }

    pub(crate) async fn objects_delete(
        &self,
        request: v3::DeleteObjectsRequest,
    ) -> Result<v3::DeleteObjectsResponse, ConnectError> {
        let bucket = self.bucket(&request.workspace, &request.bucket).await?;
        // Always by key, never by the empty one: that is the bucket itself.
        let keys: Vec<String> = if request.recursive {
            bucket
                .walk()
                .await?
                .into_iter()
                .map(|e| e.name)
                .filter(|name| name.starts_with(request.prefix.as_str()))
                .collect()
        } else if request.keys.is_empty() {
            return Err(ConnectError::invalid_argument(
                "specify object keys to delete, or set `recursive` to delete by prefix",
            ));
        } else if request.keys.len() > MAX_DELETE_KEYS {
            return Err(ConnectError::invalid_argument(format!(
                "delete accepts at most {MAX_DELETE_KEYS} keys (got {})",
                request.keys.len()
            )));
        } else {
            for key in &request.keys {
                require_key(key)?;
            }
            // Refused before anything is deleted, so that a refusal leaves
            // everything as it was.
            if request.keys.iter().any(|key| is_placeholder(key)) {
                refuse_full_folders(&request.keys, &bucket.walk().await?)?;
            }
            request.keys
        };
        let mut deleted = 0u64;
        for key in keys.iter().filter(|key| !key.is_empty()) {
            match bucket.store.delete(&bucket.name, key, None).await {
                Ok(()) => deleted += 1,
                // Not there, or gone to another deleter: as good as deleted.
                Err(GcsError::NotExist) => {}
                Err(err) => {
                    return Err(status(crate::daemon::objects_status("delete object", err)));
                }
            }
        }
        Ok(v3::DeleteObjectsResponse {
            deleted,
            ..Default::default()
        })
    }
}

impl Api {
    /// The bucket of the app's named `name`, once it is known to be one.
    async fn bucket(
        &self,
        workspace: &buffa::MessageField<v3::WorkspaceRef>,
        name: &str,
    ) -> Result<Bucket, ConnectError> {
        let target = self.target(workspace)?;
        let app = crate::daemon::app_meta(&self.daemon.workspaces, &target.app_root)
            .await
            .map_err(status)?;
        crate::daemon::ensure_bucket_declared(&app, name).map_err(status)?;
        let public = app
            .data
            .resources
            .as_ref()
            .and_then(|r| r.buckets.get(name))
            .is_some_and(|b| b.public);
        // The emulator is the run's, and serves the run's own namespace.
        let public_base = match (public, &target.namespace) {
            (true, None) => self.objects_served_at(&target.app_root),
            _ => None,
        };
        let cluster = crate::daemon::run::namespace::cluster_id_with_namespace(
            &target.app_root,
            target.namespace.as_deref(),
        );
        crate::daemon::namespaces::ready_quietly(&target.app_root, &cluster).await;
        let store = FileStore::new(crate::daemon::objects_data_dir(&cluster));
        // Kept as declared before anything here writes to it, run or no run.
        crate::daemon::apply_declared_versioning(&store, &app, name)
            .await
            .map_err(status)?;
        let settings = store
            .bucket_settings(name)
            .await
            .map_err(|err| status(crate::daemon::objects_status("read the bucket", err)))?
            .unwrap_or_default();
        Ok(Bucket {
            name: name.to_string(),
            store,
            cluster,
            public_base,
            settings,
        })
    }

    /// Where the app's open workspace serves its object store, while it does.
    fn objects_served_at(&self, app_root: &std::path::Path) -> Option<String> {
        use crate::daemon::pb::{RunInfraKind, RunUnitState};
        let workspace = self.daemon.workspaces.get(app_root)?;
        workspace
            .state()
            .infra
            .into_iter()
            .find(|infra| {
                infra.kind == RunInfraKind::Objects as i32
                    && infra.state == RunUnitState::Active as i32
            })?
            .endpoint
            .map(|endpoint| format!("http://{endpoint}/objects"))
    }
}

/// A bucket of an app's, and the store it is in.
struct Bucket {
    /// The Encore name of the bucket.
    name: String,
    store: FileStore,
    /// Whose store it is: the app's and the infra namespace's.
    cluster: ClusterId,
    /// Where the app's emulator serves the bucket's objects to anyone: for a
    /// public bucket of an app that is running, and otherwise `None`.
    public_base: Option<String>,
    /// Its settings in the store, as declared.
    settings: BucketSettings,
}

impl Bucket {
    /// Where on disk the store keeps an object, a folder (a key ending in "/")
    /// or, for the empty key, the bucket.
    async fn local_path(&self, key: &str) -> Result<std::path::PathBuf, ConnectError> {
        if !key.is_empty() {
            require_key(key)?;
        }
        self.store
            .local_path(&self.name, key)
            .await
            .map_err(|err| ConnectError::invalid_argument(err.to_string()))
    }

    /// The bucket's objects and folder placeholders, sorted by key.
    async fn walk(&self) -> Result<Vec<WalkEntry>, ConnectError> {
        crate::daemon::walk_bucket(&self.store, &self.name)
            .await
            .map_err(status)
    }

    /// The metadata of the object at `key`.
    async fn meta(&self, key: &str) -> Result<Object, ConnectError> {
        self.store
            .get_meta(&BaseUrl::none(), &self.name, key, None)
            .await
            .map_err(|err| status(crate::daemon::objects_status("stat object", err)))?
            .ok_or_else(|| no_such_object(key, &self.name))
    }

    /// Where the app's emulator serves the object at `key` to anyone; empty
    /// when it does not.
    fn public_url(&self, key: &str) -> String {
        match &self.public_base {
            Some(base) => public_object_url(base, &self.name, key),
            None => String::new(),
        }
    }

    /// The objects walked as `entries`, with their metadata. The walk has
    /// only the files: the rest is read for these objects alone.
    async fn attrs_of(&self, entries: Vec<&WalkEntry>) -> Vec<v3::ObjectAttrs> {
        let mut objects = Vec::with_capacity(entries.len());
        for entry in entries {
            let meta = self
                .store
                .get_meta(&BaseUrl::none(), &self.name, &entry.name, None)
                .await
                .ok()
                .flatten();
            let mut attrs: v3::ObjectAttrs = match meta {
                Some(object) => object_attrs(&entry.name, &object, &self.settings),
                // Gone since the walk, or unreadable: what the walk saw.
                None => v3::ObjectAttrs {
                    key: entry.name.clone(),
                    updated: entry.modified.to_rfc3339(),
                    ..Default::default()
                },
            };
            attrs.size = entry.size;
            attrs.public_url = self.public_url(&entry.name);
            objects.push(attrs);
        }
        objects
    }

    /// What an object URL for the object at `key` is to let its holder do.
    fn grant(self, key: String, write: bool, attachment: bool, ttl_seconds: u32) -> Grant {
        Grant {
            write,
            app_key: self.cluster.name,
            namespace: self.cluster.namespace,
            bucket: self.name,
            key,
            attachment,
            expires: expiry(ttl_seconds, DEFAULT_TTL, MAX_TTL),
        }
    }
}

/// The page size asked for, within what a page may hold.
/// What the emulator knows of the object at `key`, as the API gives it. Its
/// public URL, which only a running app has, is left for the caller to add.
/// The API's attributes of `object`, at `key` of a bucket with `settings`.
fn object_attrs(key: &str, object: &Object, settings: &BucketSettings) -> v3::ObjectAttrs {
    let storage_class = match object.storage_class.as_str() {
        _ if settings.autoclass_enabled() => "auto",
        "STANDARD" | "" => "standard",
        "NEARLINE" => "infrequent",
        "COLDLINE" => "cold",
        _ => "",
    };
    v3::ObjectAttrs {
        key: key.to_string(),
        size: object.size,
        content_type: object.content_type.clone(),
        etag: object.etag.clone(),
        generation: object.generation,
        time_created: object.time_created.clone(),
        updated: object.updated.clone(),
        cache_control: object.cache_control.clone(),
        content_disposition: object.content_disposition.clone(),
        metadata: object
            .metadata
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        storage_class: storage_class.to_string(),
        retain_until: retained_until(settings, object)
            .filter(|until| *until > chrono::Utc::now())
            .map(|until| until.to_rfc3339())
            .unwrap_or_default(),
        ..Default::default()
    }
}

/// The API's name of the class `bucket` declares.
fn storage_class_name(bucket: &metapb::Bucket) -> &'static str {
    use metapb::bucket::StorageClass;
    match StorageClass::try_from(bucket.storage_class) {
        Ok(StorageClass::Infrequent) => "infrequent",
        Ok(StorageClass::Cold) => "cold",
        Ok(StorageClass::Auto) => "auto",
        Ok(StorageClass::Standard) | Err(_) => "standard",
    }
}

/// A declared lifecycle rule, as the API has it.
fn lifecycle_rule(rule: &metapb::bucket::LifecycleRule) -> v3::BucketLifecycleRule {
    v3::BucketLifecycleRule {
        prefix: rule.prefix.clone(),
        move_to_infrequent_after_days: rule.move_to_infrequent_after_days,
        move_to_cold_after_days: rule.move_to_cold_after_days,
        delete_after_days: rule.delete_after_days,
        delete_noncurrent_after_days: rule.delete_noncurrent_after_days,
        keep_noncurrent_versions: rule.keep_noncurrent_versions,
        ..Default::default()
    }
}

fn page_size(asked: u32) -> usize {
    match asked {
        0 => MAX_PAGE,
        asked => (asked as usize).min(MAX_PAGE),
    }
}

/// Refuses a key Cloud Storage refuses (see [`check_object_name`]). Any other
/// key is safe to hand the store: it escapes keys, so that `../x` or `/x` is
/// an object in the bucket like any other.
fn require_key(key: &str) -> Result<(), ConnectError> {
    check_object_name(key).map_err(|err| ConnectError::invalid_argument(err.message()))
}

fn no_such_object(key: &str, bucket: &str) -> ConnectError {
    ConnectError::not_found(format!("object {key:?} not found in bucket {bucket:?}"))
}

/// Why an object of `size` bytes is not moved through an object URL.
pub fn too_large(size: u64) -> String {
    format!("the object is {size} bytes, and the most an object URL moves is {MAX_TRANSFER_BYTES}")
}

/// Whether `key` is a folder's placeholder: the zero-byte object that makes
/// an empty folder exist.
fn is_placeholder(key: &str) -> bool {
    key.ends_with('/')
}

/// Refuses the deletion of `keys` if a folder among them would be left with
/// something in it: an object or folder under it that is not among them too.
/// `entries` is the bucket's walk.
fn refuse_full_folders(keys: &[String], entries: &[WalkEntry]) -> Result<(), ConnectError> {
    let deleting: HashSet<&str> = keys.iter().map(String::as_str).collect();
    for folder in keys.iter().filter(|key| is_placeholder(key)) {
        // A folder's keys sort together, right after its own.
        let start = entries.partition_point(|e| e.name.as_str() <= folder.as_str());
        let kept = entries[start..]
            .iter()
            .take_while(|e| e.name.starts_with(folder.as_str()))
            .find(|e| !deleting.contains(e.name.as_str()));
        if let Some(kept) = kept {
            return Err(ConnectError::failed_precondition(format!(
                "folder {folder:?} is not empty (contains {:?}); delete its contents first",
                kept.name
            )));
        }
    }
    Ok(())
}

/// Writes an object, making its bucket's directory first.
pub async fn put(
    store: &FileStore,
    bucket: &str,
    key: &str,
    contents: Staged,
    content_type: &str,
) -> Result<v3::ObjectAttrs, tonic::Status> {
    let size = contents.len();
    store
        .create_bucket(bucket)
        .await
        .map_err(|err| crate::daemon::objects_status("create bucket", err))?;
    let mut object = Object {
        content_type: content_type.to_string(),
        ..Object::default()
    };
    store
        .add(bucket, key, contents, &mut object)
        .await
        .map_err(|err| crate::daemon::objects_status("upload object", err))?;
    // `add` scrubs the size, which it computes: report what was written.
    let settings = store
        .bucket_settings(bucket)
        .await
        .map_err(|err| crate::daemon::objects_status("read the bucket", err))?
        .unwrap_or_default();
    let mut attrs: v3::ObjectAttrs = object_attrs(key, &object, &settings);
    attrs.size = size;
    Ok(attrs)
}

/// One page of a listing, before its objects' metadata is read.
struct Listing<'a> {
    objects: Vec<&'a WalkEntry>,
    prefixes: Vec<String>,
    /// Empty on the last page.
    next_page_token: String,
}

/// The page after `token` of a bucket's keys under `prefix`, at most `size`
/// items: every key when `recursive`, and otherwise the folder's own, with
/// the keys further down rolled up into the folders ("prefixes") they are in.
/// Objects and prefixes count alike. `entries` is the bucket's walk, sorted
/// by key.
///
/// A token is the item the page before ended on, a key or a prefix. A
/// folder's keys sort together, so the page after resumes past all of them.
/// A placeholder is never an object: it is the folder it makes exist.
fn listing<'a>(
    entries: &'a [WalkEntry],
    prefix: &str,
    recursive: bool,
    token: &str,
    size: usize,
) -> Listing<'a> {
    let mut listing = Listing {
        objects: Vec::new(),
        prefixes: Vec::new(),
        next_page_token: String::new(),
    };
    let mut count = 0;
    let mut last = "";
    for entry in entries {
        let Some(within) = entry.name.strip_prefix(prefix) else {
            continue;
        };
        let folder = match within.find('/') {
            Some(slash) if !recursive => Some(&entry.name[..prefix.len() + slash + 1]),
            _ => None,
        };
        let item = folder.unwrap_or(&entry.name);
        if item <= token || item == last {
            continue; // on a page before, or a folder already listed
        }
        if folder.is_none() && is_placeholder(&entry.name) {
            continue;
        }
        if count == size {
            listing.next_page_token = last.to_string();
            break;
        }
        count += 1;
        match folder {
            Some(folder) => listing.prefixes.push(folder.to_string()),
            None => listing.objects.push(entry),
        }
        last = item;
    }
    listing
}

/// Says whether a key is one a search finds.
type Matcher = Box<dyn Fn(&str) -> bool + Send + Sync>;

/// Which keys `request` finds. A prefix search finds the keys in the folder
/// that start with the query, and, unless recursive, are not further down. A
/// glob search matches the whole key against the folder — escaped, since a
/// key is not a pattern — and the query after it, which says its own depth.
fn matcher(request: &v3::SearchObjectsRequest) -> Result<Matcher, ConnectError> {
    let glob = matches!(request.mode.as_known(), Some(SearchMode::SEARCH_MODE_GLOB));
    if glob {
        let pattern = escape_glob_literal(&request.prefix) + &request.query;
        let compiled = compile_glob(&pattern)
            .map_err(|err| ConnectError::invalid_argument(format!("invalid glob: {err}")))?;
        return Ok(Box::new(move |key| compiled.is_match(key)));
    }
    let start = format!("{}{}", request.prefix, request.query);
    let recursive = request.recursive;
    Ok(Box::new(move |key| {
        key.strip_prefix(start.as_str())
            .is_some_and(|rest| recursive || !rest.contains('/'))
    }))
}

/// The page after `token` of the keys in `entries` that `matches` finds, at
/// most `size` of them, and the token for the page after it: empty when this
/// is the last. A placeholder is never found.
fn search<'a>(
    entries: &'a [WalkEntry],
    matches: Matcher,
    token: &str,
    size: usize,
) -> (Vec<&'a WalkEntry>, String) {
    let mut found = entries
        .iter()
        .filter(|e| e.name.as_str() > token && !is_placeholder(&e.name) && matches(&e.name));
    let page: Vec<&WalkEntry> = found.by_ref().take(size).collect();
    let next = match (found.next(), page.last()) {
        (Some(_), Some(last)) => last.name.clone(),
        _ => String::new(),
    };
    (page, next)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn walk(keys: &[&str]) -> Vec<WalkEntry> {
        let mut entries: Vec<WalkEntry> = keys
            .iter()
            .map(|key| WalkEntry {
                name: key.to_string(),
                size: 1,
                modified: chrono::Utc::now(),
                generation: None,
            })
            .collect();
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        entries
    }

    fn items(listing: &Listing) -> Vec<String> {
        let mut items: Vec<String> = listing
            .objects
            .iter()
            .map(|e| e.name.clone())
            .chain(listing.prefixes.iter().map(|p| format!("[{p}]")))
            .collect();
        items.sort_by(|a, b| a.trim_matches(['[', ']']).cmp(b.trim_matches(['[', ']'])));
        items
    }

    const BUCKET: &[&str] = &[
        "a.txt",
        "docs/",
        "docs/guide.md",
        "docs/img/logo.png",
        "empty/",
        "z.txt",
    ];

    #[test]
    fn a_folder_view_rolls_what_is_further_down_into_folders() {
        let entries = walk(BUCKET);
        let page = listing(&entries, "", false, "", MAX_PAGE);
        assert_eq!(items(&page), ["a.txt", "[docs/]", "[empty/]", "z.txt"]);
        assert_eq!(page.next_page_token, "");

        // Inside a folder its placeholder is not an object of it.
        let page = listing(&entries, "docs/", false, "", MAX_PAGE);
        assert_eq!(items(&page), ["docs/guide.md", "[docs/img/]"]);
    }

    #[test]
    fn a_recursive_listing_is_every_object_and_no_folder() {
        let entries = walk(BUCKET);
        let page = listing(&entries, "", true, "", MAX_PAGE);
        assert_eq!(
            items(&page),
            ["a.txt", "docs/guide.md", "docs/img/logo.png", "z.txt"]
        );
    }

    #[test]
    fn a_listing_is_read_a_page_at_a_time() {
        let entries = walk(BUCKET);
        let first = listing(&entries, "", false, "", 3);
        assert_eq!(items(&first), ["a.txt", "[docs/]", "[empty/]"]);
        assert_eq!(first.next_page_token, "empty/");
        let second = listing(&entries, "", false, &first.next_page_token, 3);
        assert_eq!(items(&second), ["z.txt"]);
        // The last page says it is the last.
        assert_eq!(second.next_page_token, "");
        // A page that ends where the listing does is the last too.
        let exact = listing(&entries, "", false, "", 4);
        assert_eq!(items(&exact).len(), 4);
        assert_eq!(exact.next_page_token, "");

        // A page that ends on a folder resumes past everything in it.
        let entries = walk(&["a/x", "a/y", "b/x", "c/x"]);
        let first = listing(&entries, "", false, "", 1);
        assert_eq!(first.next_page_token, "a/");
        let second = listing(&entries, "", false, &first.next_page_token, 1);
        assert_eq!(items(&second), ["[b/]"]);
    }

    #[test]
    fn a_page_holds_at_most_a_thousand() {
        assert_eq!(page_size(0), 1000);
        assert_eq!(page_size(10), 10);
        assert_eq!(page_size(5000), 1000);
    }

    fn found(entries: &[WalkEntry], request: v3::SearchObjectsRequest) -> Vec<String> {
        let (page, _) = search(entries, matcher(&request).unwrap(), "", MAX_PAGE);
        page.into_iter().map(|e| e.name.clone()).collect()
    }

    fn query(
        prefix: &str,
        query: &str,
        mode: SearchMode,
        recursive: bool,
    ) -> v3::SearchObjectsRequest {
        v3::SearchObjectsRequest {
            prefix: prefix.into(),
            query: query.into(),
            mode: mode.into(),
            recursive,
            ..Default::default()
        }
    }

    #[test]
    fn a_prefix_search_finds_keys_that_start_with_the_query() {
        use SearchMode::SEARCH_MODE_PREFIX as PREFIX;
        let entries = walk(&["docs/", "docs/a.md", "docs/ab/c.md", "docs/b.md", "a.md"]);
        assert_eq!(
            found(&entries, query("docs/", "a", PREFIX, false)),
            ["docs/a.md"]
        );
        assert_eq!(
            found(&entries, query("docs/", "a", PREFIX, true)),
            ["docs/a.md", "docs/ab/c.md"]
        );
        // The query is the key relative to the folder, so not a file's name
        // further down. And a placeholder is never found.
        assert_eq!(
            found(&entries, query("", "c", PREFIX, true)),
            Vec::<String>::new()
        );
        assert_eq!(found(&entries, query("", "d", PREFIX, true)).len(), 3);
        // Unspecified is a prefix search.
        let unspecified = query("docs/", "b", SearchMode::SEARCH_MODE_UNSPECIFIED, false);
        assert_eq!(found(&entries, unspecified), ["docs/b.md"]);
    }

    #[test]
    fn a_glob_search_matches_as_cloud_storage_does() {
        use SearchMode::SEARCH_MODE_GLOB as GLOB;
        let entries = walk(&[
            "a.md",
            "docs/a.md",
            "docs/img/b.md",
            "[x]/a.md",
            "[x]/b.txt",
        ]);
        assert_eq!(found(&entries, query("", "*.md", GLOB, false)), ["a.md"]);
        assert_eq!(
            found(&entries, query("", "**.md", GLOB, false)),
            ["[x]/a.md", "a.md", "docs/a.md", "docs/img/b.md"]
        );
        assert_eq!(
            found(&entries, query("docs/", "*.md", GLOB, false)),
            ["docs/a.md"]
        );
        assert_eq!(
            found(&entries, query("docs/", "{a,b}.md", GLOB, false)),
            ["docs/a.md"]
        );
        // The folder is a key, not a pattern: its brackets are themselves.
        assert_eq!(
            found(&entries, query("[x]/", "*", GLOB, false)),
            ["[x]/a.md", "[x]/b.txt"]
        );
        // A pattern that is not one is said to be wrong.
        let wrong = query("", "[", GLOB, false);
        assert!(matcher(&wrong).is_err());
    }

    #[test]
    fn a_search_is_read_a_page_at_a_time() {
        let entries = walk(&["a1", "a2", "a3"]);
        let request = query("", "a", SearchMode::SEARCH_MODE_PREFIX, false);
        let (page, token) = search(&entries, matcher(&request).unwrap(), "", 2);
        assert_eq!(page.len(), 2);
        assert_eq!(token, "a2");
        let (page, token) = search(&entries, matcher(&request).unwrap(), &token, 2);
        assert_eq!(page[0].name, "a3");
        assert_eq!(token, "");
    }

    #[test]
    fn a_folder_is_deleted_only_when_it_is_empty() {
        let entries = walk(&[
            "docs/",
            "docs/a.md",
            "docs/img/",
            "docs/img/b.png",
            "empty/",
        ]);
        let keys = |keys: &[&str]| keys.iter().map(|k| k.to_string()).collect::<Vec<_>>();
        assert!(refuse_full_folders(&keys(&["empty/"]), &entries).is_ok());
        // Not a folder that holds an object, or another folder.
        let refused = refuse_full_folders(&keys(&["docs/"]), &entries).unwrap_err();
        assert!(refused.to_string().contains("docs/a.md"), "{refused}");
        assert!(refuse_full_folders(&keys(&["docs/", "docs/a.md"]), &entries).is_err());
        // Unless what it holds goes with it.
        let everything = keys(&["docs/", "docs/a.md", "docs/img/", "docs/img/b.png"]);
        assert!(refuse_full_folders(&everything, &entries).is_ok());
        // A folder that has no placeholder is no emptier for it.
        let entries = walk(&["only/a.md"]);
        assert!(refuse_full_folders(&keys(&["only/"]), &entries).is_err());
    }

    #[test]
    fn a_key_is_refused_only_when_cloud_storage_refuses_it() {
        // The store escapes these: they are objects in the bucket.
        for key in [
            "a.txt",
            "docs/",
            "/etc/passwd",
            "../outside",
            "a/../b",
            r"docs\a",
            "a\0b",
        ] {
            assert!(require_key(key).is_ok(), "{key:?}");
        }
        for key in ["", ".", "..", "a\nb", ".well-known/acme-challenge/x"] {
            assert!(require_key(key).is_err(), "{key:?}");
        }
    }
}
