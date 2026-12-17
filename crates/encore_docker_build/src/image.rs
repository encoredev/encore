//! Assembling a container image on top of a base image, and delivering it to a
//! sink (OCI layout on disk, or a registry push).
//!
//! The base image is fetched for its manifest + config only; its own layers are
//! referenced by digest and mounted-or-copied (push) or streamed (layout) rather
//! than rebuilt. Our new layers (from [`build_layer`]) stack on top, and a new
//! image config is derived from the base's — appending our layer diff-ids and
//! setting the entrypoint / working dir / env / labels / exposed ports — so base
//! env like `PATH` is kept.
//!
//! No blob is held in memory whole: our layers are built into files, in
//! parallel, and a push uploads from those files, and only the ones the target
//! repository doesn't have.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

use futures_util::StreamExt;
use tokio::io::AsyncReadExt;

use oci_client::client::{Client, ClientConfig, ClientProtocol};
use oci_client::manifest::{
    IMAGE_LAYER_GZIP_MEDIA_TYPE, ImageIndexEntry, OCI_IMAGE_MEDIA_TYPE, OciDescriptor,
    OciImageManifest, OciManifest,
};
use oci_client::secrets::RegistryAuth;
use oci_client::{Reference, RegistryOperation};
use sha2::{Digest, Sha256};

use crate::layer::{Layer, build_layer};
use crate::spec::{ImageSpec, Platform};

#[derive(Debug, thiserror::Error)]
pub enum ImageError {
    #[error("invalid image reference: {0}")]
    Reference(#[from] oci_client::ParseError),
    #[error("registry/OCI error: {0}")]
    Oci(#[from] oci_client::errors::OciDistributionError),
    #[error("base image config JSON has an unexpected shape")]
    BaseConfig,
    #[error(transparent)]
    Layer(#[from] crate::layer::LayerError),
    #[error("building a layer: {0}")]
    LayerTask(String),
    #[error("filesystem error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serializing image JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("`docker load` failed: {0}")]
    DockerLoad(String),
    #[error("invalid registry proxy {0:?}: expected a URL such as http://127.0.0.1:5000")]
    RegistryProxy(String),
}

/// The content digests of an image that was built, each `sha256:<hex>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Built {
    /// The manifest's digest: what a registry addresses the image by.
    pub manifest: String,
    /// The config's digest: what a Docker daemon calls the image's ID.
    pub config: String,
    /// The digest of the base image's manifest, for the image's platform.
    pub base: String,
    /// The layers built on the base, bottom first.
    pub layers: Vec<BuiltLayer>,
}

/// A layer of a [`Built`] image that the build made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltLayer {
    /// The index into [`ImageSpec::layers`] of the layer it was built from.
    pub input: usize,
    /// The compressed blob's digest, as the image manifest names it.
    pub digest: String,
    /// The uncompressed tar's digest, as the image config's `diff_ids` name it.
    pub diff_id: String,
    /// The compressed blob's size, in bytes.
    pub size: u64,
    /// The blob's media type, in the base image's format (OCI or Docker).
    pub media_type: String,
}

/// A pull-through registry proxy that base images are fetched through. It
/// serves an upstream image under its own host, with the upstream registry as
/// the first path segment (a `:` in it written `_`):
///
/// ```text
/// 127.0.0.1:5000/index.docker.io/library/node:24-trixie-slim
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryProxy {
    /// The proxy's `host[:port]`.
    host: String,
    /// Whether it is reached over plain HTTP.
    plain_http: bool,
}

impl RegistryProxy {
    /// Parses the proxy's URL: `http://host[:port]` or `https://host[:port]`.
    pub fn parse(url: &str) -> Result<Self, ImageError> {
        let invalid = || ImageError::RegistryProxy(url.to_string());
        let (plain_http, rest) = match url.split_once("://") {
            Some(("http", rest)) => (true, rest),
            Some(("https", rest)) => (false, rest),
            _ => return Err(invalid()),
        };
        let host = rest.trim_end_matches('/');
        if host.is_empty() || host.contains('/') {
            return Err(invalid());
        }
        Ok(Self {
            host: host.to_string(),
            plain_http,
        })
    }

    /// `reference` as the proxy serves it, with the same tag or digest.
    pub fn proxied(&self, reference: &Reference) -> Reference {
        // `resolve_registry` names Docker Hub `index.docker.io`, as the proxy does.
        let upstream = reference.resolve_registry().replace(':', "_");
        let repository = format!("{upstream}/{}", reference.repository());
        match reference.digest() {
            Some(digest) => {
                Reference::with_digest(self.host.clone(), repository, digest.to_string())
            }
            None => Reference::with_tag(
                self.host.clone(),
                repository,
                reference.tag().unwrap_or("latest").to_string(),
            ),
        }
    }
}

/// Builds container images daemonlessly on top of a base image, targeting a
/// fixed platform.
pub struct ImageBuilder {
    client: Client,
    #[allow(dead_code)] // retained for future config (arch/os in the image config)
    platform: Platform,
    /// The proxy base images are fetched through, if any.
    registry_proxy: Option<RegistryProxy>,
}

impl ImageBuilder {
    /// A builder targeting `platform`. Multi-arch base images are resolved to the
    /// requested platform (not the host's — the host may be macOS while the base
    /// is Linux). `plain_http_registries` names registries reached over plain HTTP
    /// (e.g. a `localhost:5000` dev registry); all others use HTTPS. Base images
    /// are fetched through `registry_proxy` when one is given.
    pub fn new(
        platform: Platform,
        mut plain_http_registries: Vec<String>,
        registry_proxy: Option<RegistryProxy>,
    ) -> Self {
        if let Some(proxy) = registry_proxy.as_ref().filter(|proxy| proxy.plain_http) {
            plain_http_registries.push(proxy.host.clone());
        }
        let want_os = platform.os.clone();
        let want_arch = platform.arch.clone();
        let resolver = move |entries: &[ImageIndexEntry]| -> Option<String> {
            entries
                .iter()
                .find(|e| {
                    e.platform
                        .as_ref()
                        .is_some_and(|p| platform_matches(p, &want_os, &want_arch))
                })
                .map(|e| e.digest.clone())
        };
        let protocol = if plain_http_registries.is_empty() {
            ClientProtocol::Https
        } else {
            ClientProtocol::HttpsExcept(plain_http_registries)
        };
        let config = ClientConfig {
            protocol,
            platform_resolver: Some(Box::new(resolver)),
            ..Default::default()
        };
        ImageBuilder {
            client: Client::new(config),
            platform,
            registry_proxy,
        }
    }

    /// Fetches the base, builds our layers into `dir` (see [`build_layer`]), and
    /// derives the new manifest/config.
    async fn assemble(&self, spec: &ImageSpec, dir: &Path) -> Result<Assembled, ImageError> {
        // The base is fetched through the proxy, if any, and its layers come
        // from wherever it was fetched.
        let base_ref: Reference = spec.base.parse()?;
        let base_ref = match &self.registry_proxy {
            Some(proxy) => proxy.proxied(&base_ref),
            None => base_ref,
        };
        let auth = auth_for(base_ref.resolve_registry()).await;

        // Build our new layers, in the order they stack: each on a blocking
        // thread of its own, while the base manifest + config are pulled (which
        // also seeds the client's auth store for subsequent base-blob pulls on
        // the same client). Both finish before either's error is returned, so
        // no build is left writing into `dir`.
        let stacked = spec.stacked_order();
        let builds = stacked.iter().map(|&i| {
            let (input, dir) = (spec.layers[i].clone(), dir.to_path_buf());
            tokio::task::spawn_blocking(move || build_layer(&input, &dir))
        });
        let (base, built) = tokio::join!(
            self.client.pull_manifest_and_config(&base_ref, &auth),
            futures_util::future::join_all(builds),
        );
        let new_layers: Vec<Layer> = built
            .into_iter()
            .map(|build| {
                build
                    .map_err(|e| ImageError::LayerTask(e.to_string()))?
                    .map_err(Into::into)
            })
            .collect::<Result<_, ImageError>>()?;
        let (base_manifest, base_digest, base_config) = base?;

        // Derive the new image config from the base's, appending our diff-ids and
        // setting the runtime config.
        let new_diff_ids: Vec<String> = new_layers.iter().map(|l| l.diff_id.clone()).collect();
        let config_bytes = build_config_json(&base_config, spec, &new_diff_ids)?;
        let config_digest = sha256_hex(&config_bytes);

        // Keep the base's format family (docker vs OCI) for the media types.
        let config_media_type = base_manifest.config.media_type.clone();
        let layer_media_type = base_manifest
            .layers
            .last()
            .map(|d| d.media_type.clone())
            .unwrap_or_else(|| IMAGE_LAYER_GZIP_MEDIA_TYPE.to_string());
        let manifest_media_type = base_manifest
            .media_type
            .clone()
            .unwrap_or_else(|| OCI_IMAGE_MEDIA_TYPE.to_string());

        // New manifest = base layers (referenced) + our new layers.
        let mut layers = base_manifest.layers.clone();
        for l in &new_layers {
            layers.push(OciDescriptor {
                media_type: layer_media_type.clone(),
                digest: l.digest.clone(),
                size: l.size as i64,
                ..Default::default()
            });
        }
        let config = OciDescriptor {
            media_type: config_media_type,
            digest: config_digest.clone(),
            size: config_bytes.len() as i64,
            ..Default::default()
        };
        let manifest = OciImageManifest {
            schema_version: 2,
            media_type: Some(manifest_media_type),
            config,
            layers,
            ..Default::default()
        };
        let manifest_bytes = serde_json::to_vec(&manifest)?;
        let manifest_digest = sha256_hex(&manifest_bytes);

        Ok(Assembled {
            base_ref,
            base_manifest,
            base_digest,
            layer_media_type,
            stacked,
            manifest,
            manifest_bytes,
            manifest_digest,
            config_bytes,
            config_digest,
            new_layers,
        })
    }

    /// Builds the image and pushes it to `target`, uploading only the blobs the
    /// target repo lacks: a base blob is mounted from the base's repository
    /// within a registry, else copied; one of ours is uploaded from its file.
    pub async fn push(&self, spec: &ImageSpec, target: &str) -> Result<Built, ImageError> {
        let work = tempfile::tempdir()?;
        let a = self.assemble(spec, work.path()).await?;
        let target_ref: Reference = target.parse()?;
        let auth = auth_for(target_ref.resolve_registry()).await;
        // Seed the auth store for the low-level blob/manifest calls below.
        self.client
            .auth(&target_ref, &auth, RegistryOperation::Push)
            .await?;

        // Base layers: skip those already present, else mount-or-copy.
        let same_registry = a.base_ref.resolve_registry() == target_ref.resolve_registry();
        for desc in &a.base_manifest.layers {
            if self.client.blob_exists(&target_ref, &desc.digest).await? {
                continue;
            }
            let mounted = same_registry
                && self
                    .client
                    .mount_blob(&target_ref, &a.base_ref, &desc.digest)
                    .await
                    .is_ok();
            if !mounted {
                // Copied through a file, as large as base layers get.
                let path = work
                    .path()
                    .join(format!("base-{}", digest_hex(&desc.digest)));
                let file = tokio::fs::File::create(&path).await?;
                self.client.pull_blob(&a.base_ref, desc, file).await?;
                self.push_file(&target_ref, &path, &desc.digest).await?;
                tokio::fs::remove_file(&path).await?;
            }
        }

        // Our new layers, those the target lacks: one whose files haven't
        // changed has the digest it had when last pushed. Then the config blob.
        for l in &a.new_layers {
            if self.client.blob_exists(&target_ref, &l.digest).await? {
                continue;
            }
            self.push_file(&target_ref, &l.path, &l.digest).await?;
        }
        self.client
            .push_blob(&target_ref, a.config_bytes.clone(), &a.config_digest)
            .await?;

        // Finally the manifest (tags the image).
        self.client
            .push_manifest(&target_ref, &OciManifest::Image(a.manifest.clone()))
            .await?;
        Ok(a.built())
    }

    /// Builds the image and writes it as a self-contained OCI image layout under
    /// `dir` (`oci-layout`, `index.json`, `blobs/sha256/<hex>`), materializing the
    /// base layers so the layout stands alone. It also holds the `manifest.json`
    /// of a `docker save` archive, so either kind of archive loader takes it.
    /// `tag`, if given, is recorded as the image's
    /// `org.opencontainers.image.ref.name` and its `RepoTags`.
    pub async fn write_oci_layout(
        &self,
        spec: &ImageSpec,
        dir: &Path,
        tag: Option<&str>,
    ) -> Result<Built, ImageError> {
        // Our layers are built where the layout keeps them.
        let blobs = dir.join("blobs/sha256");
        tokio::fs::create_dir_all(&blobs).await?;
        let a = self.assemble(spec, &blobs).await?;

        // Base layers (streamed to disk so the layout is self-contained).
        for desc in &a.base_manifest.layers {
            let path = blobs.join(digest_hex(&desc.digest));
            if tokio::fs::try_exists(&path).await.unwrap_or(false) {
                continue;
            }
            let mut file = tokio::fs::File::create(&path).await?;
            self.client.pull_blob(&a.base_ref, desc, &mut file).await?;
        }
        // The config and the manifest.
        tokio::fs::write(blobs.join(digest_hex(&a.config_digest)), &a.config_bytes).await?;
        tokio::fs::write(
            blobs.join(digest_hex(&a.manifest_digest)),
            &a.manifest_bytes,
        )
        .await?;

        // index.json → the one manifest; oci-layout marker.
        let mut manifest_desc = serde_json::json!({
            "mediaType": a.manifest.media_type.clone().unwrap_or_else(|| OCI_IMAGE_MEDIA_TYPE.to_string()),
            "digest": a.manifest_digest,
            "size": a.manifest_bytes.len(),
        });
        if let Some(tag) = tag {
            manifest_desc["annotations"] =
                serde_json::json!({ "org.opencontainers.image.ref.name": tag });
        }
        let index = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": [manifest_desc],
        });
        tokio::fs::write(dir.join("index.json"), serde_json::to_vec(&index)?).await?;
        tokio::fs::write(dir.join("oci-layout"), br#"{"imageLayoutVersion":"1.0.0"}"#).await?;
        // A Docker daemon on its classic image store (no containerd snapshotter)
        // loads only an archive with a `manifest.json`; without one it takes the
        // archive for a pre-1.10 one and looks for `<dir>/json` in each
        // directory. So the layout carries one too, as `docker save` writes it.
        tokio::fs::write(
            dir.join("manifest.json"),
            serde_json::to_vec(&docker_archive_manifest(&a.manifest, tag))?,
        )
        .await?;
        Ok(a.built())
    }

    /// Builds the image and loads it into the local Docker daemon under `tag`.
    ///
    /// Writes a temporary OCI layout (no `ref.name` or `RepoTags`, so `docker
    /// load` reports the image *ID*), `docker load`s it, then `docker tag`s the
    /// loaded ID to `tag`.
    /// The OCI `ref.name` annotation alone does not produce a resolvable Docker
    /// tag, so the load-then-tag-by-id dance is required.
    ///
    /// `env`, when given, is the environment the `docker`/`podman` invocations
    /// run in and the `PATH` the engine is resolved against — it *replaces*
    /// this process's rather than layering over it. A daemon serving a client
    /// that supplied its own environment must pass it, or it can resolve an
    /// engine the client does not have and run it with credentials and registry
    /// settings the client did not ask for. `None` uses this process's own.
    pub async fn docker_load(
        &self,
        spec: &ImageSpec,
        tag: &str,
        env: Option<&BTreeMap<String, String>>,
    ) -> Result<Built, ImageError> {
        let tmp = tempfile::tempdir()?;
        let layout = tmp.path().join("layout");
        let built = self.write_oci_layout(spec, &layout, None).await?;

        let tar_path = tmp.path().join("image.tar");
        let (from, to) = (layout.clone(), tar_path.clone());
        tokio::task::spawn_blocking(move || tar_dir(&from, &to))
            .await
            .map_err(|e| ImageError::DockerLoad(format!("tar task panicked: {e}")))??;

        // `load` and `tag` are spelled identically by both CLIs. Resolve the
        // engine against the same PATH the invocations will run with, so the
        // probe and the spawn cannot disagree.
        let path = match env {
            Some(env) => env.get("PATH").map(OsString::from),
            None => std::env::var_os("PATH"),
        };
        let cli = crate::engine::engine_in(path.as_deref()).ok_or_else(|| {
            ImageError::DockerLoad(
                "neither the `docker` nor the `podman` command was found in PATH".to_string(),
            )
        })?;

        let mut load = tokio::process::Command::new(cli.binary());
        apply_env(&mut load, env);
        let out = load
            .arg("load")
            .arg("-i")
            .arg(&tar_path)
            .output()
            .await
            .map_err(|e| ImageError::DockerLoad(format!("running `{cli} load`: {e}")))?;
        if !out.status.success() {
            return Err(ImageError::DockerLoad(
                String::from_utf8_lossy(&out.stderr).trim().to_string(),
            ));
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let id = parse_loaded_id(&stdout).ok_or_else(|| {
            ImageError::DockerLoad(format!("could not parse image id from: {}", stdout.trim()))
        })?;

        let mut retag = tokio::process::Command::new(cli.binary());
        apply_env(&mut retag, env);
        let status = retag
            .arg("tag")
            .arg(&id)
            .arg(tag)
            .status()
            .await
            .map_err(|e| ImageError::DockerLoad(format!("running `{cli} tag`: {e}")))?;
        if !status.success() {
            return Err(ImageError::DockerLoad(format!(
                "`{cli} tag {id} {tag}` failed"
            )));
        }
        Ok(built)
    }

    /// Uploads the blob in the file at `path`, whose digest is `digest`, to
    /// `target`, a chunk at a time.
    ///
    /// A registry that doesn't take a blob in chunks as the distribution spec
    /// says gets it in one request instead, as `Client::push_blob` would send it:
    /// read into memory, for those alone.
    async fn push_file(
        &self,
        target: &Reference,
        path: &Path,
        digest: &str,
    ) -> Result<(), ImageError> {
        let file = tokio::fs::File::open(path).await?;
        let chunks = futures_util::stream::try_unfold(file, |mut file| async move {
            let mut chunk = vec![0; PUSH_CHUNK_SIZE];
            let mut filled = 0;
            while filled < chunk.len() {
                match file.read(&mut chunk[filled..]).await? {
                    0 => break,
                    n => filled += n,
                }
            }
            if filled == 0 {
                return Ok(None);
            }
            chunk.truncate(filled);
            Ok(Some((bytes::Bytes::from(chunk), file)))
        });
        match self
            .client
            .push_blob_stream(target, chunks.boxed(), digest)
            .await
        {
            Ok(_) => Ok(()),
            Err(oci_client::errors::OciDistributionError::SpecViolationError(violation)) => {
                tracing::warn!(
                    %violation,
                    "the registry does not take a blob in chunks as the distribution spec says: \
                     pushing it in one request"
                );
                let data = tokio::fs::read(path).await?;
                self.client.push_blob(target, data, digest).await?;
                Ok(())
            }
            Err(err) => Err(err.into()),
        }
    }
}

/// How much of a blob is read for each chunk of an upload: the client's own
/// chunk size, so a chunk read is a chunk sent.
const PUSH_CHUNK_SIZE: usize = 4 << 20;

impl Assembled {
    fn built(&self) -> Built {
        Built {
            manifest: self.manifest_digest.clone(),
            config: self.config_digest.clone(),
            base: self.base_digest.clone(),
            layers: self
                .stacked
                .iter()
                .zip(&self.new_layers)
                .map(|(&input, layer)| BuiltLayer {
                    input,
                    digest: layer.digest.clone(),
                    diff_id: layer.diff_id.clone(),
                    size: layer.size,
                    media_type: self.layer_media_type.clone(),
                })
                .collect(),
        }
    }
}

/// The in-memory result of [`ImageBuilder::assemble`]: everything a sink needs.
struct Assembled {
    base_ref: Reference,
    /// The base manifest — its `layers` are referenced (not rebuilt).
    base_manifest: OciImageManifest,
    /// The base manifest's digest.
    base_digest: String,
    /// The media type of the layers we built, in the base's format family.
    layer_media_type: String,
    /// For each of `new_layers`, the index into the spec's layers it was
    /// built from.
    stacked: Vec<usize>,
    /// The assembled image manifest.
    manifest: OciImageManifest,
    manifest_bytes: Vec<u8>,
    manifest_digest: String,
    config_bytes: Vec<u8>,
    config_digest: String,
    /// The layers we built and must upload/write ourselves.
    new_layers: Vec<Layer>,
}

/// Derives the new image config JSON from the base's: appends our layer diff-ids
/// to `rootfs.diff_ids` and a `history` entry for each, and sets
/// `config.{Entrypoint,WorkingDir,Cmd,Env}` — with our env appended to the
/// base's, so base `PATH`/locale settings survive. Our labels are set over the
/// base's, and our exposed ports added to its, as a Dockerfile's `LABEL` and
/// `EXPOSE` would.
fn build_config_json(
    base_config: &str,
    spec: &ImageSpec,
    new_diff_ids: &[String],
) -> Result<Vec<u8>, ImageError> {
    let mut cfg: serde_json::Value = serde_json::from_str(base_config)?;
    let root = cfg.as_object_mut().ok_or(ImageError::BaseConfig)?;

    let base_layers;
    {
        let rootfs = root
            .entry("rootfs")
            .or_insert_with(|| serde_json::json!({}));
        let rootfs = rootfs.as_object_mut().ok_or(ImageError::BaseConfig)?;
        rootfs
            .entry("type")
            .or_insert_with(|| serde_json::json!("layers"));
        let diff = rootfs
            .entry("diff_ids")
            .or_insert_with(|| serde_json::json!([]));
        let arr = diff.as_array_mut().ok_or(ImageError::BaseConfig)?;
        base_layers = arr.len();
        for id in new_diff_ids {
            arr.push(serde_json::json!(id));
        }
    }

    append_history(root, base_layers, &spec.stacked_layers())?;

    {
        let container = root
            .entry("config")
            .or_insert_with(|| serde_json::json!({}));
        let container = container.as_object_mut().ok_or(ImageError::BaseConfig)?;
        let mut env: Vec<String> = container
            .get("Env")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        for (k, v) in &spec.config.env {
            // Like Dockerfile ENV, override any inherited value for this key.
            env.retain(|entry| !entry.split_once('=').is_some_and(|(key, _)| key == k));
            env.push(format!("{k}={v}"));
        }
        container.insert("Env".into(), serde_json::json!(env));
        container.insert(
            "Entrypoint".into(),
            serde_json::json!(spec.config.entrypoint),
        );
        container.insert("Cmd".into(), serde_json::Value::Null);
        container.insert(
            "WorkingDir".into(),
            serde_json::json!(spec.config.working_dir),
        );

        if !spec.config.labels.is_empty() {
            let labels = object_entry(container, "Labels")?;
            for (key, value) in &spec.config.labels {
                labels.insert(key.clone(), serde_json::json!(value));
            }
        }
        if !spec.config.exposed_ports.is_empty() {
            let ports = object_entry(container, "ExposedPorts")?;
            for port in &spec.config.exposed_ports {
                ports.insert(format!("{port}/tcp"), serde_json::json!({}));
            }
        }
    }

    Ok(serde_json::to_vec(&cfg)?)
}

/// Records a `history` entry for each of our `layers`, so that tools listing an
/// image by its history (`docker history`, registry UIs, scanners) attribute
/// each layer to what added it.
///
/// History entries pair with layers in order, skipping those marked
/// `empty_layer`. A base that records fewer entries than it has layers would
/// shift ours onto its layers, so it is padded first. Entries carry no
/// `created` time, which would change the config digest on every build.
fn append_history(
    root: &mut serde_json::Map<String, serde_json::Value>,
    base_layers: usize,
    layers: &[&crate::spec::LayerInput],
) -> Result<(), ImageError> {
    let history = root
        .entry("history")
        .or_insert_with(|| serde_json::json!([]));
    if history.is_null() {
        *history = serde_json::json!([]);
    }
    let history = history.as_array_mut().ok_or(ImageError::BaseConfig)?;

    let described = history
        .iter()
        .filter(|entry| !entry["empty_layer"].as_bool().unwrap_or(false))
        .count();
    for _ in described..base_layers {
        history.push(serde_json::json!({
            "created_by": "base image layer",
            "comment": "the base image recorded no history for this layer",
        }));
    }
    for layer in layers {
        history.push(serde_json::json!({
            "created_by": format!(
                "encore build: {} layer at {}",
                layer.kind.name(),
                layer.dest_prefix
            ),
        }));
    }
    Ok(())
}

/// The object at `key` in `parent`, created if absent or `null` (as a base
/// config without labels may carry it).
fn object_entry<'a>(
    parent: &'a mut serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<&'a mut serde_json::Map<String, serde_json::Value>, ImageError> {
    let value = parent.entry(key).or_insert_with(|| serde_json::json!({}));
    if value.is_null() {
        *value = serde_json::json!({});
    }
    value.as_object_mut().ok_or(ImageError::BaseConfig)
}

/// Looks up registry credentials from the Docker config (falling back to
/// anonymous, which suffices for public base images).
async fn auth_for(registry: &str) -> RegistryAuth {
    let registry = registry.to_string();
    let cred = tokio::task::spawn_blocking(move || docker_credential::get_credential(&registry))
        .await
        .ok()
        .and_then(Result::ok);
    match cred {
        Some(docker_credential::DockerCredential::UsernamePassword(u, p)) => {
            RegistryAuth::Basic(u, p)
        }
        Some(docker_credential::DockerCredential::IdentityToken(t)) => RegistryAuth::Bearer(t),
        None => RegistryAuth::Anonymous,
    }
}

/// Matches an index entry's platform against a target `os`/`arch`, comparing the
/// serde string form so it works across the oci-spec version boundary.
fn platform_matches(p: &oci_client::manifest::Platform, os: &str, arch: &str) -> bool {
    serde_str(&p.os).as_deref() == Some(os) && serde_str(&p.architecture).as_deref() == Some(arch)
}

/// Serializes a value to its plain string form (`Arch::Amd64` → `"amd64"`).
fn serde_str<T: serde::Serialize>(v: &T) -> Option<String> {
    serde_json::to_value(v)
        .ok()
        .and_then(|j| j.as_str().map(str::to_owned))
}

/// `sha256:<hex>` of `data`.
fn sha256_hex(data: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(data)))
}

/// The hex portion of a `sha256:<hex>` digest (the blob filename).
fn digest_hex(digest: &str) -> &str {
    digest.strip_prefix("sha256:").unwrap_or(digest)
}

/// The `manifest.json` of a `docker save` archive for the image `manifest`
/// describes, naming the blobs where an OCI layout keeps them, so the same
/// directory is both. `tag`, if given, is the image's one `RepoTags` entry.
fn docker_archive_manifest(manifest: &OciImageManifest, tag: Option<&str>) -> serde_json::Value {
    let blob = |digest: &str| format!("blobs/sha256/{}", digest_hex(digest));
    serde_json::json!([{
        "Config": blob(&manifest.config.digest),
        "RepoTags": tag.into_iter().collect::<Vec<_>>(),
        "Layers": manifest.layers.iter().map(|l| blob(&l.digest)).collect::<Vec<_>>(),
    }])
}

/// Tars the contents of `dir` (at the archive root) into `out` — the OCI archive
/// `docker load` consumes.
fn tar_dir(dir: &Path, out: &Path) -> Result<(), ImageError> {
    let file = std::fs::File::create(out)?;
    let mut builder = tar::Builder::new(file);
    builder.append_dir_all(".", dir)?;
    builder.finish()?;
    Ok(())
}

/// Extracts the loaded image reference from `docker load` output — either
/// `Loaded image ID: sha256:<hex>` or `Loaded image: <ref>`.
///
/// Podman prints the same `Loaded image: <ref>` line (some versions pluralize
/// it). Either a digest or a name works, since the caller only feeds it back to
/// `tag`.
fn parse_loaded_id(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        for prefix in ["Loaded image ID:", "Loaded image:", "Loaded image(s):"] {
            if let Some(rest) = line.strip_prefix(prefix) {
                // A pluralized line can carry a comma-separated list; the first
                // entry is the image just loaded.
                let first = rest.split(',').next().unwrap_or(rest);
                return Some(first.trim().to_string());
            }
        }
    }
    None
}

/// Replaces `cmd`'s inherited environment with `env`, if given.
///
/// Replacing rather than extending is the point: a caller supplying an
/// environment is saying this process's own should not apply, so anything left
/// over from it would be a leak.
fn apply_env(cmd: &mut tokio::process::Command, env: Option<&BTreeMap<String, String>>) {
    if let Some(env) = env {
        cmd.env_clear();
        cmd.envs(env.iter());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_proxied_base_names_its_upstream_registry_in_the_path() {
        let proxy = RegistryProxy::parse("http://127.0.0.1:5000").unwrap();
        let proxied = |reference: &str| {
            let reference: Reference = reference.parse().unwrap();
            proxy.proxied(&reference).whole()
        };
        assert_eq!(
            proxied("node:24-trixie-slim"),
            "127.0.0.1:5000/index.docker.io/library/node:24-trixie-slim"
        );
        assert_eq!(
            proxied("gcr.io/distroless/cc-debian13:nonroot"),
            "127.0.0.1:5000/gcr.io/distroless/cc-debian13:nonroot"
        );
        assert_eq!(
            proxied("localhost:5001/team/base"),
            "127.0.0.1:5000/localhost_5001/team/base:latest"
        );
        let digest = format!("sha256:{}", "a".repeat(64));
        assert_eq!(
            proxied(&format!("python:3.13-slim@{digest}")),
            format!("127.0.0.1:5000/index.docker.io/library/python@{digest}")
        );
    }

    #[test]
    fn the_docker_archive_manifest_names_the_layouts_blobs_bottom_first() {
        let desc = |hex: char| OciDescriptor {
            digest: format!("sha256:{}", hex.to_string().repeat(64)),
            ..Default::default()
        };
        let manifest = OciImageManifest {
            config: desc('c'),
            layers: vec![desc('1'), desc('2')],
            ..Default::default()
        };
        let blob = |hex: char| format!("blobs/sha256/{}", hex.to_string().repeat(64));
        assert_eq!(
            docker_archive_manifest(&manifest, Some("localhost/app:1")),
            serde_json::json!([{
                "Config": blob('c'),
                "RepoTags": ["localhost/app:1"],
                "Layers": [blob('1'), blob('2')],
            }])
        );
        // Untagged, Docker reports the loaded image by its ID.
        assert_eq!(
            docker_archive_manifest(&manifest, None)[0]["RepoTags"],
            serde_json::json!([])
        );
    }

    #[test]
    fn a_registry_proxy_is_a_url_with_a_scheme() {
        let proxy = RegistryProxy::parse("https://proxy.example.com/").unwrap();
        assert_eq!(proxy.host, "proxy.example.com");
        assert!(!proxy.plain_http);
        assert!(
            RegistryProxy::parse("http://127.0.0.1:5000")
                .unwrap()
                .plain_http
        );
        for bad in [
            "127.0.0.1:5000",
            "ftp://host",
            "http://",
            "http://host/path",
        ] {
            assert!(RegistryProxy::parse(bad).is_err(), "{bad}");
        }
    }
    use crate::spec::{ImageConfig, Platform};

    fn spec(config: ImageConfig) -> ImageSpec {
        ImageSpec {
            base: "scratch".into(),
            platform: Platform::parse("linux/amd64").unwrap(),
            layers: Vec::new(),
            config,
        }
    }

    fn image_config() -> ImageConfig {
        ImageConfig {
            entrypoint: vec!["/encore/bin/supervisor".into()],
            env: vec![("ENCORE_X".into(), "1".into())],
            working_dir: "/app".into(),
            labels: BTreeMap::new(),
            exposed_ports: Vec::new(),
        }
    }

    fn derive(base: serde_json::Value, config: ImageConfig) -> serde_json::Value {
        let bytes = build_config_json(&base.to_string(), &spec(config), &["sha256:new".into()]);
        serde_json::from_slice(&bytes.unwrap()).unwrap()
    }

    #[test]
    fn the_runtime_config_is_set_over_the_base() {
        let base = serde_json::json!({
            "config": { "Env": ["PATH=/usr/bin", "ENCORE_X=old"], "Cmd": ["sh"], "WorkingDir": "/" },
            "rootfs": { "type": "layers", "diff_ids": ["sha256:base"] },
        });

        let cfg = derive(base, image_config());
        assert_eq!(
            cfg["config"]["Env"],
            serde_json::json!(["PATH=/usr/bin", "ENCORE_X=1"])
        );
        assert_eq!(
            cfg["config"]["Entrypoint"],
            serde_json::json!(["/encore/bin/supervisor"])
        );
        assert_eq!(cfg["config"]["Cmd"], serde_json::Value::Null);
        assert_eq!(cfg["config"]["WorkingDir"], "/app");
        assert_eq!(
            cfg["rootfs"]["diff_ids"],
            serde_json::json!(["sha256:base", "sha256:new"])
        );
        // Nothing asked for, nothing added.
        assert!(cfg["config"].get("Labels").is_none());
        assert!(cfg["config"].get("ExposedPorts").is_none());
    }

    #[test]
    fn labels_are_set_over_the_bases() {
        let base = serde_json::json!({
            "config": { "Labels": { "maintainer": "base", "org.opencontainers.image.revision": "old" } },
        });
        let mut config = image_config();
        config.labels = BTreeMap::from([
            ("org.opencontainers.image.revision".into(), "abc123".into()),
            ("dev.encore.app".into(), "shop".into()),
        ]);

        let cfg = derive(base, config);
        assert_eq!(
            cfg["config"]["Labels"],
            serde_json::json!({
                "maintainer": "base",
                "org.opencontainers.image.revision": "abc123",
                "dev.encore.app": "shop",
            })
        );
    }

    #[test]
    fn exposed_ports_join_the_bases() {
        // Docker writes `null` for an image without any.
        let base =
            serde_json::json!({ "config": { "Labels": null, "ExposedPorts": { "22/tcp": {} } } });
        let mut config = image_config();
        config.exposed_ports = vec![8080];

        let cfg = derive(base, config);
        assert_eq!(
            cfg["config"]["ExposedPorts"],
            serde_json::json!({ "22/tcp": {}, "8080/tcp": {} })
        );
    }

    /// A layer of `kind` at `prefix`, as far as the config is concerned.
    fn layer(kind: crate::spec::LayerKind, prefix: &str) -> crate::spec::LayerInput {
        crate::spec::LayerInput::files(kind, prefix, Vec::new())
    }

    fn history(cfg: &serde_json::Value) -> Vec<&str> {
        cfg["history"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["created_by"].as_str().unwrap_or(""))
            .collect()
    }

    #[test]
    fn each_of_our_layers_gets_a_history_entry_after_the_bases() {
        use crate::spec::LayerKind;
        let base = serde_json::json!({
            "rootfs": { "type": "layers", "diff_ids": ["sha256:base"] },
            "history": [
                { "created_by": "ADD rootfs.tar /" },
                { "created_by": "CMD [\"sh\"]", "empty_layer": true },
            ],
        });
        let mut spec = spec(image_config());
        spec.layers = vec![
            layer(LayerKind::Config, "/encore"),
            layer(LayerKind::Compiled, "/app/users"),
            layer(LayerKind::Runtime, "/encore/bin"),
        ];
        let diff_ids = ["sha256:a".into(), "sha256:b".into(), "sha256:c".into()];
        let bytes = build_config_json(&base.to_string(), &spec, &diff_ids).unwrap();
        let cfg: serde_json::Value = serde_json::from_slice(&bytes).unwrap();

        // In stacking order, as the layers are.
        assert_eq!(
            history(&cfg),
            [
                "ADD rootfs.tar /",
                "CMD [\"sh\"]",
                "encore build: runtime layer at /encore/bin",
                "encore build: compiled layer at /app/users",
                "encore build: config layer at /encore",
            ]
        );
        // One entry that adds a layer per layer.
        let adding = cfg["history"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|h| !h["empty_layer"].as_bool().unwrap_or(false))
            .count();
        assert_eq!(adding, cfg["rootfs"]["diff_ids"].as_array().unwrap().len());
        // No timestamps, so the config stays reproducible.
        assert!(cfg["history"][2].get("created").is_none());
    }

    #[test]
    fn a_base_without_history_is_padded_so_ours_pair_with_our_layers() {
        use crate::spec::LayerKind;
        let base = serde_json::json!({
            "rootfs": { "type": "layers", "diff_ids": ["sha256:one", "sha256:two"] },
        });
        let mut spec = spec(image_config());
        spec.layers = vec![layer(LayerKind::Compiled, "/app/users")];
        let bytes = build_config_json(&base.to_string(), &spec, &["sha256:new".into()]).unwrap();
        let cfg: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            history(&cfg),
            [
                "base image layer",
                "base image layer",
                "encore build: compiled layer at /app/users",
            ]
        );
    }

    #[test]
    fn a_null_labels_object_is_replaced() {
        let base = serde_json::json!({ "config": { "Labels": null } });
        let mut config = image_config();
        config.labels = BTreeMap::from([("dev.encore.app".into(), "shop".into())]);

        let cfg = derive(base, config);
        assert_eq!(
            cfg["config"]["Labels"],
            serde_json::json!({ "dev.encore.app": "shop" })
        );
    }
}
