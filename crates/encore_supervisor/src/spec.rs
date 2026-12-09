//! Reading the process list an image was built with, and checking it makes
//! sense before anything is started.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use encore_runtimecfg::pb;
use pb::process::Role;
use prost::Message;

/// Where `encore build` puts the spec in an image.
pub const SPEC_PATH: &str = "/encore/container.pb";

/// Overrides [`SPEC_PATH`], for running the supervisor outside an image.
pub const SPEC_PATH_ENV: &str = "ENCORE_CONTAINER_SPEC_PATH";

/// The spec version this supervisor reads.
pub const VERSION: u32 = 1;

#[derive(Debug, thiserror::Error)]
pub enum SpecError {
    #[error("failed to read container spec {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("decoding container spec {path} failed: {source}")]
    Decode {
        path: PathBuf,
        source: prost::DecodeError,
    },
    #[error(
        "the container spec has version {0}, but this supervisor reads version {VERSION}; \
         rebuild the image with a matching Encore release"
    )]
    Version(u32),
    #[error("process #{0} has no id")]
    NoId(usize),
    #[error("two processes have the id {0:?}")]
    DuplicateId(String),
    #[error("process {0:?} has no command")]
    NoCommand(String),
    #[error("process {0:?} has an unknown role ({1})")]
    UnknownRole(String, i32),
    #[error("process {0:?} runs after {1:?}, which is not a process in this image")]
    UnknownAfter(String, String),
    #[error(
        "process {0:?} is a sidecar, which has no address to probe, but sets a readiness probe"
    )]
    SidecarProbe(String),
    #[error("processes {0:?} and {1:?} are both the infra proxy; an image has at most one")]
    TwoInfraProxies(String, String),
    #[error("worker process {0:?} is missing its service or worker name")]
    WorkerUnnamed(String),
    #[error("worker process {0:?} for {1:?} must have id \"{1}\"")]
    WorkerId(String, String),
    #[error("process {0:?} is a worker, which has no address to probe, but sets a readiness probe")]
    WorkerProbe(String),
}

/// Where to read the spec from: [`SPEC_PATH_ENV`] if set, else [`SPEC_PATH`].
pub fn path_from_env() -> PathBuf {
    std::env::var_os(SPEC_PATH_ENV)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(SPEC_PATH))
}

/// Read, decode and [`validate`] the spec at `path`.
pub fn load(path: &Path) -> Result<pb::ContainerSpec, SpecError> {
    let bytes = std::fs::read(path).map_err(|source| SpecError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    let spec = pb::ContainerSpec::decode(bytes.as_slice()).map_err(|source| SpecError::Decode {
        path: path.to_path_buf(),
        source,
    })?;
    validate(&spec)?;
    Ok(spec)
}

/// Gives each gateway the runtime config gives no CORS policy the one the
/// image declares for it, as its `encore.gateway.json` says: a self-hosted
/// gateway is served as the app declares it, unless its infra config says
/// otherwise. Even then it allows and exposes the headers the image's
/// policy does, its endpoints' among them, which it would not work without.
///
/// Either way it allows credentials from every origin the runtime config
/// gives each frontend the image's policy allows (parser ADR 0020): the
/// grant is the app's, the origins the environment's. A gateway whose CORS
/// the app turns off is served with it off, whatever the runtime config
/// says: the app's services answer CORS themselves.
pub fn fill_gateway_cors(spec: &pb::ContainerSpec, runtime: &mut pb::RuntimeConfig) {
    let Some(resources) = runtime
        .infra
        .as_mut()
        .and_then(|infra| infra.resources.as_mut())
    else {
        return;
    };
    let frontends: BTreeMap<String, Vec<String>> = resources
        .frontends
        .iter()
        .map(|f| (f.encore_name.clone(), f.origins.clone()))
        .collect();
    for gateway in &mut resources.gateways {
        let Some(declared) = spec.gateway_cors.get(&gateway.encore_name) else {
            continue;
        };
        let policy = declared.cors.clone().unwrap_or_default();
        if policy.disabled {
            if gateway.cors.as_ref().is_some_and(|own| !own.disabled) {
                tracing::warn!(
                    gateway = %gateway.encore_name,
                    "the runtime config gives the gateway a CORS policy, but the app turns its \
                     CORS off: it is served with CORS off"
                );
            }
            gateway.cors = Some(pb::gateway::Cors {
                disabled: true,
                ..Default::default()
            });
            continue;
        }
        let cors = match &mut gateway.cors {
            None => gateway.cors.insert(policy),
            Some(own) => {
                add_headers(
                    &mut own.extra_allowed_headers,
                    &policy.extra_allowed_headers,
                );
                add_headers(
                    &mut own.extra_exposed_headers,
                    &policy.extra_exposed_headers,
                );
                own
            }
        };
        for name in &declared.allow_frontends {
            let Some(origins) = frontends.get(name) else {
                tracing::warn!(
                    gateway = %gateway.encore_name,
                    frontend = %name,
                    "the gateway's CORS allows a frontend the runtime config gives no origins: \
                     no origin of it is allowed credentials"
                );
                continue;
            };
            // The catch-all is no origin a browser sends.
            for origin in origins.iter().filter(|o| o.trim() != "*") {
                let listed = cors.credentialed_origins_mut();
                if !listed.contains(origin) {
                    listed.push(origin.clone());
                }
            }
        }
    }
}

/// Gives each gateway the runtime config gives no paths policy the one the
/// image declares for it, as its `encore.gateway.json` says: a self-hosted
/// gateway is served as the app declares it, unless its infra config says
/// otherwise.
pub fn fill_gateway_paths(spec: &pb::ContainerSpec, runtime: &mut pb::RuntimeConfig) {
    let Some(resources) = runtime
        .infra
        .as_mut()
        .and_then(|infra| infra.resources.as_mut())
    else {
        return;
    };
    for gateway in &mut resources.gateways {
        let Some(declared) = spec.gateway_paths.get(&gateway.encore_name) else {
            continue;
        };
        let paths = gateway.paths.get_or_insert_default();
        if paths.encoded_slashes == pb::gateway::paths::Action::Unspecified as i32 {
            paths.encoded_slashes = declared.encoded_slashes;
        }
        if paths.duplicate_slashes == pb::gateway::paths::Action::Unspecified as i32 {
            paths.duplicate_slashes = declared.duplicate_slashes;
        }
    }
}

/// Gives each gateway the runtime config gives no CSRF check the one the
/// image declares for it, as its `encore.gateway.json` says (gateway ADR
/// 0010): a self-hosted gateway is served as the app declares it, unless its
/// infra config says otherwise.
pub fn fill_gateway_csrf(spec: &pb::ContainerSpec, runtime: &mut pb::RuntimeConfig) {
    let Some(resources) = runtime
        .infra
        .as_mut()
        .and_then(|infra| infra.resources.as_mut())
    else {
        return;
    };
    for gateway in &mut resources.gateways {
        if gateway.csrf.is_none() {
            gateway.csrf = spec.gateway_csrf.get(&gateway.encore_name).cloned();
        }
    }
}

/// Adds to `headers` those of `more` it doesn't have, in any case.
fn add_headers(headers: &mut Vec<String>, more: &[String]) {
    for header in more {
        if !headers.iter().any(|h| h.eq_ignore_ascii_case(header)) {
            headers.push(header.clone());
        }
    }
}

/// Check that the spec is one this supervisor can run.
///
/// A spec may list no processes: it is the stock gateway image's, whose
/// supervisor serves the container's edge and runs nothing else. A gateway
/// process is passed over, as the supervisor serves the edge itself (build
/// ADR 0007).
pub fn validate(spec: &pb::ContainerSpec) -> Result<(), SpecError> {
    if spec.version != VERSION {
        return Err(SpecError::Version(spec.version));
    }

    let mut ids = BTreeSet::new();
    let mut infra_proxy: Option<&str> = None;
    for (index, process) in spec.processes.iter().enumerate() {
        let id = process.id.as_str();
        if id.is_empty() {
            return Err(SpecError::NoId(index));
        }
        if !ids.insert(id) {
            return Err(SpecError::DuplicateId(id.to_string()));
        }
        if process
            .command
            .first()
            .is_none_or(|program| program.is_empty())
        {
            return Err(SpecError::NoCommand(id.to_string()));
        }

        match role(process)? {
            Role::Service | Role::GatewayProgram | Role::Gateway => {}
            Role::Worker => {
                if process.service.is_empty() || process.worker.is_empty() {
                    return Err(SpecError::WorkerUnnamed(id.to_string()));
                }
                let want = worker_id(&process.service, &process.worker);
                if id != want {
                    return Err(SpecError::WorkerId(id.to_string(), want));
                }
                if process.readiness.is_some() {
                    return Err(SpecError::WorkerProbe(id.to_string()));
                }
            }
            Role::Unspecified => {
                if process.readiness.is_some() {
                    return Err(SpecError::SidecarProbe(id.to_string()));
                }
            }
            Role::InfraProxy => {
                if let Some(first) = infra_proxy {
                    return Err(SpecError::TwoInfraProxies(
                        first.to_string(),
                        id.to_string(),
                    ));
                }
                infra_proxy = Some(id);
            }
        }
    }

    for process in &spec.processes {
        if let Some(missing) = process.after.iter().find(|a| !ids.contains(a.as_str())) {
            return Err(SpecError::UnknownAfter(process.id.clone(), missing.clone()));
        }
    }
    Ok(())
}

/// A process's role, refusing values this supervisor does not know.
pub fn role(process: &pb::Process) -> Result<Role, SpecError> {
    Role::try_from(process.role)
        .map_err(|_| SpecError::UnknownRole(process.id.clone(), process.role))
}

/// The service a process serves: its id, if it is a service.
pub fn service(process: &pb::Process) -> Option<&str> {
    (process.role == Role::Service as i32).then_some(process.id.as_str())
}

/// The gateway a process serves: its id, the name of the service hosting
/// the gateway, if it is a gateway program.
pub fn gateway_program(process: &pb::Process) -> Option<&str> {
    (process.role == Role::GatewayProgram as i32).then_some(process.id.as_str())
}

/// The service in the runtime config's `hosted_services` that a process
/// runs for: a service's, or the service hosting a gateway program's
/// gateway. A process with one runs only where its service is hosted.
pub fn hosted_service(process: &pb::Process) -> Option<&str> {
    service(process).or_else(|| gateway_program(process))
}

/// The Worker a process runs: its id, `<service>.<worker>`, which the runtime
/// config's `hosted_workers` lists it by, if it is a worker.
pub fn worker(process: &pb::Process) -> Option<&str> {
    (process.role == Role::Worker as i32).then_some(process.id.as_str())
}

/// The service a process is of: a service's, a gateway program's, or the
/// service whose Worker it runs.
pub fn service_of(process: &pb::Process) -> Option<&str> {
    hosted_service(process).or_else(|| worker(process).map(|_| process.service.as_str()))
}

/// A Worker's id: `<service>.<worker>`.
pub fn worker_id(service: &str, worker: &str) -> String {
    format!("{service}.{worker}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service(id: &str) -> pb::Process {
        pb::Process {
            id: id.into(),
            command: vec![format!("/app/{id}/{id}")],
            role: Role::Service as i32,
            ..Default::default()
        }
    }

    fn sidecar(id: &str) -> pb::Process {
        pb::Process {
            id: id.into(),
            command: vec!["/bin/sh".into()],
            ..Default::default()
        }
    }

    fn gateway(id: &str) -> pb::Process {
        pb::Process {
            id: id.into(),
            command: vec!["/encore/bin/gateway".into()],
            role: Role::Gateway as i32,
            ..Default::default()
        }
    }

    fn program(id: &str) -> pb::Process {
        pb::Process {
            role: Role::GatewayProgram as i32,
            ..service(id)
        }
    }

    /// A gateway the infra config gives no CORS policy gets the image's; one
    /// it gives a policy keeps it, with the image's headers added.
    #[test]
    fn a_gateway_without_a_cors_policy_gets_the_one_the_image_declares() {
        let declared = pb::gateway::Cors {
            extra_allowed_headers: vec!["x-api-key".into()],
            extra_exposed_headers: vec!["x-total-count".into()],
            ..Default::default()
        };
        let mut spec = bare(Vec::new());
        let image = pb::DeclaredGatewayCors {
            cors: Some(declared.clone()),
            allow_frontends: Vec::new(),
        };
        spec.gateway_cors = [
            ("api".to_string(), image.clone()),
            ("admin".to_string(), image),
        ]
        .into();
        let own = pb::gateway::Cors {
            debug: true,
            extra_allowed_headers: vec!["X-Api-Key".into(), "x-admin".into()],
            ..Default::default()
        };
        let gateway = |name: &str, cors: Option<pb::gateway::Cors>| pb::Gateway {
            encore_name: name.into(),
            cors,
            ..Default::default()
        };
        let mut runtime = pb::RuntimeConfig {
            infra: Some(pb::Infrastructure {
                resources: Some(pb::infrastructure::Resources {
                    gateways: vec![
                        gateway("api", None),
                        gateway("admin", Some(own.clone())),
                        gateway("other", None),
                    ],
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        fill_gateway_cors(&spec, &mut runtime);
        let gateways = runtime.infra.unwrap().resources.unwrap().gateways;
        assert_eq!(gateways[0].cors, Some(declared));
        assert_eq!(
            gateways[1].cors,
            Some(pb::gateway::Cors {
                extra_exposed_headers: vec!["x-total-count".into()],
                ..own
            }),
            "the infra config's wins, with the image's headers"
        );
        assert_eq!(gateways[2].cors, None);
    }

    /// The frontends a gateway's policy allows are expanded to every origin
    /// the runtime config gives each, patterns included, the catch-all not:
    /// for the image's policy, and for one the runtime config gives.
    #[test]
    fn a_gateway_allows_credentials_from_its_frontends_origins() {
        let mut spec = bare(Vec::new());
        let declared = |frontends: &[&str]| pb::DeclaredGatewayCors {
            cors: Some(pb::gateway::Cors {
                allowed_origins_with_credentials: pb::credentialed(["https://partner.example"]),
                ..Default::default()
            }),
            allow_frontends: frontends.iter().map(|f| f.to_string()).collect(),
        };
        spec.gateway_cors = [
            ("api".to_string(), declared(&["web", "admin", "gone"])),
            ("own".to_string(), declared(&["web"])),
            ("none".to_string(), declared(&[])),
        ]
        .into();
        let gateway = |name: &str, cors: Option<pb::gateway::Cors>| pb::Gateway {
            encore_name: name.into(),
            cors,
            ..Default::default()
        };
        let frontend = |name: &str, origins: &[&str]| pb::Frontend {
            encore_name: name.into(),
            origins: origins.iter().map(|o| o.to_string()).collect(),
            ..Default::default()
        };
        let own = pb::gateway::Cors {
            allowed_origins_with_credentials: pb::credentialed(["https://ops.example"]),
            ..Default::default()
        };
        let mut runtime = pb::RuntimeConfig {
            infra: Some(pb::Infrastructure {
                resources: Some(pb::infrastructure::Resources {
                    gateways: vec![
                        gateway("api", None),
                        gateway("own", Some(own)),
                        gateway("none", None),
                    ],
                    frontends: vec![
                        frontend(
                            "web",
                            &["https://example.com", "https://*.example.com", "*"],
                        ),
                        frontend("admin", &["https://admin.example.com"]),
                    ],
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        fill_gateway_cors(&spec, &mut runtime);
        let gateways = runtime.infra.unwrap().resources.unwrap().gateways;
        let with = |i: usize| {
            gateways[i]
                .cors
                .clone()
                .unwrap()
                .credentialed_origins()
                .to_vec()
        };
        assert_eq!(
            with(0),
            [
                "https://partner.example",
                "https://example.com",
                "https://*.example.com",
                "https://admin.example.com",
            ],
            "a frontend the runtime config does not give is left out"
        );
        assert_eq!(
            with(1),
            [
                "https://ops.example",
                "https://example.com",
                "https://*.example.com"
            ],
            "the infra config's origins, and the app's frontends'"
        );
        assert_eq!(with(2), ["https://partner.example"]);
    }

    /// A gateway whose CORS the app turns off is served with it off, though
    /// the runtime config gives it a policy.
    #[test]
    fn a_gateway_whose_cors_the_app_turns_off_is_served_with_it_off() {
        let mut spec = bare(Vec::new());
        let off = pb::gateway::Cors {
            disabled: true,
            ..Default::default()
        };
        spec.gateway_cors = [(
            "api".to_string(),
            pb::DeclaredGatewayCors {
                cors: Some(off.clone()),
                allow_frontends: Vec::new(),
            },
        )]
        .into();
        for own in [
            None,
            Some(pb::gateway::Cors {
                debug: true,
                ..Default::default()
            }),
        ] {
            let mut runtime = pb::RuntimeConfig {
                infra: Some(pb::Infrastructure {
                    resources: Some(pb::infrastructure::Resources {
                        gateways: vec![pb::Gateway {
                            encore_name: "api".into(),
                            cors: own,
                            ..Default::default()
                        }],
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            };
            fill_gateway_cors(&spec, &mut runtime);
            let gateways = runtime.infra.unwrap().resources.unwrap().gateways;
            assert_eq!(gateways[0].cors, Some(off.clone()));
        }
    }

    /// A spec of exactly `processes`.
    fn bare(processes: Vec<pb::Process>) -> pb::ContainerSpec {
        pb::ContainerSpec {
            version: VERSION,
            processes,
            listen: None,
            metrics: Vec::new(),
            reqctx_fields: Vec::new(),
            app_configs: Vec::new(),
            gateways_with_code: Vec::new(),
            gateway_cors: Default::default(),
            gateway_paths: Default::default(),
            gateway_csrf: Default::default(),
            worker_subscriptions: Vec::new(),
            topics: Vec::new(),
        }
    }

    #[test]
    fn fills_gateway_csrf_when_runtime_omits_it_and_keeps_overrides() {
        let declared = pb::gateway::Csrf {
            disabled: false,
            trusted_origins: vec!["https://www.example.com".into()],
            insecure_bypass_patterns: vec!["/auth/saml/acs".into()],
        };
        let off = pb::gateway::Csrf {
            disabled: true,
            ..Default::default()
        };
        let mut spec = bare(vec![]);
        spec.gateway_csrf = [
            ("api".to_string(), declared.clone()),
            ("admin".to_string(), declared.clone()),
        ]
        .into_iter()
        .collect();
        let gateway = |name: &str, csrf: Option<pb::gateway::Csrf>| pb::Gateway {
            encore_name: name.into(),
            csrf,
            ..Default::default()
        };
        let mut runtime = pb::RuntimeConfig {
            infra: Some(pb::Infrastructure {
                resources: Some(pb::infrastructure::Resources {
                    gateways: vec![
                        gateway("api", None),
                        gateway("admin", Some(off.clone())),
                        gateway("web", None),
                    ],
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        fill_gateway_csrf(&spec, &mut runtime);
        let gateways = &runtime.infra.unwrap().resources.unwrap().gateways;
        assert_eq!(gateways[0].csrf, Some(declared));
        assert_eq!(gateways[1].csrf, Some(off));
        assert_eq!(gateways[2].csrf, None);
    }

    #[test]
    fn fills_gateway_paths_when_runtime_omits_them_and_keeps_overrides() {
        use pb::gateway::paths::Action;

        let mut spec = spec(vec![]);
        spec.gateway_paths = [(
            "api".to_string(),
            pb::gateway::Paths {
                encoded_slashes: Action::Normalize as i32,
                duplicate_slashes: Action::Normalize as i32,
            },
        )]
        .into_iter()
        .collect();

        // Runtime config omits paths -> filled from image spec.
        let mut runtime = pb::RuntimeConfig {
            infra: Some(pb::Infrastructure {
                resources: Some(pb::infrastructure::Resources {
                    gateways: vec![pb::Gateway {
                        encore_name: "api".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        fill_gateway_paths(&spec, &mut runtime);
        assert_eq!(
            runtime.infra.unwrap().resources.unwrap().gateways[0].paths,
            Some(pb::gateway::Paths {
                encoded_slashes: Action::Normalize as i32,
                duplicate_slashes: Action::Normalize as i32,
            })
        );

        // Runtime config explicitly overrides encoded_slashes to Reject -> kept,
        // while unspecified duplicate_slashes falls back to image spec.
        let mut runtime = pb::RuntimeConfig {
            infra: Some(pb::Infrastructure {
                resources: Some(pb::infrastructure::Resources {
                    gateways: vec![pb::Gateway {
                        encore_name: "api".into(),
                        paths: Some(pb::gateway::Paths {
                            encoded_slashes: Action::Reject as i32,
                            duplicate_slashes: Action::Unspecified as i32,
                        }),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        fill_gateway_paths(&spec, &mut runtime);
        assert_eq!(
            runtime.infra.unwrap().resources.unwrap().gateways[0].paths,
            Some(pb::gateway::Paths {
                encoded_slashes: Action::Reject as i32,
                duplicate_slashes: Action::Normalize as i32,
            })
        );
    }

    /// A spec of `processes`.
    fn spec(processes: Vec<pb::Process>) -> pb::ContainerSpec {
        bare(processes)
    }

    fn error(spec: pb::ContainerSpec) -> String {
        validate(&spec).unwrap_err().to_string()
    }

    #[test]
    fn services_and_sidecars_validate() {
        let mut shipper = sidecar("log-shipper");
        shipper.after = vec!["users".into()];
        validate(&spec(vec![service("users"), service("billing"), shipper])).unwrap();
    }

    #[test]
    fn an_unknown_version_is_refused() {
        let mut spec = spec(vec![service("users")]);
        spec.version = 2;
        assert!(error(spec).contains("version 2"));
    }

    #[test]
    fn a_spec_with_nothing_to_run_is_the_stock_gateway_images() {
        validate(&spec(vec![])).unwrap();
    }

    #[test]
    fn ids_are_unique_and_present() {
        assert_eq!(
            error(spec(vec![service("users"), sidecar("users")])),
            r#"two processes have the id "users""#
        );
        assert_eq!(error(spec(vec![sidecar("")])), "process #0 has no id");
    }

    #[test]
    fn every_process_has_a_command() {
        let mut empty = sidecar("x");
        empty.command.clear();
        assert_eq!(error(spec(vec![empty])), r#"process "x" has no command"#);
    }

    #[test]
    fn gateway_processes_and_gateway_programs_validate() {
        // Gateway processes are passed over, however many.
        validate(&spec(vec![gateway("a"), gateway("b")])).unwrap();
        let mut probed = program("edge");
        probed.readiness = Some(pb::ReadinessProbe::default());
        validate(&spec(vec![service("users"), probed, program("admin")])).unwrap();
        assert!(error(spec(vec![service("edge"), program("edge")])).contains("two processes"));
    }

    fn infra_proxy(id: &str) -> pb::Process {
        let mut proxy = sidecar(id);
        proxy.role = Role::InfraProxy as i32;
        proxy
    }

    #[test]
    fn an_image_has_at_most_one_infra_proxy() {
        validate(&spec(vec![service("users"), infra_proxy("infra-proxy")])).unwrap();
        assert!(
            error(spec(vec![infra_proxy("a"), infra_proxy("b")])).contains("both the infra proxy")
        );
    }

    #[test]
    fn a_service_is_its_id_and_nothing_else_is_a_service() {
        assert_eq!(super::service(&service("users")), Some("users"));
        assert_eq!(super::service(&sidecar("users")), None);
        assert_eq!(super::service(&gateway("gateway")), None);
        assert_eq!(super::service(&program("edge")), None);
    }

    #[test]
    fn a_gateway_program_serves_the_gateway_its_service_hosts() {
        assert_eq!(super::gateway_program(&program("edge")), Some("edge"));
        assert_eq!(super::gateway_program(&service("users")), None);
        // Both run where the runtime config hosts their service.
        assert_eq!(super::hosted_service(&program("edge")), Some("edge"));
        assert_eq!(super::hosted_service(&service("users")), Some("users"));
        assert_eq!(super::hosted_service(&sidecar("x")), None);
    }

    #[test]
    fn roles_this_supervisor_does_not_know_are_refused() {
        let mut odd = sidecar("odd");
        odd.role = 42;
        assert!(error(spec(vec![odd])).contains("unknown role (42)"));
    }

    #[test]
    fn after_names_a_process_in_the_image() {
        let mut late = sidecar("late");
        late.after = vec!["ghost".into()];
        assert!(error(spec(vec![late])).contains(r#"after "ghost""#));
    }

    #[test]
    fn a_sidecar_cannot_be_probed() {
        let mut probed = sidecar("x");
        probed.readiness = Some(pb::ReadinessProbe::default());
        assert!(error(spec(vec![probed])).contains("no address to probe"));
    }

    #[test]
    fn load_reads_what_the_build_encodes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("container.pb");
        let spec = spec(vec![service("users")]);
        std::fs::write(&path, spec.encode_to_vec()).unwrap();
        assert_eq!(load(&path).unwrap(), spec);

        std::fs::write(&path, b"\xff\xff").unwrap();
        assert!(load(&path).unwrap_err().to_string().starts_with("decoding"));
    }
}
