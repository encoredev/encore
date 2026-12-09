use super::*;
use crate::{SamplingPolicy, TenantId, test_support::*};
use encore_telemetry::otlp::export::Batch as _;
use encore_telemetry::otlp::{
    items::{Item, Origin, SpanItem},
    trace::v1::Span,
};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

fn item() -> Item {
    Item::Span(
        SpanItem::new(
            Arc::new(Origin::default()),
            Span {
                trace_id: vec![1; 16],
                span_id: vec![1; 8],
                ..Default::default()
            },
        )
        .unwrap(),
    )
}
struct Count(Arc<AtomicUsize>);
#[async_trait]
impl Destination for Count {
    fn name(&self) -> &str {
        "count"
    }
    async fn export(&self, batch: &mut OtlpBatch) -> Result<(), ExportError> {
        self.0.fetch_add(batch.len(), SeqCst);
        *batch = Default::default();
        Ok(())
    }
}
#[tokio::test(start_paused = true)]
async fn drain_waits_for_aggregate_output_room() {
    let count = Arc::new(AtomicUsize::new(0));
    let config = crate::SamplerConfig {
        batch_items: 1,
        max_output_items: 1,
        ..config()
    };
    let (registry, routes) = registry_with(
        config,
        Some(Arc::new(Factory(vec![Arc::new(Count(count.clone()))]))),
    );
    let mut a = admission("a", 0, SamplingPolicy::keep_all());
    a.policy.destinations = vec![destination("0")];
    let e = registry.admit(&a).unwrap();
    let plan = lock(&e.state).snapshot.plan.clone();
    plan.send(&[item(), item(), item()], e.held.clone(), &a.tenant, true)
        .await;
    routes.finish().await;
    assert_eq!(count.load(SeqCst), 3);
}

#[tokio::test]
async fn auth_debug_errors_and_mixed_signal_endpoint_validation_are_redacted() {
    use encore_runtimecfg::pb::{
        self, request_auth::Method, secret_data::Source, telemetry_destination::Kind,
    };
    let secret = "DO_NOT_PRINT_CREDENTIAL";
    let auth = pb::RequestAuth {
        method: Some(Method::Header(pb::HeaderAuth {
            headers: [(
                "authorization".into(),
                pb::SecretData {
                    source: Some(Source::Embedded(secret.as_bytes().to_vec())),
                    ..Default::default()
                },
            )]
            .into(),
            ..Default::default()
        })),
    };
    for grpc in [false, true] {
        let mut d = destination(secret);
        d.kind = Some(if grpc {
            Kind::OtlpGrpc(pb::OtlpGrpc {
                endpoint: "http://localhost:4317".into(),
                auth: Some(auth.clone()),
                ..Default::default()
            })
        } else {
            Kind::OtlpHttp(pb::OtlpHttp {
                endpoint: "http://localhost:4318".into(),
                auth: Some(auth.clone()),
                ..Default::default()
            })
        });
        let a = crate::Admission {
            tenant: TenantId::new("tenant"),
            policy: crate::ExportPolicy {
                destinations: vec![d.clone()],
                ..Default::default()
            },
        };
        let debug = format!("{a:?}");
        assert!(!debug.contains(secret));
        assert!(!debug.contains("authorization"));
        let e = validate(&d, false).expect_err("auth needs TLS");
        assert!(!format!("{e:?} {}", tonic::Status::from(e.clone())).contains(secret));
    }
    for endpoint in [
        "https://user:DO_NOT_PRINT_CREDENTIAL@example.com",
        "https://example.com/v1/traces",
        "https://example.com/v1/logs",
        "https://example.com/anything",
        "https://example.com/?token=DO_NOT_PRINT_CREDENTIAL",
    ] {
        let d = pb::TelemetryDestination {
            rid: secret.into(),
            kind: Some(Kind::OtlpHttp(pb::OtlpHttp {
                endpoint: endpoint.into(),
                ..Default::default()
            })),
        };
        let e = validate(&d, false).unwrap_err();
        assert!(!format!("{e:?} {}", tonic::Status::from(e.clone())).contains(secret));
    }
    for endpoint in [
        "http://localhost:4318",
        "http://localhost:4318/",
        "https://example.com",
    ] {
        let d = pb::TelemetryDestination {
            rid: "root".into(),
            kind: Some(Kind::OtlpHttp(pb::OtlpHttp {
                endpoint: endpoint.into(),
                ..Default::default()
            })),
        };
        assert!(validate(&d, false).is_ok());
    }
}

#[test]
fn credential_headers_require_https_or_numeric_loopback() {
    use encore_runtimecfg::pb::{self, secret_data::Source, telemetry_destination::Kind};

    for grpc in [false, true] {
        for (endpoint, allowed) in [
            ("http://collector.example:4317", false),
            ("http://localhost:4317", false),
            ("http://127.0.0.1:4317", true),
            ("http://[::1]:4317", true),
            ("https://collector.example:4317", true),
        ] {
            let headers = [(
                "authorization".into(),
                pb::SecretData {
                    source: Some(Source::Embedded(b"Bearer test".to_vec())),
                    ..Default::default()
                },
            )]
            .into();
            #[allow(deprecated)]
            let kind = if grpc {
                Kind::OtlpGrpc(pb::OtlpGrpc {
                    endpoint: endpoint.into(),
                    headers,
                    ..Default::default()
                })
            } else {
                Kind::OtlpHttp(pb::OtlpHttp {
                    endpoint: endpoint.into(),
                    headers,
                    ..Default::default()
                })
            };
            let policy = crate::ExportPolicy {
                destinations: vec![pb::TelemetryDestination {
                    rid: "collector".into(),
                    kind: Some(kind),
                }],
                ..Default::default()
            };
            assert_eq!(
                policy.validate(&crate::SamplerConfig::default()).is_ok(),
                allowed,
                "{endpoint}, grpc={grpc}"
            );
        }
    }
}

struct LifetimeFactory {
    created: Arc<AtomicUsize>,
    destroyed: Arc<AtomicUsize>,
}
struct LifetimeDestination(Arc<AtomicUsize>);
impl Drop for LifetimeDestination {
    fn drop(&mut self) {
        self.0.fetch_add(1, SeqCst);
    }
}
#[async_trait]
impl Destination for LifetimeDestination {
    fn name(&self) -> &str {
        "lifetime"
    }
    async fn export(&self, _: &mut OtlpBatch) -> Result<(), ExportError> {
        Ok(())
    }
}
impl DestinationFactory for LifetimeFactory {
    fn build(
        &self,
        _tenant: &crate::TenantId,
        _: &encore_runtimecfg::pb::TelemetryDestination,
    ) -> Result<Arc<dyn Destination>, Rejection> {
        self.created.fetch_add(1, SeqCst);
        Ok(Arc::new(LifetimeDestination(self.destroyed.clone())))
    }
}
#[tokio::test]
async fn routes_reuse_full_config_isolate_tenants_and_retire_at_hard_capacity() {
    let created = Arc::new(AtomicUsize::new(0));
    let destroyed = Arc::new(AtomicUsize::new(0));
    let routes = Routes::new(
        Some(Arc::new(LifetimeFactory {
            created: created.clone(),
            destroyed: destroyed.clone(),
        })),
        &crate::SamplerConfig {
            max_active_destinations: 2,
            max_output_items: 10,
            max_output_bytes: 1 << 20,
            ..config()
        },
    );

    let a = TenantId::new("a");
    let b = TenantId::new("b");
    let p1 = routes.prepare(&a, &[destination("one")]).unwrap();
    let p2 = routes.prepare(&a, &[destination("one")]).unwrap();
    assert!(Arc::ptr_eq(&p1.routes[0], &p2.routes[0]));
    assert_eq!(created.load(SeqCst), 1);
    let p3 = routes.prepare(&b, &[destination("one")]).unwrap();
    assert!(!Arc::ptr_eq(&p1.routes[0], &p3.routes[0]));
    assert!(matches!(
        routes.prepare(&a, &[destination("two")]),
        Err(Rejection::Unavailable(_))
    ));
    drop(p1);
    drop(p2);
    for _ in 0..100 {
        if destroyed.load(SeqCst) >= 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    let p4 = routes.prepare(&a, &[destination("two")]).unwrap();
    assert_eq!(created.load(SeqCst), 3);
    assert!(routes.state.lock().unwrap().workers.len() <= 2);
    drop(p3);
    drop(p4);
    routes.finish().await;
    assert_eq!(destroyed.load(SeqCst), 3);
}

struct Partial {
    calls: Arc<Mutex<Vec<(usize, usize)>>>,
    fail: bool,
}
#[async_trait]
impl Destination for Partial {
    fn name(&self) -> &str {
        "partial"
    }
    async fn export(&self, batch: &mut OtlpBatch) -> Result<(), ExportError> {
        let mut calls = self.calls.lock().unwrap();
        calls.push((batch.spans(), batch.log_records()));
        batch.traces.resource_spans.clear();
        if self.fail || calls.len() == 1 {
            return Err(ExportError::Timeout);
        }
        batch.logs.resource_logs.clear();
        Ok(())
    }
}
#[tokio::test(start_paused = true)]
async fn fanout_retries_only_undelivered_signals_and_releases_permits() {
    use encore_telemetry::otlp::{items::LogItem, logs::v1::LogRecord};
    for fail in [false, true] {
        let calls = Arc::new(Mutex::new(vec![]));

        let factory = Arc::new(Factory(vec![Arc::new(Partial {
            calls: calls.clone(),
            fail,
        })]));
        let mut routes = Routes::new(
            Some(factory),
            &crate::SamplerConfig {
                batch_items: 2,
                max_active_destinations: 2,
                max_output_items: 10,
                max_output_bytes: 1 << 20,
                ..config()
            },
        );
        Arc::get_mut(&mut routes).unwrap().config.retries = 2;
        let tenant = TenantId::new("a");
        let plan = routes
            .prepare(
                &tenant,
                &[destination("0"), {
                    let mut d = destination("0");
                    if let Some(encore_runtimecfg::pb::telemetry_destination::Kind::OtlpGrpc(g)) =
                        &mut d.kind
                    {
                        g.endpoint = "http://127.0.0.1:4319".into();
                    }
                    d
                }],
            )
            .unwrap();
        let log = Item::Log(LogItem::new(
            Arc::new(Origin::default()),
            LogRecord {
                trace_id: vec![1; 16],
                event_name: encore_telemetry::semconv::event::ENCORE_PAYLOAD.into(),
                ..Default::default()
            },
        ));
        plan.send(&[item(), log], Arc::default(), &tenant, false)
            .await;
        routes.finish().await;
        assert_eq!(routes.outstanding(), 0);
        let calls = calls.lock().unwrap();
        assert_eq!(calls.iter().filter(|&&call| call == (1, 1)).count(), 2);
        assert_eq!(
            calls.iter().filter(|&&call| call == (0, 1)).count(),
            if fail { 4 } else { 1 }
        );
        assert_eq!(calls.len(), if fail { 6 } else { 3 });
    }
}

#[tokio::test]
async fn same_tenant_endpoint_and_rid_with_different_outbound_credentials_never_reuses_a_client() {
    use encore_runtimecfg::pb::{
        self, request_auth::Method, secret_data::Source, telemetry_destination::Kind,
    };
    let created = Arc::new(AtomicUsize::new(0));
    let destroyed = Arc::new(AtomicUsize::new(0));
    let routes = Routes::new(
        Some(Arc::new(LifetimeFactory {
            created: created.clone(),
            destroyed: destroyed.clone(),
        })),
        &crate::SamplerConfig {
            max_active_destinations: 2,
            max_output_items: 10,
            max_output_bytes: 1 << 20,
            ..config()
        },
    );
    let config = |value| pb::TelemetryDestination {
        rid: "same".into(),
        kind: Some(Kind::OtlpGrpc(pb::OtlpGrpc {
            endpoint: "https://customer.example".into(),
            auth: Some(pb::RequestAuth {
                method: Some(Method::Header(pb::HeaderAuth {
                    headers: [(
                        "authorization".into(),
                        pb::SecretData {
                            source: Some(Source::Embedded(vec![value])),
                            ..Default::default()
                        },
                    )]
                    .into(),
                    ..Default::default()
                })),
            }),
            ..Default::default()
        })),
    };

    let plan = routes
        .prepare(&TenantId::new("a"), &[config(b'a'), config(b'b')])
        .unwrap();
    assert!(!Arc::ptr_eq(&plan.routes[0], &plan.routes[1]));
    assert_eq!(created.load(SeqCst), 2);
    let same = routes
        .prepare(&TenantId::new("a"), &[config(b'a')])
        .unwrap();
    assert!(Arc::ptr_eq(&plan.routes[0], &same.routes[0]));
    routes.abort_join().await;
    assert_eq!(destroyed.load(SeqCst), 2);
}
#[tokio::test(start_paused = true)]
async fn aggregate_item_and_byte_refusals_do_not_leak_permits() {
    for too_large in [false, true] {
        let count = Arc::new(AtomicUsize::new(0));
        let (registry, routes) = registry_with(
            crate::SamplerConfig {
                batch_items: 1,
                max_output_items: 1,
                max_output_bytes: if too_large {
                    prost::Message::encoded_len(&export_request(&[item()])) - 1
                } else {
                    1 << 20
                },
                ..config()
            },
            Some(Arc::new(Factory(vec![Arc::new(Count(count.clone()))]))),
        );
        let mut a = admission("a", 0, SamplingPolicy::keep_all());
        a.policy.destinations = vec![destination("0")];
        let e = registry.admit(&a).unwrap();
        let plan = lock(&e.state).snapshot.plan.clone();
        plan.send(&[item(), item(), item()], e.held.clone(), &a.tenant, false)
            .await;
        assert_eq!(routes.outstanding(), if too_large { 0 } else { 1 });
        routes.finish().await;
        assert_eq!(count.load(SeqCst), if too_large { 0 } else { 1 });
        assert_eq!(routes.outstanding(), 0);
    }
}

struct Blackhole;
#[async_trait]
impl Destination for Blackhole {
    fn name(&self) -> &str {
        "blackhole"
    }
    async fn export(&self, _: &mut OtlpBatch) -> Result<(), ExportError> {
        std::future::pending().await
    }
}
#[tokio::test]
async fn tenant_output_budget_spans_routes_and_retired_revisions() {
    let (registry, routes) = registry_with(
        crate::SamplerConfig {
            max_tenant_output_items: 3,
            batch_items: 1,
            ..config()
        },
        Some(Arc::new(Factory(vec![Arc::new(Blackhole)]))),
    );
    let mut a = admission("a", 1, SamplingPolicy::keep_all());
    a.policy.destinations = vec![destination("0")];
    let e = registry.admit(&a).unwrap();
    let plan = lock(&e.state).snapshot.plan.clone();
    let items = [item(), item()];
    plan.send(&items, e.held.clone(), &a.tenant, false).await;
    a.policy.revision = 2;
    let mut changed = destination("0");
    let Some(encore_runtimecfg::pb::telemetry_destination::Kind::OtlpGrpc(g)) = &mut changed.kind
    else {
        unreachable!()
    };
    g.endpoint = "http://127.0.0.1:4319".into();
    a.policy.destinations = vec![changed];
    registry.admit(&a).unwrap();
    drop(plan);
    let new = lock(&e.state).snapshot.plan.clone();
    new.send(&items, e.held.clone(), &a.tenant, false).await;
    assert_eq!(
        routes.outstanding(),
        3,
        "revision churn cannot reset a tenant quota"
    );
    let mut b = admission("b", 1, SamplingPolicy::keep_all());
    b.policy.destinations = vec![destination("0")];
    let b_entry = registry.admit(&b).unwrap();
    let b_plan = lock(&b_entry.state).snapshot.plan.clone();
    b_plan
        .send(&[item()], b_entry.held.clone(), &b.tenant, false)
        .await;
    assert_eq!(routes.outstanding(), 4);
    routes.abort_join().await;
    assert_eq!(routes.outstanding(), 0);
}
#[tokio::test(start_paused = true)]
async fn drain_chunks_fit_effective_tenant_item_and_byte_quotas() {
    for byte_limit in [false, true] {
        let count = Arc::new(AtomicUsize::new(0));
        let (registry, routes) = registry_with(
            crate::SamplerConfig {
                batch_items: 10,
                max_output_items: 100,
                max_output_bytes: 1 << 20,
                max_tenant_output_items: if byte_limit { 100 } else { 2 },
                max_tenant_output_bytes: if byte_limit {
                    item().standalone_export_bytes() * 2
                } else {
                    1 << 20
                },
                ..config()
            },
            Some(Arc::new(Factory(vec![Arc::new(Count(count.clone()))]))),
        );
        let mut a = admission("a", 1, SamplingPolicy::keep_all());
        a.policy.destinations = vec![destination("0")];
        let e = registry.admit(&a).unwrap();
        let plan = lock(&e.state).snapshot.plan.clone();
        let items: Vec<_> = (0..7).map(|_| item()).collect();
        plan.send(&items, e.held.clone(), &a.tenant, true).await;
        routes.finish().await;
        assert_eq!(count.load(SeqCst), 7);
        assert_eq!(routes.outstanding(), 0);
    }
}

struct TenantFactory {
    calls: Mutex<Vec<TenantId>>,
    started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
    destroyed: Arc<AtomicUsize>,
}
impl DestinationFactory for TenantFactory {
    fn build(
        &self,
        tenant: &TenantId,
        _: &encore_runtimecfg::pb::TelemetryDestination,
    ) -> Result<Arc<dyn Destination>, Rejection> {
        lock(&self.calls).push(tenant.clone());
        if tenant.key() == "a" {
            if let Some(started) = lock(&self.started).take() {
                let _ = started.send(());
            }
            lock(&self.release).recv().unwrap();
        }
        Ok(Arc::new(LifetimeDestination(self.destroyed.clone())))
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn factory_binds_tenant_without_blocking_other_routes_or_observations() {
    let (started, ready) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let factory = Arc::new(TenantFactory {
        calls: Mutex::default(),
        started: Mutex::new(Some(started)),
        release: Mutex::new(wait),
        destroyed: Arc::default(),
    });
    let routes = Routes::new(Some(factory.clone()), &config());
    let r = routes.clone();
    let first =
        tokio::task::spawn_blocking(move || r.prepare(&TenantId::new("a"), &[destination("same")]));
    ready.await.unwrap();
    let r = routes.clone();
    let mut second = tokio::task::spawn_blocking(move || {
        assert!(!r.has_failed());
        r.prepare(&TenantId::new("b"), &[destination("same")])
    });
    let progressed = tokio::time::timeout(std::time::Duration::from_secs(1), &mut second).await;
    release.send(()).unwrap();
    let a = first.await.unwrap().unwrap();
    let b = match progressed {
        Ok(result) => result.unwrap().unwrap(),
        Err(_) => {
            second.await.unwrap().unwrap();
            panic!("other tenant blocked");
        }
    };
    assert!(!Arc::ptr_eq(&a.routes[0], &b.routes[0]));
    assert_eq!(
        *lock(&factory.calls),
        [TenantId::new("a"), TenantId::new("b")]
    );
    routes.abort_join().await;
    assert_eq!(factory.destroyed.load(SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_waits_for_preparation_and_destroys_unpublished_client() {
    let (started, ready) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let destroyed = Arc::default();
    let factory = Arc::new(TenantFactory {
        calls: Mutex::default(),
        started: Mutex::new(Some(started)),
        release: Mutex::new(wait),
        destroyed,
    });
    let routes = Routes::new(Some(factory.clone()), &config());
    let r = routes.clone();
    let first =
        tokio::task::spawn_blocking(move || r.prepare(&TenantId::new("a"), &[destination("same")]));
    ready.await.unwrap();
    let r = routes.clone();
    let finish = tokio::spawn(async move { r.abort_join().await });
    while !lock(&routes.state).closed {
        tokio::task::yield_now().await;
    }
    assert!(!finish.is_finished());
    release.send(()).unwrap();
    assert!(matches!(
        first.await.unwrap(),
        Err(Rejection::Unavailable(_))
    ));
    finish.await.unwrap();
    assert_eq!(factory.destroyed.load(SeqCst), 1);
    assert_eq!(routes.slots.available_permits(), routes.capacity);
    assert!(lock(&routes.state).cache.is_empty());
    assert!(lock(&routes.state).workers.is_empty());
}

struct RacingFactory {
    barrier: std::sync::Barrier,
    destroyed: Arc<AtomicUsize>,
}
impl DestinationFactory for RacingFactory {
    fn build(
        &self,
        _: &TenantId,
        _: &encore_runtimecfg::pb::TelemetryDestination,
    ) -> Result<Arc<dyn Destination>, Rejection> {
        self.barrier.wait();
        Ok(Arc::new(LifetimeDestination(self.destroyed.clone())))
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_same_route_preparations_publish_once_and_dispose_loser() {
    let destroyed = Arc::new(AtomicUsize::new(0));
    let factory = Arc::new(RacingFactory {
        barrier: std::sync::Barrier::new(2),
        destroyed: destroyed.clone(),
    });
    let routes = Routes::new(Some(factory), &config());
    let tasks: Vec<_> = (0..2)
        .map(|_| {
            let r = routes.clone();
            tokio::task::spawn_blocking(move || {
                r.prepare(&TenantId::new("a"), &[destination("same")])
                    .unwrap()
            })
        })
        .collect();
    let mut plans = Vec::new();
    for task in tasks {
        plans.push(task.await.unwrap());
    }
    assert!(Arc::ptr_eq(&plans[0].routes[0], &plans[1].routes[0]));
    assert_eq!(lock(&routes.state).workers.len(), 1);
    assert_eq!(destroyed.load(SeqCst), 1);
    routes.abort_join().await;
    assert_eq!(destroyed.load(SeqCst), 2);
    assert_eq!(routes.slots.available_permits(), routes.capacity);
    assert!(lock(&routes.state).cache.is_empty());
}

#[tokio::test]
async fn dead_cache_owns_only_tenant_identity_and_weak_route() {
    let routes = Routes::new(
        Some(Arc::new(Factory(vec![Arc::new(Blackhole)]))),
        &config(),
    );
    let plan = routes
        .prepare(&TenantId::new("a"), &[destination("0")])
        .unwrap();
    let weak = Arc::downgrade(&plan.routes[0]);
    drop(plan);
    assert!(weak.upgrade().is_none());
    // Exhaustive fields prevent the weak index from owning cloned configurations.
    {
        let state = lock(&routes.state);
        let Cached { tenant, route } = &state.cache[0];
        assert_eq!(tenant, &TenantId::new("a"));
        assert!(route.upgrade().is_none());
    }
    routes.abort_join().await;
}

#[tokio::test]
async fn tenant_bytes_span_retired_workers_and_do_not_starve_another_tenant() {
    let (registry, routes) = registry_with(
        crate::SamplerConfig {
            batch_items: 10,
            max_output_items: 100,
            max_output_bytes: item().standalone_export_bytes() * 4,
            max_tenant_output_items: 100,
            max_tenant_output_bytes: item().standalone_export_bytes() * 2,
            ..config()
        },
        Some(Arc::new(Factory(vec![Arc::new(Blackhole)]))),
    );
    let mut a = admission("a", 1, SamplingPolicy::keep_all());
    a.policy.destinations = vec![destination("0")];
    let e = registry.admit(&a).unwrap();
    let old = lock(&e.state).snapshot.plan.clone();
    old.send(&[item()], e.held.clone(), &a.tenant, false).await;
    a.policy.revision = 2;
    let Some(encore_runtimecfg::pb::telemetry_destination::Kind::OtlpGrpc(g)) =
        &mut a.policy.destinations[0].kind
    else {
        unreachable!()
    };
    g.endpoint = "http://127.0.0.1:4319".into();
    registry.admit(&a).unwrap();
    drop(old);
    let new = lock(&e.state).snapshot.plan.clone();
    new.send(&[item()], e.held.clone(), &a.tenant, false).await;
    new.send(&[item()], e.held.clone(), &a.tenant, false).await;
    let mut b = admission("b", 1, SamplingPolicy::keep_all());
    b.policy.destinations = vec![destination("0")];
    let b_entry = registry.admit(&b).unwrap();
    let b_plan = lock(&b_entry.state).snapshot.plan.clone();
    b_plan
        .send(&[item()], b_entry.held.clone(), &b.tenant, false)
        .await;
    assert_eq!(routes.outstanding(), 3);
    routes.abort_join().await;
    assert_eq!(routes.outstanding(), 0);
}

struct FailingFactory(Arc<AtomicUsize>);
impl DestinationFactory for FailingFactory {
    fn build(
        &self,
        _: &TenantId,
        config: &encore_runtimecfg::pb::TelemetryDestination,
    ) -> Result<Arc<dyn Destination>, Rejection> {
        if config.rid == "bad" {
            return Err(Rejection::Unavailable("private factory error".into()));
        }
        Ok(Arc::new(LifetimeDestination(self.0.clone())))
    }
}
#[tokio::test]
async fn partial_preparation_failure_leaves_only_tracked_draining_workers() {
    let destroyed = Arc::new(AtomicUsize::new(0));
    let routes = Routes::new(Some(Arc::new(FailingFactory(destroyed.clone()))), &config());
    assert!(matches!(
        routes.prepare(
            &TenantId::new("a"),
            &[destination("good"), destination("bad")],
        ),
        Err(Rejection::Unavailable(_))
    ));
    assert_eq!(lock(&routes.state).preparing, 0);
    assert_eq!(lock(&routes.state).workers.len(), 1);
    routes.abort_join().await;
    assert_eq!(destroyed.load(SeqCst), 1);
    assert_eq!(routes.slots.available_permits(), routes.capacity);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn in_progress_build_reserves_capacity_before_another_factory_call() {
    let (started, ready) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let factory = Arc::new(TenantFactory {
        calls: Mutex::default(),
        started: Mutex::new(Some(started)),
        release: Mutex::new(wait),
        destroyed: Arc::default(),
    });
    let routes = Routes::new(
        Some(factory.clone()),
        &crate::SamplerConfig {
            max_active_destinations: 1,
            ..config()
        },
    );
    let r = routes.clone();
    let first =
        tokio::task::spawn_blocking(move || r.prepare(&TenantId::new("a"), &[destination("same")]));
    ready.await.unwrap();
    let refused = routes.prepare(&TenantId::new("b"), &[destination("same")]);
    release.send(()).unwrap();
    let plan = first.await.unwrap().unwrap();
    assert!(matches!(refused, Err(Rejection::Unavailable(_))));
    assert_eq!(*lock(&factory.calls), [TenantId::new("a")]);
    routes.abort_join().await;
    assert_eq!(factory.destroyed.load(SeqCst), 1);
    drop(plan);
}
