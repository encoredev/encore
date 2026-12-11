use super::*;
use crate::pb::secret_data::Source;
use crate::pb::service_auth::EncoreAuth;

fn embedded(value: &str) -> pb::SecretData {
    pb::SecretData {
        source: Some(Source::Embedded(value.as_bytes().to_vec())),
        ..Default::default()
    }
}

fn signing_keys() -> pb::ServiceAuth {
    pb::ServiceAuth {
        auth_method: Some(AuthMethod::EncoreAuth(EncoreAuth {
            auth_keys: vec![pb::EncoreAuthKey {
                id: 1,
                data: Some(embedded("signing-key")),
            }],
        })),
    }
}

/// A config as a deployer would inject it into a container running `users`
/// and `billing`, with `orders` in another container.
fn injected() -> pb::RuntimeConfig {
    pb::RuntimeConfig {
        environment: Some(pb::Environment {
            app_id: "app".into(),
            env_name: "prod".into(),
            ..Default::default()
        }),
        deployment: Some(pb::Deployment {
            deploy_id: "deploy-1".into(),
            revision: "abc123".into(),
            hosted_services: vec![
                pb::HostedService {
                    name: "users".into(),
                    worker_threads: Some(4),
                    log_config: Some("debug".into()),
                    ..Default::default()
                },
                pb::HostedService {
                    name: "billing".into(),
                    ..Default::default()
                },
            ],
            hosted_gateways: vec!["gw:api".into()],
            auth_methods: vec![signing_keys()],
            service_discovery: Some(pb::ServiceDiscovery {
                services: [(
                    "orders".to_string(),
                    Location {
                        base_url: "https://orders.internal:8080".into(),
                        auth_methods: vec![signing_keys()],
                    },
                )]
                .into(),
                ..Default::default()
            }),
            observability: Some(pb::Observability {
                tracing: (vec![pb::TelemetryDestination {
                    rid: "collector".into(),
                    kind: Some(pb::telemetry_destination::Kind::OtlpGrpc(pb::OtlpGrpc {
                        auth: None,
                        endpoint: "http://collector.internal:4317".into(),
                        ..Default::default()
                    })),
                }])
                .into_iter()
                .map(crate::pb::TracingProvider::from)
                .collect::<Vec<_>>(),
                logs: (vec![pb::TelemetryDestination {
                    rid: "logs".into(),
                    kind: Some(pb::telemetry_destination::Kind::OtlpGrpc(pb::OtlpGrpc {
                        auth: Some(pb::RequestAuth {
                            method: Some(pb::request_auth::Method::Header(pb::HeaderAuth {
                                headers: [("x-api-key".to_string(), embedded("vendor-key"))].into(),
                                ..Default::default()
                            })),
                        }),
                        endpoint: "https://otlp.vendor.example".into(),
                        ..Default::default()
                    })),
                }])
                .into_iter()
                .map(crate::pb::LogsProvider::from)
                .collect::<Vec<_>>(),

                telemetry: Some(pb::Telemetry {
                    ..Default::default()
                }),

                ..Default::default()
            }),
            ..Default::default()
        }),
        infra: Some(pb::Infrastructure {
            resources: Some(Resources {
                gateways: vec![pb::Gateway {
                    rid: "gw:api".into(),
                    encore_name: "api".into(),
                    origins: vec!["https://api.example.com".into()],
                    routes: vec![pb::gateway::Route {
                        path: "/users/{id}".into(),
                        methods: vec!["GET".into()],
                        service: "users".into(),
                        service_path: String::new(),
                    }],
                    ..Default::default()
                }],
                sql_clusters: vec![pb::SqlCluster {
                    rid: "cluster:main".into(),
                    servers: vec![pb::SqlServer {
                        rid: "server:primary".into(),
                        host: "db.internal:5432".into(),
                        kind: pb::ServerKind::Primary as i32,
                        tls_config: Some(pb::TlsConfig::default()),
                    }],
                    databases: vec![pb::SqlDatabase {
                        rid: "db:users".into(),
                        encore_name: "users".into(),
                        cloud_name: "users_prod".into(),
                        conn_pools: vec![pb::SqlConnectionPool {
                            role_rid: "role:app".into(),
                            ..Default::default()
                        }],
                    }],
                }],
                redis_clusters: vec![pb::RedisCluster {
                    rid: "redis:main".into(),
                    ..Default::default()
                }],
                pubsub_clusters: vec![pb::PubSubCluster {
                    rid: "pubsub:main".into(),
                    topics: vec![pb::PubSubTopic {
                        rid: "topic:signups".into(),
                        ..Default::default()
                    }],
                    subscriptions: vec![pb::PubSubSubscription {
                        rid: "sub:welcome".into(),
                        service_name: "billing".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                app_secrets: vec![pb::AppSecret {
                    rid: "secret:stripe".into(),
                    encore_name: "StripeKey".into(),
                    data: Some(embedded("sk_live")),
                    services: vec![crate::EVERY_SERVICE.into()],
                }],
                secret_providers: vec![pb::SecretProvider {
                    rid: "provider:gcp".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            credentials: Some(Credentials {
                sql_roles: vec![
                    pb::SqlRole {
                        rid: "role:app".into(),
                        username: "app".into(),
                        password: Some(embedded("hunter2")),
                        client_cert_rid: Some("cert:sql".into()),
                        ..Default::default()
                    },
                    pb::SqlRole {
                        rid: "role:admin".into(),
                        username: "admin".into(),
                        password: Some(embedded("hunter3")),
                        client_cert_rid: Some("cert:shared".into()),
                        // What the proxy authenticates with, which a service
                        // through it doesn't.
                        auth_method: pb::SqlAuthMethod::GcpIam as i32,
                    },
                ],
                redis_roles: vec![pb::RedisRole {
                    rid: "role:redis".into(),
                    client_cert_rid: Some("cert:shared".into()),
                    ..Default::default()
                }],
                clickhouse_users: Vec::new(),
                client_certs: vec![
                    pb::ClientCert {
                        rid: "cert:sql".into(),
                        ..Default::default()
                    },
                    pb::ClientCert {
                        rid: "cert:shared".into(),
                        ..Default::default()
                    },
                ],
            }),
        }),
        encore_platform: Some(pb::EncorePlatform {
            platform_signing_keys: vec![pb::EncoreAuthKey {
                id: 1,
                data: Some(embedded("platform-key")),
            }],
            encore_cloud: Some(pb::EncoreCloudProvider {
                rid: "encore-cloud".into(),
                server_url: "https://cloud.internal".into(),
                auth_keys: vec![pb::EncoreAuthKey {
                    id: 2,
                    data: Some(embedded("cloud-key")),
                }],
            }),
        }),
    }
}

/// Every Encore process this container can run.
fn full_container() -> Addresses {
    Addresses {
        egress: Some("127.0.0.1:8081".into()),
        sql: Some("127.0.0.1:9500".into()),
        services: [
            ("users".to_string(), "127.0.0.1:9000".to_string()),
            ("billing".to_string(), "127.0.0.1:9001".to_string()),
        ]
        .into(),
        routes: [("users".to_string(), vec![users_route()])].into(),
        metrics: vec![latency()],
        reqctx_fields: vec![user_field()],
        push_sockets: [(
            "billing".to_string(),
            "/tmp/encore-push/billing.sock".to_string(),
        )]
        .into(),
        workers: Default::default(),
        app_configs: Vec::new(),
        // users looks the `api` gateway's URL up.
        named: [(
            "users".to_string(),
            Named {
                gateways: ["api".to_string()].into(),
                ..Default::default()
            },
        )]
        .into(),
    }
}

/// What the `users` service declares.
/// A route `users` declares.
fn users_route() -> pb::hosted_service::Route {
    pb::hosted_service::Route {
        path: "/users/{id}".into(),
        methods: vec!["GET".into()],
        endpoint: Some(pb::Endpoint {
            name: "Get".into(),
            recording: None,
            handler: "encore.app/users.Service.Get".into(),
            body_limit: None,
            ..Default::default()
        }),
    }
}

/// [`users_route`] in a gateway's route table.
fn users_gateway_route() -> pb::gateway::Route {
    pb::gateway::Route {
        path: "/users/{id}".into(),
        methods: vec!["GET".into()],
        service: "users".into(),
        service_path: String::new(),
    }
}

/// A metric the app declares.
fn user_field() -> pb::ReqctxField {
    pb::ReqctxField {
        name: "user".into(),
        pubsub: true,
        trace: true,
    }
}

fn latency() -> pb::Metric {
    pb::Metric {
        encore_name: "latency".into(),
        unit: "s".into(),
        description: "How long it took.".into(),
        buckets: vec![0.1, 1.0],
        ..Default::default()
    }
}

/// The services and the gateway, with no infra proxy.
fn without_infra_proxy() -> Addresses {
    Addresses {
        sql: None,
        ..full_container()
    }
}

fn deployment(cfg: &pb::RuntimeConfig) -> &pb::Deployment {
    cfg.deployment.as_ref().unwrap()
}

fn deployment_mut(cfg: &mut pb::RuntimeConfig) -> &mut pb::Deployment {
    cfg.deployment.as_mut().unwrap()
}

fn resources(cfg: &pb::RuntimeConfig) -> &Resources {
    cfg.infra.as_ref().unwrap().resources.as_ref().unwrap()
}

fn credentials(cfg: &pb::RuntimeConfig) -> Option<&Credentials> {
    cfg.infra.as_ref().unwrap().credentials.as_ref()
}

fn discovery(cfg: &pb::RuntimeConfig) -> &std::collections::HashMap<String, Location> {
    &deployment(cfg).service_discovery.as_ref().unwrap().services
}

fn is_noop(auth: &[pb::ServiceAuth]) -> bool {
    matches!(
        auth,
        [pb::ServiceAuth {
            auth_method: Some(AuthMethod::Noop(_))
        }]
    )
}

// --- service slices ---

#[test]
fn a_service_slice_hosts_only_its_service_and_keeps_its_tuning() {
    let cfg = for_service(&injected(), "users", &full_container());
    let hosted = &deployment(&cfg).hosted_services;
    assert_eq!(hosted.len(), 1);
    assert_eq!(hosted[0].name, "users");
    assert_eq!(hosted[0].worker_threads, Some(4));
    assert_eq!(hosted[0].log_config.as_deref(), Some("debug"));
    assert!(deployment(&cfg).hosted_gateways.is_empty());
}

#[test]
fn a_service_the_deployer_gave_no_tuning_still_hosts_itself() {
    let mut injected = injected();
    injected
        .deployment
        .as_mut()
        .unwrap()
        .hosted_services
        .clear();
    let cfg = for_service(&injected, "billing", &full_container());
    assert_eq!(deployment(&cfg).hosted_services[0].name, "billing");
}

#[test]
fn with_a_gateway_every_service_is_reached_through_egress_unsigned() {
    let cfg = for_service(&injected(), "users", &full_container());
    let discovery = discovery(&cfg);

    // Local and remote services alike.
    let mut names: Vec<_> = discovery.keys().cloned().collect();
    names.sort();
    assert_eq!(names, ["billing", "orders", "users"]);
    for (name, location) in discovery {
        assert_eq!(location.base_url, format!("http://127.0.0.1:8081/{name}"));
        assert!(location.auth_methods.is_empty(), "{name} would be signed");
    }
    assert!(is_noop(&deployment(&cfg).auth_methods));
}

#[test]
fn without_a_gateway_services_here_are_reached_on_loopback_and_others_as_deployed() {
    let addrs = Addresses {
        egress: None,
        ..full_container()
    };
    let cfg = for_service(&injected(), "users", &addrs);
    let urls: BTreeMap<&str, &str> = discovery(&cfg)
        .iter()
        .map(|(name, location)| (name.as_str(), location.base_url.as_str()))
        .collect();
    assert_eq!(
        urls,
        BTreeMap::from([
            ("billing", "http://127.0.0.1:9001"),
            ("orders", "https://orders.internal:8080"),
            ("users", "http://127.0.0.1:9000"),
        ])
    );
    assert!(discovery(&cfg)["billing"].auth_methods.is_empty());
    assert!(is_noop(&deployment(&cfg).auth_methods));
}

#[test]
fn without_a_gateway_a_service_holds_no_keys_to_sign_remote_calls_with() {
    let addrs = Addresses {
        egress: None,
        ..full_container()
    };
    let cfg = for_service(&injected(), "users", &addrs);
    let orders = &discovery(&cfg)["orders"];
    assert_eq!(orders.base_url, "https://orders.internal:8080");
    assert!(orders.auth_methods.is_empty(), "orders would be signed");
    let bytes = prost::Message::encode_to_vec(&cfg);
    assert!(
        !bytes
            .windows(b"signing-key".len())
            .any(|w| w == b"signing-key"),
        "the slice holds a signing key"
    );
}

#[test]
fn a_service_keeps_gateway_urls_but_not_route_tables() {
    let cfg = for_service(&injected(), "users", &full_container());
    let gateway = &resources(&cfg).gateways[0];
    assert_eq!(gateway.origins, ["https://api.example.com"]);
    assert!(gateway.routes.is_empty());
}

#[test]
fn with_an_infra_proxy_sql_goes_through_it_with_placeholder_credentials() {
    let cfg = for_service(&injected(), "users", &full_container());

    let cluster = &resources(&cfg).sql_clusters[0];
    assert_eq!(cluster.servers.len(), 1);
    assert_eq!(cluster.servers[0].host, "127.0.0.1:9500");
    assert_eq!(cluster.servers[0].kind(), pb::ServerKind::Primary);
    assert_eq!(cluster.servers[0].tls_config, None);
    // The proxy routes on the encore name.
    assert_eq!(cluster.databases[0].cloud_name, "users");

    let creds = credentials(&cfg).unwrap();
    // Same rids, so the pools still resolve.
    let rids: Vec<_> = creds.sql_roles.iter().map(|r| r.rid.as_str()).collect();
    assert_eq!(rids, ["role:app", "role:admin"]);
    for role in &creds.sql_roles {
        assert_eq!(role.username, PLACEHOLDER_SQL_USERNAME);
        assert_eq!(role.password, Some(embedded(PLACEHOLDER_SQL_PASSWORD)));
        assert_eq!(role.client_cert_rid, None);
        assert_eq!(role.auth_method(), pb::SqlAuthMethod::Password);
    }

    // The SQL-only certificate goes; the one Redis also uses stays.
    let certs: Vec<_> = creds.client_certs.iter().map(|c| c.rid.as_str()).collect();
    assert_eq!(certs, ["cert:shared"]);
}

#[test]
fn without_an_infra_proxy_a_service_keeps_its_real_sql_config() {
    let cfg = for_service(&injected(), "users", &without_infra_proxy());
    assert_eq!(
        resources(&cfg).sql_clusters,
        resources(&injected()).sql_clusters
    );
    assert_eq!(credentials(&cfg), credentials(&injected()));
}

#[test]
fn a_service_keeps_what_its_sdk_reaches_directly() {
    let original = injected();
    let cfg = for_service(&original, "users", &full_container());
    let (got, want) = (resources(&cfg), resources(&original));
    assert_eq!(got.redis_clusters, want.redis_clusters);
    assert_eq!(got.pubsub_clusters, want.pubsub_clusters);
    assert_eq!(got.bucket_clusters, want.bucket_clusters);
    assert_eq!(got.app_secrets, want.app_secrets);
    assert_eq!(
        deployment(&cfg).observability,
        without_logs(deployment(&original).observability.clone())
    );
}

/// `observability` without the logs destinations.
fn without_logs(mut observability: Option<pb::Observability>) -> Option<pb::Observability> {
    if let Some(obs) = &mut observability {
        obs.logs.clear();
    }
    observability
}

fn telemetry(cfg: &pb::RuntimeConfig) -> &pb::Observability {
    deployment(cfg)
        .observability
        .as_ref()
        .expect("observability")
}

#[test]
fn a_service_gets_the_reqctx_fields_the_image_declares() {
    let cfg = for_service(&injected(), "users", &full_container());
    assert_eq!(deployment(&cfg).reqctx_fields, [user_field()]);
}

#[test]
fn a_service_gets_the_metrics_the_image_declares() {
    let mut original = injected();
    deployment_mut(&mut original).metrics = vec![pb::Metric {
        encore_name: "injected".into(),
        ..Default::default()
    }];
    let cfg = for_service(&original, "users", &full_container());
    assert_eq!(deployment(&cfg).metrics, [latency()]);
    // The gateway records none of them.
    assert!(
        deployment(&for_gateway(&original, &full_container()))
            .metrics
            .is_empty()
    );
}

/// A config the app declares, as the container spec does: with its schema
/// and no value, given to its service, or to every service when it is shared.
fn declared(service: Option<&str>, name: &str, schema: &str) -> pb::AppConfig {
    pb::AppConfig {
        rid: format!("config:{name}"),
        encore_name: name.into(),
        services: vec![service.unwrap_or(crate::EVERY_SERVICE).into()],
        json_schema: schema.into(),
        value: Vec::new(),
    }
}

/// A config value, as an infra config gives one: without a schema, given to
/// the service whose own config it is, and naming none for a shared one.
fn value_of(service: Option<&str>, name: &str, value: &str) -> pb::AppConfig {
    pb::AppConfig {
        rid: "7".into(),
        encore_name: name.into(),
        services: service.into_iter().map(Into::into).collect(),
        json_schema: String::new(),
        value: value.as_bytes().to_vec(),
    }
}

fn with_configs(values: Vec<pb::AppConfig>) -> pb::RuntimeConfig {
    let mut cfg = injected();
    let resources = cfg.infra.as_mut().unwrap().resources.as_mut().unwrap();
    resources.app_configs = values;
    cfg
}

/// The configs a service's slice of `injected` gives it, as `name=value`.
fn configs_of(
    injected: &pb::RuntimeConfig,
    declared: &[pb::AppConfig],
    service: &str,
) -> Vec<String> {
    let addrs = Addresses {
        app_configs: app_configs(injected, declared).unwrap(),
        ..full_container()
    };
    let cfg = for_service(injected, service, &addrs);
    resources(&cfg)
        .app_configs
        .iter()
        .map(|c| format!("{}={}", c.encore_name, String::from_utf8_lossy(&c.value)))
        .collect()
}

#[test]
fn config_values_get_the_schemas_the_image_declares() {
    let declared = [
        declared(Some("users"), "checkout", r#"{"type":"object"}"#),
        declared(None, "flags", r#"{"type":"string"}"#),
        // Declared without a value: its code defaults apply.
        declared(None, "unset", "{}"),
    ];
    let mut flags = value_of(None, "flags", r#""on""#);
    // The image's schema wins over the deployer's.
    flags.json_schema = r#"{"type":"number"}"#.into();
    let injected = with_configs(vec![value_of(Some("users"), "checkout", "{}"), flags]);

    let configs = app_configs(&injected, &declared).unwrap();
    let got: Vec<_> = configs
        .iter()
        .map(|c| {
            (
                c.encore_name.as_str(),
                c.json_schema.as_str(),
                c.value.as_slice(),
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            ("checkout", r#"{"type":"object"}"#, b"{}".as_slice()),
            ("flags", r#"{"type":"string"}"#, br#""on""#.as_slice()),
        ]
    );
    assert_eq!(configs[0].rid, "7", "the runtime config's id");

    let cfg = for_service(
        &injected,
        "users",
        &Addresses {
            app_configs: configs.clone(),
            ..full_container()
        },
    );
    assert_eq!(resources(&cfg).app_configs, configs);
}

#[test]
fn a_service_is_given_only_the_configs_given_to_it() {
    let mut flags = declared(None, "flags", "{}");
    flags.services = vec!["users".into()];
    let declared = [
        declared(Some("users"), "checkout", "{}"),
        declared(Some("billing"), "checkout", "{}"),
        flags,
        declared(None, "limits", "{}"),
    ];
    // The deployer names the services each is given to, as the image does.
    let given = |mut value: pb::AppConfig, services: &[&str]| {
        value.services = services.iter().map(|s| s.to_string()).collect();
        value
    };
    let injected = with_configs(vec![
        given(value_of(None, "checkout", "1"), &["users"]),
        given(value_of(None, "checkout", "2"), &["billing"]),
        given(value_of(None, "flags", "3"), &["users"]),
        given(value_of(None, "limits", "4"), &[crate::EVERY_SERVICE]),
    ]);
    assert_eq!(
        configs_of(&injected, &declared, "users"),
        ["checkout=1", "flags=3", "limits=4"]
    );
    assert_eq!(
        configs_of(&injected, &declared, "billing"),
        ["checkout=2", "limits=4"]
    );

    // A shared value that names none is given to the services the image
    // declares it for, as an infra config's values are.
    let injected = with_configs(vec![
        value_of(Some("users"), "checkout", "1"),
        value_of(Some("billing"), "checkout", "2"),
        value_of(None, "flags", "3"),
        value_of(None, "limits", "4"),
    ]);
    assert_eq!(
        configs_of(&injected, &declared, "users"),
        ["checkout=1", "flags=3", "limits=4"]
    );
    assert_eq!(
        configs_of(&injected, &declared, "billing"),
        ["checkout=2", "limits=4"]
    );
}

#[test]
fn a_value_for_a_config_the_app_does_not_declare_is_refused() {
    let declared = [declared(Some("users"), "checkout", "{}")];
    for value in [
        value_of(Some("users"), "chekout", "{}"),
        // Another service's: the config is users' own.
        value_of(Some("billing"), "checkout", "{}"),
    ] {
        let label = config_label(&value);
        let err = app_configs(&with_configs(vec![value]), &declared).unwrap_err();
        assert_eq!(err, ConfigError::Undeclared(label));
    }
    let err = app_configs(&injected(), &declared).map(|c| c.len());
    assert_eq!(err, Ok(0), "no values, none refused");
}

#[test]
fn a_value_that_names_no_service_of_several_services_configs_is_refused() {
    let declared = [
        declared(Some("users"), "checkout", "{}"),
        declared(Some("billing"), "checkout", "{}"),
    ];
    let value = value_of(None, "checkout", "{}");
    let label = config_label(&value);
    let err = app_configs(&with_configs(vec![value]), &declared).unwrap_err();
    assert_eq!(err, ConfigError::Unowned(label));
}

#[test]
fn a_shared_config_has_one_value_whoever_it_is_given_to() {
    let mut flags = declared(None, "flags", "{}");
    flags.services = vec!["users".into(), "billing".into()];
    let declared = [flags];
    // Two values for different services: two services would read two values
    // of one app-wide config.
    let given = |value: &str, service: &str| {
        let mut v = value_of(None, "flags", value);
        v.services = vec![service.into()];
        v
    };
    let split = with_configs(vec![given("1", "users"), given("2", "billing")]);
    let err = app_configs(&split, &declared).unwrap_err();
    assert_eq!(
        err.to_string(),
        r#"the runtime config gives config "flags" (for billing) two values"#
    );
}

#[test]
fn two_values_for_one_config_are_refused() {
    let declared = [declared(None, "flags", "{}")];
    let twice = with_configs(vec![
        value_of(None, "flags", "1"),
        value_of(None, "flags", "2"),
    ]);
    let err = app_configs(&twice, &declared).unwrap_err();
    assert_eq!(
        err.to_string(),
        r#"the runtime config gives config "flags" (for *) two values"#
    );
}

#[test]
fn a_service_holds_no_platform_keys() {
    let cfg = for_service(&injected(), "users", &full_container());
    assert_eq!(cfg.encore_platform, None);
}

// --- the gateway slice ---

#[test]
fn the_gateway_slice_keeps_its_gateways_routes_and_inbound_keys() {
    let cfg = for_gateway(&injected(), &full_container());
    assert_eq!(deployment(&cfg).hosted_gateways, ["gw:api"]);
    assert_eq!(resources(&cfg).gateways, resources(&injected()).gateways);
    assert_eq!(deployment(&cfg).auth_methods, [signing_keys()]);
}

#[test]
fn the_gateway_slice_keeps_the_egress_check_its_healthz_waits_on() {
    let check = pb::EgressReadiness {
        targets: vec!["8.8.8.8:443".into()],
        give_up_after: Some(prost_types::Duration {
            seconds: 90,
            nanos: 0,
        }),
    };
    let mut original = injected();
    original.deployment.as_mut().unwrap().egress_readiness = Some(check.clone());
    let cfg = for_gateway(&original, &full_container());
    assert_eq!(deployment(&cfg).egress_readiness, Some(check));
    assert_eq!(
        deployment(&for_gateway(&injected(), &full_container())).egress_readiness,
        None
    );
}

#[test]
fn the_gateway_slice_names_the_services_beside_it_without_their_tuning() {
    let cfg = for_gateway(&injected(), &full_container());
    let hosted = &deployment(&cfg).hosted_services;
    let names: Vec<_> = hosted.iter().map(|h| h.name.as_str()).collect();
    assert_eq!(names, ["billing", "users"]);
    assert!(hosted.iter().all(|h| h.worker_threads.is_none()));
    // The routes of their endpoints.
    assert!(hosted[0].routes.is_empty());
    assert_eq!(hosted[1].routes, [users_route()]);
}

#[test]
fn a_service_and_the_gateway_are_told_its_push_socket() {
    let socket = Some("/tmp/encore-push/billing.sock".to_string());
    let billing = for_service(&injected(), "billing", &full_container());
    assert_eq!(deployment(&billing).hosted_services[0].push_socket, socket);
    let gateway = for_gateway(&injected(), &full_container());
    let hosted = &deployment(&gateway).hosted_services;
    assert_eq!(
        (hosted[0].name.as_str(), &hosted[0].push_socket),
        ("billing", &socket)
    );
    assert_eq!(hosted[1].push_socket, None);

    // A socket only the supervisor gives: one the deployer names is dropped.
    let mut named = injected();
    for hosted in &mut deployment_mut(&mut named).hosted_services {
        hosted.push_socket = Some("/elsewhere.sock".into());
    }
    let users = for_service(&named, "users", &full_container());
    assert_eq!(deployment(&users).hosted_services[0].push_socket, None);
    let billing = for_service(&named, "billing", &full_container());
    assert_eq!(deployment(&billing).hosted_services[0].push_socket, socket);
}

#[test]
fn a_service_slice_holds_its_own_routes_from_the_image() {
    let mut injected = injected();
    // Whatever the deployer said.
    deployment_mut(&mut injected).hosted_services[0].routes = vec![pb::hosted_service::Route {
        path: "/stale".into(),
        ..Default::default()
    }];
    let cfg = for_service(&injected, "users", &full_container());
    // With the handler its program binds the endpoint by.
    assert_eq!(deployment(&cfg).hosted_services[0].routes, [users_route()]);
    // A service declaring none has none.
    let cfg = for_service(&injected, "billing", &full_container());
    assert!(deployment(&cfg).hosted_services[0].routes.is_empty());
}

#[test]
fn the_gateway_reaches_local_services_on_loopback_and_others_as_injected() {
    let cfg = for_gateway(&injected(), &full_container());
    let discovery = discovery(&cfg);

    let users = &discovery["users"];
    assert_eq!(users.base_url, "http://127.0.0.1:9000");
    assert!(is_noop(&users.auth_methods));

    let orders = &discovery["orders"];
    assert_eq!(orders.base_url, "https://orders.internal:8080");
    assert_eq!(orders.auth_methods, [signing_keys()]);
}

#[test]
fn the_gateway_slice_keeps_only_the_platform_signing_keys() {
    let original = injected();
    let cfg = for_gateway(&original, &full_container());
    let platform = cfg.encore_platform.unwrap();
    assert_eq!(
        platform.platform_signing_keys,
        original.encore_platform.unwrap().platform_signing_keys
    );
    assert_eq!(platform.encore_cloud, None);

    let mut without = injected();
    without.encore_platform = None;
    assert_eq!(
        for_gateway(&without, &full_container()).encore_platform,
        None
    );
}

#[test]
fn the_gateway_slice_holds_no_infrastructure_credentials() {
    let cfg = for_gateway(&injected(), &full_container());
    let resources = resources(&cfg);
    assert!(resources.sql_clusters.is_empty());
    assert!(resources.redis_clusters.is_empty());
    assert!(resources.bucket_clusters.is_empty());
    assert!(resources.app_secrets.is_empty());
    assert_eq!(credentials(&cfg), None);
    // Declarations only; the signing keys may resolve through them.
    assert_eq!(resources.secret_providers.len(), 1);
    // Nor the logs providers' keys, which only services use.
    let observability = deployment(&cfg).observability.as_ref();
    assert!(observability.is_none_or(|o| o.logs.is_empty()));
}

#[test]
fn the_gateway_slice_keeps_the_telemetry_config_it_records_edge_spans_with() {
    let mut original = injected();
    let observability = original
        .deployment
        .as_mut()
        .and_then(|d| d.observability.as_mut())
        .unwrap();
    observability.tracing[0].sampling_config = crate::sampling::Head {
        ratio: Some(0.25),
        rules: vec![],
    }
    .to_rules();
    let cfg = for_gateway(&original, &full_container());
    let observability = deployment(&cfg).observability.as_ref().unwrap();
    assert_eq!(
        Some(observability.clone()),
        without_logs(deployment(&original).observability.clone())
    );
    // The resource the edge spans are recorded under.
    assert_eq!(deployment(&cfg).deploy_id, "deploy-1");
    assert_eq!(deployment(&cfg).revision, "abc123");
}

#[test]
fn the_gateway_slice_keeps_the_metrics_providers_it_records_durations_to() {
    let mut original = injected();
    let telemetry = original
        .deployment
        .as_mut()
        .and_then(|d| d.observability.as_mut())
        .unwrap();
    let destinations: Vec<_> = (telemetry.tracing.iter())
        .map(|d| pb::MetricsProvider {
            temporality: pb::metrics_provider::Temporality::Delta.into(),

            collection_interval: None,
            ..crate::pb::MetricsProvider::from(crate::observability::OtlpConfig::otlp_destination(
                d,
            ))
        })
        .collect();
    telemetry.metrics = destinations.clone();
    let cfg = for_gateway(&original, &full_container());
    let observability = deployment(&cfg).observability.as_ref().unwrap();
    let metrics = &observability.metrics;
    assert!(!metrics.is_empty());
    assert_eq!(metrics, &destinations);
}

#[test]
fn the_gateway_keeps_subscriptions_for_push_routing_but_not_topics() {
    let cfg = for_gateway(&injected(), &full_container());
    let cluster = &resources(&cfg).pubsub_clusters[0];
    assert!(cluster.topics.is_empty());
    assert_eq!(cluster.subscriptions[0].service_name, "billing");
}

// --- the infra proxy slice ---

#[test]
fn the_infra_proxy_slice_holds_the_real_sql_config_and_nothing_else() {
    let cfg = for_infra_proxy(&injected());
    let got = resources(&cfg);
    assert_eq!(got.sql_clusters, resources(&injected()).sql_clusters);
    assert!(got.gateways.is_empty());
    assert!(got.redis_clusters.is_empty());
    assert!(got.pubsub_clusters.is_empty());
    assert!(got.app_secrets.is_empty());

    let creds = credentials(&cfg).unwrap();
    assert_eq!(creds.sql_roles, credentials(&injected()).unwrap().sql_roles);
    assert!(creds.redis_roles.is_empty());
    // Both certificates a SQL role uses, and no others.
    let certs: Vec<_> = creds.client_certs.iter().map(|c| c.rid.as_str()).collect();
    assert_eq!(certs, ["cert:sql", "cert:shared"]);

    assert_eq!(cfg.deployment, None);
    assert_eq!(cfg.encore_platform, None);
}

// --- gateway program slices ---

/// [`injected`], also hosting the gateway `edge` (`gw:edge`), which has code,
/// and its service, which runs in this container but listens on no port.
fn with_edge() -> pb::RuntimeConfig {
    let mut cfg = injected();
    let resources = cfg.infra.as_mut().unwrap().resources.as_mut().unwrap();
    resources.gateways.push(pb::Gateway {
        rid: "gw:edge".into(),
        encore_name: "edge".into(),
        origins: vec!["https://edge.example.com".into()],
        routes: vec![users_gateway_route()],
        cors: Some(pb::gateway::Cors {
            disable_credentials: true,
            ..Default::default()
        }),

        ..Default::default()
    });
    let deployment = deployment_mut(&mut cfg);
    deployment.hosted_gateways.push("gw:edge".into());
    deployment.hosted_services.push(pb::HostedService {
        name: "edge".into(),
        worker_threads: Some(2),
        ..Default::default()
    });
    cfg
}

fn edge_program(port: ProgramPort) -> pb::RuntimeConfig {
    for_gateway_program(&with_edge(), "edge", &full_container(), port)
}

/// The keys of `encore-auth` methods among `auth`.
fn keys(auth: &[pb::ServiceAuth]) -> usize {
    auth.iter()
        .map(|auth| match &auth.auth_method {
            Some(AuthMethod::EncoreAuth(method)) => method.auth_keys.len(),
            _ => 0,
        })
        .sum()
}

#[test]
fn a_gateway_program_hosts_its_service_and_its_gateway_with_its_routes() {
    let cfg = edge_program(ProgramPort::BehindFront);
    let deployment = deployment(&cfg);
    let hosted: Vec<_> = deployment.hosted_services.iter().collect();
    assert_eq!(hosted.len(), 1);
    // Its own service, with its tuning.
    assert_eq!(hosted[0].name, "edge");
    assert_eq!(hosted[0].worker_threads, Some(2));
    assert_eq!(deployment.hosted_gateways, ["gw:edge"]);

    let gateways = &resources(&cfg).gateways;
    let edge = gateways.iter().find(|g| g.encore_name == "edge").unwrap();
    assert_eq!(edge.routes, [users_gateway_route()]);
    assert!(edge.cors.as_ref().unwrap().disable_credentials);
    // Its code names no other.
    assert_eq!(gateways.len(), 1, "{gateways:?}");
    // Behind the front it verifies nothing.
    assert!(is_noop(&deployment.auth_methods));
}

#[test]
fn a_gateway_programs_gateway_dials_services_here_on_loopback_and_others_with_no_keys() {
    let cfg = edge_program(ProgramPort::BehindFront);
    let forwarding = &gateway_program(&cfg)
        .service_discovery
        .as_ref()
        .expect("its gateway's own service discovery")
        .services;
    // Not through egress, which would parse each request twice more.
    assert_eq!(forwarding["users"].base_url, "http://127.0.0.1:9000");
    assert!(is_noop(&forwarding["users"].auth_methods));
    assert_eq!(forwarding["billing"].base_url, "http://127.0.0.1:9001");
    // Another container's: the method its calls are signed with, which the
    // signing service signs them by.
    let orders = &forwarding["orders"];
    assert_eq!(orders.base_url, "https://orders.internal:8080");
    assert!(matches!(
        &orders.auth_methods[..],
        [pb::ServiceAuth {
            auth_method: Some(AuthMethod::EncoreAuth(EncoreAuth { auth_keys }))
        }] if auth_keys.is_empty()
    ));
}

/// What its Middleware calls is signed by the edge, as a service's calls
/// are: the program holds no keys to sign them with.
#[test]
fn a_gateway_programs_code_calls_every_service_through_egress() {
    for port in [ProgramPort::BehindFront, ProgramPort::External] {
        let cfg = edge_program(port);
        let discovery = discovery(&cfg);
        let mut names: Vec<_> = discovery.keys().cloned().collect();
        names.sort();
        assert_eq!(names, ["billing", "orders", "users"], "{port:?}");
        for (name, location) in discovery {
            assert_eq!(location.base_url, format!("http://127.0.0.1:8081/{name}"));
            assert!(location.auth_methods.is_empty(), "{name} would be signed");
        }
    }
}

#[test]
fn a_gateway_program_is_a_service_to_its_resources() {
    let original = with_edge();
    let cfg = edge_program(ProgramPort::BehindFront);
    // SQL through the infra proxy, with placeholders.
    assert_eq!(
        resources(&cfg).sql_clusters[0].servers[0].host,
        "127.0.0.1:9500"
    );
    let (got, want) = (resources(&cfg), resources(&original));
    assert_eq!(got.redis_clusters, want.redis_clusters);
    assert_eq!(got.app_secrets, want.app_secrets);
    assert_eq!(
        deployment(&cfg).observability,
        without_logs(deployment(&original).observability.clone())
    );
}

fn gateway_program(cfg: &pb::RuntimeConfig) -> &pb::GatewayProgram {
    deployment(cfg)
        .gateway_program
        .as_ref()
        .expect("a gateway program's gateway")
}

#[test]
fn on_the_external_port_a_gateway_program_serves_what_the_edge_would() {
    let cfg = edge_program(ProgramPort::External);
    let deployment = deployment(&cfg);
    // Its code hosts its own service alone, as a service's does: its SDK
    // takes no other service's pushes, and scopes nothing to another.
    let names: Vec<_> = deployment
        .hosted_services
        .iter()
        .map(|h| h.name.as_str())
        .collect();
    assert_eq!(names, ["edge"]);
    // Its gateway knows the services beside it, as the edge's slice names
    // them: for healthz, pushes and verified calls.
    let colocated = &gateway_program(&cfg).colocated_services;
    let names: Vec<_> = colocated.iter().map(|h| h.name.as_str()).collect();
    assert_eq!(names, ["billing", "users"]);
    assert_eq!(
        colocated[0].push_socket.as_deref(),
        Some("/tmp/encore-push/billing.sock")
    );
    assert_eq!(colocated[1].routes, [users_route()]);
    assert!(colocated.iter().all(|h| h.worker_threads.is_none()));
    // The deployment's methods, verified by the signing service.
    assert_eq!(deployment.auth_methods.len(), 1);
    assert_eq!(keys(&deployment.auth_methods), 0);
    // The push subscriptions it verifies pushes by.
    assert_eq!(
        resources(&cfg).pubsub_clusters,
        resources(&with_edge()).pubsub_clusters
    );
}

#[test]
fn behind_the_front_a_gateway_programs_gateway_knows_the_services_beside_it_by_their_routes() {
    let cfg = edge_program(ProgramPort::BehindFront);
    let colocated = &gateway_program(&cfg).colocated_services;
    let names: Vec<_> = colocated.iter().map(|h| h.name.as_str()).collect();
    assert_eq!(names, ["billing", "users"]);
    // It takes no pushes.
    assert!(colocated.iter().all(|h| h.push_socket.is_none()));
    // It names and captures the requests it hands them by their routes.
    assert_eq!(colocated[1].routes, [users_route()]);
}

#[test]
fn a_gateway_programs_service_has_its_routes() {
    let mut addrs = full_container();
    addrs.routes.insert("edge".to_string(), vec![users_route()]);
    for port in [ProgramPort::BehindFront, ProgramPort::External] {
        let cfg = for_gateway_program(&with_edge(), "edge", &addrs, port);
        let hosted = &deployment(&cfg).hosted_services;
        assert_eq!(hosted[0].name, "edge");
        assert_eq!(hosted[0].routes, [users_route()], "{port:?}");
    }
}

// --- the invariant the slices exist for ---

#[test]
fn no_slice_holds_both_the_signing_keys_and_the_sql_credentials() {
    let addrs = full_container();
    let real_passwords = [Some(embedded("hunter2")), Some(embedded("hunter3"))];

    // Keys to verify with, or to sign calls to any other service with.
    let holds_keys = |cfg: &pb::RuntimeConfig| {
        if cfg.encore_platform.is_some() {
            return true;
        }
        let Some(deployment) = &cfg.deployment else {
            return false;
        };
        let discovered: Vec<pb::ServiceAuth> = deployment
            .service_discovery
            .iter()
            .chain(
                deployment
                    .gateway_program
                    .iter()
                    .flat_map(|p| &p.service_discovery),
            )
            .flat_map(|d| d.services.values())
            .flat_map(|location| location.auth_methods.clone())
            .collect();
        keys(&deployment.auth_methods) + keys(&discovered) > 0
    };
    let holds_sql_credentials = |cfg: &pb::RuntimeConfig| {
        credentials(cfg).is_some_and(|creds| {
            creds.sql_roles.iter().any(|role| {
                real_passwords.contains(&role.password) || role.client_cert_rid.is_some()
            })
        })
    };

    let service = for_service(&injected(), "users", &addrs);
    let gateway = for_gateway(&injected(), &addrs);
    let infra_proxy = for_infra_proxy(&injected());

    assert!(!holds_keys(&service) && !holds_sql_credentials(&service));
    assert!(holds_keys(&gateway) && !holds_sql_credentials(&gateway));
    assert!(!holds_keys(&infra_proxy) && holds_sql_credentials(&infra_proxy));

    // A gateway program runs user code: it holds no keys, wherever it
    // listens, even where it dials the databases itself.
    for addrs in [addrs, without_infra_proxy()] {
        for port in [ProgramPort::BehindFront, ProgramPort::External] {
            let program = for_gateway_program(&with_edge(), "edge", &addrs, port);
            assert!(!holds_keys(&program), "{port:?}");
        }
    }
}

#[test]
fn only_the_supervisor_holds_the_logs_destinations() {
    let original = injected();
    let addrs = full_container();
    assert!(!telemetry(&original).logs.is_empty());
    assert!(
        telemetry(&for_service(&original, "users", &addrs))
            .logs
            .is_empty()
    );
    assert!(telemetry(&for_gateway(&original, &addrs)).logs.is_empty());
    assert!(
        for_infra_proxy(&original)
            .deployment
            .and_then(|d| d.observability)
            .is_none_or(|t| t.logs.is_empty())
    );
}

/// A service's slice holds the secrets given to it, and those given to every
/// service: not another service's own value of the same name, nor a shared
/// secret it does not read.
#[test]
fn a_service_is_given_only_its_secrets() {
    let secret = |rid: &str, name: &str, services: &[&str]| pb::AppSecret {
        rid: rid.into(),
        encore_name: name.into(),
        data: Some(embedded(rid)),
        services: services.iter().map(|s| s.to_string()).collect(),
    };
    let mut original = injected();
    original
        .infra
        .as_mut()
        .and_then(|i| i.resources.as_mut())
        .unwrap()
        .app_secrets = vec![
        secret("secret:users.APIKey", "APIKey", &["users"]),
        secret("secret:billing.APIKey", "APIKey", &["billing"]),
        secret("secret:Signing", "Signing", &["billing", "users"]),
        secret("secret:Webhook", "Webhook", &["billing"]),
        secret("secret:Telemetry", "Telemetry", &["*"]),
    ];
    let cfg = for_service(&original, "users", &full_container());
    let rids: Vec<&str> = resources(&cfg)
        .app_secrets
        .iter()
        .map(|s| s.rid.as_str())
        .collect();
    assert_eq!(
        rids,
        ["secret:users.APIKey", "secret:Signing", "secret:Telemetry"]
    );
}

/// The gateways other containers serve, and the keys their relays are signed
/// with, are the gateway's alone: neither a service nor a gateway program
/// relays, so neither is given them.
#[test]
fn only_the_gateway_learns_where_other_containers_gateways_are() {
    let mut injected = with_edge();
    deployment_mut(&mut injected)
        .service_discovery
        .get_or_insert_with(Default::default)
        .gateways
        .insert(
            "admin".into(),
            pb::service_discovery::GatewayLocation {
                base_url: "http://localhost:8071".into(),
                auth_methods: vec![signing_keys()],
                origins: vec!["https://admin.example.com".into()],

                ..Default::default()
            },
        );
    let holds_a_key = |cfg: &pb::RuntimeConfig| {
        prost::Message::encode_to_vec(cfg)
            .windows(b"signing-key".len())
            .any(|w| w == b"signing-key")
    };

    for egress in [full_container().egress, None] {
        let addrs = Addresses {
            egress,
            ..full_container()
        };
        let cfg = for_service(&injected, "users", &addrs);
        let discovery = deployment(&cfg).service_discovery.as_ref().unwrap();
        assert!(
            discovery.gateways.is_empty(),
            "a service learns of gateway admin"
        );
        assert!(!holds_a_key(&cfg), "a service's slice holds a signing key");
    }
    for port in [ProgramPort::External, ProgramPort::BehindFront] {
        let cfg = for_gateway_program(&injected, "edge", &full_container(), port);
        let program = deployment(&cfg).gateway_program.as_ref().unwrap();
        let forwarding = program.service_discovery.as_ref().unwrap();
        assert!(
            forwarding.gateways.is_empty(),
            "a gateway program relays to admin"
        );
        assert!(
            !holds_a_key(&cfg),
            "a gateway program's slice holds a signing key"
        );
    }
}

// --- worker slices ---

/// [`full_container`] with billing's Worker `sender`, which has a push
/// socket.
fn with_worker() -> Addresses {
    let mut addrs = full_container();
    addrs.workers.insert(
        "billing.sender".to_string(),
        ("billing".to_string(), "sender".to_string()),
    );
    addrs.push_sockets.insert(
        "billing.sender".to_string(),
        "/tmp/encore-push/billing.sender.sock".to_string(),
    );
    addrs
}

#[test]
fn a_worker_slice_is_its_services_naming_the_worker_without_routes() {
    let addrs = with_worker();
    let cfg = for_worker(&injected(), "users", "indexer", &addrs);
    let service = for_service(&injected(), "users", &addrs);

    let hosted = &deployment(&cfg).hosted_services;
    assert_eq!(hosted.len(), 1);
    assert_eq!(hosted[0].name, "users");
    assert_eq!(hosted[0].worker.as_deref(), Some("indexer"));
    assert!(hosted[0].routes.is_empty(), "a Worker serves no routes");
    assert_eq!(hosted[0].push_socket, None);
    // The rest is its service's, its graceful shutdown included.
    assert_eq!(
        deployment(&cfg).graceful_shutdown,
        deployment(&service).graceful_shutdown
    );
    assert_eq!(discovery(&cfg), discovery(&service));
    assert_eq!(resources(&cfg).app_secrets, resources(&service).app_secrets);
}

#[test]
fn a_worker_takes_its_pushes_on_its_own_socket() {
    let cfg = for_worker(&injected(), "billing", "sender", &with_worker());
    let hosted = &deployment(&cfg).hosted_services[0];
    assert_eq!(
        hosted.push_socket.as_deref(),
        Some("/tmp/encore-push/billing.sender.sock")
    );
    // Its service's graceful shutdown.
    assert_eq!(
        deployment(&cfg).graceful_shutdown,
        deployment(&for_service(&injected(), "billing", &with_worker())).graceful_shutdown
    );
}

#[test]
fn the_gateway_delivers_pushes_to_workers_naming_their_services() {
    let cfg = for_gateway(&injected(), &with_worker());
    let worker = deployment(&cfg)
        .hosted_services
        .iter()
        .find(|h| h.worker.is_some())
        .expect("the Worker with a push socket");
    assert_eq!(worker.name, "billing");
    assert_eq!(worker.worker.as_deref(), Some("sender"));
    assert_eq!(
        worker.push_socket.as_deref(),
        Some("/tmp/encore-push/billing.sender.sock")
    );
}

#[test]
fn the_image_assigns_subscriptions_to_workers_whatever_the_config_says() {
    let sub = |name: &str, service: &str, worker: Option<&str>| pb::PubSubSubscription {
        topic_encore_name: "orders".into(),
        subscription_encore_name: name.into(),
        service_name: service.into(),
        worker: worker.map(Into::into),
        ..Default::default()
    };
    let mut cfg = pb::RuntimeConfig {
        infra: Some(pb::Infrastructure {
            resources: Some(Resources {
                pubsub_clusters: vec![pb::PubSubCluster {
                    subscriptions: vec![
                        sub("ship", "", None),
                        sub("charge", "billing", Some("stale")),
                        sub("audit", "billing", None),
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }),
            credentials: None,
        }),
        ..Default::default()
    };
    assign_workers(
        &mut cfg,
        &[pb::WorkerSubscription {
            topic: "orders".into(),
            subscription: "ship".into(),
            service: "billing".into(),
            worker: "sender".into(),
        }],
    );
    assert_eq!(
        resources(&cfg).pubsub_clusters[0].subscriptions,
        [
            sub("ship", "billing", Some("sender")),
            sub("charge", "billing", None),
            sub("audit", "billing", None),
        ]
    );
}

#[test]
#[allow(deprecated)]
fn request_auth_survives_process_slicing() {
    use crate::observability::OtlpConfig;
    for legacy in [false, true] {
        let mut original = injected();
        let obs = original
            .deployment
            .as_mut()
            .unwrap()
            .observability
            .as_mut()
            .unwrap();
        let mut auth = pb::RequestAuth {
            method: Some(pb::request_auth::Method::Header(pb::HeaderAuth {
                headers: [
                    ("authorization".into(), embedded("secret-header")),
                    ("x-api-key".into(), embedded("second-secret")),
                ]
                .into(),
                ..Default::default()
            })),
        };
        if legacy {
            auth.method = Some(pb::request_auth::Method::Header(pb::HeaderAuth {
                name: "authorization".into(),
                value: Some(embedded("secret-header")),
                ..Default::default()
            }));
        }
        if let Some(pb::tracing_provider::Provider::OtlpGrpc(g)) = obs.tracing[0].provider.as_mut()
        {
            g.headers = [("x-legacy".into(), embedded("legacy-secret"))].into();
            g.auth = Some(auth.clone());
            g.public_headers = [("x-team".into(), "routing".into())].into();
        }
        obs.metrics = vec![pb::MetricsProvider::from(obs.tracing[0].otlp_destination())];
        for cfg in [
            for_service(&original, "users", &full_container()),
            for_gateway(&original, &full_container()),
        ] {
            let obs = telemetry(&cfg);
            for d in [
                obs.tracing[0].otlp_destination(),
                obs.metrics[0].otlp_destination(),
            ] {
                let Some(pb::telemetry_destination::Kind::OtlpGrpc(g)) = d.kind else {
                    panic!("missing destination")
                };
                assert_eq!(g.headers["x-legacy"], embedded("legacy-secret"));
                assert_eq!(g.auth, Some(auth.clone()));
                assert_eq!(g.public_headers["x-team"], "routing");
            }
        }
    }
}

// --- env vars ---

#[test]
fn no_slice_holds_env_vars() {
    let mut injected = with_edge();
    let given = injected.infra.as_mut().unwrap().resources.as_mut().unwrap();
    given.env_vars = vec![pb::EnvVar {
        name: "API_TOKEN".into(),
        services: vec!["users".into(), "edge".into()],
        value: Some(embedded("token")),
        template: None,
    }];
    let addrs = with_worker();

    let slices = [
        ("users", for_service(&injected, "users", &addrs)),
        ("billing", for_service(&injected, "billing", &addrs)),
        (
            "users.indexer",
            for_worker(&injected, "users", "indexer", &addrs),
        ),
        (
            "edge behind the front",
            for_gateway_program(&injected, "edge", &addrs, ProgramPort::BehindFront),
        ),
        (
            "edge on the port",
            for_gateway_program(&injected, "edge", &addrs, ProgramPort::External),
        ),
        ("the gateway", for_gateway(&injected, &addrs)),
        ("the infra proxy", for_infra_proxy(&injected)),
    ];
    for (process, cfg) in slices {
        assert!(
            resources(&cfg).env_vars.is_empty(),
            "{process}'s slice holds env vars"
        );
    }
}

/// [`injected`] with the frontends `web`, static, and `shop`, which the
/// `billing` service hosts, and the gateways `admin`, stock, and `billing`,
/// which `billing` hosts.
fn with_frontends() -> pb::RuntimeConfig {
    let mut cfg = injected();
    let resources = cfg.infra.as_mut().unwrap().resources.as_mut().unwrap();
    resources.frontends = vec![
        pb::Frontend {
            rid: "fe:web".into(),
            encore_name: "web".into(),
            origins: vec!["https://web.example.com".into()],
            service: String::new(),
        },
        pb::Frontend {
            rid: "fe:shop".into(),
            encore_name: "shop".into(),
            origins: vec!["https://shop.example.com".into()],
            service: "billing".into(),
        },
    ];
    for name in ["admin", "billing"] {
        resources.gateways.push(pb::Gateway {
            rid: format!("gw:{name}"),
            encore_name: name.into(),
            origins: vec![format!("https://{name}.example.com")],
            ..Default::default()
        });
    }
    cfg
}

fn names<'a>(names: impl IntoIterator<Item = &'a String>) -> Vec<&'a str> {
    let mut names: Vec<&str> = names.into_iter().map(String::as_str).collect();
    names.sort();
    names
}

fn frontend_names(cfg: &pb::RuntimeConfig) -> Vec<&str> {
    names(resources(cfg).frontends.iter().map(|f| &f.encore_name))
}

fn gateway_names(cfg: &pb::RuntimeConfig) -> Vec<&str> {
    names(resources(cfg).gateways.iter().map(|g| &g.encore_name))
}

/// A service is given the frontends and gateways its code names, and no
/// other: neither the app's default gateway nor a frontend beside it.
#[test]
fn a_service_is_given_only_the_frontends_and_gateways_its_code_names() {
    let mut addrs = full_container();
    addrs.named.insert(
        "users".to_string(),
        Named {
            frontends: ["web".to_string()].into(),
            gateways: ["admin".to_string()].into(),
            ..Default::default()
        },
    );
    let cfg = for_service(&with_frontends(), "users", &addrs);
    assert_eq!(frontend_names(&cfg), ["web"]);
    assert_eq!(gateway_names(&cfg), ["admin"]);

    // One its code names none of is given none.
    addrs.named.remove("users");
    let cfg = for_service(&with_frontends(), "users", &addrs);
    assert!(frontend_names(&cfg).is_empty());
    assert!(gateway_names(&cfg).is_empty());
}

/// A service hosting a frontend and a gateway keeps them whether its code
/// names them or not: its program serves the gateway, and its server is the
/// frontend.
#[test]
fn a_service_keeps_the_frontend_and_gateway_it_hosts() {
    let cfg = for_service(&with_frontends(), "billing", &full_container());
    assert_eq!(frontend_names(&cfg), ["shop"]);
    assert_eq!(gateway_names(&cfg), ["billing"]);
}

/// A Worker runs its service's code, so it is given what its service is.
#[test]
fn a_worker_is_given_its_services_frontends_and_gateways() {
    let mut addrs = with_worker();
    addrs.named.insert(
        "billing".to_string(),
        Named {
            frontends: ["web".to_string()].into(),
            gateways: ["api".to_string()].into(),
            ..Default::default()
        },
    );
    let cfg = for_worker(&with_frontends(), "billing", "sender", &addrs);
    assert_eq!(frontend_names(&cfg), ["shop", "web"]);
    assert_eq!(gateway_names(&cfg), ["api", "billing"]);
}

/// The edge serves every gateway, whatever the services here name, and no
/// frontend (gateway ADR 0008); a gateway program its own gateway, which its
/// code need not name.
#[test]
fn the_edge_and_a_gateway_program_keep_what_they_serve() {
    let injected = with_frontends();
    let cfg = for_gateway(&injected, &full_container());
    assert!(resources(&cfg).frontends.is_empty());
    assert_eq!(resources(&cfg).gateways, resources(&injected).gateways);

    let cfg = for_gateway_program(
        &injected,
        "billing",
        &full_container(),
        ProgramPort::BehindFront,
    );
    assert_eq!(gateway_names(&cfg), ["billing"]);
    assert_eq!(frontend_names(&cfg), ["shop"]);
}

/// `injected` with two ClickHouse databases: `events`, with a user for each
/// level, and `audit`, with no read user, whose admin authenticates with a
/// certificate of its own and whose writer with the one Redis shares.
fn with_clickhouse() -> pb::RuntimeConfig {
    let mut cfg = injected();
    let infra = cfg.infra.as_mut().unwrap();
    let user = |rid: &str, cert: Option<&str>| pb::ClickHouseUser {
        rid: rid.into(),
        username: rid.replace(':', "_"),
        password: Some(embedded(&format!("{rid}-password"))),
        client_cert_rid: cert.map(Into::into),
    };
    infra.resources.as_mut().unwrap().clickhouse_clusters = vec![pb::ClickHouseCluster {
        rid: "clickhouse:main".into(),
        databases: vec![
            pb::ClickHouseDatabase {
                rid: "ch:events".into(),
                encore_name: "events".into(),
                cloud_name: "events_prod".into(),
                read_user_rid: "user:events-read".into(),
                write_user_rid: "user:events-write".into(),
                admin_user_rid: "user:events-admin".into(),
                service_roles: [
                    ("users".to_string(), "svc_users_role".to_string()),
                    ("billing".to_string(), "svc_billing_role".to_string()),
                ]
                .into(),
                ..Default::default()
            },
            pb::ClickHouseDatabase {
                rid: "ch:audit".into(),
                encore_name: "audit".into(),
                cloud_name: "audit_prod".into(),
                write_user_rid: "user:audit-write".into(),
                admin_user_rid: "user:audit-admin".into(),
                ..Default::default()
            },
        ],
        ..Default::default()
    }];
    let credentials = infra.credentials.as_mut().unwrap();
    credentials.clickhouse_users = vec![
        user("user:events-read", None),
        user("user:events-write", None),
        user("user:events-admin", None),
        user("user:audit-write", Some("cert:shared")),
        user("user:audit-admin", Some("cert:clickhouse")),
    ];
    credentials.client_certs.push(pb::ClientCert {
        rid: "cert:clickhouse".into(),
        ..Default::default()
    });
    // One nothing authenticates with.
    credentials.client_certs.push(pb::ClientCert {
        rid: "cert:spare".into(),
        ..Default::default()
    });
    cfg
}

/// A container whose `users` uses ClickHouse databases as `uses` says.
fn using_clickhouse(uses: &[(&str, ClickHouseAccess)]) -> Addresses {
    let mut addrs = full_container();
    addrs
        .named
        .entry("users".to_string())
        .or_default()
        .clickhouse_databases = uses
        .iter()
        .map(|(db, access)| (db.to_string(), *access))
        .collect();
    addrs
}

fn clickhouse_databases(cfg: &pb::RuntimeConfig) -> Vec<&pb::ClickHouseDatabase> {
    resources(cfg)
        .clickhouse_clusters
        .iter()
        .flat_map(|c| &c.databases)
        .collect()
}

fn clickhouse_users(cfg: &pb::RuntimeConfig) -> Vec<&str> {
    names(
        credentials(cfg)
            .unwrap()
            .clickhouse_users
            .iter()
            .map(|u| &u.rid),
    )
}

fn cert_rids(cfg: &pb::RuntimeConfig) -> Vec<&str> {
    names(
        credentials(cfg)
            .unwrap()
            .client_certs
            .iter()
            .map(|c| &c.rid),
    )
}

/// A service is given the ClickHouse databases its code uses, each with the
/// users of the levels up to the one it uses it at and its own role, and no
/// other database's users: ClickHouse is reached with the users' own
/// passwords, so they would let it act as another service.
#[test]
fn a_service_is_given_only_the_clickhouse_users_of_what_its_code_uses() {
    let addrs = using_clickhouse(&[("events", ClickHouseAccess::Read)]);
    let cfg = for_service(&with_clickhouse(), "users", &addrs);
    let dbs = clickhouse_databases(&cfg);
    assert_eq!(dbs.len(), 1);
    assert_eq!(dbs[0].encore_name, "events");
    assert_eq!(dbs[0].read_user_rid, "user:events-read");
    assert_eq!(dbs[0].write_user_rid, "");
    assert_eq!(dbs[0].admin_user_rid, "");
    assert_eq!(
        dbs[0].service_roles,
        [("users".to_string(), "svc_users_role".to_string())].into()
    );
    assert_eq!(clickhouse_users(&cfg), ["user:events-read"]);
    // The certificate only audit's admin used is gone, as is the one nothing
    // uses; the one Redis shares stays.
    assert_eq!(cert_rids(&cfg), ["cert:shared"]);

    // A writer reads too.
    let addrs = using_clickhouse(&[("events", ClickHouseAccess::Write)]);
    let cfg = for_service(&with_clickhouse(), "users", &addrs);
    assert_eq!(
        clickhouse_users(&cfg),
        ["user:events-read", "user:events-write"]
    );

    // One whose code uses none is given none.
    let cfg = for_service(&with_clickhouse(), "billing", &addrs);
    assert!(resources(&cfg).clickhouse_clusters.is_empty());
    assert!(clickhouse_users(&cfg).is_empty());
}

/// A level without a user of its own uses the next level up's, so that one
/// stays, and its certificate with it.
#[test]
fn a_clickhouse_level_keeps_the_user_it_falls_back_to() {
    let addrs = using_clickhouse(&[("audit", ClickHouseAccess::Read)]);
    let cfg = for_service(&with_clickhouse(), "users", &addrs);
    let dbs = clickhouse_databases(&cfg);
    assert_eq!(dbs[0].read_user_rid, "");
    assert_eq!(dbs[0].write_user_rid, "user:audit-write");
    assert_eq!(dbs[0].admin_user_rid, "");
    assert_eq!(clickhouse_users(&cfg), ["user:audit-write"]);

    let addrs = using_clickhouse(&[("audit", ClickHouseAccess::Admin)]);
    let cfg = for_service(&with_clickhouse(), "users", &addrs);
    assert_eq!(
        clickhouse_users(&cfg),
        ["user:audit-admin", "user:audit-write"]
    );
    assert_eq!(cert_rids(&cfg), ["cert:clickhouse", "cert:shared"]);
}

/// A Worker runs its service's code, so it is given its service's ClickHouse
/// databases and role.
#[test]
fn a_worker_is_given_its_services_clickhouse_databases() {
    let mut addrs = with_worker();
    addrs
        .named
        .entry("billing".to_string())
        .or_default()
        .clickhouse_databases = [("events".to_string(), ClickHouseAccess::Read)].into();
    let cfg = for_worker(&with_clickhouse(), "billing", "sender", &addrs);
    let dbs = clickhouse_databases(&cfg);
    assert_eq!(dbs.len(), 1);
    assert_eq!(
        dbs[0].service_roles,
        [("billing".to_string(), "svc_billing_role".to_string())].into()
    );
    assert_eq!(clickhouse_users(&cfg), ["user:events-read"]);
}
