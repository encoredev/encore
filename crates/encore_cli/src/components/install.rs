//! Installing components: downloading a component's archive, checking it
//! against the manifest, and unpacking it into the store.
//!
//! One component version is installed once at a time: whoever asks for it
//! while it downloads waits for that download rather than starting another.
//! A download runs on its own task, so one a waiter gave up on (a prefetch,
//! a client that went away) still finishes. Two processes (the developer's
//! daemon and a throwaway one) are kept apart by a lock file per version.

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use encore_lib::components::{
    self as lib, Artifact, DEV_VERSION, Entry, Format, Installed, Kind, Manifest, Metadata,
    Platform, ReleaseManifest, Store,
};
use sha2::{Digest, Sha256};
use tokio::sync::{broadcast, watch};

use super::delta;

/// Where components are downloaded from, unless `components.url` or
/// `ENCORE_COMPONENTS_URL` says otherwise (a mirror).
pub const DEFAULT_BASE_URL: &str = "https://storage.googleapis.com/encore-optional/v2";

/// Overrides [`DEFAULT_BASE_URL`].
pub const URL_ENV: &str = "ENCORE_COMPONENTS_URL";

/// Why a component could not be installed.
#[derive(Debug, Clone, thiserror::Error)]
pub enum InstallError {
    #[error("unknown component {0:?}")]
    Unknown(String),
    #[error("{name} is not built for {platform}")]
    Unsupported { name: String, platform: Platform },
    #[error(
        "{name} is not installed and automatic installation is disabled \
         (components.auto-install); install it with `encore component add {name}`{size}"
    )]
    AutoInstallOff { name: String, size: String },
    #[error(
        "{name} is not published for development builds of Encore; build it from the checkout \
         with `{hint}`"
    )]
    Development { name: String, hint: String },
    #[error(
        "could not determine component store directory; set {} to specify one",
        lib::DIR_ENV
    )]
    NoStore,
    #[error("downloading {what}: {why}")]
    Download { what: String, why: String },
    #[error("checksum mismatch for {url} (expected {expected}, got {actual})")]
    Checksum {
        url: String,
        expected: String,
        actual: String,
    },
    #[error("installing {name}: {why}")]
    Io { name: String, why: String },
}

/// How a download stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Download {
    pub name: String,
    pub version: String,
    pub platform: Platform,
    /// Bytes downloaded so far.
    pub done: u64,
    /// Size of the current transfer (patch or full archive).
    pub total: u64,
}

/// What happens to installs, for anyone showing them.
#[derive(Debug, Clone)]
pub enum Event {
    /// A download began.
    Started(Download),
    /// It got further.
    Progress(Download),
    /// It is installed.
    Installed {
        download: Download,
        dir: PathBuf,
        took: Duration,
    },
    /// It failed.
    Failed { download: Download, error: String },
}

type Key = (String, String, Platform);

#[derive(Debug, Clone)]
enum State {
    Running(Download),
    Done(Result<PathBuf, InstallError>),
}

/// Installs components into a store.
pub struct Installer {
    store: Option<Store>,
    base_url: String,
    manifest: Manifest,
    inflight: Mutex<HashMap<Key, watch::Receiver<State>>>,
    events: broadcast::Sender<Event>,
    /// The release components' archives, once the release's manifest is read.
    release: tokio::sync::Mutex<Option<Manifest>>,
    client: Mutex<Option<reqwest::Client>>,
}

impl Installer {
    /// The installer of this process, into the user's store.
    pub fn global() -> Arc<Installer> {
        static GLOBAL: std::sync::OnceLock<Arc<Installer>> = std::sync::OnceLock::new();
        GLOBAL
            .get_or_init(|| {
                Arc::new(Installer::new(
                    Store::user(),
                    base_url(),
                    Manifest::current().clone(),
                ))
            })
            .clone()
    }

    pub fn new(store: Option<Store>, base_url: String, manifest: Manifest) -> Installer {
        Installer {
            store,
            base_url: base_url.trim_end_matches('/').to_string(),
            manifest,
            inflight: Mutex::default(),
            events: broadcast::channel(256).0,
            release: tokio::sync::Mutex::new(None),
            client: Mutex::default(),
        }
    }

    pub fn store(&self) -> Option<&Store> {
        self.store.as_ref()
    }

    /// The components this CLI knows, without their release archives.
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// Every install as it happens.
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    /// The downloads in progress.
    pub fn downloads(&self) -> Vec<Download> {
        self.inflight
            .lock()
            .unwrap()
            .values()
            .filter_map(|rx| match &*rx.borrow() {
                State::Running(d) => Some(d.clone()),
                State::Done(_) => None,
            })
            .collect()
    }

    /// Where `entry` for `platform` is installed, if it is.
    pub fn installed(&self, entry: &Entry, platform: Platform) -> Option<Installed> {
        lib::Store::system()
            .and_then(|s| s.installed(entry, platform))
            .or_else(|| self.store.as_ref()?.installed(entry, platform))
    }

    /// The version of `name` this CLI uses for `platform`, installed now if it
    /// isn't, when `components.auto-install` allows installing what is needed.
    pub async fn need(&self, name: &str, platform: Platform) -> Result<Installed, InstallError> {
        let entry = self
            .manifest
            .get(name)
            .ok_or_else(|| InstallError::Unknown(name.to_string()))?
            .clone();
        self.need_entry(&entry, platform).await
    }

    /// [`need`](Self::need) for a given version.
    pub async fn need_entry(
        &self,
        entry: &Entry,
        platform: Platform,
    ) -> Result<Installed, InstallError> {
        if let Some(found) = self.installed(entry, platform) {
            found.touch();
            return Ok(found);
        }
        if !auto_install() {
            let size = entry
                .artifacts
                .get(&platform)
                .map(|a| format!(" ({})", human_size(a.size)))
                .unwrap_or_default();
            return Err(InstallError::AutoInstallOff {
                name: entry.name.to_string(),
                size,
            });
        }
        self.install_entry(entry, platform).await
    }

    /// Starts installing `name` for `platform` if it isn't installed, without
    /// waiting, and ignoring failure: for what is known to be needed soon.
    pub fn prefetch(self: &Arc<Self>, name: &str, platform: Platform) {
        if !auto_install() {
            return;
        }
        let Some(entry) = self.manifest.get(name).cloned() else {
            return;
        };
        if self.installed(&entry, platform).is_some() {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            if let Err(err) = this.install_entry(&entry, platform).await {
                tracing::debug!(component = %entry.name, %err, "prefetch failed");
            }
        });
    }

    /// Installs `name` (the version this CLI uses) for `platform`, whatever
    /// `components.auto-install` says: it was asked for.
    #[cfg(test)]
    pub async fn install(&self, name: &str, platform: Platform) -> Result<Installed, InstallError> {
        let entry = self
            .manifest
            .get(name)
            .ok_or_else(|| InstallError::Unknown(name.to_string()))?
            .clone();
        self.install_entry(&entry, platform).await
    }

    /// Installs `entry` for `platform`, and the component it extends first.
    pub async fn install_entry(
        &self,
        entry: &Entry,
        platform: Platform,
    ) -> Result<Installed, InstallError> {
        if let Some(parent) = entry.parent() {
            let parent = self
                .manifest
                .find(
                    parent.as_str(),
                    entry.extends.as_deref().unwrap_or_default(),
                )
                .ok_or_else(|| InstallError::Unknown(parent.to_string()))?
                .clone();
            Box::pin(self.install_entry(&parent, platform)).await?;
        }
        if let Some(found) = self.installed(entry, platform) {
            return Ok(found);
        }
        if !entry.supports(platform) {
            return Err(InstallError::Unsupported {
                name: entry.name.to_string(),
                platform,
            });
        }
        let entry = self.with_artifacts(entry).await?;
        let store = self.store.clone().ok_or(InstallError::NoStore)?;

        let key: Key = (entry.name.to_string(), entry.dir_version(), platform);
        let mut rx = {
            let mut inflight = self.inflight.lock().unwrap();
            match inflight.get(&key) {
                Some(rx) if matches!(&*rx.borrow(), State::Running(_)) => rx.clone(),
                _ => {
                    let artifact = entry.artifacts[&platform].clone();
                    let download = Download {
                        name: entry.name.to_string(),
                        version: entry.version.clone(),
                        platform,
                        done: 0,
                        total: artifact.size,
                    };
                    let (tx, rx) = watch::channel(State::Running(download.clone()));
                    inflight.insert(key.clone(), rx.clone());
                    let job = Job {
                        store,
                        entry: entry.clone(),
                        platform,
                        artifact,
                        url: self.url(&entry, platform),
                        client: self.client()?,
                        events: self.events.clone(),
                        tx,
                    };
                    tokio::spawn(job.run(download));
                    rx
                }
            }
        };
        let result = loop {
            if let State::Done(result) = &*rx.borrow_and_update() {
                break result.clone();
            }
            if rx.changed().await.is_err() {
                break Err(InstallError::Io {
                    name: entry.name.to_string(),
                    why: "installation interrupted".into(),
                });
            }
        };
        let dir = result?;
        self.installed(&entry, platform)
            .ok_or_else(|| InstallError::Io {
                name: entry.name.to_string(),
                why: format!("{} was installed, but could not be read", dir.display()),
            })
    }

    /// `entry` with its archives: a release component's come from the
    /// release's manifest.
    async fn with_artifacts(&self, entry: &Entry) -> Result<Entry, InstallError> {
        if entry.kind != Kind::Release || !entry.artifacts.is_empty() {
            return Ok(entry.clone());
        }
        if entry.version == DEV_VERSION {
            return Err(InstallError::Development {
                name: entry.name.to_string(),
                hint: dev_hint(entry.name.as_str()).into(),
            });
        }
        let manifest = self.release_manifest().await?;
        manifest
            .find(entry.name.as_str(), &entry.version)
            .filter(|e| !e.artifacts.is_empty())
            .cloned()
            .ok_or_else(|| InstallError::Download {
                what: entry.name.to_string(),
                why: format!("release {} does not include {}", entry.version, entry.name),
            })
    }

    /// The manifest with the release components' archives: the release's
    /// manifest as it was first downloaded, kept in the store.
    pub async fn release_manifest(&self) -> Result<Manifest, InstallError> {
        let mut cached = self.release.lock().await;
        if let Some(manifest) = &*cached {
            return Ok(manifest.clone());
        }
        // The release the release components are versioned with.
        let tag = self
            .manifest
            .entries()
            .iter()
            .find(|e| e.kind == Kind::Release)
            .map(|e| e.version.clone())
            .unwrap_or_else(|| lib::release_tag().to_string());
        let kept = self
            .store
            .as_ref()
            .map(|s| s.release_manifests().join(format!("{tag}.json")));
        let release = match kept
            .as_ref()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|text| ReleaseManifest::parse(&text).ok())
        {
            Some(release) => release,
            None => {
                let url = format!("{}/components/release/{tag}.json", self.base_url);
                let body = self
                    .client()?
                    .get(&url)
                    .send()
                    .await
                    .and_then(reqwest::Response::error_for_status)
                    .map_err(|e| download_error(&url, e))?
                    .text()
                    .await
                    .map_err(|e| download_error(&url, e))?;
                let release =
                    ReleaseManifest::parse(&body).map_err(|e| InstallError::Download {
                        what: url.clone(),
                        why: e.to_string(),
                    })?;
                if let Some(path) = &kept {
                    let _ = write_atomically(path, body.as_bytes());
                }
                release
            }
        };
        let manifest = self.manifest.with_release(&release);
        *cached = Some(manifest.clone());
        Ok(manifest)
    }

    /// The manifest with the release components' archives, if the release's
    /// manifest has been read before: what is known without the network.
    pub fn cached_release_manifest(&self) -> Option<Manifest> {
        if let Ok(cached) = self.release.try_lock()
            && let Some(manifest) = &*cached
        {
            return Some(manifest.clone());
        }
        let tag = &self
            .manifest
            .entries()
            .iter()
            .find(|e| e.kind == Kind::Release)?
            .version;
        let path = self
            .store
            .as_ref()?
            .release_manifests()
            .join(format!("{tag}.json"));
        let release = ReleaseManifest::parse(&std::fs::read_to_string(path).ok()?).ok()?;
        Some(self.manifest.with_release(&release))
    }

    /// Where `entry`'s archive for `platform` is downloaded from.
    pub fn url(&self, entry: &Entry, platform: Platform) -> String {
        let artifact = entry.artifacts.get(&platform);
        if let Some(url) = artifact.and_then(|a| a.url.clone()) {
            return url;
        }
        let ext = artifact.map(|a| a.format).unwrap_or_default().extension();
        format!(
            "{}/components/{}/{}/{platform}.{ext}",
            self.base_url,
            entry.name,
            entry.dir_version()
        )
    }

    fn client(&self) -> Result<reqwest::Client, InstallError> {
        let mut client = self.client.lock().unwrap();
        if let Some(client) = &*client {
            return Ok(client.clone());
        }
        let built = encore_platform::tls::http_client()
            .connect_timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| InstallError::Download {
                what: "components".into(),
                why: e.to_string(),
            })?;
        *client = Some(built.clone());
        Ok(built)
    }
}

/// One component version being installed.
struct Job {
    store: Store,
    entry: Entry,
    platform: Platform,
    artifact: Artifact,
    url: String,
    client: reqwest::Client,
    events: broadcast::Sender<Event>,
    tx: watch::Sender<State>,
}

impl Job {
    async fn run(self, mut download: Download) {
        let started = Instant::now();
        let result = self.install(&mut download).await;
        match &result {
            Ok(dir) => {
                let _ = self.events.send(Event::Installed {
                    download: download.clone(),
                    dir: dir.clone(),
                    took: started.elapsed(),
                });
            }
            Err(err) => {
                let _ = self.events.send(Event::Failed {
                    download: download.clone(),
                    error: err.to_string(),
                });
            }
        }
        let _ = self.tx.send(State::Done(result));
    }

    async fn install(&self, download: &mut Download) -> Result<PathBuf, InstallError> {
        let name = self.entry.name.to_string();
        let io = |why: std::io::Error| InstallError::Io {
            name: name.clone(),
            why: why.to_string(),
        };
        let final_dir = self.store.dir(&self.entry, self.platform);

        // Another process may be installing it: wait for its lock, and use what
        // it installed.
        std::fs::create_dir_all(self.store.locks()).map_err(io)?;
        let lock_path = self.store.locks().join(format!(
            "{}@{}-{}.lock",
            name.replace('/', "~"),
            self.entry.dir_version(),
            self.platform
        ));
        let lock = std::fs::File::create(&lock_path).map_err(io)?;
        let lock = tokio::task::spawn_blocking(move || lock.lock().map(|()| lock))
            .await
            .map_err(|e| InstallError::Io {
                name: name.clone(),
                why: e.to_string(),
            })?
            .map_err(io)?;
        if final_dir.join(lib::METADATA_FILE).is_file() {
            return Ok(final_dir);
        }

        std::fs::create_dir_all(self.store.downloads()).map_err(io)?;
        let parent = final_dir
            .parent()
            .expect("a component's directory has a parent");
        std::fs::create_dir_all(parent).map_err(io)?;
        let patch = delta::select(&self.store, &self.entry, self.platform);
        let (staging, root) = if let Some((delta, base)) = patch {
            let url = format!(
                "{}.from-{}.zst",
                self.url.trim_end_matches(".tar.gz"),
                delta.from
            );
            match self
                .transfer(parent, &url, download, Some((delta, base)))
                .await
            {
                Ok(result) => result,
                Err(err) => {
                    tracing::debug!(component = %name, from = %delta.from, %err, "component delta failed, downloading full archive");
                    self.transfer(parent, &self.url, download, None).await?
                }
            }
        } else {
            self.transfer(parent, &self.url, download, None).await?
        };
        let metadata = Metadata {
            name: name.clone(),
            version: self.entry.version.clone(),
            extends: self.entry.extends.clone(),
            platform: self.platform.to_string(),
            sha256: self.artifact.sha256.clone(),
            size: self.artifact.size,
            installed: lib::now_secs(),
        };
        let target = final_dir.clone();
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            lib::write_metadata(&root, &metadata)?;
            // Whole, or not at all: a reader never sees a half-unpacked
            // component.
            std::fs::rename(&root, &target)
        })
        .await
        .map_err(|e| InstallError::Io {
            name: name.clone(),
            why: e.to_string(),
        })?
        .map_err(io)?;
        drop(staging);
        drop(lock);
        Ok(final_dir)
    }

    /// Each attempt has its own staging directory. A failed patch never
    /// leaves files in the full download's destination.
    async fn transfer(
        &self,
        parent: &Path,
        url: &str,
        download: &mut Download,
        patch: Option<(&lib::Delta, Installed)>,
    ) -> Result<(tempfile::TempDir, PathBuf), InstallError> {
        let name = self.entry.name.to_string();
        let io = |why: std::io::Error| InstallError::Io {
            name: name.clone(),
            why: why.to_string(),
        };
        let (size, expected) = match &patch {
            Some((delta, _)) => (delta.size, &delta.sha256),
            None => (self.artifact.size, &self.artifact.sha256),
        };
        download.done = 0;
        download.total = size;
        let _ = self.tx.send(State::Running(download.clone()));
        let _ = self.events.send(Event::Started(download.clone()));
        let archive = tempfile::Builder::new()
            .prefix(&format!("{}-", name.replace('/', "~")))
            .tempfile_in(self.store.downloads())
            .map_err(io)?;
        let sha256 = self.fetch(url, archive.path(), download).await?;
        if !sha256.eq_ignore_ascii_case(expected) {
            return Err(InstallError::Checksum {
                url: url.into(),
                expected: expected.clone(),
                actual: sha256,
            });
        }
        let staging = tempfile::Builder::new()
            .prefix(".unpacking-")
            .tempdir_in(parent)
            .map_err(io)?;
        let (format, strip) = (self.artifact.format, self.artifact.strip.clone());
        let file_name = name.rsplit('/').next().unwrap_or(&name).to_string();
        let patch = patch.map(|(delta, base)| (delta.clone(), base.dir));
        // A Python gateway reference alone can be over 200 MB. Limit peak
        // memory when the daemon prefetches several components together.
        static DECODER: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let permit = if patch.is_some() {
            Some(DECODER.acquire().await.expect("semaphore never closes"))
        } else {
            None
        };
        tokio::task::spawn_blocking(move || {
            let root = if let Some((delta, base)) = patch {
                let tar = delta::apply(&base, archive.path(), &delta, staging.path())?;
                drop(permit);
                let root = staging.path().join("unpacked");
                unpack_tar(tar, &root)?;
                root
            } else {
                unpack(
                    archive.path(),
                    format,
                    staging.path(),
                    strip.as_deref(),
                    &file_name,
                )?
            };
            Ok((staging, root))
        })
        .await
        .map_err(|e| io(std::io::Error::other(e)))?
        .map_err(io)
    }

    /// Download the patch or archive, reporting progress and computing its SHA-256.
    async fn fetch(
        &self,
        url: &str,
        dest: &Path,
        download: &mut Download,
    ) -> Result<String, InstallError> {
        let mut response = self
            .client
            .get(url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| download_error(url, e))?;
        let mut file = std::fs::File::create(dest).map_err(|e| InstallError::Io {
            name: self.entry.name.to_string(),
            why: e.to_string(),
        })?;
        let mut hash = Sha256::new();
        let mut reported = Instant::now();
        while let Some(chunk) = response.chunk().await.map_err(|e| download_error(url, e))? {
            if chunk.len() as u64 > download.total - download.done {
                return Err(InstallError::Download {
                    what: url.into(),
                    why: "download exceeds manifest size".into(),
                });
            }
            file.write_all(&chunk).map_err(|e| InstallError::Io {
                name: self.entry.name.to_string(),
                why: e.to_string(),
            })?;
            hash.update(&chunk);
            download.done += chunk.len() as u64;
            if reported.elapsed() > Duration::from_millis(200) {
                reported = Instant::now();
                let _ = self.tx.send(State::Running(download.clone()));
                let _ = self.events.send(Event::Progress(download.clone()));
            }
        }
        if download.done != download.total {
            return Err(InstallError::Download {
                what: url.into(),
                why: "download shorter than manifest size".into(),
            });
        }
        file.sync_all().map_err(|e| InstallError::Io {
            name: self.entry.name.to_string(),
            why: e.to_string(),
        })?;
        Ok(hex::encode(hash.finalize()))
    }
}

/// Unpacks `archive` into `dir` and returns the component's root in it:
/// `dir` itself, or `strip` below it. A [`Format::Binary`] artifact is the
/// root's one file, named `file_name`, made executable.
fn unpack(
    archive: &Path,
    format: Format,
    dir: &Path,
    strip: Option<&str>,
    file_name: &str,
) -> std::io::Result<PathBuf> {
    let unpacked = dir.join("unpacked");
    std::fs::create_dir_all(&unpacked)?;
    match format {
        Format::Binary => {
            let file = unpacked.join(file_name);
            std::fs::copy(archive, &file)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755))?;
            }
            return Ok(unpacked);
        }
        Format::TarGz => {
            let file = std::fs::File::open(archive)?;
            unpack_tar(flate2::read::GzDecoder::new(file), &unpacked)?;
        }
        Format::Zip => unzip(archive, &unpacked)?,
    }
    let root = match strip {
        Some(strip) => unpacked.join(strip),
        None => unpacked,
    };
    if !root.is_dir() {
        return Err(std::io::Error::other(format!(
            "archive does not contain {}",
            strip.unwrap_or("files")
        )));
    }
    Ok(root)
}

fn unpack_tar(reader: impl std::io::Read, dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut tar = tar::Archive::new(reader);
    tar.set_preserve_permissions(true);
    tar.set_overwrite(false);
    // Refuse entries whose paths leave the directory, including via links.
    tar.unpack(dir)
}

/// Unpacks a zip archive with the system's tools: bsdtar (macOS's and
/// Windows' `tar`) reads zip, and Linux has `unzip`.
fn unzip(archive: &Path, dir: &Path) -> std::io::Result<()> {
    let mut command = if cfg!(target_os = "linux") {
        let mut c = std::process::Command::new("unzip");
        c.arg("-q").arg(archive).arg("-d").arg(dir);
        c
    } else {
        let mut c = std::process::Command::new("tar");
        c.arg("-xf").arg(archive).arg("-C").arg(dir);
        c
    };
    let output = command.output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "unpacking {}: {}",
            archive.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

/// Whether components may be installed when something needs them:
/// `components.auto-install`, on unless set false.
pub fn auto_install() -> bool {
    encore_lib::settings::ResolvedSettings::for_user()
        .ok()
        .and_then(|s| s.get::<bool>("components.auto-install").ok())
        .unwrap_or(true)
}

/// Where components are downloaded from: `ENCORE_COMPONENTS_URL`, else
/// `components.url`, else Encore's.
pub fn base_url() -> String {
    encore_lib::devenv::var(URL_ENV)
        .map(|v| v.to_string_lossy().into_owned())
        .filter(|v| !v.is_empty())
        .or_else(|| {
            encore_lib::settings::ResolvedSettings::for_user()
                .ok()?
                .get::<String>("components.url")
                .ok()
                .filter(|v| !v.is_empty())
        })
        .unwrap_or_else(|| DEFAULT_BASE_URL.to_string())
}

/// How to build a release component in a checkout, for a development build.
fn dev_hint(name: &str) -> &'static str {
    match name {
        "runtime/go" => "cargo xtask build-go-runtime",
        "runtime/ts" | "runtime/ts-gateway" => "cargo xtask build-ts-runtime",
        "runtime/python" | "runtime/python-gateway" => "cargo xtask build-py-runtime",
        "image-bins" => "cargo xtask build-image-bins",
        _ => "cargo xtask dist",
    }
}

fn download_error(url: &str, err: reqwest::Error) -> InstallError {
    InstallError::Download {
        what: url.to_string(),
        why: err.without_url().to_string(),
    }
}

fn write_atomically(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(contents)?;
    file.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// `bytes` as "27 MB".
pub fn human_size(bytes: u64) -> String {
    const MB: u64 = 1024 * 1024;
    if bytes >= 10 * MB {
        format!("{} MB", bytes / MB)
    } else if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else {
        format!("{} KB", bytes.div_ceil(1024))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tar.gz holding `files`, its SHA-256 and size.
    fn tarball(files: &[(&str, &str)]) -> (Vec<u8>, String) {
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        for (path, contents) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, path, contents.as_bytes())
                .unwrap();
        }
        let bytes = builder.into_inner().unwrap().finish().unwrap();
        let sha = hex::encode(Sha256::digest(&bytes));
        (bytes, sha)
    }

    /// Serves `files` by path over HTTP, counting requests; returns the base
    /// URL.
    async fn serve(
        files: HashMap<String, Vec<u8>>,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let files = Arc::new(files);
        let counter = hits.clone();
        tokio::spawn(async move {
            let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
                let files = files.clone();
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    match files.get(uri.path()) {
                        Some(body) => (axum::http::StatusCode::OK, body.clone()),
                        None => (axum::http::StatusCode::NOT_FOUND, Vec::new()),
                    }
                }
            });
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), hits)
    }

    fn manifest(sha: &str, size: usize) -> Manifest {
        Manifest::parse_pins(&format!(
            r#"
            [postgres]
            version = "19.1"
            [postgres.artifacts]
            {p} = {{ sha256 = "{sha}", size = {size} }}
            [postgres.postgis]
            version = "3.6.1"
            [postgres.postgis.artifacts]
            {p} = {{ sha256 = "{sha}", size = {size} }}
            "#,
            p = Platform::host()
        ))
        .unwrap()
    }

    #[tokio::test]
    async fn a_component_is_downloaded_checked_and_installed_once() {
        let (archive, sha) = tarball(&[("bin/postgres", "binary"), ("VERSION", "19.1")]);
        let p = Platform::host();
        let files = HashMap::from([
            (
                format!("/components/postgres/19.1/{p}.tar.gz"),
                archive.clone(),
            ),
            (
                format!("/components/postgres/postgis/3.6.1+19.1/{p}.tar.gz"),
                archive.clone(),
            ),
        ]);
        let (base, hits) = serve(files).await;
        let root = tempfile::tempdir().unwrap();
        let installer = Arc::new(Installer::new(
            Some(Store::at(root.path())),
            base,
            manifest(&sha, archive.len()),
        ));
        let mut events = installer.subscribe();

        // Two at once share one download.
        let (a, b) = tokio::join!(
            installer.install("postgres", p),
            installer.install("postgres", p)
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!(a.dir, b.dir);
        assert_eq!(
            std::fs::read_to_string(a.dir.join("bin/postgres")).unwrap(),
            "binary"
        );
        assert_eq!(a.metadata.sha256, sha);
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(matches!(events.recv().await.unwrap(), Event::Started(_)));

        // Installed: no download.
        installer.install("postgres", p).await.unwrap();
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        // An extension lands under its parent's build.
        let postgis = installer.install("postgres/postgis", p).await.unwrap();
        assert!(
            postgis
                .dir
                .ends_with(format!("postgres/postgis/3.6.1+19.1/{p}"))
        );
        assert!(installer.downloads().is_empty());
        // Nothing is left behind but the components.
        let leftovers: Vec<_> = std::fs::read_dir(root.path().join(".downloads"))
            .unwrap()
            .collect();
        assert!(leftovers.is_empty());
    }

    #[tokio::test]
    async fn an_archive_that_does_not_match_its_checksum_is_refused() {
        let (archive, _) = tarball(&[("VERSION", "19.1")]);
        let p = Platform::host();
        let files = HashMap::from([(
            format!("/components/postgres/19.1/{p}.tar.gz"),
            archive.clone(),
        )]);
        let (base, _) = serve(files).await;
        let root = tempfile::tempdir().unwrap();
        let installer = Installer::new(
            Some(Store::at(root.path())),
            base,
            manifest(&"0".repeat(64), archive.len()),
        );
        let err = installer.install("postgres", p).await.unwrap_err();
        assert!(matches!(err, InstallError::Checksum { .. }), "{err}");
        let entry = installer.manifest().get("postgres").unwrap().clone();
        assert!(installer.installed(&entry, p).is_none());
    }

    #[tokio::test]
    async fn a_release_component_s_archive_comes_from_its_release_s_manifest() {
        let (archive, sha) = tarball(&[("encore-runtime.node", "node")]);
        let p = Platform::host();
        let tag = "v9.9.9";
        // A development build's release components have nothing to download.
        let mut manifest = Manifest::default();
        manifest.add_release(DEV_VERSION, None);
        let installer = Installer::new(None, "http://unused".into(), manifest);
        let err = installer.install("runtime/ts", p).await.unwrap_err();
        assert!(matches!(err, InstallError::Development { .. }), "{err}");

        let release = ReleaseManifest {
            tag: "v9.9.9".into(),
            components: [(
                "runtime/ts".to_string(),
                [(
                    p.to_string(),
                    Artifact {
                        sha256: sha,
                        size: archive.len() as u64,
                        url: None,
                        format: Format::TarGz,
                        strip: None,
                        deltas: vec![],
                    },
                )]
                .into(),
            )]
            .into(),
        };
        let files = HashMap::from([
            (
                format!("/components/release/{tag}.json"),
                release.to_json().into_bytes(),
            ),
            (format!("/components/runtime/ts/v9.9.9/{p}.tar.gz"), archive),
        ]);
        let (base, _) = serve(files).await;
        let root = tempfile::tempdir().unwrap();
        let mut manifest = Manifest::default();
        manifest.add_release("v9.9.9", None);
        let installer = Installer::new(Some(Store::at(root.path())), base, manifest);
        let installed = installer.install("runtime/ts", p).await.unwrap();
        assert!(installed.dir.join("encore-runtime.node").is_file());
        // The release's manifest is kept.
        assert!(root.path().join(format!(".releases/{tag}.json")).is_file());
    }

    #[tokio::test]
    async fn direct_delta_or_full_download() {
        use std::io::Read;
        use std::sync::atomic::Ordering;

        let p = Platform::host();
        let tag = "v2.0.10";
        let name = "runtime/ts";
        let contents: String = (0u32..256)
            .map(|n| hex::encode(Sha256::digest(n.to_le_bytes())))
            .collect();
        let (archive, sha) = tarball(&[("new/location", &contents), ("added", "new")]);
        let mut tar = Vec::new();
        flate2::read::GzDecoder::new(archive.as_slice())
            .read_to_end(&mut tar)
            .unwrap();
        let mut encoder =
            zstd::Encoder::with_ref_prefix(Vec::new(), 5, contents.as_bytes()).unwrap();
        encoder.write_all(&tar).unwrap();
        let patch = encoder.finish().unwrap();
        assert!(patch.len() < archive.len() / 4);

        for case in [
            "success",
            "missing",
            "corrupt",
            "bad tar hash",
            "bad tar size",
            "invalid frame",
            "oversized window",
            "changed base",
            "too old",
            "wrong base hash",
            "too large",
            "malformed",
        ] {
            let root = tempfile::tempdir().unwrap();
            let store = Store::at(root.path());
            let mut manifest = Manifest::default();
            manifest.add_release(tag, None);
            let mut base = manifest.get(name).unwrap().clone();
            let base_sha = "ab".repeat(32);
            for version in if case == "too old" {
                vec!["v2.0.1"]
            } else {
                vec!["v2.0.2", "v2.0.9"]
            } {
                base.version = version.into();
                let dir = store.dir(&base, p);
                std::fs::create_dir_all(dir.join("nested")).unwrap();
                // Hidden files count. The store's own two markers do not.
                std::fs::write(dir.join(".source"), &contents[..8192]).unwrap();
                std::fs::write(dir.join("nested/file"), &contents[8192..]).unwrap();
                std::fs::write(dir.join(lib::LAST_USED_FILE), "ignored").unwrap();
                if case == "changed base" {
                    std::fs::write(dir.join(".source"), "changed").unwrap();
                }
                lib::write_metadata(
                    &dir,
                    &Metadata {
                        name: name.into(),
                        version: version.into(),
                        extends: None,
                        platform: p.to_string(),
                        sha256: base_sha.clone(),
                        size: 1,
                        installed: 1,
                    },
                )
                .unwrap();
            }

            let mut bytes = patch.clone();
            if case == "oversized window" {
                // This streaming frame has a window descriptor after the magic
                // and frame header byte. Request 512 MiB without changing the
                // output or invalidating either checksum.
                assert_eq!(bytes[4] & 0x20, 0);
                bytes[5] = (29 - 10) << 3;
            }
            let mut delta = lib::Delta {
                from: "v2.0.2".into(),
                from_sha256: base_sha,
                sha256: hex::encode(Sha256::digest(&bytes)),
                size: patch.len() as u64,
                tar_sha256: hex::encode(Sha256::digest(&tar)),
                tar_size: tar.len() as u64,
            };
            match case {
                "bad tar hash" => delta.tar_sha256 = "00".repeat(32),
                "bad tar size" => delta.tar_size -= 1,
                "invalid frame" => delta.sha256 = hex::encode(Sha256::digest(vec![0; patch.len()])),
                "wrong base hash" => delta.from_sha256 = "00".repeat(32),
                "too large" => delta.size = archive.len() as u64,
                _ => {}
            }
            let mut deltas = serde_json::json!([delta]);
            if case == "success" {
                // A newer but larger patch would 404. Prefer the smaller one.
                delta.from = "v2.0.9".into();
                delta.size += 1;
                deltas
                    .as_array_mut()
                    .unwrap()
                    .insert(0, serde_json::json!(delta));
            } else if case == "malformed" {
                deltas = serde_json::json!([{"from":"../bad"}]);
            }
            let release = serde_json::json!({
                "tag": tag, "components": { (name): { (p.to_string()): {
                    "sha256": sha, "size": archive.len(), "deltas": deltas
                }}}
            });
            let path = format!("/components/{name}/{tag}/{p}");
            let mut files = HashMap::from([(
                format!("/components/release/{tag}.json"),
                release.to_string().into_bytes(),
            )]);
            if case != "success" {
                files.insert(format!("{path}.tar.gz"), archive.clone());
            }
            if case != "missing" {
                if case == "invalid frame" {
                    bytes.fill(0);
                } else if case == "corrupt" {
                    bytes[0] ^= 1;
                }
                files.insert(format!("{path}.from-v2.0.2.zst"), bytes);
            }
            let (url, hits) = serve(files).await;
            let installer = Installer::new(Some(store), url, manifest);
            let mut events = installer.subscribe();
            let installed = installer.install(name, p).await.unwrap();
            assert_eq!(
                std::fs::read_to_string(installed.dir.join("new/location")).unwrap(),
                contents
            );
            assert!(!installed.dir.join(".source").exists());
            assert_eq!(installed.metadata.sha256, sha);
            assert_eq!(installed.metadata.size, archive.len() as u64);
            let retry = matches!(
                case,
                "missing"
                    | "corrupt"
                    | "bad tar hash"
                    | "bad tar size"
                    | "invalid frame"
                    | "oversized window"
                    | "changed base"
            );
            assert_eq!(
                hits.load(Ordering::SeqCst),
                if retry { 3 } else { 2 },
                "{case}"
            );
            let mut started = vec![];
            while let Ok(event) = events.try_recv() {
                match event {
                    Event::Started(d) => started.push(d.total),
                    Event::Failed { .. } => panic!("unexpected failure for {case}"),
                    _ => {}
                }
            }
            let mut expected = vec![];
            if retry || case == "success" {
                expected.push(patch.len() as u64);
            }
            if case != "success" {
                expected.push(archive.len() as u64);
            }
            assert_eq!(started, expected, "{case}");
        }
    }

    #[test]
    fn a_binary_is_installed_as_the_component_s_one_executable() {
        let dir = tempfile::tempdir().unwrap();
        let download = dir.path().join("download");
        std::fs::write(&download, b"#!/bin/sh\n").unwrap();
        let root = unpack(&download, Format::Binary, dir.path(), None, "clickhouse").unwrap();
        let bin = root.join("clickhouse");
        assert_eq!(std::fs::read(&bin).unwrap(), b"#!/bin/sh\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(bin.metadata().unwrap().permissions().mode() & 0o777, 0o755);
        }
    }

    #[test]
    fn sizes_read_as_megabytes() {
        assert_eq!(human_size(28_237_096), "26 MB");
        assert_eq!(human_size(2 * 1024 * 1024), "2.0 MB");
        assert_eq!(human_size(10), "1 KB");
    }
}
