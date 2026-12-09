use super::*;
use crate::spec::VERSION;

/// Where the plans put push sockets.
const PUSH_DIR: &str = "/tmp/encore-push-test";

/// Where the plans put the signing service's and gateway programs' sockets.
const EDGE_DIR: &str = "/tmp/encore-edge-test";

/// [`super::plan`], with push sockets in [`PUSH_DIR`] and the edge's in
/// [`EDGE_DIR`].
fn plan(
    spec: &pb::ContainerSpec,
    runtime: &pb::RuntimeConfig,
    env: &BTreeMap<String, String>,
    probe: impl FnMut(SocketAddr) -> Option<SocketAddr>,
) -> Result<Plan, PlanError> {
    super::plan(
        spec,
        runtime,
        env,
        Path::new(PUSH_DIR),
        Path::new(EDGE_DIR),
        probe,
    )
}

fn service(name: &str) -> pb::Process {
    pb::Process {
        id: name.into(),
        command: vec![format!("/app/{name}/{name}"), "--serve".into()],
        working_dir: Some(format!("/app/{name}")),
        role: Role::Service as i32,
        ..Default::default()
    }
}

/// The gateway program of the gateway `name`, which its service of that
/// name hosts.
fn program(name: &str) -> pb::Process {
    pb::Process {
        role: Role::GatewayProgram as i32,
        ..service(name)
    }
}

fn sidecar(id: &str, after: &[&str]) -> pb::Process {
    pb::Process {
        id: id.into(),
        command: vec!["/usr/bin/vector".into()],
        after: after.iter().map(|a| a.to_string()).collect(),
        ..Default::default()
    }
}

/// A spec of `processes`, as the build writes one.
fn spec(processes: Vec<pb::Process>) -> pb::ContainerSpec {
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

fn runtime(hosted: &[&str]) -> pb::RuntimeConfig {
    pb::RuntimeConfig {
        deployment: Some(pb::Deployment {
            hosted_services: hosted
                .iter()
                .map(|name| pb::HostedService {
                    name: name.to_string(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn env(vars: &[(&str, &str)]) -> BTreeMap<String, String> {
    vars.iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// The first ephemeral port the OS picks in these tests: it picks them in
/// order from here.
const EPHEMERAL: u16 = 40_000;

/// The `n`th ephemeral loopback address the OS picks in a plan.
fn ephemeral(n: u16) -> SocketAddr {
    loopback(EPHEMERAL + n)
}

/// A probe finding every port free but `taken`, and an OS picking ephemeral
/// ports in order from [`EPHEMERAL`].
fn free_but(taken: &'static [u16]) -> impl FnMut(SocketAddr) -> Option<SocketAddr> {
    let mut next = EPHEMERAL;
    move |addr| match addr.port() {
        0 => {
            next += 1;
            Some(SocketAddr::new(addr.ip(), next - 1))
        }
        port if taken.contains(&port) => None,
        _ => Some(addr),
    }
}

fn all_free() -> impl FnMut(SocketAddr) -> Option<SocketAddr> {
    free_but(&[])
}

/// A runtime config hosting every service in `spec`, and every gateway
/// program's.
fn hosting_all(spec: &pb::ContainerSpec) -> pb::RuntimeConfig {
    let services: Vec<&str> = spec
        .processes
        .iter()
        .filter_map(crate::spec::hosted_service)
        .collect();
    runtime(&services)
}

/// `runtime`, configuring the gateways `gateways`, by name, each with the rid
/// `gw:<name>`, and hosting those of them in `hosted`.
fn with_gateways(
    mut runtime: pb::RuntimeConfig,
    gateways: &[&str],
    hosted: &[&str],
) -> pb::RuntimeConfig {
    let resources = runtime
        .infra
        .get_or_insert_default()
        .resources
        .get_or_insert_default();
    resources
        .gateways
        .extend(gateways.iter().map(|name| pb::Gateway {
            rid: format!("gw:{name}"),
            encore_name: name.to_string(),
            routes: vec![pb::gateway::Route {
                path: format!("/{name}"),
                methods: Vec::new(),
                service: "users".into(),
                service_path: String::new(),
            }],
            ..Default::default()
        }));
    runtime.deployment.get_or_insert_default().hosted_gateways =
        hosted.iter().map(|name| format!("gw:{name}")).collect();
    runtime
}

fn planned(spec: &pb::ContainerSpec, env: &BTreeMap<String, String>) -> Plan {
    plan(spec, &hosting_all(spec), env, all_free()).unwrap()
}

fn plan_err(spec: &pb::ContainerSpec, env: &BTreeMap<String, String>) -> String {
    plan(spec, &hosting_all(spec), env, all_free())
        .unwrap_err()
        .to_string()
}

fn process<'a>(plan: &'a Plan, id: &str) -> &'a Process {
    plan.processes.iter().find(|p| p.id == id).unwrap()
}

fn slice_of(process: &Process) -> pb::RuntimeConfig {
    encoding::decode_env_value(&process.env[encore_runtimecfg::RUNTIME_CONFIG_ENV]).unwrap()
}

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

// --- addresses ---

#[test]
fn the_edge_takes_the_external_port_and_everything_else_loopback() {
    let plan = planned(&spec(vec![service("users")]), &env(&[]));

    assert_eq!(plan.edge.external, Some("0.0.0.0:8080".parse().unwrap()));
    assert_eq!(plan.edge.egress, ephemeral(0));
    // No process is the edge.
    let ids: Vec<_> = plan.processes.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, ["users"]);

    // Even a lone service is reached only through the edge.
    let users = process(&plan, "users");
    assert_eq!(users.listen, Some(ephemeral(1)));
    assert_eq!(users.env[LISTEN_ADDR_ENV], "127.0.0.1:40001");
    assert_eq!(users.env[PORT_ENV], "40001");
    assert_eq!(
        users.readiness.as_ref().unwrap().probe,
        Probe::Tcp(ephemeral(1))
    );
    // Nothing else may already serve there when it starts.
    assert!(users.readiness.as_ref().unwrap().owned);
}

#[test]
fn port_decides_the_external_port() {
    let plan = planned(&spec(vec![service("users")]), &env(&[("PORT", "3000")]));
    assert_eq!(plan.edge.external, Some("0.0.0.0:3000".parse().unwrap()));

    let err = plan_err(&spec(vec![service("users")]), &env(&[("PORT", "http")]));
    assert_eq!(
        err,
        r#"invalid PORT value "http": expected a valid port number"#
    );
}

#[test]
fn listen_addr_decides_the_external_address_over_port() {
    // Containers sharing a network namespace, as a Cloud Run worker pool's
    // do, are each given an address of their own.
    let plan = planned(
        &spec(vec![service("users")]),
        &env(&[("PORT", "8080"), (LISTEN_ADDR_ENV, "127.0.0.1:8072")]),
    );
    assert_eq!(plan.edge.external, Some(loopback(8072)));
    // A service is given its own, never the container's.
    assert_eq!(
        process(&plan, "users").env[LISTEN_ADDR_ENV],
        "127.0.0.1:40001"
    );

    // Empty is unset.
    let plan = planned(
        &spec(vec![service("users")]),
        &env(&[(LISTEN_ADDR_ENV, "")]),
    );
    assert_eq!(plan.edge.external, Some("0.0.0.0:8080".parse().unwrap()));

    for bad in ["8072", "127.0.0.1:0", "loopback:8072"] {
        let err = plan_err(
            &spec(vec![service("users")]),
            &env(&[(LISTEN_ADDR_ENV, bad)]),
        );
        assert_eq!(
            err,
            format!(
                "invalid ENCORE_LISTEN_ADDR value {bad:?}: expected host:port with a non-zero port"
            )
        );
    }
}

#[test]
fn the_spec_can_move_the_external_port_and_the_egress_endpoint() {
    let mut spec = spec(vec![service("users")]);
    spec.listen = Some(pb::ListenDefaults {
        external_port: 8000,
        egress: "127.0.0.1:7000".into(),
        ..Default::default()
    });
    let edge = planned(&spec, &env(&[])).edge;
    assert_eq!(edge.external, Some("0.0.0.0:8000".parse().unwrap()));
    assert_eq!(edge.egress, "127.0.0.1:7000".parse().unwrap());

    spec.listen.as_mut().unwrap().egress = "loopback".into();
    assert!(plan_err(&spec, &env(&[])).contains("not a valid host:port"));
}

#[test]
fn several_services_get_ephemeral_loopback_ports() {
    let spec = spec(vec![
        service("users"),
        service("billing"),
        service("orders"),
    ]);
    let plan = planned(&spec, &env(&[]));

    let ports: Vec<_> = ["users", "billing", "orders"]
        .iter()
        .map(|id| process(&plan, id).listen.unwrap())
        .collect();
    assert_eq!(ports, [ephemeral(1), ephemeral(2), ephemeral(3)]);
    assert_eq!(process(&plan, "billing").env[PORT_ENV], "40002");
}

#[test]
fn an_ephemeral_port_already_handed_out_is_asked_for_again() {
    let spec = spec(vec![service("users"), service("billing")]);
    // The OS picks 40001 again once the probe has let it go.
    let mut picks = [40_000, 40_001, 40_001, 40_002].into_iter();
    let plan = plan(&spec, &hosting_all(&spec), &env(&[]), |addr| {
        match addr.port() {
            0 => Some(loopback(picks.next()?)),
            _ => Some(addr),
        }
    })
    .unwrap();
    assert_eq!(process(&plan, "users").listen, Some(ephemeral(1)));
    assert_eq!(process(&plan, "billing").listen, Some(ephemeral(2)));
}

#[test]
fn no_ephemeral_port_is_an_error() {
    let spec = spec(vec![service("users")]);
    let err = plan(&spec, &hosting_all(&spec), &env(&[]), |addr| {
        (addr.port() != 0).then_some(addr)
    })
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "no ephemeral loopback port available for the egress endpoint"
    );
}

#[test]
fn the_spec_can_give_services_free_loopback_ports_from_a_base() {
    let mut spec = spec(vec![
        service("users"),
        service("billing"),
        service("orders"),
    ]);
    spec.listen = Some(pb::ListenDefaults {
        service_port_base: 9000,
        ..Default::default()
    });
    // 9001 is taken by something else in the container.
    let plan = plan(&spec, &hosting_all(&spec), &env(&[]), free_but(&[9001])).unwrap();

    let ports: Vec<_> = ["users", "billing", "orders"]
        .iter()
        .map(|id| process(&plan, id).listen.unwrap())
        .collect();
    assert_eq!(ports, [loopback(9000), loopback(9002), loopback(9003)]);
    assert_eq!(process(&plan, "billing").env[PORT_ENV], "9002");
}

#[test]
fn no_port_is_handed_out_twice() {
    // Services from 8079 up would collide with the external port and egress.
    let mut spec = spec(vec![service("users"), service("billing")]);
    spec.listen = Some(pb::ListenDefaults {
        egress: "127.0.0.1:8081".into(),
        service_port_base: 8079,
        ..Default::default()
    });
    let plan = planned(&spec, &env(&[]));
    assert_eq!(process(&plan, "users").listen, Some(loopback(8079)));
    assert_eq!(process(&plan, "billing").listen, Some(loopback(8082)));
}

#[test]
fn a_taken_egress_port_the_spec_sets_moves_up() {
    let mut spec = spec(vec![service("users")]);
    spec.listen = Some(pb::ListenDefaults {
        egress: "127.0.0.1:8081".into(),
        ..Default::default()
    });
    let plan = plan(&spec, &runtime(&["users"]), &env(&[]), free_but(&[8081])).unwrap();
    assert_eq!(plan.edge.egress, loopback(8082));
}

#[test]
fn running_out_of_ports_is_an_error() {
    let mut spec = spec(vec![service("users"), service("billing")]);
    spec.listen = Some(pb::ListenDefaults {
        egress: "127.0.0.1:8081".into(),
        ..Default::default()
    });
    let err = plan(&spec, &hosting_all(&spec), &env(&[]), |_| None).unwrap_err();
    assert_eq!(
        err.to_string(),
        "no free loopback port starting at 8081 for the egress endpoint"
    );
}

// --- environment ---

#[test]
fn children_do_not_inherit_the_containers_config() {
    let supervisor = env(&[
        ("PATH", "/usr/bin"),
        ("TZ", "Europe/Stockholm"),
        ("ENCORE_INFRA_CONFIG_PATH", "/etc/infra.json"),
        ("ENCORE_RUNTIME_CONFIG_PATH", "/etc/runtime.pb"),
        ("ENCORE_RUNTIME_CONFIG", "gzip:…"),
        ("ENCORE_PROCESS_CONFIG", "v1"),
        ("ENCORE_CONTAINER_SPEC_PATH", "/tmp/container.pb"),
        ("PORT", "8080"),
        ("ENCORE_LISTEN_ADDR", "127.0.0.1:8072"),
    ]);
    let plan = planned(
        &spec(vec![
            service("users"),
            sidecar("shipper", &[]),
            infra_proxy(),
        ]),
        &supervisor,
    );

    for process in &plan.processes {
        // Replaced by what the supervisor decided for the process.
        let decided: &[&str] = match process.role {
            Role::Unspecified => &[],
            Role::Worker => &[encore_runtimecfg::RUNTIME_CONFIG_ENV],
            Role::InfraProxy => &[encore_runtimecfg::RUNTIME_CONFIG_ENV, LISTEN_ADDR_ENV],
            Role::Service | Role::GatewayProgram | Role::Gateway => &[
                encore_runtimecfg::RUNTIME_CONFIG_ENV,
                PORT_ENV,
                LISTEN_ADDR_ENV,
            ],
        };
        for stripped in STRIPPED_ENV {
            if decided.contains(stripped) {
                continue;
            }
            assert!(
                !process.env.contains_key(*stripped),
                "{} inherited {stripped}",
                process.id
            );
        }
        // Operator variables still pass through.
        assert_eq!(process.env["TZ"], "Europe/Stockholm");
        assert_eq!(process.env["PATH"], "/usr/bin");
    }
}

#[test]
fn children_print_the_format_the_log_collector_parses() {
    // They choose the supervisor's own output.
    let supervisor = env(&[("ENCORE_LOG_FORMAT", "pretty"), ("ENCORE_NOLOG", "1")]);
    let plan = planned(
        &spec(vec![
            service("users"),
            sidecar("shipper", &[]),
            infra_proxy(),
        ]),
        &supervisor,
    );
    for process in &plan.processes {
        for var in ["ENCORE_LOG_FORMAT", "ENCORE_NOLOG"] {
            assert!(
                !process.env.contains_key(var),
                "{} inherited {var}",
                process.id
            );
        }
    }
}

#[test]
fn the_platforms_keys_are_withheld_without_a_deployment() {
    use pb::secret_data::Source;
    let runtime = pb::RuntimeConfig {
        encore_platform: Some(pb::EncorePlatform {
            platform_signing_keys: vec![pb::EncoreAuthKey {
                id: 1,
                data: Some(pb::SecretData {
                    source: Some(Source::Env("PLATFORM_KEY".into())),
                    ..Default::default()
                }),
            }],
            encore_cloud: None,
        }),
        ..Default::default()
    };
    assert_eq!(
        signing_key_secrets(&runtime),
        BTreeSet::from([EnvSecret {
            var: "PLATFORM_KEY".into(),
            key: None,
            encoding: 0,
        }])
    );
}

#[test]
fn no_process_is_given_the_variables_signing_keys_are_read_from() {
    use pb::secret_data::Source;
    use pb::service_auth::{AuthMethod, EncoreAuth};
    let key_from = |var: &str| pb::ServiceAuth {
        auth_method: Some(AuthMethod::EncoreAuth(EncoreAuth {
            auth_keys: vec![pb::EncoreAuthKey {
                id: 1,
                data: Some(pb::SecretData {
                    source: Some(Source::Env(var.into())),
                    ..Default::default()
                }),
            }],
        })),
    };
    let mut runtime = runtime(&["users"]);
    let deployment = runtime.deployment.as_mut().unwrap();
    deployment.auth_methods = vec![key_from("INBOUND_KEY")];
    deployment.service_discovery = Some(pb::ServiceDiscovery {
        services: [(
            "orders".to_string(),
            pb::service_discovery::Location {
                base_url: "http://orders:8080".into(),
                auth_methods: vec![key_from("ORDERS_KEY")],
            },
        )]
        .into(),
        ..Default::default()
    });
    runtime.encore_platform = Some(pb::EncorePlatform {
        platform_signing_keys: vec![pb::EncoreAuthKey {
            id: 1,
            data: Some(pb::SecretData {
                source: Some(Source::Env("PLATFORM_KEY".into())),
                ..Default::default()
            }),
        }],
        encore_cloud: None,
    });
    let supervisor = env(&[
        ("INBOUND_KEY", "k1"),
        ("ORDERS_KEY", "k2"),
        ("PLATFORM_KEY", "k3"),
        ("DATABASE_PASSWORD", "p"),
    ]);
    runtime
        .deployment
        .as_mut()
        .unwrap()
        .hosted_services
        .push(pb::HostedService {
            name: "edge".into(),
            ..Default::default()
        });
    let plan = plan(
        &spec(vec![
            service("users"),
            sidecar("shipper", &[]),
            program("edge"),
        ]),
        &runtime,
        &supervisor,
        all_free(),
    )
    .unwrap();

    // The supervisor signs and verifies, for every process; a gateway
    // program, which runs user code, least of all holds them.
    for id in ["users", "shipper", "edge"] {
        let env = &process(&plan, id).env;
        assert!(!env.contains_key("INBOUND_KEY"), "{id} got a signing key");
        assert!(!env.contains_key("ORDERS_KEY"), "{id} got a signing key");
        assert!(!env.contains_key("PLATFORM_KEY"), "{id} got a signing key");
        assert_eq!(env["DATABASE_PASSWORD"], "p", "other secrets still pass");
    }
}

#[test]
fn a_service_gets_its_slice_its_address_and_its_name() {
    let plan = plan(
        &spec(vec![service("users"), service("billing")]),
        &runtime(&["users", "billing"]),
        &env(&[]),
        all_free(),
    )
    .unwrap();
    let users = process(&plan, "users");
    assert_eq!(users.env[SERVICE_ENV], "users");

    let slice = slice_of(users);
    let deployment = slice.deployment.unwrap();
    let hosted: Vec<_> = deployment.hosted_services.iter().map(|h| &h.name).collect();
    assert_eq!(hosted, ["users"]);
    // Every other service, co-located or not, through the egress endpoint.
    let billing = &deployment.service_discovery.unwrap().services["billing"];
    assert_eq!(billing.base_url, "http://127.0.0.1:40000/billing");
}

#[test]
fn each_service_gets_the_metrics_the_image_declares() {
    let latency = pb::Metric {
        encore_name: "latency".into(),
        unit: "s".into(),
        buckets: vec![0.1, 1.0],
        ..Default::default()
    };
    let spec = pb::ContainerSpec {
        metrics: vec![latency.clone()],
        ..spec(vec![service("users"), service("billing")])
    };
    let plan = planned(&spec, &env(&[]));
    for id in ["users", "billing"] {
        let deployment = slice_of(process(&plan, id)).deployment.unwrap();
        assert_eq!(deployment.metrics, std::slice::from_ref(&latency));
    }
}

/// Each service's processes, its Workers' among them, are given the
/// frontends and gateways the image records its code naming, and no other;
/// the edge keeps every gateway, and no frontend, which it serves none of.
#[test]
fn each_service_gets_the_frontends_and_gateways_its_code_names() {
    let naming = |process: pb::Process, frontends: &[&str], gateways: &[&str]| pb::Process {
        frontends: frontends.iter().map(|f| f.to_string()).collect(),
        gateways: gateways.iter().map(|g| g.to_string()).collect(),
        ..process
    };
    let spec = spec(vec![
        naming(service("users"), &["web"], &["api"]),
        service("billing"),
        // A Worker's process records its service's usage too.
        naming(worker("billing", "sender"), &[], &["admin"]),
    ]);
    let mut runtime = with_gateways(
        running(runtime(&["users", "billing"]), &["billing.sender"]),
        &["api", "admin"],
        &[],
    );
    let resources = runtime.infra.as_mut().unwrap().resources.as_mut().unwrap();
    resources.frontends = ["web", "docs"]
        .into_iter()
        .map(|name| pb::Frontend {
            rid: format!("fe:{name}"),
            encore_name: name.into(),
            origins: vec![format!("https://{name}.example.com")],
            service: String::new(),
        })
        .collect();
    let plan = plan(&spec, &runtime, &env(&[]), all_free()).unwrap();

    let given = |id: &str| {
        let resources = slice_of(process(&plan, id))
            .infra
            .unwrap()
            .resources
            .unwrap();
        let frontends: Vec<String> = resources
            .frontends
            .into_iter()
            .map(|f| f.encore_name)
            .collect();
        let gateways: Vec<String> = resources
            .gateways
            .into_iter()
            .map(|g| g.encore_name)
            .collect();
        (frontends, gateways)
    };
    assert_eq!(given("users"), (vec!["web".into()], vec!["api".into()]));
    assert_eq!(given("billing"), (vec![], vec!["admin".into()]));
    assert_eq!(given("billing.sender"), (vec![], vec!["admin".into()]));

    let edge = plan.edge.slice.infra.unwrap().resources.unwrap();
    assert!(edge.frontends.is_empty());
    assert_eq!(edge.gateways.len(), 2);
}

/// Each service's processes are given the ClickHouse databases the image
/// records its code using, with the users of the levels it uses them at, and
/// no other's: a service holding another's users could act as it. A
/// service's processes are joined, so a Worker writing makes its service a
/// writer.
#[test]
fn each_service_gets_the_clickhouse_users_of_what_its_code_uses() {
    use pb::click_house_database_use::Access;
    let using = |process: pb::Process, uses: &[(&str, Access)]| pb::Process {
        clickhouse_databases: uses
            .iter()
            .map(|(database, access)| pb::ClickHouseDatabaseUse {
                database: database.to_string(),
                access: *access as i32,
            })
            .collect(),
        ..process
    };
    let spec = spec(vec![
        using(service("users"), &[("events", Access::Read)]),
        using(service("billing"), &[("events", Access::Read)]),
        using(worker("billing", "sender"), &[("events", Access::Write)]),
    ]);
    let mut runtime = running(runtime(&["users", "billing"]), &["billing.sender"]);
    let infra = runtime.infra.get_or_insert_with(Default::default);
    infra
        .resources
        .get_or_insert_with(Default::default)
        .clickhouse_clusters = vec![pb::ClickHouseCluster {
        rid: "clickhouse:main".into(),
        databases: ["events", "audit"]
            .into_iter()
            .map(|name| pb::ClickHouseDatabase {
                rid: format!("ch:{name}"),
                encore_name: name.into(),
                cloud_name: name.into(),
                read_user_rid: format!("user:{name}-read"),
                write_user_rid: format!("user:{name}-write"),
                admin_user_rid: format!("user:{name}-admin"),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }];
    infra
        .credentials
        .get_or_insert_with(Default::default)
        .clickhouse_users = ["events", "audit"]
        .into_iter()
        .flat_map(|name| ["read", "write", "admin"].map(|level| format!("user:{name}-{level}")))
        .map(|rid| pb::ClickHouseUser {
            username: rid.clone(),
            rid,
            ..Default::default()
        })
        .collect();
    let plan = plan(&spec, &runtime, &env(&[]), all_free()).unwrap();

    let users_of = |id: &str| -> Vec<String> {
        let credentials = slice_of(process(&plan, id))
            .infra
            .unwrap()
            .credentials
            .unwrap();
        let mut rids: Vec<String> = credentials
            .clickhouse_users
            .into_iter()
            .map(|u| u.rid)
            .collect();
        rids.sort();
        rids
    };
    assert_eq!(users_of("users"), ["user:events-read"]);
    let writer = ["user:events-read", "user:events-write"];
    assert_eq!(users_of("billing"), writer);
    assert_eq!(users_of("billing.sender"), writer);
}

/// A runtime config hosting `users` with `values` for the app's configs, as
/// one made from an infra config gives them: without schemas.
fn with_config_values(values: &[(&str, &str)]) -> pb::RuntimeConfig {
    let mut runtime = runtime(&["users"]);
    runtime.infra = Some(pb::Infrastructure {
        resources: Some(pb::infrastructure::Resources {
            app_configs: values
                .iter()
                .map(|(name, value)| pb::AppConfig {
                    rid: "1".into(),
                    encore_name: name.to_string(),
                    value: value.as_bytes().to_vec(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }),
        credentials: None,
    });
    runtime
}

/// A spec running `users` and declaring the shared config `flags`, which
/// `users` reads.
fn declaring_flags() -> pb::ContainerSpec {
    pb::ContainerSpec {
        app_configs: vec![pb::AppConfig {
            rid: "config:flags".into(),
            encore_name: "flags".into(),
            json_schema: r#"{"type":"object"}"#.into(),
            services: vec!["users".into()],
            ..Default::default()
        }],
        ..spec(vec![service("users")])
    }
}

#[test]
fn each_service_gets_the_config_values_with_the_schemas_the_image_declares() {
    let spec = declaring_flags();
    let runtime = with_config_values(&[("flags", r#"{"on":true}"#)]);
    let plan = plan(&spec, &runtime, &env(&[]), all_free()).expect("plans");
    let cfg = slice_of(process(&plan, "users"));
    let configs = cfg.infra.unwrap().resources.unwrap().app_configs;
    assert_eq!(
        configs,
        [pb::AppConfig {
            rid: "1".into(),
            encore_name: "flags".into(),
            json_schema: r#"{"type":"object"}"#.into(),
            value: br#"{"on":true}"#.to_vec(),
            services: vec!["users".into()],
        }]
    );
}

#[test]
fn a_value_for_a_config_the_app_does_not_declare_stops_the_container() {
    let spec = declaring_flags();
    let runtime = with_config_values(&[("flgas", "{}")]);
    let err = plan(&spec, &runtime, &env(&[]), all_free()).unwrap_err();
    assert_eq!(
        err.to_string(),
        r#"the runtime config gives a value for config "flgas", which the app does not declare"#
    );
}

#[test]
fn the_edge_gets_its_slice_naming_the_services_beside_it() {
    let plan = plan(
        &spec(vec![service("users"), service("billing")]),
        &runtime(&["users", "billing"]),
        &env(&[]),
        all_free(),
    )
    .unwrap();
    let deployment = plan.edge.slice.deployment.unwrap();
    let hosted: Vec<_> = deployment.hosted_services.iter().map(|h| &h.name).collect();
    assert_eq!(hosted, ["billing", "users"]);
    // It reaches them on their own loopback addresses.
    let users = &deployment.service_discovery.unwrap().services["users"];
    assert_eq!(users.base_url, "http://127.0.0.1:40001");
}

/// A runtime config hosting `hosted`, with a push subscription for each of
/// `pushed`, and one pulled for every hosted service.
fn pushing(hosted: &[&str], pushed: &[&str]) -> pb::RuntimeConfig {
    let sub = |service: &str, push_only| pb::PubSubSubscription {
        rid: format!("sub:{service}:{push_only}"),
        service_name: service.into(),
        push_only,
        ..Default::default()
    };
    let subscriptions = pushed
        .iter()
        .map(|s| sub(s, true))
        .chain(hosted.iter().map(|s| sub(s, false)))
        .collect();
    pb::RuntimeConfig {
        infra: Some(pb::Infrastructure {
            resources: Some(pb::infrastructure::Resources {
                pubsub_clusters: vec![pb::PubSubCluster {
                    subscriptions,
                    ..Default::default()
                }],
                ..Default::default()
            }),
            credentials: None,
        }),
        ..runtime(hosted)
    }
}

#[test]
fn a_subscriber_gets_payload_rules_without_a_broker_topic() {
    let rules = pb::RedactionRules {
        rules: Some(pb::redaction_rules::Rules::Json(pb::JsonRules::default())),
    };
    let mut image = spec(vec![service("billing")]);
    image.topics.push(pb::Topic {
        name: "orders".into(),
        payload_redaction: Some(rules.clone()),
        ordered: false,
    });
    let mut cfg = pushing(&["billing"], &[]);
    cfg.infra
        .as_mut()
        .unwrap()
        .resources
        .as_mut()
        .unwrap()
        .pubsub_clusters[0]
        .subscriptions[0]
        .topic_encore_name = "orders".into();

    let plan = plan(&image, &cfg, &env(&[]), all_free()).unwrap();
    let resources = slice_of(process(&plan, "billing"))
        .infra
        .unwrap()
        .resources
        .unwrap();
    let cluster = &resources.pubsub_clusters[0];
    assert!(cluster.topics.is_empty());
    assert_eq!(cluster.subscriptions[0].payload_redaction, Some(rules));
}

#[test]
fn a_topic_the_app_declares_ordered_is_ordered_whatever_the_infra_config_says() {
    let mut image = spec(vec![service("billing")]);
    image.topics.push(pb::Topic {
        name: "orders".into(),
        payload_redaction: None,
        ordered: true,
    });
    // A runtime config mapped from an infra config, which cannot say a
    // topic is ordered.
    let mut cfg = pushing(&["billing"], &[]);
    let cluster = &mut cfg
        .infra
        .as_mut()
        .unwrap()
        .resources
        .as_mut()
        .unwrap()
        .pubsub_clusters[0];
    for name in ["orders", "emails"] {
        cluster.topics.push(pb::PubSubTopic {
            encore_name: name.into(),
            cloud_name: name.into(),
            ordered: false,
            ..Default::default()
        });
    }

    let plan = plan(&image, &cfg, &env(&[]), all_free()).unwrap();
    let resources = slice_of(process(&plan, "billing"))
        .infra
        .unwrap()
        .resources
        .unwrap();
    let ordered: Vec<_> = resources.pubsub_clusters[0]
        .topics
        .iter()
        .map(|t| (t.encore_name.as_str(), t.ordered))
        .collect();
    assert_eq!(ordered, [("orders", true), ("emails", false)]);
}

#[test]
fn a_service_with_push_subscriptions_gets_a_push_socket_the_edge_knows() {
    let plan = plan(
        &spec(vec![
            service("users"),
            service("billing"),
            service("orders"),
        ]),
        // `orders` is pushed to, but runs in another container.
        &pushing(&["users", "billing"], &["billing", "orders"]),
        &env(&[]),
        all_free(),
    )
    .unwrap();
    let socket = format!("{PUSH_DIR}/billing.sock");

    let billing = process(&plan, "billing");
    assert_eq!(billing.push_socket, Some(PathBuf::from(&socket)));
    let hosted = &slice_of(billing).deployment.unwrap().hosted_services;
    assert_eq!(hosted[0].push_socket.as_deref(), Some(socket.as_str()));
    // Only pulled.
    let users = process(&plan, "users");
    assert_eq!(users.push_socket, None);
    let hosted = &slice_of(users).deployment.unwrap().hosted_services;
    assert_eq!(hosted[0].push_socket, None);

    let edge = plan.edge.slice.deployment.unwrap();
    let sockets: Vec<_> = edge
        .hosted_services
        .iter()
        .map(|h| (h.name.as_str(), h.push_socket.as_deref()))
        .collect();
    assert_eq!(
        sockets,
        [("billing", Some(socket.as_str())), ("users", None)]
    );
}

#[test]
fn a_push_socket_too_long_for_its_name_is_named_by_position() {
    let long = "a".repeat(120);
    let plan = plan(
        &spec(vec![service("users"), service(&long)]),
        &pushing(&["users", &long], &["users", &long]),
        &env(&[]),
        all_free(),
    )
    .unwrap();
    assert_eq!(
        process(&plan, "users").push_socket,
        Some(PathBuf::from(format!("{PUSH_DIR}/users.sock")))
    );
    assert_eq!(
        process(&plan, &long).push_socket,
        Some(PathBuf::from(format!("{PUSH_DIR}/1.push")))
    );
}

#[test]
fn a_push_directory_too_long_for_any_socket_fails_the_plan() {
    let long = "a".repeat(120);
    let dir = format!("/tmp/{}", "d".repeat(100));
    let err = super::plan(
        &spec(vec![service("users"), service(&long)]),
        &pushing(&["users", &long], &["users", &long]),
        &env(&[]),
        Path::new(&dir),
        Path::new(EDGE_DIR),
        all_free(),
    )
    .unwrap_err();
    assert!(
        matches!(&err, PlanError::PushSocketTooLong { service, .. } if service == "users"),
        "{err}"
    );
}

#[test]
fn a_push_socket_named_by_position_is_not_a_services_by_name() {
    // `1` is the long-named service's position.
    let long = "a".repeat(120);
    let plan = plan(
        &spec(vec![service("users"), service(&long), service("1")]),
        &pushing(&["users", &long, "1"], &["users", &long, "1"]),
        &env(&[]),
        all_free(),
    )
    .unwrap();
    let long = process(&plan, &long).push_socket.clone().unwrap();
    let one = process(&plan, "1").push_socket.clone().unwrap();
    assert_eq!(one, PathBuf::from(format!("{PUSH_DIR}/1.sock")));
    assert_ne!(long, one);
}

#[test]
fn the_edge_and_each_service_get_the_routes_the_services_declare() {
    let route = pb::hosted_service::Route {
        path: "/users/{id}".into(),
        methods: vec!["GET".into()],
        endpoint: Some(pb::Endpoint {
            name: "Get".into(),
            recording: None,
            handler: String::new(),
            body_limit: None,
            ..Default::default()
        }),
    };
    let users = pb::Process {
        routes: vec![route.clone()],
        ..service("users")
    };
    let plan = planned(&spec(vec![users, service("billing")]), &env(&[]));
    let deployment = plan.edge.slice.deployment.clone().unwrap();
    let routes: Vec<_> = deployment
        .hosted_services
        .iter()
        .map(|h| (h.name.as_str(), h.routes.clone()))
        .collect();
    assert_eq!(
        routes,
        [("billing", vec![]), ("users", vec![route.clone()])]
    );
    // A service's slice has its own, which its program binds its API
    // framework handlers by.
    let slice = slice_of(process(&plan, "users"));
    assert_eq!(slice.deployment.unwrap().hosted_services[0].routes, [route]);
    let slice = slice_of(process(&plan, "billing"));
    assert!(
        slice.deployment.unwrap().hosted_services[0]
            .routes
            .is_empty()
    );
}

#[test]
fn a_gateway_program_resolves_its_services_sensitive_endpoints() {
    let route = pb::hosted_service::Route {
        path: "/hooks/{*rest}".into(),
        methods: Vec::new(),
        endpoint: Some(pb::Endpoint {
            name: "Hooks".into(),
            recording: Some(pb::endpoint::Recording::Sensitive(pb::Sensitive {})),
            handler: String::new(),
            body_limit: None,
            ..Default::default()
        }),
    };
    let edge = pb::Process {
        routes: vec![route],
        ..program("edge")
    };
    let spec = spec(vec![edge, service("users")]);
    let runtime = with_gateways(hosting_all(&spec), &["api", "edge"], &["api", "edge"]);
    let plan = plan(&spec, &runtime, &env(&[]), all_free()).unwrap();

    let program = slice_of(process(&plan, "edge"));
    let edge = encore_gateway::edge::EdgeConfig::from_runtime_config(&program);
    let endpoint = edge.routes.endpoint("edge", "POST", "/hooks/x");
    assert!(endpoint.expect("the service's route").capture.sensitive);
}

#[test]
fn the_specs_env_layers_over_the_supervisors_and_under_the_supervisors_decisions() {
    let mut users = service("users");
    users.env = [
        ("PYTHONPATH".to_string(), "/app/users/.deps".to_string()),
        (PORT_ENV.to_string(), "1".to_string()),
    ]
    .into();
    let plan = planned(
        &spec(vec![users]),
        &env(&[("PYTHONPATH", "/usr/lib"), ("PORT", "8080")]),
    );
    let users = process(&plan, "users");
    assert_eq!(users.env["PYTHONPATH"], "/app/users/.deps");
    assert_eq!(users.env[PORT_ENV], "40001");
}

#[test]
fn a_sidecar_gets_no_encore_configuration() {
    // Cloud Run sets `PORT`, which is the edge's.
    let plan = planned(
        &spec(vec![service("users"), sidecar("shipper", &[])]),
        &env(&[("PORT", "8080"), ("TZ", "UTC")]),
    );
    let shipper = process(&plan, "shipper");
    for var in [
        encore_runtimecfg::RUNTIME_CONFIG_ENV,
        LISTEN_ADDR_ENV,
        SERVICE_ENV,
        PORT_ENV,
        GATEWAY_LISTEN_ENV,
        SIGNING_SOCKET_ENV,
    ] {
        assert!(!shipper.env.contains_key(var), "sidecar got {var}");
    }
    assert_eq!(shipper.env["TZ"], "UTC");
    assert!(shipper.listen.is_none());
    assert!(shipper.readiness.is_none());
}

#[test]
fn only_the_services_are_given_a_port() {
    let plan = planned(
        &spec(vec![
            service("users"),
            sidecar("shipper", &[]),
            infra_proxy(),
        ]),
        &env(&[("PORT", "3000")]),
    );
    // The infra proxy's port is picked first.
    assert_eq!(process(&plan, "users").env[PORT_ENV], "40002");
    for id in ["shipper", "infra-proxy"] {
        assert!(
            !process(&plan, id).env.contains_key(PORT_ENV),
            "{id} got PORT"
        );
    }
}

// --- validation against the runtime config ---

#[test]
fn hosting_a_service_the_image_lacks_is_an_error() {
    let err = plan(
        &spec(vec![service("users"), service("billing")]),
        &runtime(&["users", "orders"]),
        &env(&[]),
        all_free(),
    )
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        r#"runtime config assigns service "orders" to this container, but this image only includes: billing, users"#
    );
}

#[test]
fn only_the_hosted_services_run() {
    let plan = plan(
        &spec(vec![
            service("users"),
            service("billing"),
            service("orders"),
        ]),
        &runtime(&["users", "orders"]),
        &env(&[]),
        all_free(),
    )
    .unwrap();
    let ids: Vec<_> = plan.processes.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, ["users", "orders"]);
    assert_eq!(process(&plan, "users").listen, Some(ephemeral(1)));
    assert_eq!(process(&plan, "orders").listen, Some(ephemeral(2)));

    // The edge reaches only the services beside it on loopback.
    let deployment = plan.edge.slice.deployment.unwrap();
    let hosted: Vec<_> = deployment.hosted_services.iter().map(|h| &h.name).collect();
    assert_eq!(hosted, ["orders", "users"]);
    let discovery = deployment.service_discovery.unwrap().services;
    assert!(!discovery.contains_key("billing"), "{discovery:?}");
}

#[test]
fn no_hosted_services_runs_no_service_but_everything_else() {
    let plan = plan(
        &spec(vec![
            service("users"),
            service("billing"),
            sidecar("shipper", &["users"]),
            infra_proxy(),
        ]),
        &runtime(&[]),
        &env(&[]),
        all_free(),
    )
    .unwrap();
    let ids: Vec<_> = plan.processes.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, ["shipper", "infra-proxy"]);
    assert!(process(&plan, "shipper").after.is_empty());

    let slice = plan.edge.slice;
    assert!(slice.deployment.unwrap().hosted_services.is_empty());
}

#[test]
fn a_sidecar_after_a_service_that_does_not_run_still_runs() {
    let plan = plan(
        &spec(vec![
            service("users"),
            service("billing"),
            sidecar("shipper", &["billing"]),
            sidecar("uploader", &["shipper"]),
        ]),
        &runtime(&["users"]),
        &env(&[]),
        all_free(),
    )
    .unwrap();
    assert!(process(&plan, "shipper").after.is_empty());
    assert_eq!(
        process(&plan, "uploader").after,
        BTreeSet::from(["shipper".to_string()])
    );
    // Ordered after no service, it is an early sidecar.
    assert!(process(&plan, "users").after.contains("shipper"));
}

#[test]
fn an_invalid_spec_is_refused() {
    let twice = spec(vec![service("users"), sidecar("users", &[])]);
    assert!(plan_err(&twice, &env(&[])).contains("two processes"));
}

// --- restart, readiness and stopping ---

#[test]
fn restarts_default_to_always_backing_off_with_five_in_five_minutes() {
    let plan = planned(&spec(vec![service("users"), program("edge")]), &env(&[]));
    for id in ["users", "edge"] {
        assert_eq!(
            process(&plan, id).restart,
            Restart {
                policy: RestartPolicy::Always,
                initial_delay: Duration::from_millis(200),
                max_delay: Duration::from_secs(30),
                max_restarts: Some(5),
                window: Duration::from_secs(300),
            }
        );
    }
}

#[test]
fn the_spec_overrides_the_restart_policy_and_zero_restarts_means_unlimited() {
    let mut once = sidecar("migrate", &[]);
    once.restart = Some(pb::RestartPolicy {
        policy: Policy::OnFailure as i32,
        initial_delay: Some(prost_types::Duration {
            seconds: 1,
            nanos: 0,
        }),
        max_restarts: Some(0),
        ..Default::default()
    });
    let plan = planned(&spec(vec![once]), &env(&[]));
    let restart = &process(&plan, "migrate").restart;
    assert_eq!(restart.policy, RestartPolicy::OnFailure);
    assert_eq!(restart.initial_delay, Duration::from_secs(1));
    assert_eq!(restart.max_restarts, None);
    assert_eq!(restart.max_delay, Duration::from_secs(30));
}

#[test]
fn an_http_probe_gets_the_services_address() {
    let mut users = service("users");
    users.readiness = Some(pb::ReadinessProbe {
        probe: Some(ProbeKind::Http(pb::readiness_probe::HttpProbe {
            path: "healthz".into(),
        })),
        timeout: Some(prost_types::Duration {
            seconds: 5,
            nanos: 0,
        }),
    });
    let plan = planned(&spec(vec![users]), &env(&[]));
    let readiness = process(&plan, "users").readiness.clone().unwrap();
    assert_eq!(
        readiness.probe,
        Probe::Http {
            addr: ephemeral(1),
            path: "/healthz".into()
        }
    );
    assert_eq!(readiness.timeout, Some(Duration::from_secs(5)));
}

#[test]
fn each_process_gets_as_long_to_stop_as_it_needs() {
    let spec = spec(vec![service("users"), sidecar("shipper", &[])]);
    let default = planned(&spec, &env(&[]));
    assert_eq!(
        process(&default, "users").stop_timeout,
        Duration::from_secs(7)
    );
    assert_eq!(
        process(&default, "shipper").stop_timeout,
        Duration::from_secs(10)
    );

    let mut slow = runtime(&["users"]);
    slow.deployment.as_mut().unwrap().graceful_shutdown = Some(pb::GracefulShutdown {
        total: Some(prost_types::Duration {
            seconds: 20,
            nanos: 0,
        }),
        ..Default::default()
    });
    let configured = plan(&spec, &slow, &env(&[]), all_free()).unwrap();
    assert_eq!(
        process(&configured, "users").stop_timeout,
        Duration::from_secs(22)
    );

    // Kubernetes' grace period goes to the drain delay, not to the services.
    let k8s = planned(&spec, &env(&[(K8S_GRACE_ENV, "30")]));
    assert_eq!(process(&k8s, "users").stop_timeout, Duration::from_secs(7));
}

#[test]
fn the_services_keep_serving_for_what_kubernetes_grace_period_leaves() {
    let delay = |spec: &pb::ContainerSpec, runtime: &pb::RuntimeConfig, vars: &[(&str, &str)]| {
        plan(spec, runtime, &env(vars), all_free())
            .unwrap()
            .drain_delay
    };
    let users = spec(vec![service("users")]);

    // Without a grace period, nothing waits.
    assert_eq!(delay(&users, &runtime(&["users"]), &[]), Duration::ZERO);
    assert_eq!(
        delay(&users, &runtime(&["users"]), &[(K8S_GRACE_ENV, "soon")]),
        Duration::ZERO
    );
    // 30s, less the services' 5s to shut down and the 2s margin, the
    // edge's 10s after them, and the 3s the logs get to drain.
    assert_eq!(
        delay(&users, &runtime(&["users"]), &[(K8S_GRACE_ENV, "30")]),
        Duration::from_secs(10)
    );
    // Less than stopping needs leaves nothing to wait.
    assert_eq!(
        delay(&users, &runtime(&["users"]), &[(K8S_GRACE_ENV, "15")]),
        Duration::ZERO
    );

    let mut slow = runtime(&["users"]);
    slow.deployment.as_mut().unwrap().graceful_shutdown = Some(pb::GracefulShutdown {
        total: Some(prost_types::Duration {
            seconds: 20,
            nanos: 0,
        }),
        ..Default::default()
    });
    assert_eq!(
        delay(&users, &slow, &[(K8S_GRACE_ENV, "60")]),
        Duration::from_secs(25)
    );

    // A sidecar stopped before the services takes its 10s first.
    let late = spec(vec![service("users"), sidecar("shipper", &["users"])]);
    assert_eq!(
        delay(&late, &runtime(&["users"]), &[(K8S_GRACE_ENV, "40")]),
        Duration::from_secs(10)
    );
}

#[test]
fn kubernetes_grace_period_reaches_a_program_owning_the_port_but_not_the_services() {
    // A service told it would keep accepting for part of it, after the
    // supervisor already has.
    let mut users = service("users");
    users.env = [(K8S_GRACE_ENV.to_string(), "60".to_string())].into();
    let spec = spec(vec![users, sidecar("shipper", &[]), program("edge")]);
    let grace = env(&[(K8S_GRACE_ENV, "30")]);
    let owning = with_gateways(hosting_all(&spec), &["edge"], &["edge"]);
    let plan = plan(&spec, &owning, &grace, all_free()).unwrap();
    assert!(!process(&plan, "users").env.contains_key(K8S_GRACE_ENV));
    // A program that owns the port bounds its drain with it.
    assert_eq!(process(&plan, "edge").env[K8S_GRACE_ENV], "30");
    assert_eq!(process(&plan, "shipper").env[K8S_GRACE_ENV], "30");

    // Behind the front, the front drains.
    let fronted = with_gateways(hosting_all(&spec), &["api", "edge"], &["api", "edge"]);
    let behind = super::plan(
        &spec,
        &fronted,
        &grace,
        Path::new(PUSH_DIR),
        Path::new(EDGE_DIR),
        all_free(),
    )
    .unwrap();
    assert!(!process(&behind, "edge").env.contains_key(K8S_GRACE_ENV));
}

// --- ordering ---

#[test]
fn services_start_after_early_sidecars() {
    let plan = planned(
        &spec(vec![
            service("users"),
            sidecar("proxy", &[]),
            sidecar("shipper", &["users"]),
            // After a sidecar that is after a service: late too.
            sidecar("uploader", &["shipper"]),
        ]),
        &env(&[]),
    );
    assert_eq!(
        process(&plan, "users").after,
        BTreeSet::from(["proxy".to_string()])
    );

    let order = plan.start_order();
    let pos = |id: &str| order.iter().position(|o| o == id).unwrap();
    assert!(pos("proxy") < pos("users"));
    assert!(pos("users") < pos("shipper"));
    assert!(pos("shipper") < pos("uploader"));
}

#[test]
fn an_ordering_cycle_is_an_error() {
    let err = plan_err(
        &spec(vec![sidecar("a", &["b"]), sidecar("b", &["a"])]),
        &env(&[]),
    );
    assert!(err.contains("part of a cycle"), "{err}");
}

// --- units ---

#[test]
fn a_process_becomes_a_unit_with_its_whole_environment() {
    let plan = planned(
        &spec(vec![service("users"), sidecar("proxy", &[])]),
        &env(&[("TZ", "UTC")]),
    );
    let units = plan.units();
    let users = &units[&UnitName::new("users")];

    let command = users.process_command().unwrap();
    assert_eq!(command.program, "/app/users/users");
    assert_eq!(command.args, ["--serve"]);
    assert_eq!(users.working_dir, Some(PathBuf::from("/app/users")));
    assert_eq!(
        users.base_env.as_deref(),
        Some(&process(&plan, "users").env)
    );
    assert!(users.env.is_empty());
    assert_eq!(users.restart, RestartPolicy::Always);
    assert_eq!(users.restart_delay_max, Some(Duration::from_secs(30)));
    assert_eq!(users.restart_window, Some(Duration::from_secs(300)));
    assert_eq!(
        users.dependencies.after,
        BTreeSet::from([UnitName::new("proxy")])
    );
}

// --- the infra proxy ---

fn infra_proxy() -> pb::Process {
    pb::Process {
        id: "infra-proxy".into(),
        command: vec!["/encore/bin/infra-proxy".into()],
        role: Role::InfraProxy as i32,
        ..Default::default()
    }
}

fn from_env(var: &str) -> pb::SecretData {
    pb::SecretData {
        source: Some(pb::secret_data::Source::Env(var.into())),
        ..Default::default()
    }
}

/// A runtime config hosting `users`, with the SQL databases `databases` on one
/// server, reached as a role whose password and client key are read from
/// `DB_PASSWORD` and `DB_CERT_KEY`.
fn with_sql(databases: &[&str]) -> pb::RuntimeConfig {
    let mut runtime = runtime(&["users"]);
    runtime.infra = Some(pb::Infrastructure {
        resources: Some(pb::infrastructure::Resources {
            sql_clusters: vec![pb::SqlCluster {
                rid: "cluster".into(),
                servers: vec![pb::SqlServer {
                    rid: "server".into(),
                    host: "db.internal:5432".into(),
                    kind: pb::ServerKind::Primary as i32,
                    tls_config: None,
                }],
                databases: databases
                    .iter()
                    .map(|name| pb::SqlDatabase {
                        rid: format!("db:{name}"),
                        encore_name: name.to_string(),
                        cloud_name: format!("{name}_prod"),
                        conn_pools: vec![pb::SqlConnectionPool {
                            role_rid: "role".into(),
                            ..Default::default()
                        }],
                    })
                    .collect(),
            }],
            ..Default::default()
        }),
        credentials: Some(pb::infrastructure::Credentials {
            sql_roles: vec![pb::SqlRole {
                rid: "role".into(),
                username: "app".into(),
                password: Some(from_env("DB_PASSWORD")),
                client_cert_rid: Some("cert".into()),
                ..Default::default()
            }],
            client_certs: vec![pb::ClientCert {
                rid: "cert".into(),
                key: Some(from_env("DB_CERT_KEY")),
                ..Default::default()
            }],
            ..Default::default()
        }),
    });
    runtime
}

fn sql_server(slice: &pb::RuntimeConfig) -> String {
    let resources = slice.infra.as_ref().unwrap().resources.as_ref().unwrap();
    resources.sql_clusters[0].servers[0].host.clone()
}

#[test]
fn the_infra_proxy_takes_a_loopback_port_and_services_reach_sql_through_it() {
    let plan = plan(
        &spec(vec![service("users"), infra_proxy()]),
        &with_sql(&["users"]),
        &env(&[]),
        all_free(),
    )
    .unwrap();

    let proxy = process(&plan, "infra-proxy");
    assert_eq!(proxy.listen, Some(ephemeral(1)));
    assert_eq!(proxy.env[LISTEN_ADDR_ENV], "127.0.0.1:40001");
    assert_eq!(
        proxy.readiness.as_ref().unwrap().probe,
        Probe::Tcp(ephemeral(1))
    );
    assert!(proxy.readiness.as_ref().unwrap().owned);
    assert_eq!(sql_server(&slice_of(proxy)), "db.internal:5432");

    let users = process(&plan, "users");
    assert_eq!(users.listen, Some(ephemeral(2)));
    assert_eq!(sql_server(&slice_of(users)), "127.0.0.1:40001");
}

#[test]
fn a_taken_sql_port_the_spec_sets_moves_up() {
    let mut spec = spec(vec![service("users"), infra_proxy()]);
    spec.listen = Some(pb::ListenDefaults {
        sql: "127.0.0.1:9500".into(),
        ..Default::default()
    });
    let plan = plan(&spec, &runtime(&["users"]), &env(&[]), free_but(&[9500])).unwrap();
    assert_eq!(process(&plan, "infra-proxy").listen, Some(loopback(9501)));
}

#[test]
fn services_start_after_the_infra_proxy_and_stop_before_it() {
    let plan = planned(&spec(vec![service("users"), infra_proxy()]), &env(&[]));

    assert!(process(&plan, "users").after.contains("infra-proxy"));
    let order = plan.start_order();
    let position = |id: &str| order.iter().position(|p| p == id).unwrap();
    assert!(position("infra-proxy") < position("users"));
}

#[test]
fn with_an_infra_proxy_only_it_is_given_the_variables_sql_credentials_are_read_from() {
    let mut runtime = with_sql(&["users"]);
    // Redis, which services dial themselves, shares one of them.
    let creds = runtime
        .infra
        .as_mut()
        .unwrap()
        .credentials
        .as_mut()
        .unwrap();
    creds.sql_roles[0].password = Some(from_env("SHARED_PASSWORD"));
    creds.sql_roles.push(pb::SqlRole {
        rid: "admin".into(),
        password: Some(from_env("DB_PASSWORD")),
        ..Default::default()
    });
    creds.redis_roles.push(pb::RedisRole {
        rid: "redis".into(),
        auth: Some(pb::redis_role::Auth::AuthString(from_env(
            "SHARED_PASSWORD",
        ))),
        ..Default::default()
    });
    let supervisor = env(&[
        ("DB_PASSWORD", "p"),
        ("DB_CERT_KEY", "k"),
        ("SHARED_PASSWORD", "s"),
        ("TZ", "UTC"),
    ]);

    let plan = plan(
        &spec(vec![
            service("users"),
            sidecar("shipper", &[]),
            infra_proxy(),
        ]),
        &runtime,
        &supervisor,
        all_free(),
    )
    .unwrap();

    let proxy = &process(&plan, "infra-proxy").env;
    assert_eq!(proxy["DB_PASSWORD"], "p");
    assert_eq!(proxy["DB_CERT_KEY"], "k");
    for id in ["users", "shipper"] {
        let env = &process(&plan, id).env;
        assert!(!env.contains_key("DB_PASSWORD"), "{id} got a SQL password");
        assert!(
            !env.contains_key("DB_CERT_KEY"),
            "{id} got a SQL client key"
        );
        assert_eq!(env["SHARED_PASSWORD"], "s", "{id} lost what Redis reads");
        assert_eq!(env["TZ"], "UTC");
    }
}

#[test]
fn services_keep_the_variables_their_metrics_providers_read() {
    use pb::OtlpHttp;
    use pb::telemetry_destination::Kind;
    let mut runtime = with_sql(&["users"]);
    let creds = runtime
        .infra
        .as_mut()
        .unwrap()
        .credentials
        .as_mut()
        .unwrap();
    creds.sql_roles[0].password = Some(from_env("SHARED_TOKEN"));
    runtime.deployment.get_or_insert_default().observability = Some(pb::Observability {
        metrics: [
            pb::TelemetryDestination {
                rid: "unusable".into(),
                kind: None,
            },
            pb::TelemetryDestination {
                rid: "metrics".into(),
                kind: Some(Kind::OtlpHttp(OtlpHttp {
                    auth: Some(pb::RequestAuth {
                        method: Some(pb::request_auth::Method::Header(pb::HeaderAuth {
                            headers: [("authorization".to_string(), from_env("SHARED_TOKEN"))]
                                .into(),
                            ..Default::default()
                        })),
                    }),
                    endpoint: "https://otlp.example.com".into(),
                    ..Default::default()
                })),
            },
        ]
        .map(|d| pb::MetricsProvider {
            ..encore_runtimecfg::pb::MetricsProvider::from(d)
        })
        .into(),

        telemetry: Some(pb::Telemetry {
            ..Default::default()
        }),

        ..Default::default()
    });

    let plan = plan(
        &spec(vec![service("users"), infra_proxy()]),
        &runtime,
        &env(&[("SHARED_TOKEN", "t")]),
        all_free(),
    )
    .unwrap();

    assert_eq!(process(&plan, "users").env["SHARED_TOKEN"], "t");
}

#[test]
fn services_keep_the_variables_their_traces_destinations_read() {
    use pb::OtlpGrpc;
    use pb::telemetry_destination::Kind;
    let mut runtime = with_sql(&["users"]);
    let creds = runtime
        .infra
        .as_mut()
        .unwrap()
        .credentials
        .as_mut()
        .unwrap();
    creds.sql_roles[0].password = Some(from_env("SHARED_TOKEN"));
    runtime.deployment.get_or_insert_default().observability = Some(pb::Observability {
        tracing: (vec![
            pb::TelemetryDestination {
                rid: "unusable".into(),
                kind: None,
            },
            pb::TelemetryDestination {
                rid: "traces".into(),
                kind: Some(Kind::OtlpGrpc(OtlpGrpc {
                    auth: Some(pb::RequestAuth {
                        method: Some(pb::request_auth::Method::Header(pb::HeaderAuth {
                            headers: [("authorization".to_string(), from_env("SHARED_TOKEN"))]
                                .into(),
                            ..Default::default()
                        })),
                    }),
                    endpoint: "https://otlp.example.com".into(),
                    ..Default::default()
                })),
            },
        ])
        .into_iter()
        .map(encore_runtimecfg::pb::TracingProvider::from)
        .collect::<Vec<_>>(),

        telemetry: Some(pb::Telemetry {
            ..Default::default()
        }),

        ..Default::default()
    });

    let plan = plan(
        &spec(vec![service("users"), infra_proxy()]),
        &runtime,
        &env(&[("SHARED_TOKEN", "t")]),
        all_free(),
    )
    .unwrap();

    assert_eq!(process(&plan, "users").env["SHARED_TOKEN"], "t");
}

#[test]
fn without_an_infra_proxy_services_keep_the_variables_they_reach_sql_with() {
    let plan = plan(
        &spec(vec![service("users")]),
        &with_sql(&["users"]),
        &env(&[("DB_PASSWORD", "p")]),
        all_free(),
    )
    .unwrap();

    let users = process(&plan, "users");
    assert_eq!(users.env["DB_PASSWORD"], "p");
    assert_eq!(sql_server(&slice_of(users)), "db.internal:5432");
}

/// `json` gzipped and base64-encoded, as the platform encodes the one
/// variable it puts a deployment's secrets in.
fn gzipped(json: &str) -> String {
    let encoded =
        encore_runtimecfg::secretdata::encode(json.as_bytes(), pb::secret_data::Encoding::Gzip);
    String::from_utf8(encoded).unwrap()
}

/// What `data` resolves to in `env`.
fn resolved(env: &BTreeMap<String, String>, data: &pb::SecretData) -> Option<String> {
    use pb::secret_data::Source;
    let Some(Source::Env(var)) = &data.source else {
        unreachable!("read from the environment");
    };
    let embedded = pb::SecretData {
        source: Some(Source::Embedded(env.get(var)?.clone().into_bytes())),
        ..data.clone()
    };
    encore_runtimecfg::secretdata::resolve(&embedded)
        .ok()
        .map(|v| String::from_utf8(v).unwrap())
}

#[test]
fn secrets_sharing_one_variable_are_withheld_one_by_one() {
    use pb::secret_data::{Encoding, SubPath};
    use pb::service_auth::{AuthMethod, EncoreAuth};
    let secret = |key: &str| pb::SecretData {
        source: Some(pb::secret_data::Source::Env("SECRETS".into())),
        encoding: Encoding::Gzip as i32,
        sub_path: Some(SubPath::JsonKey(key.into())),
    };
    let mut runtime = with_sql(&["users"]);
    let infra = runtime.infra.as_mut().unwrap();
    let creds = infra.credentials.as_mut().unwrap();
    creds.sql_roles[0].password = Some(secret("sql.role"));
    creds.client_certs.clear();
    creds.sql_roles[0].client_cert_rid = None;
    infra
        .resources
        .as_mut()
        .unwrap()
        .app_secrets
        .push(pb::AppSecret {
            encore_name: "Stripe".into(),
            data: Some(secret("app.Stripe")),
            services: vec!["users".into()],
            ..Default::default()
        });
    runtime.deployment.as_mut().unwrap().auth_methods = vec![pb::ServiceAuth {
        auth_method: Some(AuthMethod::EncoreAuth(EncoreAuth {
            auth_keys: vec![pb::EncoreAuthKey {
                id: 1,
                data: Some(secret("auth.1")),
            }],
        })),
    }];
    let supervisor = env(&[(
        "SECRETS",
        &gzipped(r#"{"app.Stripe": "s", "auth.1": "k", "sql.role": "p"}"#),
    )]);

    let plan = plan(
        &spec(vec![service("users"), infra_proxy()]),
        &runtime,
        &supervisor,
        all_free(),
    )
    .unwrap();

    let read = |id: &str, key: &str| resolved(&process(&plan, id).env, &secret(key));
    for id in ["users", "infra-proxy"] {
        assert_eq!(read(id, "app.Stripe").as_deref(), Some("s"), "{id}");
        assert_eq!(read(id, "auth.1"), None, "{id} got a signing key");
    }
    assert_eq!(
        read("users", "sql.role"),
        None,
        "a service got a SQL password"
    );
    assert_eq!(read("infra-proxy", "sql.role").as_deref(), Some("p"));
}

#[test]
fn a_variable_a_withheld_secret_cannot_be_picked_out_of_is_withheld_whole() {
    use pb::secret_data::{Encoding, SubPath};
    let from = |var: &str, key: Option<&str>, encoding: Encoding| pb::SecretData {
        source: Some(pb::secret_data::Source::Env(var.into())),
        encoding: encoding as i32,
        sub_path: key.map(|k| SubPath::JsonKey(k.into())),
    };
    let password = |data| pb::SqlRole {
        rid: "role".into(),
        password: Some(data),
        ..Default::default()
    };
    let json = r#"{"a": "1", "b": "2"}"#;
    let cases = [
        // All of it is a password, and a key of it too.
        (
            vec![
                password(from("V", None, Encoding::None)),
                password(from("V", Some("a"), Encoding::None)),
            ],
            json.to_string(),
        ),
        // Read with two encodings.
        (
            vec![
                password(from("V", Some("a"), Encoding::None)),
                password(from("V", Some("b"), Encoding::Gzip)),
            ],
            json.to_string(),
        ),
        // Not JSON.
        (
            vec![password(from("V", Some("a"), Encoding::None))],
            "secret".to_string(),
        ),
    ];
    for (roles, value) in cases {
        let mut runtime = with_sql(&["users"]);
        let creds = runtime
            .infra
            .as_mut()
            .unwrap()
            .credentials
            .as_mut()
            .unwrap();
        creds.sql_roles = roles;
        let plan = plan(
            &spec(vec![service("users"), infra_proxy()]),
            &runtime,
            &env(&[("V", &value)]),
            all_free(),
        )
        .unwrap();
        assert!(!process(&plan, "users").env.contains_key("V"), "{value}");
        assert_eq!(process(&plan, "infra-proxy").env["V"], value);
    }
}

#[test]
fn a_sql_credential_overlapping_what_a_service_reads_reaches_the_services() {
    use pb::secret_data::SubPath;
    let mut runtime = with_sql(&["users"]);
    let infra = runtime.infra.as_mut().unwrap();
    infra.credentials.as_mut().unwrap().sql_roles[0].password = Some(from_env("SECRETS"));
    infra
        .resources
        .as_mut()
        .unwrap()
        .app_secrets
        .push(pb::AppSecret {
            encore_name: "Stripe".into(),
            data: Some(pb::SecretData {
                sub_path: Some(SubPath::JsonKey("Stripe".into())),
                ..from_env("SECRETS")
            }),
            services: vec!["users".into()],
            ..Default::default()
        });

    let plan = plan(
        &spec(vec![service("users"), infra_proxy()]),
        &runtime,
        &env(&[("SECRETS", r#"{"Stripe": "s"}"#)]),
        all_free(),
    )
    .unwrap();

    assert_eq!(process(&plan, "users").env["SECRETS"], r#"{"Stripe": "s"}"#);
}

/// A secret given to one service keeps a SQL credential it shares a key with
/// from the services it is given to only: every other gets neither.
#[test]
fn a_secret_given_to_one_service_reaches_no_other_through_a_sql_credential() {
    use pb::secret_data::SubPath;
    let key = || pb::SecretData {
        sub_path: Some(SubPath::JsonKey("shared".into())),
        ..from_env("SECRETS")
    };
    let mut runtime = with_sql(&["users"]);
    runtime.deployment = self::runtime(&["users", "billing"]).deployment;
    let infra = runtime.infra.as_mut().unwrap();
    infra.credentials.as_mut().unwrap().sql_roles[0].password = Some(key());
    infra
        .resources
        .as_mut()
        .unwrap()
        .app_secrets
        .push(pb::AppSecret {
            encore_name: "Stripe".into(),
            data: Some(key()),
            services: vec!["users".into()],
            ..Default::default()
        });

    let plan = plan(
        &spec(vec![service("users"), service("billing"), infra_proxy()]),
        &runtime,
        &env(&[("SECRETS", r#"{"shared": "s", "other": "o"}"#)]),
        all_free(),
    )
    .unwrap();

    let read = |id: &str| resolved(&process(&plan, id).env, &key());
    assert_eq!(read("users").as_deref(), Some("s"));
    assert_eq!(read("billing"), None, "billing read users' secret");
    assert_eq!(read("infra-proxy").as_deref(), Some("s"));
    // The rest of the variable reaches billing all the same.
    assert_eq!(process(&plan, "billing").env["SECRETS"], r#"{"other":"o"}"#);
}

/// A service's own secret never reaches another service's process, though
/// they share the variable it is read from.
#[test]
fn a_services_own_secret_reaches_no_other_service() {
    use pb::secret_data::SubPath;
    let key = |name: &str| pb::SecretData {
        sub_path: Some(SubPath::JsonKey(name.into())),
        ..from_env("SECRETS")
    };
    let mut runtime = hosting_all(&spec(vec![service("users"), service("billing")]));
    let resources = runtime
        .infra
        .get_or_insert_with(Default::default)
        .resources
        .get_or_insert_with(Default::default);
    for (name, services) in [("Stripe", vec!["users"]), ("Shared", vec!["*"])] {
        resources.app_secrets.push(pb::AppSecret {
            encore_name: name.into(),
            data: Some(key(name)),
            services: services.into_iter().map(String::from).collect(),
            ..Default::default()
        });
    }

    let plan = plan(
        &spec(vec![service("users"), service("billing")]),
        &runtime,
        &env(&[("SECRETS", r#"{"Stripe": "s", "Shared": "x"}"#)]),
        all_free(),
    )
    .unwrap();

    let read = |id: &str, name: &str| resolved(&process(&plan, id).env, &key(name));
    assert_eq!(read("users", "Stripe").as_deref(), Some("s"));
    assert_eq!(
        read("billing", "Stripe"),
        None,
        "billing read users' secret"
    );
    for id in ["users", "billing"] {
        assert_eq!(read(id, "Shared").as_deref(), Some("x"), "{id}");
    }
}

/// The keys a gateway signs its relays to other containers' gateways with
/// reach no process, as the keys calls are signed with do not.
#[test]
fn no_process_is_given_the_keys_relays_are_signed_with() {
    use pb::service_auth::{AuthMethod, EncoreAuth};
    let mut runtime = hosting_all(&spec(vec![service("users")]));
    runtime
        .deployment
        .as_mut()
        .unwrap()
        .service_discovery
        .get_or_insert_with(Default::default)
        .gateways
        .insert(
            "admin".into(),
            pb::service_discovery::GatewayLocation {
                base_url: "http://localhost:8071".into(),
                auth_methods: vec![pb::ServiceAuth {
                    auth_method: Some(AuthMethod::EncoreAuth(EncoreAuth {
                        auth_keys: vec![pb::EncoreAuthKey {
                            id: 7,
                            data: Some(from_env("RELAY_KEY")),
                        }],
                    })),
                }],
                origins: vec![],

                ..Default::default()
            },
        );

    let plan = plan(
        &spec(vec![service("users")]),
        &runtime,
        &env(&[("RELAY_KEY", "k")]),
        all_free(),
    )
    .unwrap();

    assert!(!process(&plan, "users").env.contains_key("RELAY_KEY"));
}

// --- the edge and gateway programs ---

fn edge_socket(name: &str) -> PathBuf {
    PathBuf::from(format!("{EDGE_DIR}/{name}"))
}

#[test]
fn stock_gateways_are_served_by_the_edge_alone() {
    let spec = spec(vec![service("users")]);
    let runtime = with_gateways(hosting_all(&spec), &["api", "admin"], &["api", "admin"]);
    let plan = plan(&spec, &runtime, &env(&[]), all_free()).unwrap();

    let edge = &plan.edge;
    assert_eq!(edge.external, Some("0.0.0.0:8080".parse().unwrap()));
    assert!(edge.programs.is_empty());
    assert!(edge.missing_programs.is_empty());
    // With no gateway program, there is nothing to sign for.
    assert_eq!(edge.signing_socket, None);
    let deployment = edge.slice.deployment.as_ref().unwrap();
    assert_eq!(deployment.hosted_gateways, ["gw:api", "gw:admin"]);
    assert!(plan.port_owner().is_none());
}

#[test]
fn with_several_gateways_the_edge_fronts_their_programs() {
    let spec = spec(vec![service("users"), program("edge"), program("partner")]);
    let runtime = with_gateways(
        hosting_all(&spec),
        &["api", "edge", "partner"],
        &["api", "edge", "partner"],
    );
    let plan = plan(&spec, &runtime, &env(&[("PORT", "3000")]), all_free()).unwrap();

    // The edge keeps the external port, and passes each program its
    // gateway's requests on its socket.
    let edge = &plan.edge;
    assert_eq!(edge.external, Some("0.0.0.0:3000".parse().unwrap()));
    assert_eq!(
        edge.programs,
        BTreeMap::from([
            ("edge".to_string(), edge_socket("gateway-edge.sock")),
            ("partner".to_string(), edge_socket("gateway-partner.sock")),
        ])
    );
    assert_eq!(edge.signing_socket, Some(edge_socket("signing.sock")));
    assert!(plan.port_owner().is_none());

    let program = process(&plan, "edge");
    assert_eq!(program.service.as_deref(), Some("edge"));
    assert_eq!(program.gateway.as_deref(), Some("edge"));
    assert_eq!(program.listen, None);
    assert_eq!(program.socket, Some(edge_socket("gateway-edge.sock")));
    let env = &program.env;
    assert_eq!(
        env[GATEWAY_LISTEN_ENV],
        format!("unix:{EDGE_DIR}/gateway-edge.sock")
    );
    assert_eq!(env[GATEWAY_BEHIND_FRONT_ENV], "1");
    assert_eq!(env[SIGNING_SOCKET_ENV], format!("{EDGE_DIR}/signing.sock"));
    assert_eq!(env[SERVICE_ENV], "edge");
    // It serves no endpoints of its own.
    for var in [LISTEN_ADDR_ENV, PORT_ENV] {
        assert!(!env.contains_key(var), "the program got {var}");
    }
    assert_eq!(
        program.readiness.as_ref().unwrap().probe,
        Probe::Unix(edge_socket("gateway-edge.sock"))
    );
    assert_eq!(program.stop_timeout, Duration::from_secs(7));
    assert_eq!(
        plan.units()[&UnitName::new("edge")].description.as_deref(),
        Some("gateway program edge")
    );

    let slice = slice_of(program);
    let deployment = slice.deployment.unwrap();
    assert_eq!(deployment.hosted_gateways, ["gw:edge"]);
    let hosted: Vec<_> = deployment.hosted_services.iter().map(|h| &h.name).collect();
    assert_eq!(hosted, ["edge"]);
    // Its gateway dials the services itself; its code calls them through
    // egress, which signs what it calls.
    let gateway_program = deployment.gateway_program.unwrap();
    let forwarded = &gateway_program.service_discovery.unwrap().services["users"];
    assert_eq!(forwarded.base_url, "http://127.0.0.1:40001");
    let called = &deployment.service_discovery.unwrap().services["users"];
    assert_eq!(called.base_url, "http://127.0.0.1:40000/users");

    // A program down does not keep the services, or the other gateways, from
    // serving: neither waits for the other.
    assert!(process(&plan, "users").after.is_empty());
    assert!(program.after.is_empty());
}

#[test]
fn a_lone_gateway_program_leaves_the_port_to_the_edge_when_it_relays() {
    let spec = spec(vec![service("users"), program("edge")]);
    let mut runtime = with_gateways(hosting_all(&spec), &["api", "edge"], &["edge"]);
    runtime
        .deployment
        .as_mut()
        .unwrap()
        .service_discovery
        .get_or_insert_with(Default::default)
        .gateways
        .insert(
            "api".into(),
            pb::service_discovery::GatewayLocation {
                base_url: "http://127.0.0.1:8071".into(),
                auth_methods: vec![],
                origins: vec!["https://api.example.com".into()],

                ..Default::default()
            },
        );
    let plan = plan(&spec, &runtime, &env(&[("PORT", "3000")]), all_free()).unwrap();

    // The `api` gateway runs in another container, which only the edge
    // relays to: it keeps the port and fronts the program.
    assert!(plan.port_owner().is_none());
    assert_eq!(plan.edge.external, Some("0.0.0.0:3000".parse().unwrap()));
    assert_eq!(
        plan.edge.programs,
        BTreeMap::from([("edge".to_string(), edge_socket("gateway-edge.sock"))])
    );
    // Its slice says where.
    let discovery = plan.edge.slice.deployment.as_ref().unwrap();
    let discovery = discovery.service_discovery.as_ref().unwrap();
    assert_eq!(discovery.gateways["api"].base_url, "http://127.0.0.1:8071");
}

#[test]
fn a_lone_gateway_program_owns_the_port_when_a_service_hosts_a_frontend() {
    let spec = spec(vec![service("users"), program("edge")]);
    let mut runtime = with_gateways(hosting_all(&spec), &["edge"], &["edge"]);
    let resources = runtime.infra.as_mut().unwrap().resources.as_mut().unwrap();
    resources.frontends.push(pb::Frontend {
        rid: "fe:users".into(),
        encore_name: "users".into(),
        service: "users".into(),
        origins: vec!["https://users.example.com".into()],
    });
    let plan = plan(&spec, &runtime, &env(&[("PORT", "3000")]), all_free()).unwrap();

    // The edge serves no frontend (gateway ADR 0008): `users` is reached
    // through the program's gateway, which owns the port, as without it.
    assert_eq!(plan.port_owner().map(|p| p.id.as_str()), Some("edge"));
    assert_eq!(plan.edge.external, None);
    // Nor does its slice have the frontend.
    let resources = plan.edge.slice.infra.as_ref().unwrap();
    let resources = resources.resources.as_ref().unwrap();
    assert!(resources.frontends.is_empty());
}

#[test]
fn a_lone_gateway_program_owns_the_external_port() {
    let spec = spec(vec![service("users"), program("edge"), infra_proxy()]);
    let runtime = with_gateways(hosting_all(&spec), &["api", "edge"], &["edge"]);
    let plan = plan(&spec, &runtime, &env(&[("PORT", "3000")]), all_free()).unwrap();

    // The edge serves egress only.
    assert_eq!(plan.edge.external, None);
    assert_eq!(plan.edge.egress, ephemeral(0));
    assert!(plan.edge.programs.is_empty());
    assert_eq!(plan.edge.signing_socket, Some(edge_socket("signing.sock")));

    let program = process(&plan, "edge");
    assert_eq!(plan.port_owner().map(|p| p.id.as_str()), Some("edge"));
    assert_eq!(program.listen, Some("0.0.0.0:3000".parse().unwrap()));
    assert_eq!(program.socket, None);
    assert_eq!(program.env[GATEWAY_LISTEN_ENV], "tcp:0.0.0.0:3000");
    assert!(!program.env.contains_key(GATEWAY_BEHIND_FRONT_ENV));
    assert_eq!(
        program.env[SIGNING_SOCKET_ENV],
        format!("{EDGE_DIR}/signing.sock")
    );
    assert_eq!(
        program.readiness.as_ref().unwrap().probe,
        Probe::Tcp(loopback(3000))
    );
    // On the container's address, when it is given one, probed there.
    let plan = self::plan(
        &spec,
        &runtime,
        &env(&[("PORT", "3000"), (LISTEN_ADDR_ENV, "127.0.0.1:9000")]),
        all_free(),
    )
    .unwrap();
    let owner = process(&plan, "edge");
    assert_eq!(owner.listen, Some(loopback(9000)));
    assert_eq!(owner.env[GATEWAY_LISTEN_ENV], "tcp:127.0.0.1:9000");
    assert_eq!(
        owner.readiness.as_ref().unwrap().probe,
        Probe::Tcp(loopback(9000))
    );
    // On every IPv6 interface, probed on IPv6's loopback, as a socket on
    // `[::]` may take no IPv4 connections.
    let plan = self::plan(
        &spec,
        &runtime,
        &env(&[(LISTEN_ADDR_ENV, "[::]:9000")]),
        all_free(),
    )
    .unwrap();
    let owner = process(&plan, "edge");
    assert_eq!(owner.listen, Some("[::]:9000".parse().unwrap()));
    assert_eq!(
        owner.readiness.as_ref().unwrap().probe,
        Probe::Tcp("[::1]:9000".parse().unwrap())
    );

    // It answers what the edge would there: healthz, pushes and calls for the
    // services beside it.
    let deployment = slice_of(program).deployment.unwrap();
    let hosted: Vec<_> = deployment.hosted_services.iter().map(|h| &h.name).collect();
    assert_eq!(hosted, ["edge"]);
    let colocated = deployment.gateway_program.unwrap().colocated_services;
    let colocated: Vec<_> = colocated.iter().map(|h| &h.name).collect();
    assert_eq!(colocated, ["users"]);

    // The way into the container, it starts before the services and stops
    // after them, as it drains; after the infra proxy, as a service.
    assert!(process(&plan, "users").after.contains("edge"));
    assert!(program.after.contains("infra-proxy"));
    let order = plan.start_order();
    let pos = |id: &str| order.iter().position(|o| o == id).unwrap();
    assert!(pos("infra-proxy") < pos("edge"));
    assert!(pos("edge") < pos("users"));
}

#[test]
fn a_gateway_with_code_is_never_served_without_its_program() {
    // `partner` has code, and its program is in another image; `edge`'s is
    // in this one, but its service is not hosted here.
    let image = pb::ContainerSpec {
        gateways_with_code: vec!["partner".into(), "edge".into()],
        gateway_cors: Default::default(),
        ..spec(vec![service("users"), program("edge")])
    };
    let runtime = with_gateways(
        runtime(&["users"]),
        &["api", "edge", "partner"],
        &["api", "edge", "partner"],
    );
    let plan = plan(&image, &runtime, &env(&[]), all_free()).unwrap();

    let ids: Vec<_> = plan.processes.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, ["users"]);
    assert_eq!(
        plan.edge.missing_programs,
        BTreeSet::from(["edge".to_string(), "partner".to_string()])
    );
    assert!(plan.edge.programs.is_empty());
    assert_eq!(plan.edge.signing_socket, None);
    assert!(plan.edge.external.is_some());
}

#[test]
fn a_gateway_process_in_the_spec_is_passed_over() {
    let gateway = pb::Process {
        id: "gateway".into(),
        command: vec!["/encore/bin/gateway".into()],
        role: Role::Gateway as i32,
        ..Default::default()
    };
    let mut users = service("users");
    users.after = vec!["gateway".into()];
    let plan = planned(&spec(vec![users, gateway]), &env(&[]));
    let ids: Vec<_> = plan.processes.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, ["users"]);
    assert!(process(&plan, "users").after.is_empty());
    assert!(plan.edge.external.is_some());
}

#[test]
fn a_spec_with_no_processes_is_the_edge_alone() {
    let runtime = with_gateways(runtime(&[]), &["api"], &["api"]);
    let plan = plan(&spec(vec![]), &runtime, &env(&[]), all_free()).unwrap();
    assert!(plan.processes.is_empty());
    assert_eq!(plan.edge.external, Some("0.0.0.0:8080".parse().unwrap()));
    assert_eq!(plan.edge.egress, ephemeral(0));
}

#[test]
fn a_program_socket_too_long_for_its_name_is_named_by_position() {
    let long = "g".repeat(120);
    let spec = spec(vec![service("users"), program(&long)]);
    let runtime = with_gateways(hosting_all(&spec), &["api", &long], &["api", &long]);
    let plan = plan(&spec, &runtime, &env(&[]), all_free()).unwrap();
    assert_eq!(plan.edge.programs[&long], edge_socket("1.gateway"));
    assert_eq!(process(&plan, &long).socket, Some(edge_socket("1.gateway")));
}

// --- workers ---

/// The process of `service`'s Worker `worker`.
fn worker(service: &str, worker: &str) -> pb::Process {
    pb::Process {
        id: format!("{service}.{worker}"),
        command: vec![format!("/app/{service}/bin/{worker}")],
        working_dir: Some(format!("/app/{service}")),
        role: Role::Worker as i32,
        service: service.into(),
        worker: worker.into(),
        ..Default::default()
    }
}

/// `runtime`, running the Workers `workers` too.
fn running(mut runtime: pb::RuntimeConfig, workers: &[&str]) -> pb::RuntimeConfig {
    runtime.deployment.get_or_insert_default().hosted_workers =
        workers.iter().map(|w| w.to_string()).collect();
    runtime
}

#[test]
fn a_worker_gets_its_services_slice_and_name_but_no_address() {
    let plan = plan(
        &spec(vec![service("orders"), worker("orders", "indexer")]),
        &running(runtime(&["orders"]), &["orders.indexer"]),
        &env(&[]),
        all_free(),
    )
    .unwrap();
    let indexer = process(&plan, "orders.indexer");
    assert_eq!(indexer.role, Role::Worker);
    assert_eq!(indexer.service.as_deref(), Some("orders"));
    assert_eq!(indexer.env[SERVICE_ENV], "orders");
    assert_eq!(indexer.env[WORKER_ENV], "indexer");
    assert_eq!(indexer.listen, None);
    assert_eq!(indexer.readiness, None, "ready once started");
    assert!(!indexer.env.contains_key(LISTEN_ADDR_ENV));
    assert!(!indexer.env.contains_key(PORT_ENV));
    // Healthz checks it by its process's state.
    assert_eq!(
        plan.edge.workers,
        BTreeSet::from(["orders.indexer".to_string()])
    );

    let slice = slice_of(indexer);
    let hosted = &slice.deployment.unwrap().hosted_services;
    assert_eq!(hosted.len(), 1);
    assert_eq!(hosted[0].name, "orders");
    assert_eq!(hosted[0].worker.as_deref(), Some("indexer"));
    // The main process is not told it is a Worker.
    let orders = slice_of(process(&plan, "orders"));
    assert_eq!(orders.deployment.unwrap().hosted_services[0].worker, None);
}

#[test]
fn a_worker_does_not_inherit_the_containers_listen_addr() {
    let plan = plan(
        &spec(vec![service("orders"), worker("orders", "indexer")]),
        &running(runtime(&["orders"]), &["orders.indexer"]),
        &env(&[(LISTEN_ADDR_ENV, "127.0.0.1:8072")]),
        all_free(),
    )
    .unwrap();
    assert!(
        !process(&plan, "orders.indexer")
            .env
            .contains_key(LISTEN_ADDR_ENV)
    );
}

#[test]
fn only_the_workers_the_runtime_config_lists_run_with_or_without_their_service() {
    let image = spec(vec![
        service("orders"),
        worker("orders", "indexer"),
        worker("orders", "mailer"),
    ]);
    let plan = plan(
        &image,
        &running(runtime(&[]), &["orders.indexer"]),
        &env(&[]),
        all_free(),
    )
    .unwrap();
    let ids: Vec<_> = plan.processes.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, ["orders.indexer"]);

    let err = plan_err_with(&image, &running(runtime(&[]), &["orders.billing"]));
    assert!(err.contains("orders.billing"), "{err}");
    assert!(err.contains("orders.indexer, orders.mailer"), "{err}");
}

fn plan_err_with(spec: &pb::ContainerSpec, runtime: &pb::RuntimeConfig) -> String {
    plan(spec, runtime, &env(&[]), all_free())
        .unwrap_err()
        .to_string()
}

#[test]
fn a_worker_stops_within_the_runtime_configs_graceful_shutdown() {
    let temporal = worker("orders", "temporal");
    let mut cfg = running(runtime(&[]), &["orders.temporal", "orders.indexer"]);
    cfg.deployment.as_mut().unwrap().graceful_shutdown = Some(pb::GracefulShutdown {
        total: Some(prost_types::Duration {
            seconds: 8,
            nanos: 0,
        }),
        ..Default::default()
    });
    let plan = plan(
        &spec(vec![temporal, worker("orders", "indexer")]),
        &cfg,
        &env(&[]),
        all_free(),
    )
    .unwrap();
    for id in ["orders.temporal", "orders.indexer"] {
        assert_eq!(
            process(&plan, id).stop_timeout,
            Duration::from_secs(8) + STOP_MARGIN,
            "{id}"
        );
        let slice = slice_of(process(&plan, id));
        let total = slice.deployment.unwrap().graceful_shutdown.unwrap().total;
        assert_eq!(total.map(|t| t.seconds), Some(8), "{id}");
    }
}

#[test]
fn the_image_assigns_subscriptions_and_a_workers_pushes_reach_its_own_socket() {
    let mut image = spec(vec![service("orders"), worker("orders", "indexer")]);
    image.worker_subscriptions = vec![pb::WorkerSubscription {
        topic: String::new(),
        subscription: String::new(),
        service: "orders".into(),
        worker: "indexer".into(),
    }];
    // One push subscription, which the image assigns to the Worker: the
    // config's topic and subscription names are empty, as `pushing` writes
    // them, and match the assignment's.
    let mut runtime = running(pushing(&["orders"], &[]), &["orders.indexer"]);
    let subs = &mut runtime
        .infra
        .as_mut()
        .unwrap()
        .resources
        .as_mut()
        .unwrap()
        .pubsub_clusters[0]
        .subscriptions;
    subs[0].push_only = true;

    let plan = plan(&image, &runtime, &env(&[]), all_free()).unwrap();
    let socket = format!("{PUSH_DIR}/orders.indexer.sock");
    let indexer = process(&plan, "orders.indexer");
    assert_eq!(indexer.push_socket, Some(PathBuf::from(&socket)));
    assert_eq!(process(&plan, "orders").push_socket, None);

    // Every process is told the Worker consumes it.
    for id in ["orders", "orders.indexer"] {
        let slice = slice_of(process(&plan, id));
        let sub = &slice.infra.unwrap().resources.unwrap().pubsub_clusters[0].subscriptions[0];
        assert_eq!(sub.worker.as_deref(), Some("indexer"), "{id}");
    }

    // The edge delivers the Worker's pushes to its socket, naming its
    // service and itself.
    let edge = plan.edge.slice.deployment.unwrap();
    let delivered: Vec<_> = edge
        .hosted_services
        .iter()
        .map(|h| {
            (
                h.name.as_str(),
                h.worker.as_deref(),
                h.push_socket.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        delivered,
        [
            ("orders", None, None),
            ("orders", Some("indexer"), Some(socket.as_str()))
        ]
    );
}

#[test]
fn a_worker_starts_after_the_infra_proxy_and_stops_before_it() {
    let proxy = pb::Process {
        id: "infra-proxy".into(),
        command: vec!["/encore/bin/infra-proxy".into()],
        role: Role::InfraProxy as i32,
        ..Default::default()
    };
    let plan = plan(
        &spec(vec![proxy, worker("orders", "indexer")]),
        &running(runtime(&[]), &["orders.indexer"]),
        &env(&[]),
        all_free(),
    )
    .unwrap();
    assert!(
        process(&plan, "orders.indexer")
            .after
            .contains("infra-proxy")
    );
    assert_eq!(plan.start_order(), ["infra-proxy", "orders.indexer"]);
}

#[test]
fn services_keep_the_variables_their_auth_headers_read() {
    use pb::OtlpHttp;
    use pb::telemetry_destination::Kind;
    let mut runtime = with_sql(&["users"]);
    let creds = runtime
        .infra
        .as_mut()
        .unwrap()
        .credentials
        .as_mut()
        .unwrap();
    creds.sql_roles[0].password = Some(from_env("SHARED_TOKEN"));
    runtime.deployment.get_or_insert_default().observability = Some(pb::Observability {
        metrics: [
            pb::TelemetryDestination {
                rid: "unusable".into(),
                kind: None,
            },
            pb::TelemetryDestination {
                rid: "metrics".into(),
                kind: Some(Kind::OtlpHttp(OtlpHttp {
                    auth: Some(pb::RequestAuth {
                        method: Some(pb::request_auth::Method::Header(pb::HeaderAuth {
                            headers: [("authorization".into(), from_env("SHARED_TOKEN"))].into(),
                            ..Default::default()
                        })),
                    }),
                    endpoint: "https://otlp.example.com".into(),
                    ..Default::default()
                })),
            },
        ]
        .map(|d| pb::MetricsProvider {
            ..encore_runtimecfg::pb::MetricsProvider::from(d)
        })
        .into(),

        telemetry: Some(pb::Telemetry {
            ..Default::default()
        }),

        ..Default::default()
    });

    let plan = plan(
        &spec(vec![service("users"), infra_proxy()]),
        &runtime,
        &env(&[("SHARED_TOKEN", "t")]),
        all_free(),
    )
    .unwrap();

    assert_eq!(process(&plan, "users").env["SHARED_TOKEN"], "t");
    let slice = slice_of(process(&plan, "users"));
    let provider = &slice.deployment.unwrap().observability.unwrap().metrics[1];
    let Some(pb::metrics_provider::Provider::OtlpHttp(endpoint)) = &provider.provider else {
        panic!("missing HTTP destination")
    };
    assert!(endpoint.auth.is_some());
}

#[test]
#[allow(deprecated)]
fn grpc_auth_secrets_keep_their_packed_variable_keys() {
    for legacy_auth in [false, true] {
        use pb::secret_data::{Encoding, SubPath};
        let secret = |key: &str| pb::SecretData {
            source: Some(pb::secret_data::Source::Env("OTLP_PACKED_SECRETS".into())),
            encoding: Encoding::Gzip as i32,
            sub_path: Some(SubPath::JsonKey(key.into())),
        };
        let mut runtime = with_sql(&["users"]);
        let infra = runtime.infra.as_mut().unwrap();
        let creds = infra.credentials.as_mut().unwrap();
        creds.sql_roles[0].password = Some(secret("telemetry"));
        creds.sql_roles.push(pb::SqlRole {
            rid: "second".into(),
            password: Some(secret("second")),
            ..Default::default()
        });
        creds.sql_roles.push(pb::SqlRole {
            rid: "private".into(),
            password: Some(secret("sql")),
            ..Default::default()
        });
        creds.sql_roles.push(pb::SqlRole {
            rid: "legacy".into(),
            password: Some(secret("legacy")),
            ..Default::default()
        });
        runtime.deployment.as_mut().unwrap().observability = Some(pb::Observability {
            tracing: vec![pb::TracingProvider::from(pb::TelemetryDestination {
                rid: "traces".into(),
                kind: Some(pb::telemetry_destination::Kind::OtlpGrpc(pb::OtlpGrpc {
                    endpoint: "https://customer.example".into(),
                    auth: Some(pb::RequestAuth {
                        method: Some(pb::request_auth::Method::Header(pb::HeaderAuth {
                            headers: [
                                ("authorization".into(), secret("telemetry")),
                                ("x-api-key".into(), secret("second")),
                            ]
                            .into(),
                            ..Default::default()
                        })),
                    }),
                    headers: [("x-legacy".into(), secret("legacy"))].into(),
                    public_headers: [("x-team".into(), "OTLP_PACKED_SECRETS.sql".into())].into(),
                })),
            })],
            ..Default::default()
        });
        if legacy_auth {
            let obs = runtime
                .deployment
                .as_mut()
                .unwrap()
                .observability
                .as_mut()
                .unwrap();
            let Some(pb::tracing_provider::Provider::OtlpGrpc(g)) = &mut obs.tracing[0].provider
            else {
                panic!("missing gRPC")
            };
            g.auth = Some(pb::RequestAuth {
                method: Some(pb::request_auth::Method::Header(pb::HeaderAuth {
                    name: "authorization".into(),
                    value: Some(secret("telemetry")),
                    ..Default::default()
                })),
            });
            g.headers.insert("x-api-key".into(), secret("second"));
        }
        let supervisor = env(&[(
            "OTLP_PACKED_SECRETS",
            &gzipped(
                r#"{"telemetry":"Bearer token","second":"second-token","sql":"private","legacy":"legacy-token"}"#,
            ),
        )]);
        let plan = plan(
            &spec(vec![service("users"), infra_proxy()]),
            &runtime,
            &supervisor,
            all_free(),
        )
        .unwrap();
        let env = &process(&plan, "users").env;
        assert_eq!(
            resolved(env, &secret("telemetry")).as_deref(),
            Some("Bearer token")
        );
        assert_eq!(
            resolved(env, &secret("second")).as_deref(),
            Some("second-token")
        );
        assert_eq!(resolved(env, &secret("sql")), None);
        assert_eq!(
            resolved(env, &secret("legacy")).as_deref(),
            Some("legacy-token")
        );
    }
}

// --- env vars ---

/// `runtime`, giving the env var `name` the value `value` for `services`.
fn giving(
    mut runtime: pb::RuntimeConfig,
    name: &str,
    services: &[&str],
    value: pb::SecretData,
) -> pb::RuntimeConfig {
    let resources = runtime
        .infra
        .get_or_insert_default()
        .resources
        .get_or_insert_default();
    resources.env_vars.push(pb::EnvVar {
        name: name.into(),
        services: services.iter().map(|s| s.to_string()).collect(),
        value: Some(value),
        template: None,
    });
    runtime
}

/// `runtime`, giving the env var `name` for `services` the value `parts`:
/// text, or after `$` the name of an app secret whose value goes there.
fn giving_template(
    mut runtime: pb::RuntimeConfig,
    name: &str,
    services: &[&str],
    parts: &[&str],
) -> pb::RuntimeConfig {
    use pb::env_var::template::{Part as P, part::Part};
    let resources = runtime
        .infra
        .get_or_insert_default()
        .resources
        .get_or_insert_default();
    resources.env_vars.push(pb::EnvVar {
        name: name.into(),
        services: services.iter().map(|s| s.to_string()).collect(),
        value: None,
        template: Some(pb::env_var::Template {
            parts: parts
                .iter()
                .map(|p| P {
                    part: Some(match p.strip_prefix('$') {
                        Some(secret) => Part::Secret(secret.into()),
                        None => Part::Text(p.to_string()),
                    }),
                })
                .collect(),
        }),
    });
    runtime
}

/// `runtime`, giving the app secret `name` to `services`.
fn giving_secret(
    mut runtime: pb::RuntimeConfig,
    name: &str,
    services: &[&str],
    data: pb::SecretData,
) -> pb::RuntimeConfig {
    let resources = runtime
        .infra
        .get_or_insert_default()
        .resources
        .get_or_insert_default();
    resources.app_secrets.push(pb::AppSecret {
        rid: format!("secret:{name}:{}", services.join(",")),
        encore_name: name.into(),
        data: Some(data),
        services: services.iter().map(|s| s.to_string()).collect(),
    });
    runtime
}

fn plain(value: &str) -> pb::SecretData {
    pb::SecretData {
        source: Some(pb::secret_data::Source::Embedded(value.as_bytes().to_vec())),
        ..Default::default()
    }
}

/// A value read from the JSON key `key` of the variable `var`.
fn from_key(var: &str, key: &str) -> pb::SecretData {
    pb::SecretData {
        source: Some(pb::secret_data::Source::Env(var.into())),
        sub_path: Some(pb::secret_data::SubPath::JsonKey(key.into())),
        ..Default::default()
    }
}

/// A container running `users` with its Worker `indexer`, the gateway
/// program `edge`, `billing` and the sidecar `shipper`.
fn env_var_image() -> pb::ContainerSpec {
    spec(vec![
        service("users"),
        worker("users", "indexer"),
        program("edge"),
        service("billing"),
        sidecar("shipper", &[]),
    ])
}

fn env_var_runtime() -> pb::RuntimeConfig {
    running(runtime(&["users", "edge", "billing"]), &["users.indexer"])
}

#[test]
fn each_process_of_a_service_gets_its_env_vars_over_the_containers() {
    let runtime = giving(
        giving(
            env_var_runtime(),
            "LOG_LEVEL",
            &["users", "edge"],
            plain("debug"),
        ),
        "LOG_LEVEL",
        &["billing"],
        plain("warn"),
    );
    let runtime = giving(runtime, "FEATURE", &["users"], plain("on"));
    let plan = plan(
        &env_var_image(),
        &runtime,
        &env(&[("LOG_LEVEL", "info"), ("TZ", "UTC")]),
        all_free(),
    )
    .unwrap();

    for (id, log_level) in [
        ("users", "debug"),
        ("users.indexer", "debug"),
        ("edge", "debug"),
        ("billing", "warn"),
        // Not a service's process: the container's.
        ("shipper", "info"),
    ] {
        let env = &process(&plan, id).env;
        assert_eq!(env["LOG_LEVEL"], log_level, "{id}");
        assert_eq!(env["TZ"], "UTC", "{id}");
    }
    assert_eq!(process(&plan, "users").env["FEATURE"], "on");
    assert_eq!(process(&plan, "users.indexer").env["FEATURE"], "on");
    for id in ["edge", "billing", "shipper"] {
        assert!(!process(&plan, id).env.contains_key("FEATURE"), "{id}");
    }

    // The slices leave them out: the environment is where they are read.
    for id in ["users", "users.indexer", "edge", "billing"] {
        let slice = slice_of(process(&plan, id));
        let resources = slice.infra.unwrap().resources.unwrap();
        assert!(resources.env_vars.is_empty(), "{id}'s slice has env vars");
    }
    let edge = plan.edge.slice.infra.as_ref().unwrap().resources.as_ref();
    assert!(edge.unwrap().env_vars.is_empty());
}

#[test]
fn an_env_var_read_from_a_secret_is_resolved_and_its_secret_withheld() {
    let secrets = r#"{"users_token": "u", "billing_token": "b", "other": "o"}"#;
    let runtime = giving(
        giving(
            env_var_runtime(),
            "TOKEN",
            &["users"],
            from_key("SECRETS", "users_token"),
        ),
        "TOKEN",
        &["billing"],
        from_key("SECRETS", "billing_token"),
    );
    let plan = plan(
        &env_var_image(),
        &runtime,
        &env(&[("SECRETS", secrets)]),
        all_free(),
    )
    .unwrap();

    assert_eq!(process(&plan, "users").env["TOKEN"], "u");
    assert_eq!(process(&plan, "users.indexer").env["TOKEN"], "u");
    assert_eq!(process(&plan, "billing").env["TOKEN"], "b");
    assert!(!process(&plan, "edge").env.contains_key("TOKEN"));

    // No service reads them from the variable: the supervisor did. The rest
    // of it still reaches them.
    let read = |id: &str, key: &str| {
        let value = process(&plan, id).env["SECRETS"].clone();
        encore_runtimecfg::secretdata::resolve_with(&from_key("SECRETS", key), |_| {
            Some(value.clone())
        })
    };
    for id in ["users", "users.indexer", "edge", "billing"] {
        assert!(read(id, "users_token").is_err(), "{id} holds users_token");
        assert!(
            read(id, "billing_token").is_err(),
            "{id} holds billing_token"
        );
        assert_eq!(read(id, "other").unwrap(), b"o", "{id}");
    }
}

#[test]
fn an_env_var_that_fails_to_resolve_fails_the_plan_naming_it_not_its_value() {
    let runtime = giving(
        env_var_runtime(),
        "TOKEN",
        &["users"],
        from_key("SECRETS", "missing"),
    );
    let err = plan(
        &env_var_image(),
        &runtime,
        &env(&[("SECRETS", r#"{"other": "hunter2"}"#)]),
        all_free(),
    )
    .unwrap_err();
    assert!(matches!(err, PlanError::EnvVarValue(_)), "{err}");
    let message = err.to_string();
    assert!(message.contains("\"TOKEN\""), "{message}");
    assert!(message.contains("JSON key not found"), "{message}");
    assert!(!message.contains("hunter2"), "{message}");

    let binary = giving(
        env_var_runtime(),
        "BLOB",
        &["users"],
        pb::SecretData {
            source: Some(pb::secret_data::Source::Embedded(vec![0xff])),
            ..Default::default()
        },
    );
    let err = plan(&env_var_image(), &binary, &env(&[]), all_free()).unwrap_err();
    assert!(err.to_string().contains("\"BLOB\""), "{err}");
}

#[test]
fn an_env_var_template_reads_each_services_own_secret() {
    let runtime = giving_template(
        env_var_runtime(),
        "DATABASE_URL",
        &["*"],
        &["postgres://app:", "$DbPassword", "@db"],
    );
    // A service-scoped secret: one value for each service.
    let runtime = giving_secret(runtime, "DbPassword", &["users"], plain("u"));
    let runtime = giving_secret(runtime, "DbPassword", &["edge"], plain("e"));
    let runtime = giving_secret(
        runtime,
        "DbPassword",
        &["billing"],
        from_key("SECRETS", "billing"),
    );
    let plan = plan(
        &env_var_image(),
        &runtime,
        &env(&[("SECRETS", r#"{"billing": "b"}"#)]),
        all_free(),
    )
    .unwrap();
    for (id, url) in [
        ("users", "postgres://app:u@db"),
        ("users.indexer", "postgres://app:u@db"),
        ("edge", "postgres://app:e@db"),
        ("billing", "postgres://app:b@db"),
    ] {
        assert_eq!(process(&plan, id).env["DATABASE_URL"], url, "{id}");
    }
    assert!(!process(&plan, "shipper").env.contains_key("DATABASE_URL"));
}

#[test]
fn an_env_var_template_reading_a_secret_a_service_is_not_given_fails_the_plan() {
    let runtime = giving_template(env_var_runtime(), "TOKEN", &["users"], &["$Token"]);
    let runtime = giving_secret(runtime, "Token", &["billing"], plain("hunter2"));
    let err = plan(&env_var_image(), &runtime, &env(&[]), all_free()).unwrap_err();
    assert!(matches!(err, PlanError::EnvVarValue(_)), "{err}");
    let message = err.to_string();
    assert!(message.contains("\"TOKEN\""), "{message}");
    assert!(message.contains("\"Token\""), "{message}");
    assert!(!message.contains("hunter2"), "{message}");
}

#[test]
fn an_env_var_for_every_service_is_under_a_services_own() {
    let runtime = giving(env_var_runtime(), "STAGE", &["*"], plain("root"));
    let runtime = giving(runtime, "STAGE", &["billing"], plain("billing"));
    let plan = plan(
        &env_var_image(),
        &runtime,
        &env(&[("STAGE", "container")]),
        all_free(),
    )
    .unwrap();
    for (id, stage) in [
        ("users", "root"),
        ("users.indexer", "root"),
        ("edge", "root"),
        ("billing", "billing"),
        // Not a service's process: the container's.
        ("shipper", "container"),
    ] {
        assert_eq!(process(&plan, id).env["STAGE"], stage, "{id}");
    }
}

#[test]
fn an_env_var_for_every_service_that_each_replaces_is_not_resolved() {
    // Its variable is not set, so resolving it would fail the plan.
    let mut runtime = giving(
        env_var_runtime(),
        "TOKEN",
        &["*"],
        from_key("UNSET_SECRETS", "token"),
    );
    for service in ["users", "edge", "billing"] {
        runtime = giving(runtime, "TOKEN", &[service], plain(service));
    }
    let plan = plan(&env_var_image(), &runtime, &env(&[]), all_free()).unwrap();
    assert_eq!(process(&plan, "users.indexer").env["TOKEN"], "users");
}

#[test]
fn an_env_var_of_a_service_not_running_here_is_not_resolved() {
    // `orders` runs in another container, whose supervisor resolves it.
    let mut runtime = giving(
        env_var_runtime(),
        "TOKEN",
        &["orders"],
        from_key("ORDERS_SECRETS", "token"),
    );
    runtime
        .deployment
        .as_mut()
        .unwrap()
        .service_discovery
        .get_or_insert_default()
        .services
        .insert("orders".into(), Default::default());
    let plan = plan(&env_var_image(), &runtime, &env(&[]), all_free()).unwrap();
    for p in &plan.processes {
        assert!(!p.env.contains_key("TOKEN"), "{}", p.id);
    }
}

#[test]
fn env_vars_the_runtime_config_cannot_give_fail_the_plan() {
    let err = |runtime: pb::RuntimeConfig| {
        plan(&env_var_image(), &runtime, &env(&[]), all_free())
            .unwrap_err()
            .to_string()
    };
    let invalid = err(giving(env_var_runtime(), "A-B", &["users"], plain("x")));
    assert!(invalid.contains("not a valid name"), "{invalid}");

    let twice = err(giving(
        giving(env_var_runtime(), "A", &["users"], plain("1")),
        "A",
        &["users", "billing"],
        plain("2"),
    ));
    assert!(twice.contains("twice"), "{twice}");

    // Neither the image nor the runtime config knows it.
    let unknown = err(giving(env_var_runtime(), "A", &["user"], plain("x")));
    assert!(unknown.contains("\"user\""), "{unknown}");

    // A service of the image's the container does not host is no unknown one.
    let not_hosted = giving(
        running(runtime(&["users"]), &[]),
        "A",
        &["billing"],
        plain("x"),
    );
    assert!(plan(&env_var_image(), &not_hosted, &env(&[]), all_free()).is_ok());
}

#[test]
fn an_env_var_of_the_runtimes_own_name_is_dropped() {
    // The supervisor's own value is the one each process gets, as `encore
    // run` sets its own over an .env file's.
    let mut runtime = giving(env_var_runtime(), "PORT", &["users"], plain("1"));
    runtime = giving(runtime, "ENCORE_RUNTIME_CONFIG", &["*"], plain("x"));
    runtime = giving(runtime, "KEPT", &["users"], plain("y"));
    // Read from a variable of the supervisor's own, which it then does not
    // read: it is left to the services, as any variable no env var reads.
    runtime = giving(runtime, "ENCORE_LOG", &["*"], from_env("LOG_LEVEL"));
    let plan = plan(
        &env_var_image(),
        &runtime,
        &env(&[("LOG_LEVEL", "debug")]),
        all_free(),
    )
    .unwrap();
    let users = process(&plan, "users");
    assert_eq!(users.env["KEPT"], "y");
    assert_eq!(users.env["LOG_LEVEL"], "debug");
    assert_ne!(
        users.env.get("ENCORE_LOG").map(String::as_str),
        Some("debug")
    );
    assert_ne!(users.env.get("PORT").map(String::as_str), Some("1"));
    assert_ne!(
        users.env.get("ENCORE_RUNTIME_CONFIG").map(String::as_str),
        Some("x")
    );
}

#[test]
fn an_env_var_the_image_sets_for_the_process_fails_the_plan() {
    let mut users = service("users");
    users.env = [("PYTHONPATH".to_string(), "/app/users/.deps".to_string())].into();
    let image = spec(vec![users]);
    let runtime = giving(runtime(&["users"]), "PYTHONPATH", &["users"], plain("/x"));
    let err = plan(&image, &runtime, &env(&[]), all_free())
        .unwrap_err()
        .to_string();
    assert!(err.contains("\"PYTHONPATH\""), "{err}");
    assert!(err.contains("\"users\""), "{err}");
}

/// ClickHouse is reached with its users' own credentials, so a service's
/// process is given those of the users its code's usage keeps, and no
/// other's, read from the environment as they may be.
#[test]
fn a_service_is_given_only_its_own_clickhouse_users_credentials() {
    use pb::click_house_database_use::Access;
    let using = |process: pb::Process, database: &str| pb::Process {
        clickhouse_databases: vec![pb::ClickHouseDatabaseUse {
            database: database.into(),
            access: Access::Read as i32,
        }],
        ..process
    };
    let spec = spec(vec![
        using(service("users"), "events"),
        using(service("billing"), "audit"),
    ]);
    let mut runtime = hosting_all(&spec);
    let infra = runtime.infra.get_or_insert_with(Default::default);
    infra
        .resources
        .get_or_insert_with(Default::default)
        .clickhouse_clusters = vec![pb::ClickHouseCluster {
        rid: "clickhouse:main".into(),
        databases: ["events", "audit"]
            .into_iter()
            .map(|name| pb::ClickHouseDatabase {
                rid: format!("ch:{name}"),
                encore_name: name.into(),
                cloud_name: name.into(),
                read_user_rid: format!("user:{name}"),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }];
    let credentials = infra.credentials.get_or_insert_with(Default::default);
    credentials.clickhouse_users = vec![
        pb::ClickHouseUser {
            rid: "user:events".into(),
            username: "events".into(),
            password: Some(from_env("CH_EVENTS_PASSWORD")),
            client_cert_rid: None,
        },
        pb::ClickHouseUser {
            rid: "user:audit".into(),
            username: "audit".into(),
            password: Some(from_env("CH_AUDIT_PASSWORD")),
            client_cert_rid: Some("cert:audit".into()),
        },
    ];
    credentials.client_certs = vec![pb::ClientCert {
        rid: "cert:audit".into(),
        key: Some(from_env("CH_AUDIT_KEY")),
        ..Default::default()
    }];

    let plan = plan(
        &spec,
        &runtime,
        &env(&[
            ("CH_EVENTS_PASSWORD", "e"),
            ("CH_AUDIT_PASSWORD", "a"),
            ("CH_AUDIT_KEY", "k"),
        ]),
        all_free(),
    )
    .unwrap();

    let users = &process(&plan, "users").env;
    assert_eq!(
        users.get("CH_EVENTS_PASSWORD").map(String::as_str),
        Some("e")
    );
    assert!(
        !users.contains_key("CH_AUDIT_PASSWORD"),
        "users read audit's"
    );
    assert!(
        !users.contains_key("CH_AUDIT_KEY"),
        "users read audit's key"
    );
    let billing = &process(&plan, "billing").env;
    assert_eq!(
        billing.get("CH_AUDIT_PASSWORD").map(String::as_str),
        Some("a")
    );
    assert_eq!(billing.get("CH_AUDIT_KEY").map(String::as_str), Some("k"));
    assert!(
        !billing.contains_key("CH_EVENTS_PASSWORD"),
        "billing read events'"
    );
}
