use super::*;
use crate::test_support::*;
use crate::{DEFAULT_LIMITS, Item, Origin, SamplerConfig, SpanItem, TraceId};
use encore_telemetry::otlp::{
    export::{Destination, ExportError, OtlpBatch},
    trace::v1::Span,
};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

struct Discard;
#[async_trait::async_trait]
impl Destination for Discard {
    fn name(&self) -> &str {
        "discard"
    }
    async fn export(&self, b: &mut OtlpBatch) -> Result<(), ExportError> {
        *b = Default::default();
        Ok(())
    }
}
struct CountingFactory(AtomicUsize);
impl crate::DestinationFactory for CountingFactory {
    fn build(
        &self,
        _: &TenantId,
        _: &TelemetryDestination,
    ) -> Result<Arc<dyn Destination>, Rejection> {
        self.0.fetch_add(1, SeqCst);
        Ok(Arc::new(Discard))
    }
}
fn item(id: u8) -> Item {
    Item::Span(
        SpanItem::new(
            Arc::new(Origin::default()),
            Span {
                trace_id: vec![id; 16],
                span_id: vec![1; 8],
                ..Default::default()
            },
        )
        .unwrap(),
    )
}
fn routed(revision: u64, name: &str, sampling: SamplingPolicy) -> Admission {
    let mut a = admission("a", revision, sampling);
    a.policy.destinations = vec![destination(name)];
    a
}
#[tokio::test]
async fn whole_policy_conflicts_stale_validation_and_destination_only_sampling_reuse() {
    let factory = Arc::new(CountingFactory(0.into()));
    let (registry, routes) = registry_with(config(), Some(factory.clone()));
    let sampling = SamplingPolicy::rate(0.25).unwrap();
    let e = registry.admit(&routed(5, "old", sampling.clone())).unwrap();
    let old = lock(&e.state).snapshot.clone();
    let view = crate::policy::TraceView::new(TraceId([1; 16]), &[]);
    assert!(old.sampling.keeps(&view));
    assert!(matches!(
        registry.admit(&routed(5, "other", sampling.clone())),
        Err(Rejection::PermissionDenied(_))
    ));
    registry
        .admit(&routed(6, "new", SamplingPolicy::rate(0.25).unwrap()))
        .unwrap();
    let new = lock(&e.state).snapshot.clone();
    assert!(old.sampling.shares_rules_with(&new.sampling));
    assert!(new.sampling.keeps(&view));
    assert!(!Arc::ptr_eq(&old.plan, &new.plan));
    registry
        .admit(&routed(4, "stale", SamplingPolicy::keep_all()))
        .unwrap();
    assert!(Arc::ptr_eq(&new, &lock(&e.state).snapshot));
    let mut invalid = routed(0, "bad", SamplingPolicy::keep_all());
    invalid.policy.destinations[0].kind = None;
    assert!(registry.admit(&invalid).is_err());
    assert_eq!(lock(&e.state).policy.revision, 6);
    assert_eq!(
        factory.0.load(SeqCst),
        2,
        "no client for stale, conflicting or unchanged configurations"
    );
    routes.abort_join().await;
}
#[tokio::test]
#[allow(deprecated)]
async fn protobuf_map_equality_is_not_encoding_order() {
    use encore_runtimecfg::pb::{SecretData, secret_data::Source, telemetry_destination::Kind};
    let (registry, routes) = registry_with(config(), Some(Arc::new(CountingFactory(0.into()))));
    let mut a = routed(1, "route", SamplingPolicy::keep_all());
    let header = |v| SecretData {
        source: Some(Source::Embedded(vec![v])),
        ..Default::default()
    };
    let Some(Kind::OtlpGrpc(g)) = &mut a.policy.destinations[0].kind else {
        unreachable!()
    };
    g.headers.insert("x-one".into(), header(b'a'));
    g.headers.insert("x-two".into(), header(b'b'));
    let mut b = a.clone();
    let Some(Kind::OtlpGrpc(g)) = &mut b.policy.destinations[0].kind else {
        unreachable!()
    };
    g.headers.clear();
    g.headers.insert("x-two".into(), header(b'b'));
    g.headers.insert("x-one".into(), header(b'a'));
    let e = registry.admit(&a).unwrap();
    assert!(Arc::ptr_eq(&e, &registry.admit(&b).unwrap()));
    routes.abort_join().await;
}
#[tokio::test]
async fn queued_traces_use_current_plan_and_buffered_traces_keep_their_plan() {
    let (registry, routes) = registry_with(config(), Some(Arc::new(CountingFactory(0.into()))));
    let e = registry
        .admit(&routed(1, "old", SamplingPolicy::keep_all()))
        .unwrap();
    let old = lock(&e.state).snapshot.plan.clone();
    let mut sampler = sampler(DEFAULT_LIMITS);
    let at = now();
    let offer = |id| queued(e.clone(), TenantId::new("a"), item(id));
    assert!(sampler.offer(offer(1), at).forward.is_empty());
    let pending = offer(2);
    registry
        .admit(&routed(2, "new", SamplingPolicy::keep_all()))
        .unwrap();
    let new = lock(&e.state).snapshot.plan.clone();
    assert!(sampler.offer(pending, at).forward.is_empty());
    let out = sampler.drain(at);
    assert_eq!(out.forward.len(), 2);
    for forwarded in out.forward {
        let expected = if forwarded.item.trace_id() == Some(TraceId([1; 16])) {
            &old
        } else {
            &new
        };
        assert!(Arc::ptr_eq(&forwarded.plan, expected));
    }
    let out = sampler.offer(offer(1), at);
    assert!(Arc::ptr_eq(&out.forward[0].plan, &old));
    routes.abort_join().await;
}
#[tokio::test(start_paused = true)]
async fn revisions_are_pinned_by_queues_snapshots_and_export_leases_not_decisions() {
    let (registry, routes) = registry_with(
        SamplerConfig {
            registry_idle: Duration::from_secs(10),
            max_tenants: 1,
            ..config()
        },
        None,
    );
    let e = registry
        .admit(&admission("a", 5, SamplingPolicy::keep_all()))
        .unwrap();
    let snapshot = lock(&e.state).snapshot.clone();
    let lease = e.held.clone();
    let queued = queued(e.clone(), TenantId::new("a"), item(1));
    let mut sampler = sampler(DEFAULT_LIMITS);
    let at = now();
    sampler.offer(queued, at);
    assert_eq!(sampler.drain(at).forward.len(), 1);
    drop(e);
    tokio::time::advance(Duration::from_secs(10)).await;
    assert!(
        registry
            .admit(&admission("b", 0, SamplingPolicy::keep_all()))
            .is_err()
    );
    drop(snapshot);
    assert!(
        registry
            .admit(&admission("b", 0, SamplingPolicy::keep_all()))
            .is_err()
    );
    drop(lease);
    registry
        .admit(&admission("b", 0, SamplingPolicy::keep_all()))
        .unwrap();
    assert_eq!(sampler.tick(now()).forward.len(), 0);
    routes.abort_join().await;
}
#[test]
fn concurrent_admissions_share_one_high_water_and_conflicts_have_one_winner() {
    let registry = crate::test_support::registry();
    let barrier = Arc::new(std::sync::Barrier::new(16));
    let threads: Vec<_> = (0..16)
        .map(|revision| {
            let r = registry.clone();
            let b = barrier.clone();
            std::thread::spawn(move || {
                b.wait();
                r.admit(&admission(
                    "a",
                    revision,
                    SamplingPolicy::rate(revision as f64 / 100.0).unwrap(),
                ))
                .unwrap()
            })
        })
        .collect();
    let entries: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    assert!(entries.iter().all(|e| Arc::ptr_eq(e, &entries[0])));
    assert_eq!(lock(&entries[0].state).policy.revision, 15);
    for _ in 0..20 {
        let registry = crate::test_support::registry();
        let e = registry
            .admit(&admission("a", 1, SamplingPolicy::keep_all()))
            .unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let threads: Vec<_> = [
            SamplingPolicy::keep_all(),
            SamplingPolicy::rate(0.0).unwrap(),
        ]
        .into_iter()
        .map(|p| {
            let r = registry.clone();
            let b = barrier.clone();
            std::thread::spawn(move || {
                b.wait();
                r.admit(&admission("a", 2, p))
            })
        })
        .collect();
        assert_eq!(
            threads
                .into_iter()
                .map(|t| t.join().unwrap())
                .filter(Result::is_ok)
                .count(),
            1
        );
        assert_eq!(lock(&e.state).policy.revision, 2);
    }
}

#[tokio::test]
async fn idle_registry_routes_retire_before_preparing_a_new_tenant() {
    let (registry, routes) = registry_with(
        SamplerConfig {
            registry_idle: Duration::ZERO,
            max_active_destinations: 1,
            max_tenants: 1,
            ..config()
        },
        Some(Arc::new(CountingFactory(0.into()))),
    );
    let a = routed(0, "a", SamplingPolicy::keep_all());
    drop(registry.admit(&a).unwrap());
    let mut b = routed(0, "b", SamplingPolicy::keep_all());
    b.tenant = TenantId::new("b");
    let mut admitted = false;
    for _ in 0..100 {
        if registry.admit(&b).is_ok() {
            admitted = true;
            break;
        }
        tokio::task::yield_now().await;
    }
    routes.abort_join().await;
    assert!(admitted);
}

struct BlockingFactory {
    started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}
impl crate::DestinationFactory for BlockingFactory {
    fn build(
        &self,
        _: &TenantId,
        _: &TelemetryDestination,
    ) -> Result<Arc<dyn Destination>, Rejection> {
        if let Some(started) = lock(&self.started).take() {
            let _ = started.send(());
        }
        lock(&self.release).recv().unwrap();
        Ok(Arc::new(Discard))
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preparation_releases_registry_lock_and_rechecks_higher_and_conflicting_installs() {
    for revision in [1, 2] {
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let (registry, routes) = registry_with(
            config(),
            Some(Arc::new(BlockingFactory {
                started: Mutex::new(Some(started)),
                release: Mutex::new(wait),
            })),
        );
        let e = registry
            .admit(&admission("a", 0, SamplingPolicy::keep_all()))
            .unwrap();
        let r = registry.clone();
        let first = tokio::task::spawn_blocking(move || {
            r.admit(&routed(1, "slow", SamplingPolicy::keep_all()))
        });
        ready.await.unwrap();
        assert!(
            registry.tenants.try_lock().is_ok(),
            "factory preparation holds no registry lock"
        );
        let r = registry.clone();
        let mut other = tokio::task::spawn_blocking(move || {
            r.admit(&admission("a", revision, SamplingPolicy::keep_all()))
        });
        let progressed = tokio::time::timeout(Duration::from_millis(100), &mut other).await;
        release.send(()).unwrap();
        let first = first.await.unwrap();
        if progressed.is_err() {
            let _ = other.await;
        }
        routes.abort_join().await;
        assert!(
            progressed.is_ok(),
            "empty plan installation is independent of blocked client construction"
        );
        assert_eq!(lock(&e.state).policy.revision, revision);
        if revision == 1 {
            assert!(matches!(first, Err(Rejection::PermissionDenied(_))));
        } else {
            assert!(first.is_ok());
        }
        assert!(lock(&e.state).policy.destinations.is_empty());
    }
}

#[tokio::test]
async fn pinned_registry_refuses_before_factory_but_resident_can_update() {
    let factory = Arc::new(CountingFactory(0.into()));
    let (registry, routes) = registry_with(
        SamplerConfig {
            max_tenants: 1,
            ..config()
        },
        Some(factory.clone()),
    );
    let e = registry
        .admit(&routed(1, "old", SamplingPolicy::keep_all()))
        .unwrap();
    let mut b = routed(1, "b", SamplingPolicy::keep_all());
    b.tenant = TenantId::new("b");
    assert!(matches!(registry.admit(&b), Err(Rejection::Unavailable(_))));
    assert_eq!(factory.0.load(SeqCst), 1);
    registry
        .admit(&routed(2, "new", SamplingPolicy::keep_all()))
        .unwrap();
    assert_eq!(lock(&e.state).policy.revision, 2);
    assert_eq!(factory.0.load(SeqCst), 2);
    routes.abort_join().await;
}

#[tokio::test]
async fn duplicate_configs_reject_before_factory_or_state_mutation() {
    let factory = Arc::new(CountingFactory(0.into()));
    let (registry, routes) = registry_with(config(), Some(factory.clone()));
    let mut a = routed(1, "same", SamplingPolicy::keep_all());
    a.policy.destinations.push(a.policy.destinations[0].clone());
    assert!(matches!(
        registry.admit(&a),
        Err(Rejection::PermissionDenied(_))
    ));
    assert_eq!(factory.0.load(SeqCst), 0);
    assert!(lock(&registry.tenants).is_empty());
    routes.abort_join().await;
}

#[tokio::test]
async fn ambient_secrets_denied_before_lookup_and_custom_factory() {
    use encore_runtimecfg::pb::{SecretData, secret_data::Source, telemetry_destination::Kind};
    let factory = Arc::new(CountingFactory(0.into()));
    let (registry, routes) = registry_with(config(), Some(factory.clone()));
    for env in ["PATH", "ENCORE_SAMPLER_ABSENT_SECRET_R1"] {
        let mut a = routed(1, "host", SamplingPolicy::keep_all());
        let Some(Kind::OtlpGrpc(g)) = &mut a.policy.destinations[0].kind else {
            unreachable!()
        };
        g.endpoint = "https://example.com".into();
        #[allow(deprecated)]
        g.headers.insert(
            "authorization".into(),
            SecretData {
                source: Some(Source::Env(env.into())),
                ..Default::default()
            },
        );
        let error = registry.admit(&a).unwrap_err();
        assert_eq!(
            format!("{error:?}"),
            "PermissionDenied(\"destination 0: host credentials disabled\")"
        );
    }
    assert_eq!(factory.0.load(SeqCst), 0);
    routes.abort_join().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocked_factory_does_not_hold_routes_lock_or_block_other_tenant() {
    let (started, ready) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let (registry, routes) = registry_with(
        config(),
        Some(Arc::new(BlockingFactory {
            started: Mutex::new(Some(started)),
            release: Mutex::new(wait),
        })),
    );
    let r = registry.clone();
    let first = tokio::task::spawn_blocking(move || {
        r.admit(&routed(1, "slow", SamplingPolicy::keep_all()))
    });
    ready.await.unwrap();
    let r = routes.clone();
    let mut observation = tokio::task::spawn_blocking(move || r.has_failed());
    let progressed = tokio::time::timeout(Duration::from_millis(100), &mut observation).await;
    release.send(()).unwrap();
    first.await.unwrap().unwrap();
    if progressed.is_err() {
        observation.await.unwrap();
    }
    routes.abort_join().await;
    assert!(
        progressed.is_ok(),
        "route observations blocked by arbitrary factory code"
    );
}

fn payload(id: u8) -> Item {
    Item::Log(crate::LogItem::new(
        Arc::new(Origin::default()),
        encore_telemetry::otlp::logs::v1::LogRecord {
            trace_id: vec![id; 16],
            event_name: encore_telemetry::semconv::event::ENCORE_PAYLOAD.into(),
            ..Default::default()
        },
    ))
}

#[tokio::test]
async fn sampling_and_routing_snapshots_survive_keep_to_drop_updates() {
    let (registry, routes) = registry_with(config(), Some(Arc::new(CountingFactory(0.into()))));
    let e = registry
        .admit(&routed(1, "old", SamplingPolicy::keep_all()))
        .unwrap();
    let old = lock(&e.state).snapshot.plan.clone();
    let mut sampler = sampler(DEFAULT_LIMITS);
    let at = now();
    let offer = |i| queued(e.clone(), TenantId::new("a"), i);
    drop(sampler.offer(offer(item(1)), at));
    drop(sampler.offer(offer(payload(1)), at));
    let queued_old_request = offer(item(2));
    registry
        .admit(&routed(2, "new", SamplingPolicy::rate(0.0).unwrap()))
        .unwrap();
    assert!(sampler.offer(queued_old_request, at).forward.is_empty());
    sampler.offer(offer(payload(2)), at);
    let out = sampler.drain(at);
    assert_eq!(out.forward.len(), 2);
    assert!(out.forward.iter().all(|f| Arc::ptr_eq(&f.plan, &old)));
    for i in [item(1), payload(1)] {
        let out = sampler.offer(offer(i), at);
        assert_eq!(out.forward.len(), 1);
        assert!(Arc::ptr_eq(&out.forward[0].plan, &old));
    }
    for i in [item(2), payload(2)] {
        assert!(sampler.offer(offer(i), at).forward.is_empty());
    }
    routes.abort_join().await;
}

#[tokio::test]
async fn cached_keep_reverts_to_current_drop_after_ttl_fifo_or_global_eviction() {
    for eviction in ["ttl", "fifo", "global"] {
        let (registry, routes) = registry_with(config(), None);
        let e = registry
            .admit(&admission("a", 1, SamplingPolicy::keep_all()))
            .unwrap();
        let limits = crate::Limits {
            decision_cache: if eviction == "fifo" { 1 } else { 100 },
            decision_ttl: Duration::from_secs(10),
            ..DEFAULT_LIMITS
        };
        let mut sampler = crate::sampler::SamplingState::new(
            limits,
            1 << 20,
            if eviction == "global" { 1 } else { 100 },
            routes.metrics.clone(),
        );
        let at = now();
        let offer = |i| queued(e.clone(), TenantId::new("a"), i);
        assert!(sampler.offer(offer(item(1)), at).forward.is_empty());
        assert_eq!(sampler.drain(at).forward.len(), 1);
        registry
            .admit(&admission("a", 2, SamplingPolicy::rate(0.0).unwrap()))
            .unwrap();
        assert_eq!(sampler.offer(offer(payload(1)), at).forward.len(), 1);
        assert_eq!(sampler.offer(offer(item(1)), at).forward.len(), 1);
        let late = if eviction == "ttl" {
            at + Duration::from_secs(10)
        } else {
            sampler.offer(offer(item(2)), at);
            sampler.drain(at);
            at
        };
        assert!(sampler.offer(offer(payload(1)), late).forward.is_empty());
        assert!(sampler.offer(offer(item(1)), late).forward.is_empty());
        assert!(sampler.drain(late).forward.is_empty());
        routes.abort_join().await;
    }
}

#[tokio::test(start_paused = true)]
async fn superseded_snapshot_pins_revision_until_idle_eviction_allows_lower_revision() {
    let (registry, routes) = registry_with(
        SamplerConfig {
            registry_idle: Duration::from_secs(10),
            max_tenants: 1,
            ..config()
        },
        None,
    );
    let e = registry
        .admit(&admission("a", 5, SamplingPolicy::keep_all()))
        .unwrap();
    let superseded = lock(&e.state).snapshot.clone();
    registry
        .admit(&admission("a", 6, SamplingPolicy::rate(0.0).unwrap()))
        .unwrap();
    drop(e);
    tokio::time::advance(Duration::from_secs(10)).await;
    assert!(
        registry
            .admit(&admission("b", 0, SamplingPolicy::keep_all()))
            .is_err()
    );
    let stale = registry
        .admit(&admission("a", 1, SamplingPolicy::keep_all()))
        .unwrap();
    assert_eq!(lock(&stale.state).policy.revision, 6);
    drop(stale);
    drop(superseded);
    tokio::time::advance(Duration::from_secs(10)).await;
    drop(
        registry
            .admit(&admission("b", 0, SamplingPolicy::keep_all()))
            .unwrap(),
    );
    tokio::time::advance(Duration::from_secs(10)).await;
    let lower = registry
        .admit(&admission("a", 1, SamplingPolicy::keep_all()))
        .unwrap();
    assert_eq!(lock(&lower.state).policy.revision, 1);
    routes.abort_join().await;
}

#[tokio::test]
#[allow(deprecated)]
async fn host_credential_capability_guards_headers_workload_stale_inputs_and_custom_factories() {
    use encore_runtimecfg::pb::{
        self, request_auth::Method, secret_data::Source, telemetry_destination::Kind,
    };
    let factory = Arc::new(CountingFactory(0.into()));
    let (registry, routes) = registry_with(config(), Some(factory.clone()));
    let e = registry
        .admit(&routed(5, "resident", SamplingPolicy::keep_all()))
        .unwrap();
    for source in [
        Source::Env("PATH".into()),
        Source::Env("ENCORE_SAMPLER_ABSENT_SECRET_R1".into()),
        Source::Provider(Default::default()),
    ] {
        for explicit in [false, true] {
            for http in [false, true] {
                let secret = pb::SecretData {
                    source: Some(source.clone()),
                    ..Default::default()
                };
                let auth = explicit.then(|| pb::RequestAuth {
                    method: Some(Method::Header(pb::HeaderAuth {
                        name: "authorization".into(),
                        value: Some(secret.clone()),
                        ..Default::default()
                    })),
                });
                let headers = if explicit {
                    Default::default()
                } else {
                    [("authorization".into(), secret)].into_iter().collect()
                };
                let kind = if http {
                    Kind::OtlpHttp(pb::OtlpHttp {
                        endpoint: "https://example.com".into(),
                        headers,
                        auth,
                        ..Default::default()
                    })
                } else {
                    Kind::OtlpGrpc(pb::OtlpGrpc {
                        endpoint: "https://example.com".into(),
                        headers,
                        auth,
                        ..Default::default()
                    })
                };
                for revision in [1, 6] {
                    let mut a = routed(revision, "ambient", SamplingPolicy::keep_all());
                    a.policy.destinations[0].kind = Some(kind.clone());
                    assert_eq!(
                        registry.admit(&a).unwrap_err(),
                        Rejection::PermissionDenied(
                            "destination 0: host credentials disabled".into()
                        )
                    );
                }
            }
        }
    }
    for method in [
        Method::AwsSigv4(pb::AwsSigV4Auth {
            region: "us-east-1".into(),
            service: "aps".into(),
        }),
        Method::GoogleAccessToken(Default::default()),
    ] {
        let endpoint = match &method {
            Method::AwsSigv4(_) => "https://aps-workspaces.us-east-1.amazonaws.com",
            _ => "https://telemetry.googleapis.com",
        };
        let mut a = routed(6, "workload", SamplingPolicy::keep_all());
        a.policy.destinations[0].kind = Some(Kind::OtlpHttp(pb::OtlpHttp {
            endpoint: endpoint.into(),
            auth: Some(pb::RequestAuth {
                method: Some(method),
            }),
            ..Default::default()
        }));
        assert_eq!(
            registry.admit(&a).unwrap_err(),
            Rejection::PermissionDenied("destination 0: host credentials disabled".into())
        );
        assert!(
            crate::destination::validate(&a.policy.destinations[0], true).is_ok(),
            "opt-in validation does not acquire workload credentials"
        );
    }
    assert_eq!(factory.0.load(SeqCst), 1);
    assert_eq!(lock(&e.state).policy.revision, 5);
    routes.abort_join().await;
}

#[test]
#[allow(deprecated)]
fn host_credential_opt_in_resolves_bound_environment_but_not_provider() {
    use encore_runtimecfg::pb::{
        self, request_auth::Method, secret_data::Source, telemetry_destination::Kind,
    };
    const CASE: &str = "ENCORE_SAMPLER_HOST_CREDENTIAL_TEST_R1";
    const VALUE: &str = "ENCORE_SAMPLER_HOST_HEADER_R1";
    if std::env::var_os(CASE).is_none() {
        for present in [false, true] {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command.args(["--exact", "registry::tests::host_credential_opt_in_resolves_bound_environment_but_not_provider", "--nocapture"])
                .env(CASE, if present { "present" } else { "absent" }).env_remove(VALUE);
            if present {
                command.env(VALUE, "bound-header-value");
            }
            assert!(command.status().unwrap().success());
        }
        return;
    }
    let present = std::env::var(CASE).unwrap() == "present";
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _guard = runtime.enter();
    let (registry, routes) = registry_with(
        SamplerConfig {
            allow_host_credentials: true,
            ..config()
        },
        None,
    );
    for form in 0..3 {
        let mut a = routed(form + 1, "host", SamplingPolicy::keep_all());
        let secret = pb::SecretData {
            source: Some(Source::Env(VALUE.into())),
            ..Default::default()
        };
        let Some(Kind::OtlpGrpc(g)) = &mut a.policy.destinations[0].kind else {
            unreachable!()
        };
        g.endpoint = "https://example.com".into();
        match form {
            0 => {
                g.headers.insert("authorization".into(), secret);
            }
            _ => {
                let header = if form == 1 {
                    pb::HeaderAuth {
                        name: "authorization".into(),
                        value: Some(secret),
                        ..Default::default()
                    }
                } else {
                    pb::HeaderAuth {
                        headers: [("authorization".into(), secret)].into(),
                        ..Default::default()
                    }
                };
                g.auth = Some(pb::RequestAuth {
                    method: Some(Method::Header(header)),
                });
            }
        }
        assert_eq!(
            a.policy
                .validate(&SamplerConfig {
                    allow_host_credentials: true,
                    ..config()
                })
                .is_ok(),
            present
        );
        assert_eq!(registry.admit(&a).is_ok(), present);
        assert_eq!(
            crate::destination::validate(&a.policy.destinations[0], false),
            Err(Rejection::PermissionDenied(
                "host credentials disabled".into()
            ))
        );
    }
    let mut provider = routed(4, "provider", SamplingPolicy::keep_all());
    let Some(Kind::OtlpGrpc(g)) = &mut provider.policy.destinations[0].kind else {
        unreachable!()
    };
    g.endpoint = "https://example.com".into();
    g.headers.insert(
        "authorization".into(),
        pb::SecretData {
            source: Some(Source::Provider(Default::default())),
            ..Default::default()
        },
    );
    assert!(registry.admit(&provider).is_err());
    runtime.block_on(routes.abort_join());
}

struct CapacityRaceFactory(std::sync::Barrier);
impl crate::DestinationFactory for CapacityRaceFactory {
    fn build(
        &self,
        _: &TenantId,
        _: &TelemetryDestination,
    ) -> Result<Arc<dyn Destination>, Rejection> {
        self.0.wait();
        Ok(Arc::new(Discard))
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registry_capacity_is_rechecked_after_concurrent_preparations() {
    let (registry, routes) = registry_with(
        SamplerConfig {
            max_tenants: 1,
            ..config()
        },
        Some(Arc::new(CapacityRaceFactory(std::sync::Barrier::new(2)))),
    );
    let tasks: Vec<_> = ["a", "b"]
        .into_iter()
        .map(|tenant| {
            let registry = registry.clone();
            tokio::task::spawn_blocking(move || {
                let mut a = routed(1, "same", SamplingPolicy::keep_all());
                a.tenant = TenantId::new(tenant);
                registry.admit(&a)
            })
        })
        .collect();
    let mut results = Vec::new();
    for task in tasks {
        results.push(task.await.unwrap());
    }
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert_eq!(lock(&registry.tenants).len(), 1);
    assert!(
        results
            .iter()
            .any(|r| matches!(r, Err(Rejection::Unavailable(_))))
    );
    routes.abort_join().await;
}

#[tokio::test]
#[allow(deprecated)]
async fn preflight_and_admission_agree_without_mutating_on_invalid_policy() {
    use encore_runtimecfg::pb::{self, secret_data::Source, telemetry_destination::Kind};
    let config = SamplerConfig {
        max_destinations_per_policy: 2,
        max_destination_config_bytes: 1024,
        ..config()
    };
    let factory = Arc::new(CountingFactory(0.into()));
    let (registry, routes) = registry_with(config.clone(), Some(factory.clone()));
    let original = routed(5, "resident", SamplingPolicy::rate(0.0).unwrap());
    let resident = registry.admit(&original).unwrap();
    let snapshot = lock(&resident.state).snapshot.clone();
    let mut cases = vec![];
    let mut missing = routed(6, "secret-rid", SamplingPolicy::keep_all());
    missing.policy.destinations[0].kind = None;
    cases.push(missing);
    let mut http = routed(6, "secret-rid", SamplingPolicy::keep_all());
    http.policy.destinations[0].kind = Some(Kind::OtlpHttp(pb::OtlpHttp {
        endpoint: "https://secret-host.invalid/private".into(),
        ..Default::default()
    }));
    cases.push(http);
    let mut auth = routed(6, "secret-rid", SamplingPolicy::keep_all());
    let Some(Kind::OtlpGrpc(g)) = &mut auth.policy.destinations[0].kind else {
        unreachable!()
    };
    g.headers.insert(
        "secret-header".into(),
        pb::SecretData {
            source: Some(Source::Env("SAMPLER_PREFLIGHT_MISSING_SECRET".into())),
            ..Default::default()
        },
    );
    cases.push(auth);
    let mut duplicate = routed(6, "duplicate", SamplingPolicy::keep_all());
    duplicate
        .policy
        .destinations
        .push(duplicate.policy.destinations[0].clone());
    cases.push(duplicate);
    let mut too_many = routed(6, "bad", SamplingPolicy::keep_all());
    too_many.policy.destinations = vec![destination("0"), destination("1"), destination("2")];
    cases.push(too_many);
    cases.push(routed(
        6,
        &"secret-rid".repeat(200),
        SamplingPolicy::keep_all(),
    ));
    for mut invalid in cases {
        for tenant in ["a", "new"] {
            invalid.tenant = TenantId::new(tenant);
            let error = invalid.policy.validate(&config).unwrap_err();
            assert_eq!(registry.admit(&invalid).unwrap_err(), error);
            let diagnostic = format!("{error:?}");
            assert!(!diagnostic.contains("secret-"), "{diagnostic}");
            assert_eq!(lock(&registry.tenants).len(), 1);
            assert!(Arc::ptr_eq(&snapshot, &lock(&resident.state).snapshot));
            assert_eq!(factory.0.load(SeqCst), 1);
            assert_eq!(routes.outstanding(), 0);
        }
    }
    let valid = routed(6, "uncontacted", SamplingPolicy::keep_all());
    valid.policy.validate(&config).unwrap();
    assert_eq!(factory.0.load(SeqCst), 1, "preflight never builds clients");
    registry.admit(&valid).unwrap();
    assert_eq!(factory.0.load(SeqCst), 2);
    routes.abort_join().await;
}
