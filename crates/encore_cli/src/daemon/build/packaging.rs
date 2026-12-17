//! Turning built services (their staged release layouts + the strategies'
//! declared layers) into an [`encore_docker_build::ImageSpec`]: resolving the
//! base image, laying each service out under its own root, and baking the
//! [`ContainerSpec`](pb::ContainerSpec) the supervisor runs them from.
//!
//! The image packagers (`oci`/`docker`) consume the spec; `dist` never does.
//!
//! # Layout
//!
//! ```text
//! /encore/bin/supervisor      the entrypoint and the container's edge, for
//!                             every image
//! /encore/bin/infra-proxy     holds the SQL credentials, in an image that
//!                             runs a service of an app with SQL databases
//! /encore/licenses/infra-proxy/
//!                             its license and where its source is, beside it
//! /encore/runtimes/{js,python}/
//!                             the SDK runtimes its services load, one copy
//!                             of each however many of them load it
//! /encore/container.pb        what it runs
//! /app/<service>/...          each service's release layout, a gateway
//!                             program's too
//! ```
//!
//! The supervisor serves the container's edge itself (build ADR 0007), so no
//! gateway process is in the spec. A service hosting a gateway (parser ADR
//! 0008) is that gateway's program, `ROLE_GATEWAY_PROGRAM`, built and laid out
//! as any service, and every image's spec names the app's gateways with code,
//! so that no container serves one without its program.
//!
//! Strategies stage a service as if it were alone at `/app` — the root they
//! name in entrypoints and environment values. Packaging moves each to its own
//! root, `/app/<service>`, and rewrites what names `/app` to match, so services
//! sharing an image cannot collide. An explicit `docker.entrypoint` is read the
//! same way: `/app` in it is the service's own root.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use encore_docker_build::{
    FileContents, ImageConfig, ImageSpec, LayerFile, LayerInput, LayerKind as OciLayerKind,
    Platform,
};
use encore_lib::runtimepb as pb;
use encore_parser::ir::{BuildConfig, DockerConfig, ServiceLang};
use pb::process::Role;
use prost::Message;

use super::ServiceBuild;
use super::images::Image;
use super::runtime_image;
use super::strategy::{BuildOutput, LayerKind};

/// The root strategies stage a service at, and under which every service gets
/// its own directory in an image.
const CONTAINER_ROOT: &str = "/app";

/// Where Encore's own files live in an image.
const ENCORE_ROOT: &str = "/encore";

/// The image entrypoint: the container supervisor.
pub(super) const SUPERVISOR_PATH: &str = "/encore/bin/supervisor";

/// Where an image holds the SDK runtimes its services load
/// ([`BuildOutput::runtimes`]), each once: processes that load one file share
/// its pages, as they would not those of a copy each.
pub(super) const RUNTIMES_ROOT: &str = "/encore/runtimes";

/// The infra proxy, which services reach their SQL databases through.
pub(super) const INFRA_PROXY_PATH: &str = "/encore/bin/infra-proxy";

/// The infra proxy's process id.
pub(super) const INFRA_PROXY_PROCESS: &str = "infra-proxy";

/// Where, under `/encore`, an image that carries the infra proxy has its
/// license and source notice. It embeds PgDog, so the binary is AGPL-3.0 as a
/// whole, and passing it on means passing both on.
pub(super) const INFRA_PROXY_LICENSES: &str = "licenses/infra-proxy";

const INFRA_PROXY_LICENSE: &str = include_str!("../../../../encore_infra_proxy/LICENSE");
const INFRA_PROXY_NOTICE: &str = include_str!("../../../../encore_infra_proxy/NOTICE");

/// The infra proxy's license and notice, by their paths under `/encore`. The
/// notice names the Encore release the binary comes from, which is this CLI's.
pub(super) fn infra_proxy_licenses() -> [(String, Vec<u8>); 2] {
    let notice = format!(
        "{INFRA_PROXY_NOTICE}\nThis copy comes from Encore {}.\n",
        crate::version::VERSION.as_str()
    );
    [
        (
            format!("{INFRA_PROXY_LICENSES}/LICENSE"),
            INFRA_PROXY_LICENSE.as_bytes().to_vec(),
        ),
        (
            format!("{INFRA_PROXY_LICENSES}/NOTICE"),
            notice.into_bytes(),
        ),
    ]
}

/// The file the supervisor reads its process list from.
pub(super) const CONTAINER_SPEC_FILE: &str = "container.pb";
pub(super) const INFRA_FILE: &str = "infra.config.json";
pub(super) const INFRA_PATH: &str = "/encore/infra.config.json";

/// The port a container is reached on, unless `$PORT` says otherwise.
pub(super) const EXTERNAL_PORT: u16 = 8080;

/// A failure building the image spec — a configuration problem surfaced to the
/// client before any registry work.
#[derive(Debug, thiserror::Error)]
pub(super) enum PackagingError {
    #[error("invalid --platform {0:?} (expected os/arch, e.g. linux/amd64)")]
    BadPlatform(String),
    #[error(
        "service {service:?}: this build has no default start command; \
         set \"start\": [\"...\"] in encore.service.json"
    )]
    NoEntrypoint { service: String },
    #[error(
        "worker {service}.{worker}: this build has no default start command; \
         set \"start\": [\"...\"] in the worker's entry in encore.service.json"
    )]
    NoWorkerEntrypoint { service: String, worker: String },
    #[error("service {service:?}: reading the staging directory {dir}: {source}")]
    ReadDest {
        service: String,
        dir: String,
        source: std::io::Error,
    },
    #[error("image {0:?} runs the infra proxy, but its binary was not resolved")]
    NoInfraProxy(String),
    #[error(
        "image {image:?}: its services need different base images ({first:?} uses {first_base}, \
         {second:?} uses {second_base}); an image has one base, so set the same \
         \"build\": {{ \"docker\": {{ \"base_image\": \"...\" }} }} in each service's \
         encore.service.json"
    )]
    BaseMismatch {
        image: String,
        first: String,
        first_base: String,
        second: String,
        second_base: String,
    },
    #[error(
        "image {image:?}: its services were built with different SDK runtimes at {path} \
         ({first} and {second}), and an image holds one of each for all of them"
    )]
    RuntimeMismatch {
        image: String,
        path: String,
        first: PathBuf,
        second: PathBuf,
    },
}

/// One service to package: its build spec, and what its strategy staged.
pub(super) struct Member<'a> {
    pub name: &'a str,
    pub spec: &'a ServiceBuild,
    /// The staging directory holding its release layout.
    pub dest: &'a Path,
    pub output: &'a BuildOutput,
}

/// Encore's binaries the images carry, built for their platform.
#[derive(Debug, Clone)]
pub(super) struct EncoreBins {
    /// The entrypoint, which serves the container's edge too.
    pub supervisor: PathBuf,
    /// Resolved when an image runs the infra proxy.
    pub infra_proxy: Option<PathBuf>,
}

/// Whether `image` runs the infra proxy: when it runs a service and the app
/// has SQL databases (`app_has_sql`).
///
/// The app's databases decide rather than any one service's: an image without
/// the proxy leaves its services the real credentials.
pub(super) fn runs_infra_proxy(image: &Image, app_has_sql: bool) -> bool {
    app_has_sql && !image.members.is_empty()
}

/// The infra proxy's binary, if `image` runs it: then it must have been
/// resolved.
pub(super) fn infra_proxy_bin<'b>(
    image: &Image,
    app_has_sql: bool,
    bins: &'b EncoreBins,
) -> Result<Option<&'b Path>, PackagingError> {
    if !runs_infra_proxy(image, app_has_sql) {
        return Ok(None);
    }
    bins.infra_proxy
        .as_deref()
        .map(Some)
        .ok_or_else(|| PackagingError::NoInfraProxy(image.name.clone()))
}

/// What an image is made from besides its services.
pub(super) struct ImageInputs<'a> {
    pub infra_config: Option<&'a str>,
    pub image: &'a Image,
    pub platform: &'a str,
    pub bins: &'a EncoreBins,
    pub labels: BTreeMap<String, String>,
    /// Whether the app has SQL databases.
    pub app_has_sql: bool,
    /// The metrics the app declares.
    pub metrics: &'a [pb::Metric],
    /// The Request Context fields the app declares.
    pub reqctx_fields: &'a [pb::ReqctxField],
    /// The configs the app declares, with their schemas.
    pub app_configs: &'a [pb::AppConfig],
    /// The gateways the app declares with code, by name.
    pub gateways_with_code: &'a [String],
    /// The CORS policy each gateway the app declares is served with, by name
    /// (see [`declared_gateway_cors`]).
    pub gateway_cors: &'a BTreeMap<String, pb::DeclaredGatewayCors>,
    /// The path-handling policy each gateway the app declares is served with,
    /// by name (see [`declared_gateway_paths`]).
    pub gateway_paths: &'a BTreeMap<String, pb::gateway::Paths>,
    /// The CSRF check each gateway the app declares is served with, by name
    /// (see [`declared_gateway_csrf`]).
    pub gateway_csrf: &'a BTreeMap<String, pb::gateway::Csrf>,
    /// The subscriptions the app assigns to Workers (see
    /// [`declared_worker_subscriptions`]).
    pub worker_subscriptions: &'a [pb::WorkerSubscription],
    pub topics: &'a [pb::Topic],
}

/// An image's [`ImageSpec`], and the service each of its layers belongs to.
#[derive(Debug)]
pub(super) struct PackagedImage {
    pub spec: ImageSpec,
    /// For each of `spec.layers`, the service it belongs to. `None` for the
    /// runtime and config layers, which every service in the image needs.
    pub owners: Vec<Option<String>>,
}

/// Builds the [`ImageSpec`] for `inputs.image` from its staged `members`.
pub(super) fn image_spec(
    inputs: ImageInputs<'_>,
    members: &[Member<'_>],
) -> Result<PackagedImage, PackagingError> {
    let ImageInputs {
        infra_config,
        image,
        platform,
        bins,
        labels,
        app_has_sql,
        metrics,
        reqctx_fields,
        app_configs,
        gateways_with_code,
        gateway_cors,
        gateway_paths,
        gateway_csrf,
        worker_subscriptions,
        topics,
    } = inputs;
    let platform = Platform::parse(platform)
        .ok_or_else(|| PackagingError::BadPlatform(platform.to_string()))?;
    let base = shared_base_image(&image.name, members.iter().map(|m| (m.name, m.spec)))?;
    let infra_proxy = infra_proxy_bin(image, app_has_sql, bins)?;
    let runtimes = shared_runtimes(&image.name, members)?;

    let mut layers = vec![runtime_layer(bins, infra_proxy, &runtimes)];
    let mut owners = vec![None];
    let mut services = Vec::with_capacity(members.len());
    for member in members {
        let mut executable_paths = Vec::new();
        if member.spec.main {
            let (process, paths) = service_process(member)?;
            executable_paths.extend(paths);
            services.push(process);
        }
        for worker in &member.spec.workers {
            let (process, paths) = worker_process(member, worker)?;
            executable_paths.extend(paths);
            services.push(process);
        }
        executable_paths.sort();
        executable_paths.dedup();
        let mut member_layers = compute_layers(member.name, member.dest, member.output)?;
        for layer in &mut member_layers {
            layer.executable_paths.clone_from(&executable_paths);
        }
        owners.extend(member_layers.iter().map(|_| Some(member.name.to_string())));
        layers.extend(member_layers);
    }
    layers.push(config_layer(
        &container_spec(
            services,
            infra_proxy.is_some(),
            metrics,
            reqctx_fields,
            app_configs,
            gateways_with_code,
            gateway_cors,
            gateway_paths,
            gateway_csrf,
            worker_subscriptions,
            topics,
        ),
        infra_config,
    ));
    owners.push(None);

    Ok(PackagedImage {
        spec: ImageSpec {
            base,
            platform,
            layers,
            config: image_config(labels, infra_config.is_some()),
        },
        owners,
    })
}

/// The base image every member of an image agrees on: a runtime image all of
/// them can run on, when each runs on one, else the one base image they all
/// name.
pub(super) fn shared_base_image<'a>(
    image: &str,
    members: impl IntoIterator<Item = (&'a str, &'a ServiceBuild)>,
) -> Result<String, PackagingError> {
    let members: Vec<(&str, &ServiceBuild)> = members.into_iter().collect();
    let choices: Vec<BaseChoice> = members.iter().map(|(_, spec)| base_choice(spec)).collect();
    let needs: Option<Vec<&runtime_image::Needs>> = choices
        .iter()
        .map(|choice| match choice {
            BaseChoice::Runtime(needs) => Some(needs),
            BaseChoice::Image(_) => None,
        })
        .collect();
    if let Some(merged) = needs.and_then(runtime_image::Needs::merge) {
        return Ok(merged.image());
    }
    let mut first: Option<(&str, String)> = None;
    for (&(name, _), choice) in members.iter().zip(choices) {
        let base = choice.image();
        match &first {
            None => first = Some((name, base)),
            Some((first_name, first_base)) if *first_base != base => {
                return Err(PackagingError::BaseMismatch {
                    image: image.to_string(),
                    first: first_name.to_string(),
                    first_base: first_base.clone(),
                    second: name.to_string(),
                    second_base: base,
                });
            }
            Some(_) => {}
        }
    }
    Ok(first.map(|(_, base)| base).unwrap_or_default())
}

/// The runtime config of every image: the supervisor is the entrypoint, and
/// the processes' environments are in the container spec, not the image's.
fn image_config(labels: BTreeMap<String, String>, embedded: bool) -> ImageConfig {
    ImageConfig {
        entrypoint: vec![SUPERVISOR_PATH.to_string()],
        env: if embedded {
            vec![(
                encore_runtimecfg::INFRA_CONFIG_PATH_ENV.into(),
                INFRA_PATH.into(),
            )]
        } else {
            Vec::new()
        },
        working_dir: CONTAINER_ROOT.to_string(),
        labels,
        exposed_ports: vec![EXTERNAL_PORT],
    }
}

/// `/app/<service>`, a service's root in an image.
pub(super) fn service_root(name: &str) -> String {
    format!("{CONTAINER_ROOT}/{name}")
}

/// The supervisor process for `member`, and the paths in its layout that must
/// be executable (relative to its root).
fn service_process(member: &Member<'_>) -> Result<(pb::Process, Vec<String>), PackagingError> {
    let Member {
        name, spec, output, ..
    } = member;
    let entrypoint =
        resolve_entrypoint(name, &spec.build, spec.docker.as_ref(), output, &spec.args)?;

    let mut executable_paths = Vec::new();
    if matches!(spec.build, BuildConfig::Go(_) | BuildConfig::Rust(_)) {
        executable_paths.push(name.to_string());
    }
    // Container paths use '/', even when staging is on Windows. Only the
    // program is executable: arguments such as a JS file passed to node are not.
    if let Some(program) = entrypoint.first() {
        let relative = program
            .strip_prefix("/app/")
            .or_else(|| program.strip_prefix("./"))
            .or_else(|| {
                (!program.starts_with('/') && program.contains('/')).then_some(program.as_str())
            });
        if let Some(relative) = relative {
            executable_paths.push(relative.to_string());
        }
    }
    executable_paths.sort();
    executable_paths.dedup();

    let root = service_root(name);
    let process = pb::Process {
        id: name.to_string(),
        command: entrypoint.iter().map(|arg| relocate(arg, &root)).collect(),
        // Strategy-provided env only (e.g. Python's PYTHONPATH). Infra config
        // is never baked in: the supervisor hands each service its slice.
        env: output
            .env
            .iter()
            .map(|(k, v)| (k.clone(), relocate_path_list(v, &root)))
            .collect(),
        working_dir: Some(root),
        role: role(spec) as i32,
        routes: spec.routes.clone(),
        frontends: spec.named.frontends.iter().cloned().collect(),
        gateways: spec.named.gateways.iter().cloned().collect(),
        clickhouse_databases: clickhouse_uses(&spec.named),
        ..Default::default()
    };
    Ok((process, executable_paths))
}

/// The ClickHouse databases a service's processes carry, as the service's
/// code uses them.
fn clickhouse_uses(named: &encore_runtimecfg::slice::Named) -> Vec<pb::ClickHouseDatabaseUse> {
    named
        .clickhouse_databases
        .iter()
        .map(|(database, access)| pb::ClickHouseDatabaseUse {
            database: database.clone(),
            access: access.to_pb() as i32,
        })
        .collect()
}

/// The process of `member`'s Worker `worker` (parser ADR 0014), and the
/// paths in its layout that must be executable: its `docker.entrypoint`, else
/// the command its build strategy staged for it, as the service's own is.
fn worker_process(
    member: &Member<'_>,
    worker: &encore_parser::ir::Worker,
) -> Result<(pb::Process, Vec<String>), PackagingError> {
    // Its `start`, else the command its strategy staged, with its `args`.
    let command = worker
        .docker_entrypoint
        .clone()
        .filter(|ep| !ep.is_empty())
        .or_else(|| {
            let mut derived = member.output.workers.get(&worker.name)?.clone();
            derived.extend(worker.args.iter().cloned());
            Some(derived)
        })
        .ok_or_else(|| PackagingError::NoWorkerEntrypoint {
            service: member.name.to_string(),
            worker: worker.name.clone(),
        })?;
    let executable_paths = command
        .first()
        .and_then(|program| program.strip_prefix("/app/"))
        .map(|relative| vec![relative.to_string()])
        .unwrap_or_default();
    let mut process = known_worker_process(member.name, member.spec, worker, command);
    process.env = member
        .output
        .env
        .iter()
        .map(|(k, v)| (k.clone(), relocate_path_list(v, &service_root(member.name))))
        .collect();
    Ok((process, executable_paths))
}

/// The process of `service`'s Worker `worker`, running `command` (as staged
/// at `/app`): no routes, no probe, its shutdown timeout, and the frontends
/// and gateways its service, `spec`, names, as it runs its service's code.
pub(super) fn known_worker_process(
    service: &str,
    spec: &ServiceBuild,
    worker: &encore_parser::ir::Worker,
    command: Vec<String>,
) -> pb::Process {
    let root = service_root(service);
    pb::Process {
        id: encore_parser::ir::Worker::id(service, &worker.name),
        command: command.iter().map(|arg| relocate(arg, &root)).collect(),
        working_dir: Some(root),
        role: Role::Worker as i32,
        service: service.to_string(),
        worker: worker.name.clone(),
        frontends: spec.named.frontends.iter().cloned().collect(),
        gateways: spec.named.gateways.iter().cloned().collect(),
        clickhouse_databases: clickhouse_uses(&spec.named),
        ..Default::default()
    }
}

/// The subscriptions the app's metadata `meta` assigns to Workers, which
/// every image's container spec carries: the supervisor tells every process
/// which one consumes each (parser ADR 0014).
pub(super) fn declared_worker_subscriptions(
    meta: &encore_lib::metapb::Data,
) -> Vec<pb::WorkerSubscription> {
    let Some(resources) = meta.resources.as_ref() else {
        return Vec::new();
    };
    let mut assigned: Vec<pb::WorkerSubscription> = resources
        .pubsub_subscriptions
        .values()
        .filter_map(|sub| {
            let def = sub.def.as_ref()?;
            Some(pb::WorkerSubscription {
                topic: sub.topic.clone(),
                subscription: sub.name.clone(),
                service: def.service_name.clone(),
                worker: def.worker.clone()?,
            })
        })
        .collect();
    assigned.sort_by(|a, b| (&a.topic, &a.subscription).cmp(&(&b.topic, &b.subscription)));
    assigned
}

/// The role of `spec`'s process: a service's, or, for a service hosting a
/// gateway, its gateway's program.
pub(super) fn role(spec: &ServiceBuild) -> Role {
    if spec.hosts_gateway {
        Role::GatewayProgram
    } else {
        Role::Service
    }
}

/// A process of `spec`'s whose command is already known, as the in-container
/// backend knows it without a staged layout.
pub(super) fn known_service_process(
    name: &str,
    command: Vec<String>,
    spec: &ServiceBuild,
) -> pb::Process {
    let root = service_root(name);
    pb::Process {
        id: name.to_string(),
        command: command.iter().map(|arg| relocate(arg, &root)).collect(),
        working_dir: Some(root),
        role: role(spec) as i32,
        routes: spec.routes.clone(),
        frontends: spec.named.frontends.iter().cloned().collect(),
        gateways: spec.named.gateways.iter().cloned().collect(),
        clickhouse_databases: clickhouse_uses(&spec.named),
        ..Default::default()
    }
}

pub(super) fn declared_topics(meta: &encore_lib::metapb::Data) -> Vec<pb::Topic> {
    let mut topics: Vec<_> = meta
        .resources
        .iter()
        .flat_map(|res| res.pubsub_topics.values())
        .filter_map(|topic| {
            let payload_redaction = encore_parser::pubsub_schema::redaction(topic);
            (payload_redaction.is_some() || topic.ordered).then(|| pb::Topic {
                name: topic.name.clone(),
                payload_redaction,
                ordered: topic.ordered,
            })
        })
        .collect();
    topics.sort_by(|a, b| a.name.cmp(&b.name));
    topics
}

/// The container spec for an image running `services` (gateway programs
/// among them), and the infra proxy if it runs one, declaring the app's
/// `metrics`, `reqctx_fields`, `app_configs`, `gateways_with_code` and
/// `gateway_cors`. The supervisor serves the edge, so no gateway process is
/// in it. `worker_subscriptions` are the subscriptions Workers consume.
#[allow(clippy::too_many_arguments)]
pub(super) fn container_spec(
    services: Vec<pb::Process>,
    infra_proxy: bool,
    metrics: &[pb::Metric],
    reqctx_fields: &[pb::ReqctxField],
    app_configs: &[pb::AppConfig],
    gateways_with_code: &[String],
    gateway_cors: &BTreeMap<String, pb::DeclaredGatewayCors>,
    gateway_paths: &BTreeMap<String, pb::gateway::Paths>,
    gateway_csrf: &BTreeMap<String, pb::gateway::Csrf>,
    worker_subscriptions: &[pb::WorkerSubscription],
    topics: &[pb::Topic],
) -> pb::ContainerSpec {
    let mut processes = services;
    if infra_proxy {
        processes.push(pb::Process {
            id: INFRA_PROXY_PROCESS.to_string(),
            command: vec![INFRA_PROXY_PATH.to_string()],
            role: Role::InfraProxy as i32,
            ..Default::default()
        });
    }
    pb::ContainerSpec {
        version: 1,
        processes,
        listen: None,
        metrics: metrics.to_vec(),
        reqctx_fields: reqctx_fields.to_vec(),
        app_configs: app_configs.to_vec(),
        gateways_with_code: gateways_with_code.to_vec(),
        gateway_cors: gateway_cors.clone(),
        gateway_paths: gateway_paths.clone(),
        gateway_csrf: gateway_csrf.clone(),
        worker_subscriptions: worker_subscriptions.to_vec(),
        topics: topics.to_vec(),
    }
}

/// The CORS policy each gateway the app declares is served with when it is
/// deployed, by name, from the app's metadata `meta`: as the gateway declares
/// it, its endpoints' headers added as it says to, with the frontends whose
/// origins it allows by name, for the supervisor to add the origins the
/// runtime config gives them: those whose `FrontendDef.gateways` list it. What applies to local runs alone is not in the
/// metadata, and private network access is off. Origins without credentials
/// are any unless listed, as on Encore Cloud. A gateway whose CORS is off is
/// served with it off.
pub(super) fn declared_gateway_cors(
    meta: &encore_lib::metapb::Data,
) -> BTreeMap<String, pb::DeclaredGatewayCors> {
    use pb::gateway::{Cors, CorsAllowedOrigins};
    let union = |declared: &[String], computed: &[String]| {
        let mut all = declared.to_vec();
        for header in computed {
            if !all.iter().any(|h| h.eq_ignore_ascii_case(header)) {
                all.push(header.clone());
            }
        }
        all
    };
    // Each gateway's frontends: those listing it, sorted.
    let mut frontends_of: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for (name, frontend) in meta.resources.iter().flat_map(|r| &r.frontends) {
        for gateway in frontend.def.iter().flat_map(|d| &d.gateways) {
            frontends_of
                .entry(gateway.as_str())
                .or_default()
                .push(name.clone());
        }
    }
    for names in frontends_of.values_mut() {
        names.sort();
        names.dedup();
    }
    let gateways = meta.resources.iter().flat_map(|r| &r.gateways);
    gateways
        .filter_map(|(name, gateway)| {
            let cors = gateway.cors.as_ref()?;
            if cors.disabled {
                let off = Cors {
                    disabled: true,
                    ..Default::default()
                };
                return Some((
                    name.clone(),
                    pb::DeclaredGatewayCors {
                        cors: Some(off),
                        allow_frontends: Vec::new(),
                    },
                ));
            }
            let without = match cors.allow_origins_without_credentials.is_empty() {
                true => vec!["*".to_string()],
                false => cors.allow_origins_without_credentials.clone(),
            };
            let policy = Cors {
                disabled: false,
                debug: false,
                disable_credentials: false,
                allowed_origins_with_credentials: Some(
                    pb::gateway::cors::AllowedOriginsWithCredentials::AllowedOrigins(
                        CorsAllowedOrigins {
                            allowed_origins: cors.allow_origins_with_credentials.clone(),
                        },
                    ),
                ),
                allowed_origins_without_credentials: Some(CorsAllowedOrigins {
                    allowed_origins: without,
                }),
                extra_allowed_headers: union(&cors.allow_headers, &cors.static_allowed_headers),
                extra_exposed_headers: union(&cors.expose_headers, &cors.static_exposed_headers),
                allow_private_network_access: false,
            };
            Some((
                name.clone(),
                pb::DeclaredGatewayCors {
                    cors: Some(policy),
                    allow_frontends: frontends_of.get(name.as_str()).cloned().unwrap_or_default(),
                },
            ))
        })
        .collect()
}

/// The path-handling policy each gateway the app declares is served with when
/// deployed, by name, from `meta` (gateway ADR 0009).
pub(super) fn declared_gateway_paths(
    meta: &encore_lib::metapb::Data,
) -> BTreeMap<String, pb::gateway::Paths> {
    let action = |a: i32| match encore_lib::metapb::gateway_paths::Action::try_from(a) {
        Ok(encore_lib::metapb::gateway_paths::Action::Normalize) => {
            pb::gateway::paths::Action::Normalize as i32
        }
        Ok(encore_lib::metapb::gateway_paths::Action::Reject) => {
            pb::gateway::paths::Action::Reject as i32
        }
        _ => pb::gateway::paths::Action::Unspecified as i32,
    };
    meta.resources
        .iter()
        .flat_map(|r| &r.gateways)
        .filter_map(|(name, gateway)| {
            let paths = gateway.paths.as_ref()?;
            Some((
                name.clone(),
                pb::gateway::Paths {
                    encoded_slashes: action(paths.encoded_slashes),
                    duplicate_slashes: action(paths.duplicate_slashes),
                },
            ))
        })
        .collect()
}

/// The CSRF check each gateway the app declares is served with when
/// deployed, by name, from `meta` (gateway ADR 0010): only those that
/// declare one, the others being served with the default.
pub(super) fn declared_gateway_csrf(
    meta: &encore_lib::metapb::Data,
) -> BTreeMap<String, pb::gateway::Csrf> {
    meta.resources
        .iter()
        .flat_map(|r| &r.gateways)
        .filter_map(|(name, gateway)| {
            let csrf = gateway.csrf.as_ref()?;
            Some((
                name.clone(),
                pb::gateway::Csrf {
                    disabled: csrf.disabled,
                    trusted_origins: csrf.trusted_origins.clone(),
                    insecure_bypass_patterns: csrf.insecure_bypass_patterns.clone(),
                },
            ))
        })
        .collect()
}

/// The SDK runtimes `members` load, each once by its path under
/// [`RUNTIMES_ROOT`]. Services built with different files at one path, which
/// a service's `.env` naming its own can make, cannot share an image.
fn shared_runtimes(
    image: &str,
    members: &[Member<'_>],
) -> Result<BTreeMap<String, PathBuf>, PackagingError> {
    let mut runtimes = BTreeMap::new();
    for runtime in members.iter().flat_map(|m| &m.output.runtimes) {
        match runtimes.entry(runtime.path.clone()) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(runtime.source.clone());
            }
            std::collections::btree_map::Entry::Occupied(entry) => {
                if *entry.get() != runtime.source {
                    return Err(PackagingError::RuntimeMismatch {
                        image: image.to_string(),
                        path: format!("{RUNTIMES_ROOT}/{}", runtime.path),
                        first: entry.get().clone(),
                        second: runtime.source.clone(),
                    });
                }
            }
        }
    }
    Ok(runtimes)
}

/// The layer holding Encore's binaries, with the infra proxy's and its
/// licenses if the image runs it, and the SDK `runtimes` its services load:
/// the same for every image built with one release that runs the same ones,
/// so it is shared between them.
fn runtime_layer(
    bins: &EncoreBins,
    infra_proxy: Option<&Path>,
    runtimes: &BTreeMap<String, PathBuf>,
) -> LayerInput {
    let bin = |name: &str, path: &Path| LayerFile {
        path: format!("bin/{name}"),
        contents: FileContents::Path(path.to_path_buf()),
        executable: true,
    };
    let mut files = vec![bin("supervisor", &bins.supervisor)];
    if let Some(path) = infra_proxy {
        files.push(bin("infra-proxy", path));
        files.extend(
            infra_proxy_licenses()
                .into_iter()
                .map(|(path, contents)| LayerFile {
                    path,
                    contents: FileContents::Bytes(contents),
                    executable: false,
                }),
        );
    }
    files.extend(runtimes.iter().map(|(path, source)| LayerFile {
        path: format!("runtimes/{path}"),
        contents: FileContents::Path(source.clone()),
        executable: false,
    }));
    LayerInput::files(OciLayerKind::Runtime, ENCORE_ROOT, files)
}

/// The layer holding the container spec.
fn config_layer(spec: &pb::ContainerSpec, infra: Option<&str>) -> LayerInput {
    let mut files = vec![LayerFile {
        path: CONTAINER_SPEC_FILE.into(),
        contents: FileContents::Bytes(spec.encode_to_vec()),
        executable: false,
    }];
    if let Some(text) = infra {
        files.push(LayerFile {
            path: INFRA_FILE.into(),
            contents: FileContents::Bytes(text.as_bytes().to_vec()),
            executable: false,
        });
    }
    LayerInput::files(OciLayerKind::Config, ENCORE_ROOT, files)
}

/// `value` with the strategies' `/app` root replaced by `root`.
pub(super) fn relocate(value: &str, root: &str) -> String {
    if value == CONTAINER_ROOT {
        return root.to_string();
    }
    match value.strip_prefix("/app/") {
        Some(rest) => format!("{root}/{rest}"),
        None => value.to_string(),
    }
}

/// [`relocate`] for each entry of a `:`-separated path list, as `PYTHONPATH`.
fn relocate_path_list(value: &str, root: &str) -> String {
    value
        .split(':')
        .map(|part| relocate(part, root))
        .collect::<Vec<_>>()
        .join(":")
}

/// The base image each of `services` is grouped into images by
/// (`--group-by-base-image`). Those on runtime images are paired up into as
/// few as there can be ([`runtime_image::assign`]).
pub(super) fn grouping_bases<'a>(
    services: impl IntoIterator<Item = (&'a str, &'a ServiceBuild)>,
) -> Vec<(String, String)> {
    let mut bases = Vec::new();
    let mut on_runtime = Vec::new();
    for (name, spec) in services {
        match base_choice(spec) {
            BaseChoice::Runtime(needs) => on_runtime.push((name, needs)),
            BaseChoice::Image(base) => bases.push((name.to_string(), base)),
        }
    }
    bases.extend(runtime_image::assign(
        on_runtime.iter().map(|(name, needs)| (*name, needs)),
    ));
    bases
}

/// Where a service's base image comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum BaseChoice {
    /// A runtime image (build ADR 0012), shared by services of any language
    /// whose versions agree.
    Runtime(runtime_image::Needs),
    /// One base image: the service's own `docker.base_image`, or its
    /// language's, for a version no runtime image has.
    Image(String),
}

impl BaseChoice {
    /// The base image, a runtime image with the defaults for what it doesn't
    /// need.
    pub fn image(&self) -> String {
        match self {
            BaseChoice::Runtime(needs) => needs.image(),
            BaseChoice::Image(image) => image.clone(),
        }
    }
}

/// Where `spec`'s base image comes from: its own `docker.base_image`, else a
/// runtime image with the Node major or Python version it runs on (see
/// [`image_python`]), else, for a version no runtime image has, its
/// language's image of that version, as before runtime images. A service on
/// Bun runs on any runtime image, which all have Bun. A base image of the
/// service's own must carry what it runs on, Bun included.
///
/// The choice is keyed on the service's **language**, not its build strategy —
/// the base image is the language's runtime environment, which the build strategy
/// doesn't change. A frontend builds via its framework's `build` script (a Script
/// strategy), but a `lang: "typescript"` frontend still runs on Node.
pub(super) fn base_choice(spec: &ServiceBuild) -> BaseChoice {
    if let Some(image) = spec.docker.as_ref().and_then(|d| d.base_image.clone()) {
        return BaseChoice::Image(image);
    }
    let runtime = |node: Option<String>, python: Option<String>| {
        BaseChoice::Runtime(runtime_image::Needs { node, python })
    };
    // The SDK core and the TypeScript and Python runtimes are built on Ubuntu
    // 24.04 and need a newer glibc than Debian 12's 2.36, so every image is a
    // Debian 13 one.
    match spec.lang {
        // Go and Rust link glibc dynamically (Go builds with cgo, which the
        // SDK requires), which every runtime image carries.
        ServiceLang::Go | ServiceLang::Rust => runtime(None, None),
        // A service that runs on Bun needs no Node, and every runtime image
        // has Bun, whatever Node it pins.
        ServiceLang::TypeScript if spec.bun => runtime(None, None),
        ServiceLang::TypeScript => {
            let node = detect_node_major(&spec.root_dir)
                .unwrap_or_else(|| runtime_image::default_node().to_string());
            match runtime_image::has_node(&node) {
                true => runtime(Some(node), None),
                // The plain `-slim` tags are still Debian 12.
                false => BaseChoice::Image(format!("node:{node}-trixie-slim")),
            }
        }
        ServiceLang::Python => {
            let python = image_python(spec).expect("a service without a base image has a Python");
            match runtime_image::has_python(&python) {
                true => runtime(None, Some(python)),
                // The plain `-slim` tags are already Debian 13, for every
                // Python the SDK supports. They have no free-threaded builds.
                false => BaseChoice::Image(format!("python:{}-slim", python.trim_end_matches('t'))),
            }
        }
    }
}

/// The base image of `spec` alone ([`base_choice`]).
pub(super) fn resolve_base_image(spec: &ServiceBuild) -> String {
    base_choice(spec).image()
}

/// The Python version (`"3.14"`, `"3.14t"` for free-threaded) `spec`'s image
/// runs, which its wheels are installed for: a runtime image's it names as its
/// base, else the one it pins, else, on a base image Encore picks, the runtime
/// images' default. `None` for another base image of its own that it pins no
/// Python for.
pub(super) fn image_python(spec: &ServiceBuild) -> Option<String> {
    let own_base = spec.docker.as_ref().and_then(|d| d.base_image.as_deref());
    // A runtime image named by hand (a `-root` one) runs the Python its tag says.
    if let Some(tagged) = own_base.and_then(runtime_image::parse) {
        return Some(tagged.python);
    }
    detect_python(&spec.root_dir).or_else(|| {
        own_base
            .is_none()
            .then(|| runtime_image::default_python().to_string())
    })
}

/// The container entrypoint, in precedence order: an explicit `start`
/// (`docker.entrypoint`), then one the strategy derived (e.g. TypeScript's
/// bundle entry), then a per-language default for the built-in strategies
/// whose output shape is known. One Encore derives ends with the service's
/// `args`; a `start` gives the whole command.
fn resolve_entrypoint(
    name: &str,
    build: &BuildConfig,
    docker: Option<&DockerConfig>,
    output: &BuildOutput,
    args: &[String],
) -> Result<Vec<String>, PackagingError> {
    if let Some(ep) = docker.and_then(|d| d.entrypoint.clone())
        && !ep.is_empty()
    {
        return Ok(ep);
    }
    let mut derived = match (&output.entrypoint, build) {
        (Some(ep), _) if !ep.is_empty() => ep.clone(),
        // The compiled binary is staged as `<service>` at the service's root.
        (_, BuildConfig::Go(_) | BuildConfig::Rust(_)) => vec![format!("{CONTAINER_ROOT}/{name}")],
        // TypeScript and Python set one above via the strategy when they have
        // an entry; a `cmd` or `script` build's output is the developer's.
        _ => {
            return Err(PackagingError::NoEntrypoint {
                service: name.to_string(),
            });
        }
    };
    derived.extend(args.iter().cloned());
    Ok(derived)
}

/// The ordered layer inputs for one service, under its root: the strategy's
/// declared lower layers, then the compiled remainder (every top-level `dest`
/// entry not claimed by a declared layer).
fn compute_layers(
    name: &str,
    dest: &Path,
    output: &BuildOutput,
) -> Result<Vec<LayerInput>, PackagingError> {
    let root = service_root(name);
    let mut claimed: HashSet<&str> = HashSet::new();
    let mut layers: Vec<LayerInput> = Vec::new();
    for spec in &output.layers {
        // Claim every declared subpath so it never falls into the compiled
        // remainder, even if it turns out not to exist.
        for p in &spec.subpaths {
            claimed.insert(p.as_str());
        }
        // Only include subpaths that actually exist — a declared dependencies
        // layer is empty when the service has no external dependencies, and an
        // absent directory would otherwise fail the layer build.
        let entries: Vec<String> = spec
            .subpaths
            .iter()
            .filter(|p| dest.join(p).exists())
            .cloned()
            .collect();
        if entries.is_empty() {
            continue;
        }
        layers.push(LayerInput {
            kind: map_kind(spec.kind),
            src_root: dest.to_path_buf(),
            entries,
            executable_paths: Vec::new(),
            dest_prefix: root.clone(),
            files: Vec::new(),
        });
    }

    let mut remainder: Vec<String> = Vec::new();
    let entries = std::fs::read_dir(dest).map_err(|source| PackagingError::ReadDest {
        service: name.to_string(),
        dir: dest.display().to_string(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| PackagingError::ReadDest {
            service: name.to_string(),
            dir: dest.display().to_string(),
            source,
        })?;
        let fname = entry.file_name().to_string_lossy().into_owned();
        if !claimed.contains(fname.as_str()) {
            remainder.push(fname);
        }
    }
    remainder.sort();
    if !remainder.is_empty() {
        layers.push(LayerInput {
            kind: OciLayerKind::Compiled,
            src_root: dest.to_path_buf(),
            entries: remainder,
            executable_paths: Vec::new(),
            dest_prefix: root,
            files: Vec::new(),
        });
    }
    Ok(layers)
}

fn map_kind(kind: LayerKind) -> OciLayerKind {
    match kind {
        LayerKind::Dependencies => OciLayerKind::Dependencies,
        LayerKind::Embedded => OciLayerKind::Embedded,
        LayerKind::Compiled => OciLayerKind::Compiled,
    }
}

/// Detects the major Node.js version from `.nvmrc` or `package.json` `engines.node`.
fn detect_node_major(root: &Path) -> Option<String> {
    if let Ok(s) = std::fs::read_to_string(root.join(".nvmrc"))
        && let Some(major) = first_digits(s.trim().trim_start_matches('v'))
    {
        return Some(major);
    }
    let text = std::fs::read_to_string(root.join("package.json")).ok()?;
    let json: serde_json::Value = serde_json::from_str(&text).ok()?;
    let node = json.get("engines")?.get("node")?.as_str()?;
    first_digits(node)
}

/// Detects the `major.minor` Python version from `.python-version`, with a
/// `t` for a free-threaded one (`3.14t`, `3.14.2t`, `3.14+freethreaded`, as uv
/// writes them), or from `pyproject.toml`'s `requires-python`, which can't say.
pub(super) fn detect_python(root: &Path) -> Option<String> {
    if let Ok(s) = std::fs::read_to_string(root.join(".python-version")) {
        let pin = s
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#'));
        if let Some(mm) = pin.and_then(major_minor) {
            let pin = pin.unwrap_or_default();
            let free_threaded = pin.ends_with('t') || pin.contains("freethreaded");
            return Some(if free_threaded { format!("{mm}t") } else { mm });
        }
    }
    let text = std::fs::read_to_string(root.join("pyproject.toml")).ok()?;
    for line in text.lines() {
        let line = line.trim_start();
        if let Some(rest) = line.strip_prefix("requires-python")
            && let Some(value) = rest.split('=').nth(1)
            && let Some(mm) = major_minor(value)
        {
            return Some(mm);
        }
    }
    None
}

/// The leading run of digits anywhere in `s` (e.g. `">=20.1"` → `"20"`).
fn first_digits(s: &str) -> Option<String> {
    let digits: String = s
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    (!digits.is_empty()).then_some(digits)
}

/// The `major.minor` version found in `s` (e.g. `">=3.12.1"` → `"3.12"`).
fn major_minor(s: &str) -> Option<String> {
    let start = s.find(|c: char| c.is_ascii_digit())?;
    let rest = &s[start..];
    let mut parts = rest.split('.');
    let major: String = parts
        .next()?
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    let minor: String = parts
        .next()
        .unwrap_or("")
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if major.is_empty() || minor.is_empty() {
        return None;
    }
    Some(format!("{major}.{minor}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A gateway's deployed CORS policy is the one it declares, any origin
    /// without credentials unless it lists some, its endpoints' headers
    /// added, and no private network access; the frontends it allows by
    /// name, for the supervisor to expand. One whose CORS is off is off.
    #[test]
    fn a_gateway_is_deployed_with_the_cors_policy_it_declares() {
        let gateway = |cors: encore_lib::metapb::GatewayCors| encore_lib::metapb::Gateway {
            cors: Some(cors),
            ..Default::default()
        };
        let meta = encore_lib::metapb::Data {
            resources: Some(encore_lib::metapb::Resources {
                gateways: [
                    (
                        "api".to_string(),
                        gateway(encore_lib::metapb::GatewayCors {
                            allow_headers: vec!["X-Tenant".into()],
                            allow_origins_with_credentials: vec!["https://app.example.com".into()],
                            static_allowed_headers: vec!["x-api-key".into(), "x-tenant".into()],
                            static_exposed_headers: vec!["x-rate-limit".into()],
                            ..Default::default()
                        }),
                    ),
                    (
                        "off".to_string(),
                        gateway(encore_lib::metapb::GatewayCors {
                            disabled: true,
                            ..Default::default()
                        }),
                    ),
                ]
                .into(),
                // The frontends listing a gateway are those it allows, a
                // static one's and a service-hosted one's, unless its CORS is
                // off.
                frontends: [("web", vec!["api", "off"]), ("shop", vec!["api"])]
                    .into_iter()
                    .map(|(name, gateways)| {
                        let frontend = encore_lib::metapb::Frontend {
                            name: name.to_string(),
                            def: Some(encore_lib::metapb::FrontendDef {
                                gateways: gateways.into_iter().map(str::to_string).collect(),
                                ..Default::default()
                            }),
                            ..Default::default()
                        };
                        (name.to_string(), frontend)
                    })
                    .collect(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let cors = declared_gateway_cors(&meta);
        assert_eq!(cors["api"].allow_frontends, ["shop", "web"]);
        let api = cors["api"].cors.as_ref().unwrap();
        assert_eq!(
            api.allowed_origins_without_credentials
                .as_ref()
                .unwrap()
                .allowed_origins,
            ["*"]
        );
        assert_eq!(api.extra_allowed_headers, ["X-Tenant", "x-api-key"]);
        assert_eq!(api.extra_exposed_headers, ["x-rate-limit"]);
        assert!(!api.allow_private_network_access);
        assert!(!api.disabled);
        assert_eq!(
            api.allowed_origins_with_credentials,
            Some(
                pb::gateway::cors::AllowedOriginsWithCredentials::AllowedOrigins(
                    pb::gateway::CorsAllowedOrigins {
                        allowed_origins: vec!["https://app.example.com".into()],
                    }
                )
            )
        );
        assert_eq!(
            cors["off"],
            pb::DeclaredGatewayCors {
                cors: Some(pb::gateway::Cors {
                    disabled: true,
                    ..Default::default()
                }),
                allow_frontends: Vec::new(),
            }
        );
    }

    #[test]
    fn a_gateway_is_deployed_with_the_csrf_check_it_declares() {
        let csrf = encore_lib::metapb::GatewayCsrf {
            disabled: false,
            trusted_origins: vec!["https://www.example.com".into()],
            insecure_bypass_patterns: vec!["/auth/saml/acs".into()],
        };
        let meta = encore_lib::metapb::Data {
            resources: Some(encore_lib::metapb::Resources {
                gateways: [
                    (
                        "api".to_string(),
                        encore_lib::metapb::Gateway {
                            csrf: Some(csrf),
                            ..Default::default()
                        },
                    ),
                    (
                        "admin".to_string(),
                        encore_lib::metapb::Gateway {
                            csrf: Some(encore_lib::metapb::GatewayCsrf {
                                disabled: true,
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                    ),
                    (
                        "default".to_string(),
                        encore_lib::metapb::Gateway::default(),
                    ),
                ]
                .into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let csrf = declared_gateway_csrf(&meta);
        assert_eq!(csrf.len(), 2);
        assert_eq!(
            csrf["api"],
            pb::gateway::Csrf {
                disabled: false,
                trusted_origins: vec!["https://www.example.com".into()],
                insecure_bypass_patterns: vec!["/auth/saml/acs".into()],
            }
        );
        assert!(csrf["admin"].disabled);
    }

    #[test]
    fn a_gateway_is_deployed_with_the_paths_policy_it_declares() {
        use encore_lib::metapb::gateway_paths::Action as MetaAction;
        use pb::gateway::paths::Action as RuntimeAction;

        let meta = encore_lib::metapb::Data {
            resources: Some(encore_lib::metapb::Resources {
                gateways: [
                    (
                        "api".to_string(),
                        encore_lib::metapb::Gateway {
                            paths: Some(encore_lib::metapb::GatewayPaths {
                                encoded_slashes: MetaAction::Normalize as i32,
                                duplicate_slashes: MetaAction::Reject as i32,
                            }),
                            ..Default::default()
                        },
                    ),
                    (
                        "default".to_string(),
                        encore_lib::metapb::Gateway::default(),
                    ),
                ]
                .into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let paths = declared_gateway_paths(&meta);
        assert_eq!(paths.len(), 1);
        assert_eq!(
            paths["api"],
            pb::gateway::Paths {
                encoded_slashes: RuntimeAction::Normalize as i32,
                duplicate_slashes: RuntimeAction::Reject as i32,
            }
        );
    }
    use crate::daemon::build::strategy::{LayerSpec, SharedRuntime};
    use encore_docker_build::LayerKind as OciKind;
    use encore_parser::ir::{BuildConfig, DockerConfig, GoBuild, ServiceLang, TsBuild};
    use std::path::PathBuf;

    fn go() -> BuildConfig {
        BuildConfig::Go(GoBuild {
            package: ".".to_string(),
        })
    }

    fn service(
        build: BuildConfig,
        lang: ServiceLang,
        docker: Option<DockerConfig>,
    ) -> ServiceBuild {
        ServiceBuild {
            hooks: Default::default(),
            build,
            lang,
            docker,
            root_dir: PathBuf::from("/nonexistent"),
            ts_entry: None,
            bun: false,
            routes: Vec::new(),
            hosts_gateway: false,
            named: Default::default(),
            workers: Vec::new(),
            main: true,
            python_entry: None,
            args: Vec::new(),
        }
    }

    /// A staging dir with the given relative files (each a single byte).
    fn staging(files: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for f in files {
            let p = dir.path().join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"x").unwrap();
        }
        dir
    }

    fn image(name: &str, members: &[&str]) -> Image {
        Image {
            name: name.to_string(),
            members: members.iter().map(|m| m.to_string()).collect(),
        }
    }

    fn bins() -> EncoreBins {
        EncoreBins {
            supervisor: PathBuf::from("/cache/linux-amd64/encore-supervisor"),
            infra_proxy: Some(PathBuf::from("/cache/linux-amd64/encore-infra-proxy")),
        }
    }

    /// Packages `members` into `image` for linux/amd64, for an app without
    /// SQL databases.
    fn package(image: &Image, members: &[Member<'_>]) -> Result<ImageSpec, PackagingError> {
        package_for(image, members, false)
    }

    /// [`package`] for an app that has SQL databases if `app_has_sql`.
    fn package_for(
        image: &Image,
        members: &[Member<'_>],
        app_has_sql: bool,
    ) -> Result<ImageSpec, PackagingError> {
        image_spec(
            ImageInputs {
                infra_config: None,
                image,
                platform: "linux/amd64",
                bins: &bins(),
                labels: BTreeMap::from([("dev.encore.services".into(), "svc".into())]),
                app_has_sql,
                metrics: &[],
                reqctx_fields: &[],
                app_configs: &[],
                gateways_with_code: &[],
                gateway_cors: &Default::default(),
                gateway_paths: &Default::default(),
                gateway_csrf: &Default::default(),
                worker_subscriptions: &[],
                topics: &[],
            },
            members,
        )
        .map(|packaged| packaged.spec)
    }

    /// The container spec an image spec bakes.
    fn baked(spec: &ImageSpec) -> pb::ContainerSpec {
        let layer = spec
            .layers
            .iter()
            .find(|l| l.kind == OciKind::Config)
            .expect("a config layer");
        assert_eq!(layer.dest_prefix, "/encore");
        match &layer.files[0].contents {
            FileContents::Bytes(bytes) => pb::ContainerSpec::decode(bytes.as_slice()).unwrap(),
            other => panic!("the spec is written, not read from {other:?}"),
        }
    }

    fn layer_prefixes(spec: &ImageSpec) -> Vec<(OciKind, &str)> {
        spec.layers
            .iter()
            .map(|l| (l.kind, l.dest_prefix.as_str()))
            .collect()
    }

    #[test]
    fn a_go_service_runs_its_binary_under_the_supervisor() {
        let dir = staging(&["svc"]);
        let route = pb::hosted_service::Route {
            path: "/svc/{id}".into(),
            methods: vec!["GET".into()],
            endpoint: Some(pb::Endpoint {
                name: "Get".into(),
                recording: None,
                handler: "example.com/app/svc.Service.Get".into(),
                body_limit: None,
                ..Default::default()
            }),
        };
        let svc = ServiceBuild {
            hooks: Default::default(),
            routes: vec![route.clone()],
            ..service(go(), ServiceLang::Go, None)
        };
        let out = BuildOutput::default();
        let spec = package(
            &image("svc", &["svc"]),
            &[Member {
                name: "svc",
                spec: &svc,
                dest: dir.path(),
                output: &out,
            }],
        )
        .unwrap();

        assert_eq!(spec.base, default_runtime_image());
        assert_eq!(spec.platform.os, "linux");
        assert_eq!(spec.platform.arch, "amd64");
        assert_eq!(spec.config.entrypoint, ["/encore/bin/supervisor"]);
        assert_eq!(spec.config.working_dir, "/app");
        assert_eq!(spec.config.exposed_ports, [8080]);
        assert!(spec.config.env.is_empty());
        assert_eq!(spec.config.labels["dev.encore.services"], "svc");
        assert_eq!(
            layer_prefixes(&spec),
            [
                (OciKind::Runtime, "/encore"),
                (OciKind::Compiled, "/app/svc"),
                (OciKind::Config, "/encore"),
            ]
        );
        let bins: Vec<_> = spec.layers[0]
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.executable))
            .collect();
        // The supervisor is the edge too: there is no gateway binary.
        assert_eq!(bins, [("bin/supervisor", true)]);
        assert_eq!(spec.layers[1].entries, ["svc"]);
        assert_eq!(spec.layers[1].executable_paths, ["svc"]);

        let container = baked(&spec);
        assert_eq!(container.version, 1);
        let process = &container.processes[0];
        assert_eq!(process.id, "svc");
        assert_eq!(process.role, Role::Service as i32);
        assert_eq!(process.command, ["/app/svc/svc"]);
        assert_eq!(process.working_dir.as_deref(), Some("/app/svc"));
        // Every endpoint it declares, for the edge.
        assert_eq!(process.routes, [route]);
        // The supervisor serves the edge: there is no gateway process.
        assert_eq!(container.processes.len(), 1, "{:?}", container.processes);
    }

    /// A Worker of a service, run from its `entry`.
    fn worker(name: &str, entry: &str) -> encore_parser::ir::Worker {
        encore_parser::ir::Worker {
            name: name.into(),
            doc: None,
            entry: Some(entry.into()),
            run: encore_parser::ir::RunConfig::Go(encore_parser::ir::GoRun {
                package: entry.into(),
            }),
            dev_hooks: Default::default(),
            args: Vec::new(),
            docker_entrypoint: None,
            instances: Default::default(),
            shutdown_timeout_ms: None,
        }
    }

    #[test]
    fn a_services_workers_run_beside_it_from_their_binaries() {
        let dir = staging(&["svc", "bin/indexer", "bin/mailer"]);
        let mut mailer = worker("mailer", "./cmd/mailer");
        mailer.shutdown_timeout_ms = Some(90_000);
        let svc = ServiceBuild {
            hooks: Default::default(),
            workers: vec![worker("indexer", "./cmd/indexer"), mailer],
            ..service(go(), ServiceLang::Go, None)
        };
        let out = BuildOutput {
            workers: [
                ("indexer".to_string(), vec!["/app/bin/indexer".to_string()]),
                ("mailer".to_string(), vec!["/app/bin/mailer".to_string()]),
            ]
            .into(),
            ..Default::default()
        };
        let spec = package(
            &image("svc", &["svc"]),
            &[Member {
                name: "svc",
                spec: &svc,
                dest: dir.path(),
                output: &out,
            }],
        )
        .unwrap();
        assert_eq!(
            spec.layers[1].executable_paths,
            ["bin/indexer", "bin/mailer", "svc"]
        );

        let container = baked(&spec);
        let processes: Vec<_> = container
            .processes
            .iter()
            .map(|p| (p.id.as_str(), p.role, p.command.clone()))
            .collect();
        assert_eq!(
            processes,
            [
                (
                    "svc",
                    Role::Service as i32,
                    vec!["/app/svc/svc".to_string()]
                ),
                (
                    "svc.indexer",
                    Role::Worker as i32,
                    vec!["/app/svc/bin/indexer".to_string()]
                ),
                (
                    "svc.mailer",
                    Role::Worker as i32,
                    vec!["/app/svc/bin/mailer".to_string()]
                ),
            ]
        );
        let mailer = &container.processes[2];
        assert_eq!(
            (mailer.service.as_str(), mailer.worker.as_str()),
            ("svc", "mailer")
        );
        assert_eq!(mailer.working_dir.as_deref(), Some("/app/svc"));
        assert!(mailer.routes.is_empty() && mailer.readiness.is_none());
    }

    /// Each of a service's processes, its Workers' among them, carries the
    /// frontends and gateways its code names and the ClickHouse databases it
    /// uses, which the supervisor gives it.
    #[test]
    fn a_services_processes_carry_the_frontends_and_gateways_its_code_names() {
        let dir = staging(&["svc", "bin/indexer"]);
        let svc = ServiceBuild {
            hooks: Default::default(),
            named: encore_runtimecfg::slice::Named {
                frontends: ["web".to_string()].into(),
                gateways: ["admin".to_string(), "api".to_string()].into(),
                clickhouse_databases: [(
                    "events".to_string(),
                    encore_runtimecfg::slice::ClickHouseAccess::Read,
                )]
                .into(),
            },
            workers: vec![worker("indexer", "./cmd/indexer")],
            ..service(go(), ServiceLang::Go, None)
        };
        let out = BuildOutput {
            workers: [("indexer".to_string(), vec!["/app/bin/indexer".to_string()])].into(),
            ..Default::default()
        };
        let spec = package(
            &image("svc", &["svc"]),
            &[Member {
                name: "svc",
                spec: &svc,
                dest: dir.path(),
                output: &out,
            }],
        )
        .unwrap();
        let container = baked(&spec);
        assert_eq!(container.processes.len(), 2, "{:?}", container.processes);
        for process in &container.processes {
            assert_eq!(process.frontends, ["web"], "{}", process.id);
            assert_eq!(process.gateways, ["admin", "api"], "{}", process.id);
            assert_eq!(
                process.clickhouse_databases,
                [pb::ClickHouseDatabaseUse {
                    database: "events".into(),
                    access: pb::click_house_database_use::Access::Read as i32,
                }],
                "{}",
                process.id
            );
        }
    }

    #[test]
    fn a_service_without_a_main_process_runs_only_its_workers() {
        let dir = staging(&["bin/indexer"]);
        let svc = ServiceBuild {
            hooks: Default::default(),
            main: false,
            workers: vec![worker("indexer", "./cmd/indexer")],
            ..service(go(), ServiceLang::Go, None)
        };
        let out = BuildOutput {
            workers: [("indexer".to_string(), vec!["/app/bin/indexer".to_string()])].into(),
            ..Default::default()
        };
        let spec = package(
            &image("svc", &["svc"]),
            &[Member {
                name: "svc",
                spec: &svc,
                dest: dir.path(),
                output: &out,
            }],
        )
        .unwrap();
        let ids: Vec<_> = baked(&spec)
            .processes
            .iter()
            .map(|p| p.id.clone())
            .collect();
        assert_eq!(ids, ["svc.indexer"]);
    }

    #[test]
    fn a_worker_without_a_command_needs_a_docker_entrypoint() {
        let dir = staging(&["out.js"]);
        let mut indexer = worker("indexer", "indexer.sh");
        indexer.entry = None;
        let svc = ServiceBuild {
            hooks: Default::default(),
            workers: vec![indexer.clone()],
            ..service(
                BuildConfig::Custom(Default::default()),
                ServiceLang::Go,
                Some(DockerConfig {
                    base_image: None,
                    entrypoint: Some(vec!["/app/out.js".into()]),
                }),
            )
        };
        let out = BuildOutput::default();
        let member = Member {
            name: "svc",
            spec: &svc,
            dest: dir.path(),
            output: &out,
        };
        let err = package(&image("svc", &["svc"]), std::slice::from_ref(&member)).unwrap_err();
        assert!(
            matches!(&err, PackagingError::NoWorkerEntrypoint { worker, .. } if worker == "indexer"),
            "{err}"
        );

        indexer.docker_entrypoint = Some(vec!["/app/indexer.sh".into()]);
        let with_entrypoint = ServiceBuild {
            hooks: Default::default(),
            workers: vec![indexer],
            ..svc.clone()
        };
        let member = Member {
            spec: &with_entrypoint,
            ..member
        };
        let spec = package(&image("svc", &["svc"]), &[member]).unwrap();
        assert_eq!(baked(&spec).processes[1].command, ["/app/svc/indexer.sh"]);
    }

    #[test]
    fn the_subscriptions_workers_consume_are_read_from_the_metadata() {
        use encore_lib::metapb;
        let sub = |name: &str, worker: Option<&str>| metapb::PubSubSubscription {
            topic: "orders".into(),
            name: name.into(),
            def: Some(metapb::PubSubSubscriptionDef {
                service_name: "billing".into(),
                worker: worker.map(Into::into),
                ..Default::default()
            }),
            ..Default::default()
        };
        let meta = metapb::Data {
            resources: Some(metapb::Resources {
                pubsub_subscriptions: [
                    ("orders.ship".to_string(), sub("ship", Some("fulfillment"))),
                    ("orders.charge".to_string(), sub("charge", None)),
                ]
                .into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            declared_worker_subscriptions(&meta),
            [pb::WorkerSubscription {
                topic: "orders".into(),
                subscription: "ship".into(),
                service: "billing".into(),
                worker: "fulfillment".into(),
            }]
        );
    }

    #[test]
    fn an_ordered_topic_is_declared_in_the_container_spec() {
        use encore_lib::metapb;
        let topic = |name: &str, ordered: bool| metapb::PubSubTopic {
            name: name.into(),
            ordered,
            ..Default::default()
        };
        let meta = metapb::Data {
            resources: Some(metapb::Resources {
                pubsub_topics: [
                    ("carts".to_string(), topic("carts", true)),
                    ("emails".to_string(), topic("emails", false)),
                ]
                .into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            declared_topics(&meta),
            [pb::Topic {
                name: "carts".into(),
                payload_redaction: None,
                ordered: true,
            }]
        );
    }

    #[test]
    fn a_service_hosting_a_gateway_is_its_program_and_every_image_names_it() {
        let dir = staging(&["edge"]);
        let edge = ServiceBuild {
            hooks: Default::default(),
            hosts_gateway: true,
            named: Default::default(),
            ..service(go(), ServiceLang::Go, None)
        };
        let out = BuildOutput::default();
        let gateways_with_code = ["edge".to_string(), "partner".to_string()];
        let spec = image_spec(
            ImageInputs {
                infra_config: None,
                image: &image("edge", &["edge"]),
                platform: "linux/amd64",
                bins: &bins(),
                labels: BTreeMap::new(),
                app_has_sql: false,
                metrics: &[],
                reqctx_fields: &[],
                app_configs: &[],
                gateways_with_code: &gateways_with_code,
                gateway_cors: &Default::default(),
                gateway_paths: &Default::default(),
                gateway_csrf: &Default::default(),
                worker_subscriptions: &[],
                topics: &[],
            },
            &[Member {
                name: "edge",
                spec: &edge,
                dest: dir.path(),
                output: &out,
            }],
        )
        .unwrap();
        // Laid out as any service.
        assert_eq!(spec.spec.layers[1].dest_prefix, "/app/edge");

        let container = baked(&spec.spec);
        let [program] = &container.processes[..] else {
            panic!("one process: {:?}", container.processes)
        };
        assert_eq!(program.id, "edge");
        assert_eq!(program.role, Role::GatewayProgram as i32);
        assert_eq!(program.command, ["/app/edge/edge"]);
        assert_eq!(program.working_dir.as_deref(), Some("/app/edge"));
        // Including `partner`, whose program is in another image.
        assert_eq!(container.gateways_with_code, gateways_with_code);
    }

    #[test]
    fn an_images_container_spec_declares_the_apps_metrics_fields_and_configs() {
        let dir = staging(&["svc"]);
        let svc = service(go(), ServiceLang::Go, None);
        let out = BuildOutput::default();
        let latency = pb::Metric {
            encore_name: "latency".into(),
            unit: "s".into(),
            description: "How long it took.".into(),
            buckets: vec![0.1, 1.0],
            ..Default::default()
        };
        let user = pb::ReqctxField {
            name: "user".into(),
            pubsub: true,
            trace: false,
        };
        let flags = pb::AppConfig {
            rid: "config:flags".into(),
            encore_name: "flags".into(),
            json_schema: r#"{"type":"object"}"#.into(),
            ..Default::default()
        };
        let spec = image_spec(
            ImageInputs {
                infra_config: None,
                image: &image("svc", &["svc"]),
                platform: "linux/amd64",
                bins: &bins(),
                labels: BTreeMap::new(),
                app_has_sql: false,
                metrics: std::slice::from_ref(&latency),
                reqctx_fields: std::slice::from_ref(&user),
                app_configs: std::slice::from_ref(&flags),
                gateways_with_code: &[],
                gateway_cors: &Default::default(),
                gateway_paths: &Default::default(),
                gateway_csrf: &Default::default(),
                worker_subscriptions: &[],
                topics: &[],
            },
            &[Member {
                name: "svc",
                spec: &svc,
                dest: dir.path(),
                output: &out,
            }],
        )
        .unwrap();
        let baked = baked(&spec.spec);
        assert_eq!(baked.metrics, [latency]);
        assert_eq!(baked.reqctx_fields, [user]);
        assert_eq!(baked.app_configs, [flags]);
    }

    /// The runtime layer's files when it carries the infra proxy.
    const WITH_INFRA_PROXY: [&str; 4] = [
        "bin/supervisor",
        "bin/infra-proxy",
        "licenses/infra-proxy/LICENSE",
        "licenses/infra-proxy/NOTICE",
    ];

    /// Packages a Go service `svc` into `image`, for an app that has SQL
    /// databases if `app_has_sql`, and returns the runtime layer's files and
    /// the baked spec. The service is not found using any database: the app's
    /// decide.
    fn with_sql(image: &Image, app_has_sql: bool) -> (Vec<String>, pb::ContainerSpec) {
        let dir = staging(&["svc"]);
        let svc = service(go(), ServiceLang::Go, None);
        let out = BuildOutput::default();
        let spec = package_for(
            image,
            &[Member {
                name: "svc",
                spec: &svc,
                dest: dir.path(),
                output: &out,
            }],
            app_has_sql,
        )
        .unwrap();
        let bins = spec.layers[0]
            .files
            .iter()
            .map(|f| f.path.clone())
            .collect();
        (bins, baked(&spec))
    }

    #[test]
    fn an_image_running_a_service_of_an_app_with_sql_runs_and_carries_the_infra_proxy() {
        let (bins, container) = with_sql(&image("svc", &["svc"]), true);

        assert_eq!(bins, WITH_INFRA_PROXY);
        let proxy = &container.processes[1];
        assert_eq!(proxy.id, "infra-proxy");
        assert_eq!(proxy.role, Role::InfraProxy as i32);
        assert_eq!(proxy.command, ["/encore/bin/infra-proxy"]);
    }

    #[test]
    fn an_image_of_an_app_without_sql_has_no_infra_proxy() {
        let (bins, container) = with_sql(&image("svc", &["svc"]), false);

        assert_eq!(bins, ["bin/supervisor"]);
        assert!(
            container
                .processes
                .iter()
                .all(|p| p.role != Role::InfraProxy as i32)
        );
    }

    #[test]
    fn an_image_without_services_runs_no_infra_proxy() {
        assert!(!runs_infra_proxy(&image("gateway-only", &[]), true));
    }

    #[test]
    fn the_infra_proxy_binary_must_be_resolved_for_an_image_that_runs_it() {
        let unresolved = EncoreBins {
            infra_proxy: None,
            ..bins()
        };
        let svc = image("svc", &["svc"]);
        assert!(matches!(
            infra_proxy_bin(&svc, true, &unresolved),
            Err(PackagingError::NoInfraProxy(name)) if name == "svc"
        ));
        assert_eq!(infra_proxy_bin(&svc, false, &unresolved).unwrap(), None);
    }

    #[test]
    fn the_infra_proxy_comes_with_its_license_and_where_its_source_is() {
        let [(license_path, license), (notice_path, notice)] = infra_proxy_licenses();
        assert_eq!(license_path, "licenses/infra-proxy/LICENSE");
        assert!(license.starts_with(b"GNU AFFERO GENERAL PUBLIC LICENSE"));

        assert_eq!(notice_path, "licenses/infra-proxy/NOTICE");
        let notice = String::from_utf8(notice).unwrap();
        assert!(
            notice.contains("https://github.com/encoredev/encore,"),
            "{notice}"
        );
        assert!(
            notice.contains("https://github.com/encoredev/pgdog,"),
            "{notice}"
        );
        assert!(
            notice.ends_with(&format!(
                "This copy comes from Encore {}.\n",
                crate::version::VERSION.as_str()
            )),
            "{notice}"
        );
    }

    #[test]
    fn services_sharing_an_image_each_get_their_own_root() {
        let api = staging(&["node_modules/a.js", "encore.main.mjs"]);
        let worker = staging(&[".deps/lib.py", "main.py"]);
        let ts = service(
            BuildConfig::TypeScript(TsBuild::default()),
            ServiceLang::TypeScript,
            Some(DockerConfig {
                base_image: Some("shared:1".into()),
                entrypoint: None,
            }),
        );
        let py = service(
            BuildConfig::TypeScript(TsBuild::default()),
            ServiceLang::Python,
            Some(DockerConfig {
                base_image: Some("shared:1".into()),
                entrypoint: None,
            }),
        );
        let api_out = BuildOutput {
            layers: vec![LayerSpec {
                kind: LayerKind::Dependencies,
                subpaths: vec!["node_modules".into()],
            }],
            entrypoint: Some(vec!["node".into(), "/app/encore.main.mjs".into()]),
            env: Vec::new(),
            workers: Default::default(),
            runtimes: Vec::new(),
        };
        let worker_out = BuildOutput {
            layers: vec![LayerSpec {
                kind: LayerKind::Dependencies,
                subpaths: vec![".deps".into()],
            }],
            entrypoint: Some(vec!["python".into(), "/app/main.py".into()]),
            env: vec![("PYTHONPATH".into(), "/app/.deps:/usr/lib/extra".into())],
            workers: Default::default(),
            runtimes: Vec::new(),
        };
        let spec = package(
            &image("backend", &["api", "worker"]),
            &[
                Member {
                    name: "api",
                    spec: &ts,
                    dest: api.path(),
                    output: &api_out,
                },
                Member {
                    name: "worker",
                    spec: &py,
                    dest: worker.path(),
                    output: &worker_out,
                },
            ],
        )
        .unwrap();

        assert_eq!(spec.base, "shared:1");
        assert_eq!(
            layer_prefixes(&spec),
            [
                (OciKind::Runtime, "/encore"),
                (OciKind::Dependencies, "/app/api"),
                (OciKind::Compiled, "/app/api"),
                (OciKind::Dependencies, "/app/worker"),
                (OciKind::Compiled, "/app/worker"),
                (OciKind::Config, "/encore"),
            ]
        );

        let container = baked(&spec);
        let [api, worker] = &container.processes[..] else {
            panic!("two processes: {:?}", container.processes)
        };
        assert_eq!(api.command, ["node", "/app/api/encore.main.mjs"]);
        assert_eq!(worker.command, ["python", "/app/worker/main.py"]);
        assert_eq!(worker.working_dir.as_deref(), Some("/app/worker"));
        // Only the path under the service's root moves.
        assert_eq!(worker.env["PYTHONPATH"], "/app/worker/.deps:/usr/lib/extra");
    }

    /// A Python service's output, loading the runtimes at `runtimes`, each
    /// `(path, source)`.
    fn python_output(runtimes: &[(&str, &str)]) -> BuildOutput {
        BuildOutput {
            entrypoint: Some(vec!["python".into(), "/app/main.py".into()]),
            env: vec![(
                "ENCORE_PYTHON_RUNTIME_DIR".into(),
                format!("{RUNTIMES_ROOT}/python"),
            )],
            runtimes: runtimes
                .iter()
                .map(|(path, source)| SharedRuntime {
                    path: path.to_string(),
                    source: PathBuf::from(source),
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn services_sharing_an_image_share_one_copy_of_each_runtime() {
        let dir = staging(&["main.py"]);
        let py = service(
            BuildConfig::Python(Default::default()),
            ServiceLang::Python,
            Some(DockerConfig {
                base_image: Some("python:3.14-slim".into()),
                entrypoint: None,
            }),
        );
        let users = python_output(&[("python/_encore_runtime.abi3.so", "/rt/abi3.so")]);
        let edge = python_output(&[
            ("python/_encore_runtime.abi3.so", "/rt/abi3.so"),
            ("python/_encore_runtime_gateway.abi3.so", "/rt/gateway.so"),
        ]);
        let member = |name, output| Member {
            name,
            spec: &py,
            dest: dir.path(),
            output,
        };
        let spec = package(
            &image("python", &["users", "edge"]),
            &[member("users", &users), member("edge", &edge)],
        )
        .unwrap();

        let runtime: Vec<_> = spec.layers[0]
            .files
            .iter()
            .map(|f| (f.path.as_str(), &f.contents))
            .collect();
        assert_eq!(
            runtime,
            [
                ("bin/supervisor", &FileContents::Path(bins().supervisor)),
                (
                    "runtimes/python/_encore_runtime.abi3.so",
                    &FileContents::Path("/rt/abi3.so".into())
                ),
                (
                    "runtimes/python/_encore_runtime_gateway.abi3.so",
                    &FileContents::Path("/rt/gateway.so".into())
                ),
            ]
        );
        // The services' own layers hold none.
        for layer in spec
            .layers
            .iter()
            .filter(|l| l.dest_prefix.starts_with("/app"))
        {
            assert!(layer.files.is_empty(), "{layer:?}");
        }
        for process in &baked(&spec).processes {
            assert_eq!(
                process.env["ENCORE_PYTHON_RUNTIME_DIR"], "/encore/runtimes/python",
                "{}",
                process.id
            );
        }

        // Built with different files, they cannot share one.
        let other = python_output(&[("python/_encore_runtime.abi3.so", "/elsewhere/abi3.so")]);
        let err = package(
            &image("python", &["users", "other"]),
            &[member("users", &users), member("other", &other)],
        )
        .unwrap_err();
        assert!(
            matches!(&err, PackagingError::RuntimeMismatch { path, .. }
                if path == "/encore/runtimes/python/_encore_runtime.abi3.so"),
            "{err}"
        );
    }

    #[test]
    fn services_that_need_different_bases_cannot_share_an_image() {
        let dir = staging(&["svc"]);
        let go_svc = service(go(), ServiceLang::Go, None);
        let ts_svc = service(
            BuildConfig::TypeScript(TsBuild::default()),
            ServiceLang::TypeScript,
            Some(DockerConfig {
                base_image: Some("node:22-slim".into()),
                entrypoint: Some(vec!["node".into(), "x.mjs".into()]),
            }),
        );
        let out = BuildOutput::default();
        let err = package(
            &image("mixed", &["a", "b"]),
            &[
                Member {
                    name: "a",
                    spec: &go_svc,
                    dest: dir.path(),
                    output: &out,
                },
                Member {
                    name: "b",
                    spec: &ts_svc,
                    dest: dir.path(),
                    output: &out,
                },
            ],
        )
        .unwrap_err();
        assert!(matches!(err, PackagingError::BaseMismatch { .. }), "{err}");
        assert!(err.to_string().contains("node:22-slim"), "{err}");
    }

    #[test]
    fn a_service_on_bun_runs_on_a_runtime_image_whatever_node_it_pins() {
        // Node 20, which no runtime image has: a service on Node would get
        // Node's own image, one on Bun needs no Node.
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".nvmrc"), "20\n").unwrap();
        let ts = |bun: bool, base_image: Option<&str>| ServiceBuild {
            bun,
            root_dir: root.path().to_path_buf(),
            docker: base_image.map(|image| DockerConfig {
                base_image: Some(image.to_string()),
                entrypoint: None,
            }),
            ..service(
                BuildConfig::TypeScript(TsBuild::default()),
                ServiceLang::TypeScript,
                None,
            )
        };
        assert_eq!(resolve_base_image(&ts(true, None)), default_runtime_image());
        assert_eq!(resolve_base_image(&ts(false, None)), "node:20-trixie-slim");
        // A base image of its own is the service's to give Bun.
        assert_eq!(
            resolve_base_image(&ts(true, Some("oven/bun:1"))),
            "oven/bun:1"
        );

        // On Bun, it shares an image with any other service.
        let py = tempfile::tempdir().unwrap();
        std::fs::write(py.path().join(".python-version"), "3.15\n").unwrap();
        let api = rooted(ServiceLang::Python, py.path());
        let web = ts(true, None);
        let bases = grouping_bases([("web", &web), ("api", &api)]);
        let want = runtime_image::image(runtime_image::default_node(), "3.15");
        assert!(bases.iter().all(|(_, base)| *base == want), "{bases:?}");
    }

    #[test]
    fn staged_entrypoint_scripts_are_executable_but_arguments_are_not() {
        let dir = staging(&["scripts/start.sh", "scripts/data.json"]);
        for program in [
            "/app/scripts/start.sh",
            "./scripts/start.sh",
            "scripts/start.sh",
        ] {
            let output = BuildOutput {
                layers: vec![LayerSpec {
                    kind: LayerKind::Embedded,
                    subpaths: vec!["scripts".to_string()],
                }],
                ..Default::default()
            };
            let svc = service(
                BuildConfig::TypeScript(TsBuild::default()),
                ServiceLang::TypeScript,
                Some(DockerConfig {
                    base_image: Some("alpine:3".into()),
                    entrypoint: Some(vec![program.into(), "/app/scripts/data.json".into()]),
                }),
            );
            let spec = package(
                &image("svc", &["svc"]),
                &[Member {
                    name: "svc",
                    spec: &svc,
                    dest: dir.path(),
                    output: &output,
                }],
            )
            .unwrap();
            let embedded = spec
                .layers
                .iter()
                .find(|l| l.kind == OciKind::Embedded)
                .unwrap();
            assert_eq!(embedded.executable_paths, ["scripts/start.sh"]);
            // Both the program and its argument name the service's own root.
            let command = &baked(&spec).processes[0].command;
            assert_eq!(command[1], "/app/svc/scripts/data.json");
        }
    }

    #[test]
    fn docker_config_overrides_base_and_entrypoint() {
        let dir = staging(&["svc"]);
        let svc = service(
            go(),
            ServiceLang::Go,
            Some(DockerConfig {
                base_image: Some("alpine:3".to_string()),
                entrypoint: Some(vec!["/custom".to_string()]),
            }),
        );
        let out = BuildOutput::default();
        let spec = package(
            &image("svc", &["svc"]),
            &[Member {
                name: "svc",
                spec: &svc,
                dest: dir.path(),
                output: &out,
            }],
        )
        .unwrap();
        assert_eq!(spec.base, "alpine:3");
        // A path outside `/app` is left alone.
        assert_eq!(baked(&spec).processes[0].command, ["/custom"]);
    }

    /// A service's and its Workers' `args` end the commands Encore derives
    /// for them, and never a `start`, which is the whole command.
    #[test]
    fn args_end_a_derived_start_command_and_not_an_explicit_one() {
        let dir = staging(&["svc", "bin/indexer", "bin/mailer"]);
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let mut indexer = worker("indexer", "./cmd/indexer");
        indexer.args = args(&["--once"]);
        let mut mailer = worker("mailer", "./cmd/mailer");
        mailer.args = args(&["--ignored"]);
        mailer.docker_entrypoint = Some(vec!["/app/bin/mailer".into(), "--smtp".into()]);
        let svc = ServiceBuild {
            args: args(&["serve", "--port=8080"]),
            workers: vec![indexer, mailer],
            ..service(go(), ServiceLang::Go, None)
        };
        let out = BuildOutput {
            workers: [
                ("indexer".to_string(), vec!["/app/bin/indexer".to_string()]),
                ("mailer".to_string(), vec!["/app/bin/mailer".to_string()]),
            ]
            .into(),
            ..Default::default()
        };
        let commands = |spec: &ServiceBuild| {
            let member = Member {
                name: "svc",
                spec,
                dest: dir.path(),
                output: &out,
            };
            let spec = package(&image("svc", &["svc"]), &[member]).unwrap();
            baked(&spec)
                .processes
                .iter()
                .map(|p| (p.id.clone(), p.command.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            commands(&svc),
            [
                (
                    "svc".to_string(),
                    args(&["/app/svc/svc", "serve", "--port=8080"])
                ),
                (
                    "svc.indexer".to_string(),
                    args(&["/app/svc/bin/indexer", "--once"])
                ),
                (
                    "svc.mailer".to_string(),
                    args(&["/app/svc/bin/mailer", "--smtp"])
                ),
            ]
        );

        // A strategy's entry (TypeScript's bundle) takes them too; a `start`
        // does not.
        let ts = BuildOutput {
            entrypoint: Some(args(&["node", "/app/encore.main.mjs"])),
            ..Default::default()
        };
        let resolve = |docker: Option<DockerConfig>| {
            resolve_entrypoint(
                "svc",
                &BuildConfig::TypeScript(TsBuild::default()),
                docker.as_ref(),
                &ts,
                &args(&["--inspect"]),
            )
            .unwrap()
        };
        assert_eq!(resolve(None), ["node", "/app/encore.main.mjs", "--inspect"]);
        let start = DockerConfig {
            base_image: None,
            entrypoint: Some(args(&["node", "dist/server.js"])),
        };
        assert_eq!(resolve(Some(start)), ["node", "dist/server.js"]);
    }

    #[test]
    fn a_build_with_no_known_entrypoint_needs_one() {
        let dir = staging(&["svc"]);
        let svc = service(
            BuildConfig::TypeScript(TsBuild::default()),
            ServiceLang::TypeScript,
            None,
        );
        let out = BuildOutput::default();
        let err = package(
            &image("svc", &["svc"]),
            &[Member {
                name: "svc",
                spec: &svc,
                dest: dir.path(),
                output: &out,
            }],
        )
        .unwrap_err();
        assert!(matches!(err, PackagingError::NoEntrypoint { .. }), "{err}");
    }

    #[test]
    fn opaque_build_still_gets_the_lang_base_image() {
        // A Custom/Script build has an opaque output, but the base image is the
        // language's runtime — so it still resolves from `lang` (here, a
        // `lang: "typescript"` frontend running its framework `build` script).
        let dir = tempfile::tempdir().unwrap();
        let web = ServiceBuild {
            root_dir: dir.path().to_path_buf(),
            ..service(
                BuildConfig::Script(Default::default()),
                ServiceLang::TypeScript,
                None,
            )
        };
        assert_eq!(
            resolve_base_image(&web),
            runtime_image::image(
                runtime_image::default_node(),
                runtime_image::default_python()
            )
        );
    }

    #[test]
    fn bad_platform_is_rejected() {
        let dir = staging(&["svc"]);
        let svc = service(go(), ServiceLang::Go, None);
        let out = BuildOutput::default();
        let err = image_spec(
            ImageInputs {
                infra_config: None,
                image: &image("svc", &["svc"]),
                platform: "linux",
                bins: &bins(),
                labels: BTreeMap::new(),
                app_has_sql: false,
                metrics: &[],
                reqctx_fields: &[],
                app_configs: &[],
                gateways_with_code: &[],
                gateway_cors: &Default::default(),
                gateway_paths: &Default::default(),
                gateway_csrf: &Default::default(),
                worker_subscriptions: &[],
                topics: &[],
            },
            &[Member {
                name: "svc",
                spec: &svc,
                dest: dir.path(),
                output: &out,
            }],
        )
        .unwrap_err();
        assert!(matches!(err, PackagingError::BadPlatform(_)));
    }

    #[test]
    fn missing_declared_layer_is_skipped() {
        // node_modules declared but not present (no external deps).
        let dir = staging(&["encore.main.mjs"]);
        let out = BuildOutput {
            layers: vec![LayerSpec {
                kind: LayerKind::Dependencies,
                subpaths: vec!["node_modules".to_string()],
            }],
            entrypoint: Some(vec!["node".to_string(), "/app/encore.main.mjs".to_string()]),
            env: Vec::new(),
            workers: Default::default(),
            runtimes: Vec::new(),
        };
        let svc = service(
            BuildConfig::TypeScript(TsBuild::default()),
            ServiceLang::TypeScript,
            Some(DockerConfig {
                base_image: Some("node:20-slim".to_string()),
                entrypoint: None,
            }),
        );
        let spec = package(
            &image("web", &["web"]),
            &[Member {
                name: "web",
                spec: &svc,
                dest: dir.path(),
                output: &out,
            }],
        )
        .unwrap();
        // Only the compiled remainder — the empty deps layer is dropped.
        assert!(!spec.layers.iter().any(|l| l.kind == OciKind::Dependencies));
    }

    #[test]
    fn relocation_moves_only_the_strategies_root() {
        assert_eq!(relocate("/app", "/app/svc"), "/app/svc");
        assert_eq!(relocate("/app/bin/x", "/app/svc"), "/app/svc/bin/x");
        assert_eq!(relocate("/application", "/app/svc"), "/application");
        assert_eq!(relocate("node", "/app/svc"), "node");
        assert_eq!(
            relocate_path_list("/app/a:/opt/b:/app", "/app/svc"),
            "/app/svc/a:/opt/b:/app/svc"
        );
    }

    /// A service of `lang` rooted in `root`, with no base image of its own.
    fn rooted(lang: ServiceLang, root: &Path) -> ServiceBuild {
        let build = match lang {
            ServiceLang::Go => go(),
            _ => BuildConfig::TypeScript(TsBuild::default()),
        };
        ServiceBuild {
            root_dir: root.to_path_buf(),
            ..service(build, lang, None)
        }
    }

    fn default_runtime_image() -> String {
        runtime_image::image(
            runtime_image::default_node(),
            runtime_image::default_python(),
        )
    }

    #[test]
    fn every_language_defaults_to_the_default_runtime_image() {
        let root = tempfile::tempdir().unwrap();
        for lang in [
            ServiceLang::Go,
            ServiceLang::Rust,
            ServiceLang::TypeScript,
            ServiceLang::Python,
        ] {
            let svc = rooted(lang, root.path());
            assert_eq!(
                resolve_base_image(&svc),
                default_runtime_image(),
                "{lang:?}"
            );
        }
    }

    #[test]
    fn a_pinned_version_picks_its_runtime_image() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".nvmrc"), "v22.11.0\n").unwrap();
        let web = rooted(ServiceLang::TypeScript, root.path());
        assert_eq!(
            base_choice(&web),
            BaseChoice::Runtime(runtime_image::Needs {
                node: Some("22".into()),
                python: None
            })
        );

        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".python-version"), "3.15t\n").unwrap();
        let api = rooted(ServiceLang::Python, root.path());
        assert_eq!(
            resolve_base_image(&api),
            runtime_image::image(runtime_image::default_node(), "3.15t")
        );
        assert_eq!(image_python(&api).as_deref(), Some("3.15t"));
    }

    #[test]
    fn a_version_no_runtime_image_has_keeps_its_languages_image() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".nvmrc"), "v20.11.0\n").unwrap();
        let web = rooted(ServiceLang::TypeScript, root.path());
        assert_eq!(resolve_base_image(&web), "node:20-trixie-slim");

        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".python-version"), "3.12.1\n").unwrap();
        let api = rooted(ServiceLang::Python, root.path());
        assert_eq!(resolve_base_image(&api), "python:3.12-slim");

        // Free-threaded 3.13 has no SDK runtime: it runs with the GIL.
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".python-version"), "3.13t\n").unwrap();
        let api = rooted(ServiceLang::Python, root.path());
        assert_eq!(resolve_base_image(&api), "python:3.13-slim");
    }

    #[test]
    fn a_base_image_of_a_services_own_is_kept_and_its_python_is_its_own() {
        let root = tempfile::tempdir().unwrap();
        let api = ServiceBuild {
            docker: Some(DockerConfig {
                base_image: Some("python:3.12-alpine".into()),
                entrypoint: None,
            }),
            ..rooted(ServiceLang::Python, root.path())
        };
        assert_eq!(resolve_base_image(&api), "python:3.12-alpine");
        // Unpinned on a base of its own: the wheels are the host's.
        assert_eq!(image_python(&api), None);

        // A runtime image of its own, as root: its tag says its Python, which
        // the wheels are for, whatever the service pins.
        std::fs::write(root.path().join(".python-version"), "3.13\n").unwrap();
        let api = ServiceBuild {
            docker: Some(DockerConfig {
                base_image: Some("encoredotdev/runtime:node24-python3.15t-root".into()),
                entrypoint: None,
            }),
            ..rooted(ServiceLang::Python, root.path())
        };
        assert_eq!(
            resolve_base_image(&api),
            "encoredotdev/runtime:node24-python3.15t-root"
        );
        assert_eq!(image_python(&api).as_deref(), Some("3.15t"));
    }

    #[test]
    fn services_of_every_language_share_an_image_when_grouped() {
        let (ts, py, go) = (
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        );
        std::fs::write(ts.path().join(".nvmrc"), "26\n").unwrap();
        std::fs::write(py.path().join(".python-version"), "3.14t\n").unwrap();
        let (web, api, worker) = (
            rooted(ServiceLang::TypeScript, ts.path()),
            rooted(ServiceLang::Python, py.path()),
            rooted(ServiceLang::Go, go.path()),
        );
        let bases = grouping_bases([("web", &web), ("api", &api), ("worker", &worker)]);
        let want = runtime_image::image("26", "3.14t");
        assert!(bases.iter().all(|(_, base)| *base == want), "{bases:?}");

        // Packaged together, they agree on that image.
        let base =
            shared_base_image("all", [("web", &web), ("api", &api), ("worker", &worker)]).unwrap();
        assert_eq!(base, want);
    }

    #[test]
    fn node_version_detected_from_nvmrc() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".nvmrc"), "v20.11.0\n").unwrap();
        assert_eq!(detect_node_major(root.path()), Some("20".to_string()));
    }

    #[test]
    fn python_version_detected_from_python_version_file() {
        for (pin, want) in [
            ("3.12.1", "3.12"),
            ("3.14t", "3.14t"),
            ("3.14.2t", "3.14t"),
            ("cpython-3.15+freethreaded", "3.15t"),
            ("# comment\n3.13", "3.13"),
        ] {
            let root = tempfile::tempdir().unwrap();
            std::fs::write(root.path().join(".python-version"), format!("{pin}\n")).unwrap();
            assert_eq!(detect_python(root.path()).as_deref(), Some(want), "{pin}");
        }
    }

    #[test]
    fn helpers_parse_versions() {
        assert_eq!(first_digits(">=20.1"), Some("20".to_string()));
        assert_eq!(major_minor(">= 3.12.4"), Some("3.12".to_string()));
        assert_eq!(major_minor("nope"), None);
    }
}
