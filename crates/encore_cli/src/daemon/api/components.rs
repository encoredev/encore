//! `Components`: the optional parts of Encore installed apart from the CLI
//! (see [`crate::components`]). `encore component` is a client of these, and
//! so is the MCP server's `components_install` tool.

use std::collections::BTreeMap;

use connectrpc::{
    ConnectError, RequestContext, Response, ServiceRequest, ServiceResult, ServiceStream,
};
use encore_daemon_api as v3;
use encore_lib::components::{Entry, Installed, Kind, Manifest, Platform, Spec};
use tokio::sync::mpsc;
use v3::__buffa::oneof::component_event::Event as Ev;

use super::{Api, status};
use crate::components::view::{download_of, event_of};
use crate::components::{Event, InstallError, Installer, manage};

#[allow(refining_impl_trait)]
impl v3::Components for Api {
    async fn list(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ListComponentsRequest>,
    ) -> ServiceResult<v3::ListComponentsResponse> {
        Response::ok(self.list_components(request.to_owned_message()).await?)
    }

    async fn install(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::InstallComponentsRequest>,
    ) -> ServiceResult<ServiceStream<v3::ComponentEvent>> {
        let request = request.to_owned_message();
        let platform = platform(&request.platform)?;
        let installer = Installer::global();
        let manifest = installer.manifest().clone();

        let mut entries: Vec<Entry> = Vec::new();
        if request.names.is_empty() {
            if request.workspace.as_option().is_none() {
                return Err(ConnectError::invalid_argument(
                    "specify the components to install, or provide an app workspace",
                ));
            }
            for name in self.component_needs(&request.workspace).await?.keys() {
                entries.extend(manifest.get(name).cloned());
            }
        } else {
            for name in &request.names {
                entries.push(resolve(&manifest, name)?);
            }
        }

        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(install_all(installer, entries, platform, tx));
        Ok(Response::stream(Box::pin(
            tokio_stream::wrappers::ReceiverStream::new(rx),
        )))
    }

    async fn remove(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::RemoveComponentsRequest>,
    ) -> ServiceResult<v3::RemoveComponentsResponse> {
        let request = request.to_owned_message();
        let platform = (!request.platform.is_empty())
            .then(|| platform(&request.platform))
            .transpose()?;
        let specs = request
            .names
            .iter()
            .map(|n| n.parse::<Spec>())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| ConnectError::invalid_argument(e.to_string()))?;
        if specs.is_empty() {
            return Err(ConnectError::invalid_argument(
                "specify the components to remove",
            ));
        }
        let installer = Installer::global();
        let store = installer
            .store()
            .ok_or_else(|| ConnectError::failed_precondition(InstallError::NoStore.to_string()))?
            .clone();
        let force = request.force;
        let removal =
            tokio::task::spawn_blocking(move || manage::remove(&store, &specs, platform, force))
                .await
                .map_err(|e| ConnectError::internal(e.to_string()))?;
        let clusters = BTreeMap::new();
        Response::ok(v3::RemoveComponentsResponse {
            removed: removal
                .removed
                .iter()
                .map(|i| installed_only(i, &clusters))
                .collect(),
            refused: removal
                .refused
                .iter()
                .map(|(i, why)| v3::ComponentRefused {
                    component: installed_only(i, &clusters).into(),
                    reason: why.clone(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        })
    }

    async fn prune(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::PruneComponentsRequest>,
    ) -> ServiceResult<v3::PruneComponentsResponse> {
        let request = request.to_owned_message();
        let installer = Installer::global();
        let Some(store) = installer.store().cloned() else {
            return Response::ok(v3::PruneComponentsResponse::default());
        };
        let manifest = installer.manifest().clone();
        let keep = (!request.ignore_last_used).then(manage::keep_unused);
        let dry_run = request.dry_run;
        let (removed, freed) =
            tokio::task::spawn_blocking(move || manage::prune(&store, &manifest, keep, dry_run))
                .await
                .map_err(|e| ConnectError::internal(e.to_string()))?;
        let clusters = BTreeMap::new();
        Response::ok(v3::PruneComponentsResponse {
            removed: removed
                .iter()
                .map(|i| installed_only(i, &clusters))
                .collect(),
            freed,
            ..Default::default()
        })
    }

    async fn watch(
        &self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, v3::WatchComponentsRequest>,
    ) -> ServiceResult<ServiceStream<v3::ComponentEvent>> {
        let mut events = Installer::global().subscribe();
        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(event) => {
                        if tx.send(Ok(event_of(&event))).await.is_err() {
                            break;
                        }
                    }
                    // A slow watcher misses progress, not the stream.
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        Ok(Response::stream(Box::pin(
            tokio_stream::wrappers::ReceiverStream::new(rx),
        )))
    }
}

impl Api {
    pub(crate) async fn list_components(
        &self,
        request: v3::ListComponentsRequest,
    ) -> Result<v3::ListComponentsResponse, ConnectError> {
        let platform = platform(&request.platform)?;
        let needs = match request.workspace.as_option() {
            Some(_) => self.component_needs(&request.workspace).await?,
            None => BTreeMap::new(),
        };
        let installer = Installer::global();
        let manifest = installer
            .cached_release_manifest()
            .unwrap_or_else(|| installer.manifest().clone());
        let clusters = manage::clusters_on_builds();
        let downloads = installer.downloads();
        let under = |name: &str| {
            request.prefix.is_empty()
                || name
                    .parse::<encore_lib::components::Name>()
                    .is_ok_and(|n| n.is_under(&request.prefix))
        };

        let mut components = Vec::new();
        for entry in manifest.currents().filter(|e| under(e.name.as_str())) {
            if !entry.supports(platform) {
                continue;
            }
            let installed = installer.installed(entry, platform);
            let mut c = component(entry, platform, installed.as_ref(), &clusters);
            c.local = installed.is_none()
                && crate::components::runtimes::local(entry.name.as_str(), platform);
            c.needed = needs.contains_key(entry.name.as_str());
            c.downloading = downloads
                .iter()
                .find(|d| {
                    d.name == entry.name.as_str()
                        && d.version == entry.version
                        && d.platform == platform
                })
                .map(download_of)
                .into();
            components.push(c);
        }
        // Every other version installed, of any platform asked about.
        let mut others: Vec<Installed> = installer.store().map(|s| s.list()).unwrap_or_default();
        if let Some(system) = encore_lib::components::Store::system() {
            others.extend(system.list());
        }
        for installed in others {
            let m = &installed.metadata;
            if !under(&m.name) || m.platform != platform.to_string() {
                continue;
            }
            if components
                .iter()
                .any(|c| c.name == m.name && c.version == m.version && c.installed)
            {
                continue;
            }
            let entry = manifest.find(&m.name, &m.version);
            let mut c = match entry {
                Some(entry) => component(entry, platform, Some(&installed), &clusters),
                None => installed_only(&installed, &clusters),
            };
            c.current = false;
            components.push(c);
        }
        components.sort_by(|a, b| {
            (&a.name, !a.current, &a.version).cmp(&(&b.name, !b.current, &b.version))
        });

        Ok(v3::ListComponentsResponse {
            components,
            store: installer
                .store()
                .map(|s| s.root().display().to_string())
                .unwrap_or_default(),
            auto_install: crate::components::install::auto_install(),
            ..Default::default()
        })
    }

    /// The components the app `workspace` names needs, each with why.
    pub(crate) async fn component_needs(
        &self,
        workspace: &buffa::MessageField<v3::WorkspaceRef>,
    ) -> Result<BTreeMap<String, String>, ConnectError> {
        let target = self.target(workspace)?;
        let root = target.app_root.clone();
        self.daemon
            .workspaces
            .read(&target.app_root, move |session| {
                let output = session.output();
                crate::daemon::components::needs(&output.metadata, &root, Manifest::current())
            })
            .await
            .map_err(status)
    }
}

/// Installs `entries`, all at once, sending each one's progress and outcome.
async fn install_all(
    installer: std::sync::Arc<Installer>,
    entries: Vec<Entry>,
    platform: Platform,
    tx: mpsc::Sender<Result<v3::ComponentEvent, ConnectError>>,
) {
    let mut events = installer.subscribe();
    let wanted: Vec<(String, String)> = entries
        .iter()
        .map(|e| (e.name.to_string(), e.version.clone()))
        .collect();
    let relay = {
        let tx = tx.clone();
        tokio::spawn(async move {
            while let Ok(event) = events.recv().await {
                let d = match &event {
                    Event::Started(d) | Event::Progress(d) => d,
                    // Outcomes are sent below, once per component asked for.
                    Event::Installed { .. } | Event::Failed { .. } => continue,
                };
                // Its parent's download too: it is part of installing it.
                if d.platform == platform
                    && (wanted.iter().any(|(n, v)| *n == d.name && *v == d.version)
                        || wanted
                            .iter()
                            .any(|(n, _)| n.starts_with(&format!("{}/", d.name))))
                    && tx.send(Ok(event_of(&event))).await.is_err()
                {
                    break;
                }
            }
        })
    };

    let mut installs = tokio::task::JoinSet::new();
    for entry in entries {
        let installer = installer.clone();
        let tx = tx.clone();
        installs.spawn(async move {
            let already = installer.installed(&entry, platform).is_some();
            let started = std::time::Instant::now();
            let event = match installer.install_entry(&entry, platform).await {
                Ok(installed) => Ev::Installed(Box::new(v3::ComponentInstalled {
                    name: entry.name.to_string(),
                    version: entry.version.clone(),
                    platform: platform.to_string(),
                    dir: installed.dir.display().to_string(),
                    already,
                    took_ms: started.elapsed().as_millis() as u64,
                    ..Default::default()
                })),
                Err(err) => Ev::Failed(Box::new(v3::ComponentFailed {
                    name: entry.name.to_string(),
                    version: entry.version.clone(),
                    platform: platform.to_string(),
                    error: err.to_string(),
                    ..Default::default()
                })),
            };
            let _ = tx
                .send(Ok(v3::ComponentEvent {
                    event: Some(event),
                    ..Default::default()
                }))
                .await;
        });
    }
    while installs.join_next().await.is_some() {}
    relay.abort();
}

/// The entry `spec` names: a name, with a version or the current one.
fn resolve(manifest: &Manifest, spec: &str) -> Result<Entry, ConnectError> {
    let spec: Spec = spec
        .parse()
        .map_err(|e: encore_lib::components::InvalidName| {
            ConnectError::invalid_argument(e.to_string())
        })?;
    let found = match &spec.version {
        Some(version) => manifest.find(&spec.name, version),
        None => manifest.get(&spec.name),
    };
    if let Some(entry) = found {
        return Ok(entry.clone());
    }
    if manifest.is_family(&spec.name) {
        let members: Vec<String> = manifest
            .select(&spec.name)
            .iter()
            .map(|e| e.name.to_string())
            .collect();
        return Err(ConnectError::invalid_argument(format!(
            "{} is a component group, not a single component; specify one of: {}",
            spec.name,
            members.join(", ")
        )));
    }
    Err(ConnectError::not_found(match &spec.version {
        Some(version) => format!(
            "this version of Encore can't install {} {version}: it installs {}",
            spec.name,
            manifest
                .get(&spec.name)
                .map(|e| e.version.clone())
                .unwrap_or_else(|| "no version of it".into())
        ),
        None => format!("no component is named {:?}", spec.name),
    }))
}

/// The platform a request names, or this machine's.
fn platform(text: &str) -> Result<Platform, ConnectError> {
    if text.is_empty() {
        return Ok(Platform::host());
    }
    text.parse()
        .map_err(|e: encore_lib::components::platform::InvalidPlatform| {
            ConnectError::invalid_argument(e.to_string())
        })
}

fn component(
    entry: &Entry,
    platform: Platform,
    installed: Option<&Installed>,
    clusters: &BTreeMap<String, Vec<String>>,
) -> v3::Component {
    let mut c = v3::Component {
        name: entry.name.to_string(),
        version: entry.version.clone(),
        platform: platform.to_string(),
        description: entry.description.clone(),
        kind: match entry.kind {
            Kind::Pinned => "pinned",
            Kind::Release => "release",
        }
        .into(),
        current: entry.current,
        extends: entry.extends.clone().unwrap_or_default(),
        download_size: entry.artifacts.get(&platform).map(|a| a.size).unwrap_or(0),
        provides: entry.provides.clone(),
        ..Default::default()
    };
    if let Some(installed) = installed {
        fill_installed(&mut c, installed, clusters);
    }
    c
}

/// A component installed that the manifest doesn't list: an older version.
fn installed_only(
    installed: &Installed,
    clusters: &BTreeMap<String, Vec<String>>,
) -> v3::Component {
    let m = &installed.metadata;
    let mut c = v3::Component {
        name: m.name.clone(),
        version: m.version.clone(),
        platform: m.platform.clone(),
        extends: m.extends.clone().unwrap_or_default(),
        download_size: m.size,
        ..Default::default()
    };
    fill_installed(&mut c, installed, clusters);
    c
}

fn fill_installed(
    c: &mut v3::Component,
    installed: &Installed,
    clusters: &BTreeMap<String, Vec<String>>,
) {
    c.installed = true;
    c.dir = installed.dir.display().to_string();
    c.disk_size = installed.disk_size();
    c.system = installed.system;
    c.last_used = installed
        .last_used()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    c.used_by = manage::users_of(installed, clusters).to_vec();
}
