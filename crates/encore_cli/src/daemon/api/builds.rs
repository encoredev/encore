//! `Builds`: what is made from an app's source rather than run from it.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use connectrpc::{
    ConnectError, RequestContext, Response, ServiceRequest, ServiceResult, ServiceStream,
};
use encore_daemon_api as v3;
use v3::__buffa::oneof::build_request::Output;

use super::{Api, down, relay, up};
use crate::daemon::pb;
use crate::daemon::{app_environment, app_registry, build, check, clients, infra, openapi};

/// The app's settings, read for a request about the app at `app_root`.
fn settings(
    app_root: &std::path::Path,
) -> Result<encore_lib::settings::ResolvedSettings, ConnectError> {
    encore_lib::settings::ResolvedSettings::for_app(app_root)
        .map_err(|e| ConnectError::internal(format!("load app config: {e}")))
}

/// The services `requested` selects, under the app's `[svcset-aliases]`:
/// every one when it is empty.
fn service_set(
    config: &encore_lib::settings::ResolvedSettings,
    requested: &str,
) -> Result<encore_lib::svcset::Expr, ConnectError> {
    let requested = if requested.is_empty() {
        "all()"
    } else {
        requested
    };
    config
        .parse_service_set(requested)
        .map_err(|e| ConnectError::invalid_argument(e.to_string()))
}

#[allow(refining_impl_trait)]
impl v3::Builds for Api {
    async fn build(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::BuildRequest>,
    ) -> ServiceResult<ServiceStream<v3::BuildEvent>> {
        let request = request.to_owned_message();
        let target = self.target(&request.workspace)?;
        // Note the app as used, best-effort (as `run`). It is built from its
        // root as its parse names it: canonical, so that its services'
        // directories are under it. The client's may be another name for
        // it, such as Windows' 8.3 one.
        let app_root = app_registry::track(&target.app_root).app_root;
        // An explicit `--services` expression wins; otherwise every service is
        // built — unlike `run`, a build does not use the eager-start
        // `run.default-services` setting. The client validates an explicit
        // expression too; this is the authoritative check.
        let config = settings(&app_root)?;
        let service_set = service_set(&config, &request.services)?;
        // The integrations to compile in: as requested, else as the app's
        // settings say (all of them, by default).
        let integrations = if request.integrations.is_empty() {
            config
                .build_include()
                .map_err(|e| ConnectError::invalid_argument(e.to_string()))?
        } else {
            encore_lib::settings::parse_integrations(&request.integrations)
                .map_err(|e| ConnectError::invalid_argument(format!("invalid --include: {e}")))?
        };
        // `dist` makes a binary for this machine, so it defaults to the host
        // platform; an image (oci, docker) defaults to Linux.
        let is_dist = matches!(request.output, Some(Output::Dist(_)) | None);
        let platform = match request.platform.as_str() {
            "" if is_dist => build::host_platform(),
            "" => build::default_platform(),
            platform => platform.to_string(),
        };
        let dir = |dir: &str| (!dir.is_empty()).then(|| PathBuf::from(dir));
        let native = request.native;
        let target = match request.output {
            Some(Output::Dist(dist)) => build::OutputTarget::Dist {
                output_dir: dir(&dist.output_dir),
            },
            Some(Output::Oci(oci)) => build::OutputTarget::Oci {
                output_dir: dir(&oci.output_dir),
                tag: (!oci.tag.is_empty()).then(|| oci.tag.clone()),
                native,
            },
            Some(Output::Docker(docker)) => build::OutputTarget::Docker {
                tag: docker.tag.clone(),
                push: docker.push,
                infra_config: dir(&docker.infra_config),
                native,
            },
            None => build::OutputTarget::Dist { output_dir: None },
        };
        // Built in the client's environment, not the daemon's: the build
        // finds and configures its whole toolchain through it.
        let env = build::BuildEnv::new(app_environment(&app_root, &request.environ));
        // A build touches no infrastructure: it parses the app and runs the
        // services' build commands, collecting artifacts (or images).
        let building = build::start(
            build::StartParams {
                workspaces: self.daemon.workspaces.clone(),
                metadata_out: dir(&request.metadata_out),
                frontends: build::FrontendsParams {
                    out: dir(&request.frontends_out),
                    names: request.frontends.clone(),
                    none: request.no_frontends,
                },
                build_env: dir(&request.build_env),
                gateway_urls: build::GatewayUrls {
                    template: (!request.gateway_url_template.is_empty())
                        .then(|| request.gateway_url_template.clone()),
                    overrides: request
                        .gateway_urls
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect(),
                },
                app_root,
                service_set,
                target,
                platform,
                build_config: request.build_config,
                group_by_base_image: request.group_by_base_image,
                integrations,
                concurrency: request.concurrency as usize,
                color: request.color,
                env,
            },
            self.daemon.shutdown.clone(),
        );
        Ok(Response::stream(relay(building, |message| {
            Some(up(&message))
        })))
    }

    async fn check(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::CheckRequest>,
    ) -> ServiceResult<ServiceStream<v3::CheckEvent>> {
        let request = request.to_owned_message();
        let target = self.target(&request.workspace)?;
        let app_root = target.app_root;
        let commands: Vec<pb::SpecCommand> = request.commands.iter().map(down).collect();
        // A bad spec fails before any time is spent building the app. The CLI
        // validates too; this is the authoritative check. No commands at all
        // is allowed: a spec-less `encore check` asks whether the app boots.
        for (i, command) in commands.iter().enumerate() {
            match &command.cmd {
                Some(pb::spec_command::Cmd::Curl(curl)) if !curl.path.starts_with('/') => {
                    return Err(ConnectError::invalid_argument(format!(
                        "command {}: curl path {:?} must be relative (start with '/')",
                        i + 1,
                        curl.path
                    )));
                }
                Some(pb::spec_command::Cmd::Curl(curl)) => {
                    match &curl.target {
                        Some(
                            pb::curl_command::Target::Gateway(name)
                            | pb::curl_command::Target::Service(name),
                        ) if !name.is_empty()
                            && !name.contains('/')
                            && !name.chars().any(char::is_whitespace) => {}
                        Some(pb::curl_command::Target::Gateway(name)) => {
                            return Err(ConnectError::invalid_argument(format!(
                                "command {}: invalid gateway target {:?}",
                                i + 1,
                                name
                            )));
                        }
                        Some(pb::curl_command::Target::Service(name)) => {
                            return Err(ConnectError::invalid_argument(format!(
                                "command {}: invalid service target {:?}",
                                i + 1,
                                name
                            )));
                        }
                        None => {
                            return Err(ConnectError::invalid_argument(format!(
                                "command {}: curl must specify a gateway or service target",
                                i + 1
                            )));
                        }
                    }
                    if crate::daemon::check::starts_another_transfer(&curl.args) {
                        return Err(ConnectError::invalid_argument(format!(
                            "command {}: curl `--next` is not supported (each command makes one request)",
                            i + 1
                        )));
                    }
                }
                None => {
                    return Err(ConnectError::invalid_argument(format!(
                        "command {}: unsupported command (only curl is supported)",
                        i + 1
                    )));
                }
            }
        }

        // Note the app as used, best-effort (as `run`). The check boots it
        // from its root as a run does, and as its parse names it: canonical,
        // so that its services' directories are under it. The client's may
        // be another name for it, such as Windows' 8.3 one.
        let app_root = app_registry::track(&app_root).app_root;
        // The app's settings, read as `run` reads them. A check has no
        // `--services`: it boots the app's default service set, what a
        // flagless `encore run` would start.
        let config = settings(&app_root)?;
        let service_set = config
            .service_set("")
            .map_err(|e| ConnectError::invalid_argument(e.to_string()))?;
        let driver = config
            .postgres_driver()
            .map_err(|e| ConnectError::invalid_argument(format!("postgres driver config: {e}")))?;
        let redis_max_memory = config
            .redis_max_memory()
            .map_err(|e| ConnectError::invalid_argument(e.to_string()))?;
        let clickhouse = config
            .clickhouse_driver()
            .map_err(|e| ConnectError::invalid_argument(e.to_string()))?;
        let infra = infra::InfraManager::from_config(&driver)
            .with_redis_max_memory(redis_max_memory)
            .with_clickhouse_driver(clickhouse);
        let resource_bindings = Arc::new(
            config
                .resource_bindings()
                .map_err(|e| ConnectError::invalid_argument(format!("resource config: {e}")))?,
        );
        // What the instance's processes (and curl) start from: the client's
        // environment, over what the app's `.env` files set for each.
        let env = Arc::new(app_environment(&app_root, &request.environ));
        let ready_timeout = (request.ready_timeout_seconds > 0)
            .then(|| Duration::from_secs(request.ready_timeout_seconds as u64));

        // The instance does not listen where the app is configured to: the
        // check plans OS-assigned loopback ports, so that it never collides
        // with an `encore run` of the app.
        let checking = check::start(check::CheckParams {
            workspaces: self.daemon.workspaces.clone(),
            infra,
            app_root,
            secrets: Arc::clone(&self.daemon.secrets),
            service_set,
            color: request.color,
            resource_bindings,
            env: Some(env),
            commands,
            ready_timeout,
            shutdown: self.daemon.shutdown.clone(),
        });
        Ok(Response::stream(relay(checking, |message| {
            Some(up(&message))
        })))
    }

    async fn gen_clients(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::GenClientsRequest>,
    ) -> ServiceResult<ServiceStream<v3::CommandEvent>> {
        let generating = self.generate_clients(request.to_owned_message())?;
        Ok(Response::stream(relay(generating, |message| {
            Some(up(&message))
        })))
    }

    async fn gen_open_api(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::GenOpenApiRequest>,
    ) -> ServiceResult<ServiceStream<v3::CommandEvent>> {
        let writing = self.generate_openapi(request.to_owned_message())?;
        Ok(Response::stream(relay(writing, |message| {
            Some(up(&message))
        })))
    }
}

impl Api {
    pub(crate) fn generate_clients(
        &self,
        request: v3::GenClientsRequest,
    ) -> Result<clients::GenClientsStream, ConnectError> {
        let target = self.target(&request.workspace)?;
        // Note the app as used, best-effort (as `run`). Its consumers' SDK
        // is aligned from its root as its parse names it: canonical, so that
        // their directories are under it. The client's may be another name
        // for it, such as Windows' 8.3 one.
        let app_root = app_registry::track(&target.app_root).app_root;
        // The selection names the *consumers* whose clients are regenerated.
        let service_set = service_set(&settings(&app_root)?, &request.services)?;
        // The caller's environment, for installing packages when aligning the
        // SDK.
        let env = app_environment(&app_root, &request.environ);
        Ok(clients::start(
            self.daemon.workspaces.clone(),
            app_root,
            service_set,
            request.color,
            env,
        ))
    }

    /// Writes an OpenAPI document of the app's HTTP APIs: for
    /// `Builds.GenOpenApi` and the MCP tool `gen_openapi`.
    pub(crate) fn generate_openapi(
        &self,
        request: v3::GenOpenApiRequest,
    ) -> Result<clients::CommandStream, ConnectError> {
        let target = self.target(&request.workspace)?;
        // Note the app as used, best-effort (as `run`), and describe it from
        // its root as its parse names it.
        let app_root = app_registry::track(&target.app_root).app_root;
        let service_set = service_set(&settings(&app_root)?, &request.services)?;
        let gateway = Some(request.gateway).filter(|g| !g.is_empty());
        Ok(openapi::start(
            self.daemon.workspaces.clone(),
            openapi::Params {
                app_root,
                service_set,
                gateway,
                yaml: request.yaml,
                color: request.color,
            },
        ))
    }
}
