use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};
use std::time::{Duration, SystemTime};

use encore_telemetry::opentelemetry::trace::{SpanId, TraceFlags, TraceId};
use encore_telemetry::testing::{i64_attr, parent_id, point_attrs, span_id, str_attr, trace_id};
use encore_telemetry::{logs, sampling};
use pingora::http::{RequestHeader, ResponseHeader};

use super::*;
use crate::router::Matched;
use pb::endpoint::Recording;

const CLIENT_SPAN: &str = "00f067aa0ba902b7";

fn request(method: &str, path: &str, headers: &[(&str, &str)]) -> RequestHeader {
    let mut req = RequestHeader::build(method, path.as_bytes(), None).unwrap();
    for (name, value) in headers {
        req.append_header(name.to_string(), *value).unwrap();
    }
    req
}

use super::testing::{server, tracer};

/// Starts `req`'s edge span through the gateway `api`.
fn start(
    edge: &EdgeTracer,
    req: &RequestHeader,
    client: Option<IpAddr>,
    received: SystemTime,
    matched: Option<Matched<'_>>,
) -> EdgeSpan {
    edge.start(
        req,
        client,
        received,
        matched.map(|m| m.route),
        Some("api"),
        matched.map(|m| m.service),
        Capture::Exchange,
        None,
    )
}

/// A response's header with `status` and no others.
fn status_header(status: u16) -> ResponseHeader {
    ResponseHeader::build(status, None).unwrap()
}

fn peer() -> Option<IpAddr> {
    Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 7)))
}

fn users() -> Matched<'static> {
    Matched {
        service: "users",
        route: "/users/{id}",
    }
}

/// A trace id whose 56 random bits are `low`.
fn trace_id_with(low: u64) -> TraceId {
    let mut bytes = [0u8; 16];
    bytes[0] = 0x4b;
    bytes[8..].copy_from_slice(&low.to_be_bytes());
    TraceId::from_bytes(bytes)
}

fn traceparent(trace: TraceId, flags: &str) -> String {
    format!("00-{trace}-{CLIENT_SPAN}-{flags}")
}

#[test]
fn an_entry_records_a_relayed_requests_route_not_its_values() {
    let (edge, recorded) = tracer(1.0);
    let entry = |path: &str, route: Option<&str>, capture: Capture| {
        let req = request("GET", path, &[("user-agent", "secret")]);
        let mut span = edge.start(
            &req,
            peer(),
            SystemTime::now(),
            route,
            Some("api"),
            Some("users"),
            capture,
            None,
        );
        span.start_upstream("GET", Some("users"), false, false, "10.0.0.2:8080", path);
        span.upstream_response(&status_header(200));
        span.end_upstream(None);
        span.end(200, None);
    };
    // For another container: no rules here, so no values.
    entry("/users/42?card=4242", Some("/users/{id}"), Capture::Nothing);
    // For a service here: its rules apply.
    entry(
        "/users/42?card=4242",
        Some("/users/{id}"),
        Capture::Exchange,
    );
    // Answered here, no route matched.
    entry("/nowhere?card=4242", None, Capture::Exchange);

    let spans = recorded.spans();
    let servers: Vec<_> = spans
        .iter()
        .filter(|s| s.kind == encore_telemetry::otlp::trace::v1::span::SpanKind::Server as i32)
        .collect();
    let clients = testing::clients(&spans);
    let path = |i: usize| str_attr(servers[i], attr::URL_PATH);
    let full = |i: usize| str_attr(clients[i], attr::URL_FULL);
    assert_eq!(str_attr(servers[0], attr::USER_AGENT_ORIGINAL), None);
    assert_eq!(
        str_attr(servers[1], attr::USER_AGENT_ORIGINAL),
        Some("secret")
    );
    assert_eq!(path(0), Some("/users/{id}"));
    assert_eq!(servers[0].name, "GET /users/{id}");
    assert_eq!(full(0), Some("http://10.0.0.2:8080/users/{id}"));
    assert_eq!(path(1), Some("/users/42"));
    assert!(full(1).is_some_and(|f| f.starts_with("http://10.0.0.2:8080/users/42?card=")));
    assert_eq!(path(2), Some("/nowhere"));
}

#[test]
fn path_parameters_holding_sensitive_values_are_redacted_by_their_template() {
    let names = ["id".to_string(), "rest".to_string()];
    for (path, template, want) in [
        (
            "/users/42/notes",
            "/users/{id}/notes",
            "/users/REDACTED/notes",
        ),
        ("/users/42/", "/users/{id}", "/users/REDACTED/"),
        ("/files/a/b/c", "/files/{*rest}", "/files/REDACTED"),
        ("/orgs/7", "/orgs/{org}", "/orgs/7"),
        // Not lined up with its template: no values.
        ("/users/42/more", "/users/{id}", "/users/{id}"),
    ] {
        assert_eq!(redact_path_params(path, template, &names), want, "{path}");
    }
    assert_eq!(
        redact_path_params("/users/42", "/users/{id}", &[]),
        "/users/42"
    );
}

#[test]
fn cookies_holding_sensitive_values_are_redacted_by_name() {
    let names = ["session".to_string()];
    assert_eq!(
        redact_cookies("a=1; session=s; b=2", &names, false),
        "a=1; session=[REDACTED]; b=2"
    );
    assert_eq!(
        redact_cookies("session=s; Path=/; session=x", &names, true),
        "session=[REDACTED]; Path=/; session=x"
    );
    assert_eq!(redact_cookies("a=1", &names, false), "a=1");
}

#[test]
fn a_routed_request_without_traceparent_starts_a_sampled_trace() {
    let (edge, exporter) = tracer(1.0);
    let received = SystemTime::now() - Duration::from_millis(5);
    let req = request(
        "GET",
        "/users/42?full=1",
        &[
            ("host", "API.example.com:8080"),
            ("user-agent", "curl/8.0"),
            ("x-forwarded-proto", "https"),
        ],
    );
    let span = start(&edge, &req, peer(), received, Some(users()));
    let ctx = span.span_context().clone();
    assert!(ctx.is_sampled());
    assert_eq!(
        span.traceparent(),
        format!("00-{}-{}-01", ctx.trace_id(), ctx.span_id())
    );

    // Exported once ended.
    assert!(exporter.spans().is_empty());

    span.end(200, None);
    let spans = exporter.spans();
    let [s] = spans.as_slice() else {
        panic!("{spans:?}")
    };
    // The request as it came; the template is `http.route`.
    assert_eq!(s.name, "GET /users/{id}");
    assert_eq!(exporter.service_of(s).as_deref(), Some("api"));
    assert_eq!(s.kind, encore_otlp_kind_server());
    assert_eq!(trace_id(s), ctx.trace_id());
    assert_eq!(span_id(s), ctx.span_id());
    assert_eq!(parent_id(s), None);
    assert_eq!(
        s.start_time_unix_nano,
        encore_telemetry::ids::unix_nanos(received)
    );
    for (key, want) in [
        (attr::HTTP_REQUEST_METHOD, "GET"),
        (attr::HTTP_ROUTE, "/users/{id}"),
        (attr::URL_PATH, "/users/42"),
        (attr::URL_SCHEME, "https"),
        (attr::SERVER_ADDRESS, "api.example.com"),
        (attr::CLIENT_ADDRESS, "10.0.0.7"),
        (attr::USER_AGENT_ORIGINAL, "curl/8.0"),
    ] {
        assert_eq!(str_attr(s, key), Some(want), "{key}");
    }
    assert_eq!(i64_attr(s, attr::HTTP_RESPONSE_STATUS_CODE), Some(200));
    assert_eq!(str_attr(s, attr::ERROR_TYPE), None);
    assert_eq!(s.status.as_ref().map_or(0, |st| st.code), 0);
}

fn encore_otlp_kind_server() -> i32 {
    // `SPAN_KIND_SERVER` in OTLP.
    2
}

#[test]
fn at_ratio_zero_a_new_trace_propagates_unsampled_and_records_nothing() {
    let (edge, exporter) = tracer(0.0);
    let span = start(
        &edge,
        &request("GET", "/users/1", &[]),
        peer(),
        SystemTime::now(),
        Some(users()),
    );
    let ctx = span.span_context().clone();
    assert!(ctx.is_valid());
    assert!(!ctx.is_sampled());
    assert!(
        span.traceparent().ends_with("-00"),
        "{}",
        span.traceparent()
    );
    span.end(200, None);
    assert!(exporter.items().is_empty());
}

/// Whether `edge` samples the client trace `trace`, twice: deterministic.
fn samples(edge: &EdgeTracer, trace: TraceId, client_flags: &str) -> bool {
    let tp = traceparent(trace, client_flags);
    let req = request("GET", "/users/1", &[("traceparent", &tp)]);
    let span = start(edge, &req, peer(), SystemTime::now(), Some(users()));
    let again = start(edge, &req, peer(), SystemTime::now(), None);
    assert_eq!(
        again.span_context().is_sampled(),
        span.span_context().is_sampled(),
        "{tp}"
    );
    span.span_context().is_sampled()
}

#[test]
fn the_sampled_flag_of_a_client_trace_is_decided_at_the_ratio() {
    let high = trace_id_with(0x00ff_ffff_ffff_ffff);
    let low = trace_id_with(0x0000_0000_0000_0001);
    for (ratio, want) in [(0.0, false), (1.0, true)] {
        let (edge, _) = tracer(ratio);
        for trace in [high, low] {
            for client_flags in ["00", "01"] {
                assert_eq!(samples(&edge, trace, client_flags), want, "ratio {ratio}");
            }
        }
    }
}

#[test]
fn a_client_cannot_choose_its_traces_sampling() {
    // Ids the plain rule always, or never, samples at half.
    let (edge, _) = tracer(0.5);
    let ids = |low: u64| {
        (0..64u8).map(move |n| {
            let mut bytes = trace_id_with(low).to_bytes();
            bytes[1] = n;
            TraceId::from_bytes(bytes)
        })
    };
    assert!(ids(0x00ff_ffff_ffff_ffff).all(|t| sampling::sampled(t, 0.5)));
    assert!(!ids(1).any(|t| sampling::sampled(t, 0.5)));
    let sampled = ids(0x00ff_ffff_ffff_ffff)
        .filter(|t| samples(&edge, *t, "01"))
        .count();
    assert!(sampled < 64, "chosen to be sampled");
    let sampled = ids(1).filter(|t| samples(&edge, *t, "01")).count();
    assert!(sampled > 0, "chosen not to be sampled");
}

#[test]
fn a_new_trace_is_sampled_at_the_ratio_on_its_new_id() {
    let (edge, exporter) = tracer(0.5);
    let mut sampled = 0;
    for _ in 0..200 {
        let span = start(
            &edge,
            &request("GET", "/users/1", &[]),
            peer(),
            SystemTime::now(),
            None,
        );
        let ctx = span.span_context().clone();
        assert_eq!(ctx.is_sampled(), sampling::sampled(ctx.trace_id(), 0.5));
        sampled += usize::from(ctx.is_sampled());
        span.end(200, None);
    }
    assert!((40..160).contains(&sampled), "{sampled}");
    assert_eq!(exporter.spans().len(), sampled);
}

#[test]
fn a_client_traceparent_is_continued_with_its_flag_redecided() {
    let trace = trace_id_with(0x00ff_ffff_ffff_ffff);
    let client_span = SpanId::from_hex(CLIENT_SPAN).unwrap();

    // The client says unsampled; the gateway records it.
    let (edge, exporter) = tracer(1.0);
    let tp = traceparent(trace, "00");
    let span = start(
        &edge,
        &request(
            "GET",
            "/users/1",
            &[("traceparent", &tp), ("tracestate", "vendor=abc,other=1")],
        ),
        peer(),
        SystemTime::now(),
        Some(users()),
    );
    let ctx = span.span_context().clone();
    assert_eq!(ctx.trace_id(), trace);
    assert_ne!(ctx.span_id(), client_span);
    assert_eq!(ctx.trace_flags(), TraceFlags::SAMPLED);
    assert_eq!(ctx.trace_state().header(), "vendor=abc,other=1");
    assert_eq!(
        span.traceparent(),
        format!("00-{trace}-{}-01", ctx.span_id())
    );
    span.end(200, None);
    let spans = exporter.spans();
    assert_eq!(parent_id(&spans[0]), Some(client_span));
    assert_eq!(trace_id(&spans[0]), trace);

    // The client says sampled; the gateway does not record it.
    let (edge, exporter) = tracer(0.0);
    let tp = traceparent(trace, "01");
    let span = start(
        &edge,
        &request("GET", "/users/1", &[("traceparent", &tp)]),
        peer(),
        SystemTime::now(),
        None,
    );
    assert_eq!(span.span_context().trace_id(), trace);
    assert!(!span.span_context().is_sampled());
    span.end(200, None);
    assert!(exporter.items().is_empty());
}

#[test]
fn an_invalid_traceparent_starts_a_new_trace() {
    let (edge, _) = tracer(1.0);
    let zero = format!("00-{}-{CLIENT_SPAN}-01", TraceId::INVALID);
    for tp in ["garbage", zero.as_str()] {
        let span = start(
            &edge,
            &request("GET", "/", &[("traceparent", tp)]),
            peer(),
            SystemTime::now(),
            None,
        );
        assert!(span.span_context().is_valid(), "{tp}");
        assert_ne!(span.span_context().trace_id(), TraceId::INVALID);
    }
}

#[test]
fn a_rejected_request_has_its_error_type_and_no_route() {
    let (edge, exporter) = tracer(1.0);
    let mut span = start(
        &edge,
        &request("GET", "/nope", &[]),
        peer(),
        SystemTime::now(),
        None,
    );
    span.reject(route_miss(RouteMiss::UnknownPath));
    span.end(404, None);
    let spans = exporter.spans();
    let s = &spans[0];
    assert_eq!(s.name, "GET");
    assert_eq!(str_attr(s, attr::HTTP_ROUTE), None);
    assert_eq!(exporter.service_of(s).as_deref(), Some("api"));
    assert_eq!(str_attr(s, attr::ERROR_TYPE), Some("route_not_found"));
    assert_eq!(i64_attr(s, attr::HTTP_RESPONSE_STATUS_CODE), Some(404));
    // A 4xx is the client's: not an error of the span.
    assert_eq!(s.status.as_ref().map_or(0, |st| st.code), 0);
}

#[test]
fn a_cors_rejection_has_its_error_type() {
    let (edge, exporter) = tracer(1.0);
    let mut span = start(
        &edge,
        &request(
            "OPTIONS",
            "/users/1",
            &[("origin", "https://evil.example.com")],
        ),
        peer(),
        SystemTime::now(),
        None,
    );
    span.reject(rejection::CORS_REJECTED);
    span.end(200, None);
    let s = &exporter.spans()[0];
    assert_eq!(s.name, "OPTIONS");
    assert_eq!(str_attr(s, attr::ERROR_TYPE), Some("cors_rejected"));
    assert_eq!(i64_attr(s, attr::HTTP_RESPONSE_STATUS_CODE), Some(200));
}

#[test]
fn an_upstream_failure_is_an_error_with_its_type() {
    let (edge, exporter) = tracer(1.0);
    let span = start(
        &edge,
        &request("GET", "/users/1", &[]),
        peer(),
        SystemTime::now(),
        Some(users()),
    );
    let refused = pingora::Error::explain(ErrorType::ConnectRefused, "nothing listens").into_up();
    span.end(502, Some(&refused));
    let s = &exporter.spans()[0];
    assert_eq!(str_attr(s, attr::ERROR_TYPE), Some("ConnectRefused"));
    assert_eq!(i64_attr(s, attr::HTTP_RESPONSE_STATUS_CODE), Some(502));
    let status = s.status.as_ref().unwrap();
    assert_eq!(status.code, 2, "{status:?}");
}

#[test]
fn a_5xx_from_the_service_is_an_error_typed_by_its_status() {
    let (edge, exporter) = tracer(1.0);
    let span = start(
        &edge,
        &request("GET", "/users/1", &[]),
        peer(),
        SystemTime::now(),
        Some(users()),
    );
    span.end(504, None);
    let s = &exporter.spans()[0];
    assert_eq!(str_attr(s, attr::ERROR_TYPE), Some("504"));
    assert_eq!(s.status.as_ref().unwrap().code, 2);
}

#[test]
fn a_span_is_recorded_under_its_gateways_resource() {
    let (edge, recorded) = tracer(1.0);
    for (path, matched) in [("/users/1", Some(users())), ("/nope", None)] {
        start(
            &edge,
            &request("GET", path, &[]),
            peer(),
            SystemTime::now(),
            matched,
        )
        .end(200, None);
    }
    // Through no gateway known by name.
    edge.start(
        &request("GET", "/elsewhere", &[]),
        peer(),
        SystemTime::now(),
        None,
        None,
        None,
        Capture::Exchange,
        None,
    )
    .end(404, None);
    let services: Vec<_> = recorded
        .spans()
        .iter()
        .map(|s| (s.name.clone(), recorded.service_of(s).unwrap()))
        .collect();
    for want in [
        ("GET /users/{id}", "api"),
        ("GET", "api"),
        ("GET", "encore-gateway"),
    ] {
        let want = (want.0.into(), want.1.into());
        assert!(services.contains(&want), "{want:?} in {services:?}");
    }
    assert!(
        recorded
            .spans()
            .iter()
            .all(|span| recorded.scope_of(span) == RUNTIME)
    );
    // The gateway's name is on its spans, not on the one no gateway served.
    let gateways: Vec<_> = recorded
        .spans()
        .iter()
        .map(|s| {
            let gateway = str_attr(s, attr::ENCORE_GATEWAY_NAME).map(str::to_string);
            (s.name.clone(), gateway)
        })
        .collect();
    for want in [
        ("GET /users/{id}", Some("api")),
        ("GET", Some("api")),
        ("GET", None),
    ] {
        let want = (want.0.to_string(), want.1.map(str::to_string));
        assert!(gateways.contains(&want), "{want:?} in {gateways:?}");
    }
}

#[test]
fn gateway_resources_include_otel_attributes_without_overriding_runtime_identity() {
    use std::process::Command;
    use std::sync::{Arc, Mutex};

    use encore_telemetry::testing::{collect, find_metric, histogram_points};

    const CHILD: &str = "ENCORE_TEST_GATEWAY_RESOURCE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "edge::tests::gateway_resources_include_otel_attributes_without_overriding_runtime_identity",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env(
                "OTEL_RESOURCE_ATTRIBUTES",
                "gcp.project_id=project-1,cloud.provider=gcp,cloud.region=europe-west1,custom.attribute=retained,service.name=spoofed,service.namespace=spoofed,service.version=spoofed,service.instance.id=spoofed,deployment.environment.name=spoofed,encore.env.type=spoofed,encore.deploy.id=spoofed",
            )
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "stdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }

    let traces = Arc::new(Mutex::new(Vec::new()));
    let metrics = Arc::new(Mutex::new(Vec::new()));
    let trace_into = Arc::clone(&traces);
    let metric_into = Arc::clone(&metrics);
    let edge = EdgeTracer::new(
        ResourceConfig {
            app_slug: "shop".into(),
            service_version: "revision-1".into(),
            instance_id: "instance-1".into(),
            env_name: "production".into(),
            env_type: "production".into(),
            deploy_id: "deploy-1".into(),
            ..Default::default()
        },
        move |resource| {
            let (pipeline, exporter) = Pipeline::for_test_with_resource(resource.clone(), 1.0);
            trace_into.lock().unwrap().push((resource, exporter));
            pipeline
        },
    )
    .with_meters(move |resource| {
        let provider = MeterProvider::new();
        metric_into
            .lock()
            .unwrap()
            .push((resource, provider.clone()));
        provider
    });
    for gateway in [Some("api"), None] {
        edge.start(
            &request("GET", "/users/1", &[]),
            peer(),
            SystemTime::now(),
            Some("/users/{id}"),
            gateway,
            Some("users"),
            Capture::Exchange,
            None,
        )
        .end(200, None);
    }

    let traces = traces.lock().unwrap();
    let metrics = metrics.lock().unwrap();
    assert_eq!(traces.len(), 2);
    assert_eq!(metrics.len(), 2);
    for (resource, exporter) in traces.iter() {
        assert_eq!(exporter.spans().len(), 1);
        let service = resource.get(attr::SERVICE_NAME).unwrap().as_str();
        assert!(["api", "encore-gateway"].contains(&service.as_ref()));
    }
    for (_, provider) in metrics.iter() {
        let scopes = collect(provider);
        let (_, duration) = find_metric(&scopes, metric::HTTP_SERVER_REQUEST_DURATION);
        assert_eq!(histogram_points(duration)[0].value.count, 1);
    }
    for resource in traces
        .iter()
        .map(|(r, _)| r)
        .chain(metrics.iter().map(|(r, _)| r))
    {
        for (key, want) in [
            ("gcp.project_id", "project-1"),
            ("cloud.provider", "gcp"),
            ("cloud.region", "europe-west1"),
            ("custom.attribute", "retained"),
            (attr::SERVICE_NAMESPACE, "shop"),
            (attr::SERVICE_VERSION, "revision-1"),
            (attr::SERVICE_INSTANCE_ID, "instance-1"),
            (attr::DEPLOYMENT_ENVIRONMENT_NAME, "production"),
            (attr::ENCORE_ENV_TYPE, "production"),
            (attr::ENCORE_DEPLOY_ID, "deploy-1"),
        ] {
            assert_eq!(
                resource.get(key).map(|v| v.as_str()).as_deref(),
                Some(want),
                "{key}"
            );
        }
        let service = resource.get(attr::SERVICE_NAME).unwrap().as_str();
        assert!(["api", "encore-gateway"].contains(&service.as_ref()));
    }
}

#[test]
fn an_unknown_method_is_other_and_the_span_named_http() {
    let (edge, exporter) = tracer(1.0);
    let span = start(
        &edge,
        &request("PURGE", "/users/1", &[]),
        peer(),
        SystemTime::now(),
        Some(users()),
    );
    span.end(200, None);
    let s = &exporter.spans()[0];
    assert_eq!(s.name, "HTTP /users/{id}");
    assert_eq!(str_attr(s, attr::HTTP_REQUEST_METHOD), Some("_OTHER"));
}

#[test]
fn the_client_address_is_the_first_forwarded_for() {
    let (edge, exporter) = tracer(1.0);
    let span = start(
        &edge,
        &request(
            "GET",
            "/users/1",
            &[
                ("x-forwarded-for", "203.0.113.9, 10.0.0.1"),
                ("host", "[::1]:4000"),
            ],
        ),
        peer(),
        SystemTime::now(),
        None,
    );
    span.end(200, None);
    let s = &exporter.spans()[0];
    assert_eq!(str_attr(s, attr::CLIENT_ADDRESS), Some("203.0.113.9"));
    assert_eq!(str_attr(s, attr::SERVER_ADDRESS), Some("::1"));
    assert_eq!(str_attr(s, attr::URL_SCHEME), Some("http"));
}

#[test]
fn the_server_address_is_the_first_forwarded_host() {
    let (edge, exporter) = tracer(1.0);
    let span = start(
        &edge,
        &request(
            "GET",
            "/users/1",
            &[
                ("x-forwarded-host", "API.example.com:443, proxy.internal"),
                ("host", "app-abc123.a.run.app"),
            ],
        ),
        peer(),
        SystemTime::now(),
        None,
    );
    span.end(200, None);
    let s = &exporter.spans()[0];
    assert_eq!(str_attr(s, attr::SERVER_ADDRESS), Some("api.example.com"));
}

#[test]
fn log_lines_in_the_edge_context_carry_its_ids() {
    let (edge, _) = tracer(0.0);
    let span = start(
        &edge,
        &request("GET", "/users/1", &[]),
        peer(),
        SystemTime::now(),
        None,
    );
    let ctx = span.span_context().clone();
    let seen = in_context(Some(span.context()), logs::current_trace_context).unwrap();
    assert_eq!(seen.trace_id, ctx.trace_id());
    assert_eq!(seen.span_id, ctx.span_id());
    assert_eq!(seen.trace_flags, Some(TraceFlags::NOT_SAMPLED));
    assert_eq!(in_context(None, logs::current_trace_context), None);
}

#[test]
fn the_config_comes_from_the_runtime_configs_telemetry() {
    let cfg = pb::RuntimeConfig {
        environment: Some(pb::Environment {
            app_id: "app-1".into(),
            app_slug: "shop".into(),
            env_name: "prod".into(),
            env_type: pb::environment::Type::Production as i32,
            ..Default::default()
        }),
        deployment: Some(pb::Deployment {
            deploy_id: "deploy-1".into(),
            hosted_services: vec![pb::HostedService {
                name: "billing".into(),
                routes: vec![charge()],
                ..Default::default()
            }],
            observability: Some(pb::Observability {
                tracing: {
                    let head = encore_runtimecfg::sampling::Head {
                        ratio: Some(0.25),
                        rules: vec![rule(0.0, endpoint_scope("users", "Get"))],
                    };
                    let mut providers = (vec![traces()])
                        .into_iter()
                        .map(encore_runtimecfg::pb::TracingProvider::from)
                        .collect::<Vec<_>>();
                    if providers.is_empty() {
                        providers.push(Default::default());
                    }
                    for provider in &mut providers {
                        provider.sampling_config = head.to_rules();
                    }
                    providers
                },
                logs: Vec::new(),
                metrics: metrics(),

                telemetry: Some(pb::Telemetry {
                    redacted_headers: vec!["X-Api-Key".into()],

                    capture_cache_keys: false,

                    check_propagation: true,

                    record_credentials: false,
                }),
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let config = EdgeConfig::from_runtime_config(&cfg);
    assert_eq!(config.redacted_headers, ["X-Api-Key"]);
    assert_eq!(config.traces.len(), 1);
    assert_eq!(
        encore_runtimecfg::observability::OtlpConfig::otlp_destination(&config.traces[0]),
        traces()
    );
    assert_eq!(config.metrics, metrics());
    assert_eq!(
        config.routes.route("billing", "POST", "/charge").as_deref(),
        Some("/charge")
    );
    assert_eq!(config.head.default_ratio(), 0.25);
    assert_eq!(
        config.head.ratio(TraceRoot::Endpoint {
            service: "users",
            endpoint: Some("Get")
        }),
        0.0
    );
    assert!(config.check_propagation);
    assert_eq!(config.credentials, Credentials::Redacted, "deployed");
    // Each span's own service.
    assert_eq!(config.resource.service_name, "");
    assert_eq!(config.resource.app_slug, "shop");
    assert_eq!(config.resource.env_type, "production");
    assert_eq!(config.resource.deploy_id, "deploy-1");

    // Nothing configured: every trace recorded, nowhere to send it.
    let config = EdgeConfig::from_runtime_config(&pb::RuntimeConfig::default());
    assert!(config.traces.is_empty());
    assert!(config.metrics.is_empty());
    assert_eq!(config.head.default_ratio(), 1.0);
    assert!(!config.check_propagation);
    assert_eq!(config.credentials, Credentials::Redacted);

    // A runtime config records credentials when it says so, not by its
    // cloud: the daemon's does, for replaying requests.
    let config = EdgeConfig::from_runtime_config(&pb::RuntimeConfig {
        environment: Some(pb::Environment {
            cloud: pb::environment::Cloud::Local as i32,
            ..Default::default()
        }),
        ..Default::default()
    });
    assert_eq!(config.credentials, Credentials::Redacted);
    let config = EdgeConfig::from_runtime_config(&pb::RuntimeConfig {
        deployment: Some(pb::Deployment {
            observability: Some(pb::Observability {
                telemetry: Some(pb::Telemetry {
                    record_credentials: true,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    });
    assert_eq!(config.credentials, Credentials::Recorded);
}

/// The route billing declares, nothing in its bodies to redact.
fn charge() -> pb::hosted_service::Route {
    pb::hosted_service::Route {
        path: "/charge".into(),
        methods: vec!["POST".into()],
        endpoint: Some(pb::Endpoint {
            name: "Charge".into(),
            handler: String::new(),
            body_limit: None,
            recording: Some(Recording::Redaction(pb::Redaction::default())),
            ..Default::default()
        }),
    }
}

/// `route` of a Sensitive Endpoint.
fn sensitive(route: pb::hosted_service::Route) -> pb::hosted_service::Route {
    let mut route = route;
    if let Some(endpoint) = &mut route.endpoint {
        endpoint.recording = Some(Recording::Sensitive(pb::Sensitive {}));
    }
    route
}

fn metrics() -> Vec<pb::MetricsProvider> {
    vec![pb::MetricsProvider {
        ..encore_runtimecfg::pb::MetricsProvider::from(traces())
    }]
}

#[test]
fn invalid_head_sampling_rules_are_skipped() {
    let cfg = |head: encore_runtimecfg::sampling::Head| pb::RuntimeConfig {
        deployment: Some(pb::Deployment {
            observability: Some(pb::Observability {
                tracing: {
                    let mut providers = Vec::<encore_runtimecfg::pb::TracingProvider>::new();
                    if providers.is_empty() {
                        providers.push(Default::default());
                    }
                    for provider in &mut providers {
                        provider.sampling_config = head.to_rules();
                    }
                    providers
                },

                telemetry: Some(pb::Telemetry {
                    ..Default::default()
                }),

                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let head = EdgeConfig::from_runtime_config(&cfg(encore_runtimecfg::sampling::Head {
        ratio: Some(0.25),
        rules: vec![
            rule(0.0, endpoint_scope("users", "Get")),
            rule(0.5, endpoint_scope("users", "Get")),
            encore_runtimecfg::sampling::SamplingRule {
                rate: 0.5,

                scope: None,
            },
            rule(0.75, service_scope("orders")),
        ],
    }))
    .head;
    assert_eq!(head.default_ratio(), 0.25);
    let ratio = |service, endpoint| {
        head.ratio(TraceRoot::Endpoint {
            service,
            endpoint: Some(endpoint),
        })
    };
    assert_eq!(
        ratio("users", "Get"),
        0.0,
        "the first of a duplicate applies"
    );
    assert_eq!(ratio("orders", "List"), 0.75);

    // An invalid default: every trace recorded.
    let head = EdgeConfig::from_runtime_config(&cfg(encore_runtimecfg::sampling::Head {
        ratio: Some(2.0),
        rules: vec![rule(0.75, service_scope("orders"))],
    }))
    .head;
    assert_eq!(head, HeadSampler::new(1.0));
}

fn rule(
    ratio: f64,
    scope: encore_runtimecfg::sampling::sampling_rule::Scope,
) -> encore_runtimecfg::sampling::SamplingRule {
    encore_runtimecfg::sampling::SamplingRule {
        rate: ratio,

        scope: Some(scope),
    }
}

fn endpoint_scope(
    service: &str,
    endpoint: &str,
) -> encore_runtimecfg::sampling::sampling_rule::Scope {
    use encore_runtimecfg::sampling::sampling_rule::{Endpoint, Scope};
    Scope::Endpoint(Endpoint {
        service: service.into(),
        endpoint: endpoint.into(),
    })
}

fn service_scope(service: &str) -> encore_runtimecfg::sampling::sampling_rule::Scope {
    encore_runtimecfg::sampling::sampling_rule::Scope::Service(service.into())
}

/// A sampler at `ratio` with `rules`.
fn sampler(ratio: f64, rules: Vec<encore_runtimecfg::sampling::SamplingRule>) -> HeadSampler {
    HeadSampler::from_proto(
        &encore_runtimecfg::sampling::Head {
            ratio: Some(ratio),
            rules,
        },
        |err| panic!("{err}"),
    )
    .unwrap()
}

mod rules {
    use super::*;

    fn list() -> Matched<'static> {
        Matched {
            service: "users",
            route: "/users",
        }
    }

    /// Whether `edge` samples a request routed to `matched`, with the client
    /// trace `client` if any.
    fn sampled(edge: &EdgeTracer, matched: Option<Matched<'_>>, client: Option<TraceId>) -> bool {
        let tp = client.map(|t| traceparent(t, "01"));
        let headers: Vec<(&str, &str)> = tp.iter().map(|tp| ("traceparent", tp.as_str())).collect();
        let span = start(
            edge,
            &request("GET", "/users/1", &headers),
            peer(),
            SystemTime::now(),
            matched,
        );
        let sampled = span.span_context().is_sampled();
        span.end(200, None);
        sampled
    }

    #[test]
    fn public_requests_use_service_rules_without_endpoint_identity() {
        let (edge, recorded) = tracer(sampler(
            1.0,
            vec![
                rule(0.0, service_scope("users")),
                rule(1.0, endpoint_scope("users", "Get")),
            ],
        ));
        for _ in 0..20 {
            assert!(!sampled(&edge, Some(users()), None));
            assert!(!sampled(&edge, Some(list()), None));
            assert!(sampled(&edge, None, None));
        }
        assert_eq!(recorded.spans().len(), 20);
    }

    #[test]
    fn a_client_trace_is_decided_by_the_rule_on_the_keyed_id() {
        let (edge, _) = tracer(sampler(0.0, vec![rule(1.0, service_scope("users"))]));
        for low in [1, 0x00ff_ffff_ffff_ffff] {
            let trace = trace_id_with(low);
            assert!(sampled(&edge, Some(users()), Some(trace)));
            assert!(sampled(&edge, Some(list()), Some(trace)));
        }

        // At one half, ids the plain rule always, or never, samples are not
        // decided on the id itself.
        let (edge, _) = tracer(sampler(0.0, vec![rule(0.5, service_scope("users"))]));
        let ids = |low: u64| {
            (0..64u8).map(move |n| {
                let mut bytes = trace_id_with(low).to_bytes();
                bytes[1] = n;
                TraceId::from_bytes(bytes)
            })
        };
        let kept = ids(0x00ff_ffff_ffff_ffff)
            .filter(|t| sampled(&edge, Some(users()), Some(*t)))
            .count();
        assert!(kept < 64, "chosen to be sampled");
        let kept = ids(1)
            .filter(|t| sampled(&edge, Some(users()), Some(*t)))
            .count();
        assert!(kept > 0, "chosen not to be sampled");
        // Deterministic.
        for t in ids(1) {
            let first = sampled(&edge, Some(users()), Some(t));
            assert_eq!(sampled(&edge, Some(users()), Some(t)), first);
        }
    }

    #[test]
    fn a_new_trace_from_a_call_takes_its_targets_rule() {
        let (edge, _) = tracer(sampler(
            1.0,
            vec![
                rule(0.0, service_scope("billing")),
                rule(1.0, endpoint_scope("billing", "Refund")),
            ],
        ));
        let edge = edge.with_routes(EndpointRoutes::new([("billing", &[][..])]));
        let call = |target: &str, callee: Option<&str>| {
            let headers: Vec<(&str, &str)> = callee
                .map(|c| ("x-encore-meta-callee", c))
                .into_iter()
                .collect();
            let req = request("POST", "/charge", &headers);
            let span = edge.start_call(&req, target, "/charge", peer(), SystemTime::now());
            let ctx = span.span_context().clone();
            assert_eq!(
                ctx.is_sampled(),
                sampling::sampled(
                    ctx.trace_id(),
                    edge.pipeline(target)
                        .head_sampler()
                        .ratio(TraceRoot::Endpoint {
                            service: target,
                            endpoint: callee
                                .and_then(|c| c.split_once('.'))
                                .and_then(|(s, e)| (s == target).then_some(e)),
                        })
                ),
                "on the trace id itself, not keyed"
            );
            ctx.is_sampled()
        };
        for _ in 0..20 {
            assert!(!call("billing", None));
            assert!(!call("billing", Some("billing.Charge")));
            assert!(call("billing", Some("billing.Refund")));
            // A callee of another service names no endpoint of the target.
            assert!(!call("billing", Some("orders.Refund")));
            assert!(call("orders", None));
        }

        // Through the run proxy.
        let req = request("POST", "/charge", &[]);
        let span = encore_runtime_proxy::CallTracer::start(
            &edge,
            &req,
            "billing",
            "/charge",
            peer(),
            SystemTime::now(),
        )
        .unwrap();
        let mut upstream = request("POST", "/charge", &[]);
        span.inject(&mut upstream).unwrap();
        let sent = header_str(&upstream, TRACEPARENT).unwrap();
        assert!(sent.ends_with("-00"), "{sent}");
    }

    #[test]
    fn platform_sampling_does_not_enable_callee_fallback() {
        for service_rule in [false, true] {
            for (rate, sampled) in [(0.0, false), (1.0, true)] {
                let mut rules = vec![rule(1.0 - rate, endpoint_scope("billing", "Refund"))];
                if service_rule {
                    rules.push(rule(rate, service_scope("billing")));
                }
                let (edge, _) =
                    tracer(sampler(if service_rule { 1.0 - rate } else { rate }, rules));
                let edge = edge.with_routes(EndpointRoutes::new([("billing", &[][..])]));
                for parent in [None, Some("malformed")] {
                    let mut headers = vec![("x-encore-meta-callee", "billing.Refund")];
                    if let Some(parent) = parent {
                        headers.push(("traceparent", parent));
                    }
                    let req = request("POST", "/unmatched", &headers);
                    let platform = edge.start_platform(&req, "billing", peer(), SystemTime::now());
                    let service =
                        edge.start_call(&req, "billing", "/unmatched", peer(), SystemTime::now());
                    assert_eq!(platform.span_context().is_sampled(), sampled);
                    assert_eq!(service.span_context().is_sampled(), !sampled);
                }
            }
        }
    }

    #[test]
    fn a_call_continuing_a_trace_ignores_the_rules() {
        let (edge, _) = tracer(sampler(0.0, vec![rule(0.0, service_scope("billing"))]));
        let tp = traceparent(trace_id_with(1), "01");
        let req = request("POST", "/charge", &[("traceparent", &tp)]);
        let span = edge.start_call(&req, "billing", "/charge", peer(), SystemTime::now());
        assert!(span.span_context().is_sampled());
    }
}

#[test]
fn a_force_header_does_not_override_trusted_service_sampling() {
    for (ratio, local) in [(0.0, false), (1.0, true)] {
        for (parent_flags, expected) in [(None, local), (Some("00"), false), (Some("01"), true)] {
            let (edge, _) = tracer(ratio);
            let parent = parent_flags.map(|flags| traceparent(trace_id_with(1), flags));
            let mut headers = vec![("x-encore-force-trace-sample", "true")];
            if let Some(parent) = &parent {
                headers.push(("traceparent", parent));
            }
            let req = request("POST", "/charge", &headers);
            let span = edge.start_call(&req, "billing", "/charge", peer(), SystemTime::now());
            assert_eq!(span.span_context().is_sampled(), expected);
        }
    }
}

fn traces() -> pb::TelemetryDestination {
    use pb::OtlpGrpc;
    use pb::telemetry_destination::Kind;
    pb::TelemetryDestination {
        rid: "traces".into(),
        kind: Some(Kind::OtlpGrpc(OtlpGrpc {
            auth: None,
            endpoint: "http://otel:4317".into(),
            ..Default::default()
        })),
    }
}

#[tokio::test]
async fn without_a_destination_trace_context_is_decided_and_propagates() {
    for (ratio, flags) in [(0.0, "00"), (1.0, "01")] {
        let edge = EdgeConfig {
            traces: Vec::new(),
            metrics: Vec::new(),
            routes: EndpointRoutes::default(),
            head: ratio.into(),
            resource: ResourceConfig::default(),
            credentials: Credentials::Redacted,
            redacted_headers: Vec::new(),
            check_propagation: false,
        }
        .start(&tokio::runtime::Handle::current());
        let span = start(
            &edge,
            &request("GET", "/users/1", &[]),
            peer(),
            SystemTime::now(),
            Some(users()),
        );
        let ctx = span.span_context().clone();
        assert!(ctx.is_valid());
        assert_eq!(
            span.traceparent(),
            format!("00-{}-{}-{flags}", ctx.trace_id(), ctx.span_id())
        );
        span.end(200, None);
        edge.shutdown().await;
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_gives_up_on_a_stuck_export() {
    use encore_telemetry::{BatchConfig, Exporter, Item, Limits, Resource};

    struct Stuck;

    #[async_trait::async_trait]
    impl Exporter for Stuck {
        fn export(&self, _: &Resource, _: Vec<Item>) {}

        async fn flush(&self) {
            std::future::pending::<()>().await
        }
    }

    let edge = EdgeTracer::new(ResourceConfig::default(), |resource| {
        Pipeline::start(
            resource,
            Arc::new(Stuck),
            &tokio::runtime::Handle::current(),
            Limits::default(),
            1.0,
            BatchConfig::default(),
            BatchConfig::default(),
        )
    });
    let span = start(
        &edge,
        &request("GET", "/", &[]),
        peer(),
        SystemTime::now(),
        None,
    );
    span.end(200, None);
    tokio::time::timeout(FLUSH_BUDGET * 2, edge.shutdown())
        .await
        .expect("shutdown is bounded by the flush budget");
}

fn call(edge: &EdgeTracer, req: &RequestHeader) -> EdgeSpan {
    edge.start_call(req, "billing", "/charge", peer(), SystemTime::now())
}

#[test]
fn a_call_continues_its_callers_trace_with_the_callers_flag() {
    for (ratio, flags) in [(0.0, "01"), (1.0, "00")] {
        let (edge, exporter) = tracer(ratio);
        let trace = trace_id_with(1);
        let req = request(
            "POST",
            "/billing/charge",
            &[
                ("traceparent", &traceparent(trace, flags)),
                ("tracestate", "vendor=abc"),
            ],
        );
        let span = call(&edge, &req);
        let ctx = span.span_context().clone();
        assert_eq!(ctx.trace_id(), trace);
        assert_eq!(ctx.is_sampled(), flags == "01", "ratio {ratio}");
        assert_eq!(span.tracestate().as_deref(), Some("vendor=abc"));
        span.end(200, None);

        let spans = exporter.spans();
        if flags == "00" {
            assert!(exporter.items().is_empty());
            continue;
        }
        let span = &spans[0];
        assert_eq!(span.name, "POST");
        assert_eq!(parent_id(span), SpanId::from_hex(CLIENT_SPAN).ok());
        assert_eq!(str_attr(span, "url.path"), Some("/billing/charge"));
        assert_eq!(str_attr(span, "http.route"), None);
        assert_eq!(exporter.service_of(span).as_deref(), Some("billing"));
    }
}

/// A request from outside the app that the hop hands a service itself — at
/// the run proxy's app port — continues the client's trace with its flag
/// decided here, as an entry gateway's: under the service, as a call's.
#[test]
fn an_entry_continues_its_clients_trace_with_its_flag_redecided() {
    for (ratio, flags) in [(0.0, "01"), (1.0, "00")] {
        let (edge, exporter) = tracer(ratio);
        let trace = trace_id_with(0x00ff_ffff_ffff_ffff);
        let req = request(
            "POST",
            "/billing/charge",
            &[
                ("traceparent", &traceparent(trace, flags)),
                ("tracestate", "vendor=abc"),
            ],
        );
        let span = edge.start_entry(&req, "billing", "/charge", peer(), SystemTime::now());
        let ctx = span.span_context().clone();
        assert_eq!(ctx.trace_id(), trace);
        assert_eq!(ctx.is_sampled(), ratio == 1.0, "ratio {ratio}");
        assert_eq!(span.tracestate().as_deref(), Some("vendor=abc"));
        span.end(200, None);

        let spans = exporter.spans();
        if ratio == 0.0 {
            assert!(exporter.items().is_empty());
            continue;
        }
        let span = &spans[0];
        assert_eq!(span.name, "POST");
        assert_eq!(parent_id(span), SpanId::from_hex(CLIENT_SPAN).ok());
        assert_eq!(exporter.service_of(span).as_deref(), Some("billing"));
        assert_eq!(exporter.scope_of(span), RUNTIME);
        assert_eq!(str_attr(span, "encore.span.role"), None);
    }
}

/// Under test, a request made for a test carries the test's id in a
/// Request Context field of Encore's own, and every span the hop records of
/// it has the id: the request's, and that of each attempt to send it on.
/// Anywhere else the header is a client's claim, and nothing is made of it.
#[test]
fn under_test_a_request_made_for_a_test_has_the_test_s_id_on_its_spans() {
    let field = encore_reqauth::reqctx::encode(b"\"4f2a91c03b7d5e68\"");
    let req = request(
        "POST",
        "/billing/charge",
        &[("x-encore-meta-ctx-encore-test", &field)],
    );
    let ids = |edge: &EdgeTracer, exporter: &testing::Recorded| -> Vec<Option<String>> {
        use encore_runtime_proxy::CallSpan as _;
        let from = SystemTime::now();
        let mut span = edge.start_call(&req, "billing", "/charge", peer(), from);
        // Held while its service started, then sent on.
        span.held(from, from + Duration::from_millis(5), None);
        span.start_upstream(
            "POST",
            Some("billing"),
            true,
            false,
            "127.0.0.1:4000",
            "/charge",
        );
        span.end_upstream(None);
        span.end(200, None);
        exporter
            .spans()
            .iter()
            .map(|span| str_attr(span, "encore.test.id").map(str::to_string))
            .collect()
    };

    let under_test = encore_telemetry::ResourceConfig {
        env_type: encore_telemetry::semconv::value::encore_env_type::TEST.to_string(),
        ..Default::default()
    };
    let (edge, exporter) = testing::tracer_of(under_test, 1.0);
    assert!(edge.under_test());
    assert_eq!(edge.test_field(&req), Some(field.as_str()));
    let id = Some("4f2a91c03b7d5e68".to_string());
    assert_eq!(ids(&edge, &exporter), [id.clone(), id.clone(), id]);

    let (edge, exporter) = tracer(1.0);
    assert!(!edge.under_test());
    assert_eq!(edge.test_field(&req), None);
    assert_eq!(ids(&edge, &exporter), [None, None, None]);
}

#[test]
fn a_hold_for_a_service_to_start_is_a_span_under_the_request() {
    use encore_runtime_proxy::CallSpan as _;
    let (edge, exporter) = tracer(0.0);
    let from = SystemTime::now();
    let to = from + Duration::from_millis(1500);
    let req = request(
        "POST",
        "/billing/charge",
        &[("traceparent", &traceparent(trace_id_with(1), "01"))],
    );
    let span = edge.start_call(&req, "billing", "/charge", peer(), from);
    span.held(from, to, None);
    let parent = span.span_context().span_id();
    span.end(200, None);

    let held = exporter
        .spans()
        .into_iter()
        .find(|s| s.name == "encore.service.start")
        .expect("a hold");
    assert_eq!(parent_id(&held), Some(parent));
    assert_eq!(exporter.scope_of(&held), RUNTIME);
    assert_eq!(exporter.service_of(&held).as_deref(), Some("billing"));
    assert_eq!(
        held.end_time_unix_nano - held.start_time_unix_nano,
        1_500_000_000
    );
}

#[test]
fn a_hold_for_a_service_that_did_not_start_is_an_error() {
    use encore_runtime_proxy::{CallSpan as _, ResolveError};
    let (edge, exporter) = tracer(1.0);
    let from = SystemTime::now();
    let to = from + Duration::from_millis(10);
    let req = request("GET", "/users/1", &[]);
    let span = edge.start_call(&req, "users", "/1", peer(), from);
    let timeout = ResolveError::Timeout("users".into());
    span.held(from, to, Some(&timeout));
    span.end(502, None);

    let held = exporter
        .spans()
        .into_iter()
        .find(|s| s.name == "encore.service.start")
        .expect("a hold");
    assert_eq!(str_attr(&held, "error.type"), Some("timeout"));
    let status = held.status.expect("a status");
    assert_eq!(
        status.code,
        encore_telemetry::otlp::trace::v1::status::StatusCode::Error as i32
    );
    assert_eq!(status.message, timeout.to_string());
}

#[test]
fn a_call_without_a_trace_starts_one_at_the_ratio_by_the_plain_rule() {
    for (ratio, want) in [(0.0, false), (1.0, true)] {
        let (edge, _) = tracer(ratio);
        let span = call(
            &edge,
            &request("GET", "/x", &[("tracestate", "vendor=abc")]),
        );
        let ctx = span.span_context();
        assert_eq!(ctx.is_sampled(), want);
        assert_eq!(
            ctx.is_sampled(),
            sampling::sampled(ctx.trace_id(), ratio),
            "on the trace id itself, not keyed"
        );
        assert_eq!(span.tracestate(), None);
    }
}

#[test]
fn a_calls_span_injects_its_context_and_logs_in_it() {
    let (edge, _) = tracer(1.0);
    let req = request(
        "GET",
        "/x",
        &[("traceparent", &traceparent(trace_id_with(9), "01"))],
    );
    let span = encore_runtime_proxy::CallTracer::start(
        &edge,
        &req,
        "users",
        "/x",
        peer(),
        SystemTime::now(),
    )
    .unwrap();
    let mut upstream = request("GET", "/x", &[("tracestate", "stale=1")]);
    span.inject(&mut upstream).unwrap();
    let sent = header_str(&upstream, TRACEPARENT).unwrap().to_string();
    let ctx = SpanContext::parse_traceparent(&sent, None).unwrap();
    assert_eq!(ctx.trace_id(), trace_id_with(9));
    assert_eq!(span.trace_id(), trace_id_with(9).to_string());
    assert_eq!(header_str(&upstream, TRACESTATE), None);

    let mut seen = None;
    span.in_scope(&mut || seen = logs::current_trace_context());
    let seen = seen.unwrap();
    assert_eq!(seen.span_id, ctx.span_id());
}

mod capture {
    use encore_telemetry::otlp::common::v1::any_value::Value;
    use encore_telemetry::otlp::logs::v1::LogRecord;
    use encore_telemetry::otlp::trace::v1::Span;
    use encore_telemetry::semconv::{event, value::encore_payload_kind};
    use pingora::http::ResponseHeader;

    use super::*;
    use pb::redaction_rules::Rules;
    use pb::{
        FieldPath, FieldPathElement, FieldType, JsonRules, ProtobufRules, Redaction, RedactionRules,
    };

    /// The route at `path` of the endpoint `endpoint`, its requests recorded
    /// as `recording` says.
    fn route(
        path: &str,
        endpoint: &str,
        recording: Option<Recording>,
    ) -> pb::hosted_service::Route {
        pb::hosted_service::Route {
            path: path.into(),
            methods: Vec::new(),
            endpoint: Some(pb::Endpoint {
                name: endpoint.into(),
                handler: String::new(),
                body_limit: None,
                recording,
                ..Default::default()
            }),
        }
    }

    /// Nothing to redact: bodies recorded as sent, whatever their format.
    fn as_sent() -> Option<Recording> {
        Some(Recording::Redaction(Redaction::default()))
    }

    /// A passthrough's: no recording, bodies not recorded.
    fn passthrough() -> Option<Recording> {
        None
    }

    /// A gRPC method whose request holds a Sensitive Value in field 1,
    /// `secret` in proto JSON, and its response too unless `request_only`,
    /// which is then recorded as sent.
    fn protected(request_only: bool) -> Option<Recording> {
        let rules = || {
            vec![
                RedactionRules {
                    rules: Some(Rules::Protobuf(ProtobufRules {
                        paths: vec![FieldPath {
                            elements: vec![FieldPathElement {
                                field_number: 1,
                                field_type: FieldType::String.into(),
                                value_type: None,
                            }],
                        }],
                    })),
                },
                RedactionRules {
                    rules: Some(Rules::Json(JsonRules {
                        paths: vec![encore_runtimecfg::scrub::fields(&["secret"])],
                    })),
                },
            ]
        };
        let response = if request_only { Vec::new() } else { rules() };
        Some(Recording::Redaction(Redaction {
            request: rules(),
            response,
            ..Default::default()
        }))
    }

    /// A tracer for the endpoints of users and billing.
    fn tracer(ratio: f64) -> (EdgeTracer, Arc<testing::Recorded>) {
        let users = [
            route("/users/{id}", "Get", as_sent()),
            route("/proxy/{*rest}", "Proxy", passthrough()),
            pb::hosted_service::Route {
                path: "/anon/{*rest}".into(),
                ..Default::default()
            },
            sensitive(route("/secret/{id}", "Secret", as_sent())),
            route("/protected", "Protected", protected(false)),
            route("/request-only", "RequestOnly", protected(true)),
            pay(),
            route("/{*rest}", "Any", as_sent()),
        ];
        let billing = [charge()];
        let (edge, recorded) = super::tracer(ratio);
        let routes = EndpointRoutes::new([("users", &users[..]), ("billing", &billing[..])]);
        (edge.with_routes(routes), recorded)
    }

    /// An OpenAPI operation whose JSON bodies hold `card`, a Sensitive
    /// Value, and whose parameters of each kind hold some.
    fn pay() -> pb::hosted_service::Route {
        let json = || {
            vec![RedactionRules {
                rules: Some(Rules::Json(JsonRules {
                    paths: vec![encore_runtimecfg::scrub::fields(&["card"])],
                })),
            }]
        };
        let redaction = Redaction {
            request: json(),
            response: json(),
            request_headers: vec!["x-api-key".into()],
            response_headers: vec!["set-token".into()],
            query: vec!["otp".into(), "filter".into()],
            path_params: vec!["account".into()],
            cookies: vec!["session".into()],
        };
        route(
            "/accounts/{account}/pay",
            "Pay",
            Some(Recording::Redaction(redaction)),
        )
    }

    fn response(status: u16, headers: &[(&str, &str)]) -> ResponseHeader {
        let mut resp = ResponseHeader::build(status, None).unwrap();
        for (name, value) in headers {
            resp.append_header(name.to_string(), *value).unwrap();
        }
        resp
    }

    fn log_attr<'a>(record: &'a LogRecord, key: &str) -> Option<&'a Value> {
        record
            .attributes
            .iter()
            .find(|kv| kv.key == key)
            .and_then(|kv| kv.value.as_ref()?.value.as_ref())
    }

    /// The string array `key` of `span`.
    fn strs(span: &Span, key: &str) -> Option<Vec<String>> {
        let value = span
            .attributes
            .iter()
            .find(|kv| kv.key == key)?
            .value
            .as_ref()?
            .value
            .as_ref()?;
        match value {
            Value::ArrayValue(values) => Some(
                values
                    .values
                    .iter()
                    .map(|v| match &v.value {
                        Some(Value::StringValue(s)) => s.clone(),
                        other => panic!("want a string, got {other:?}"),
                    })
                    .collect(),
            ),
            other => panic!("want a string array at {key}, got {other:?}"),
        }
    }

    fn kind(record: &LogRecord) -> &str {
        match log_attr(record, attr::ENCORE_PAYLOAD_KIND) {
            Some(Value::StringValue(s)) => s,
            other => panic!("want a kind, got {other:?}"),
        }
    }

    fn truncated(record: &LogRecord) -> bool {
        match log_attr(record, attr::ENCORE_PAYLOAD_TRUNCATED) {
            Some(Value::BoolValue(b)) => *b,
            other => panic!("want truncated, got {other:?}"),
        }
    }

    fn body(record: &LogRecord) -> Option<&Value> {
        record.body.as_ref()?.value.as_ref()
    }

    #[test]
    fn bodies_are_payload_events_in_the_span_and_headers_its_attributes() {
        let (edge, recorded) = tracer(1.0);
        let req = request(
            "POST",
            "/users",
            &[
                ("content-type", "application/json"),
                ("content-length", "8"),
                ("x-tag", "a"),
                ("x-tag", "b"),
            ],
        );
        let mut span = start(&edge, &req, peer(), SystemTime::now(), Some(users()));
        let ctx = span.span_context().clone();
        span.request_body(b"{\"id\":");
        span.request_body(b"1}");
        let resp = response(201, &[("content-type", "text/plain")]);
        span.upstream_response(&resp);
        span.response_body(b"ok");
        span.record_exchange(Some(&resp));
        span.end(201, None);

        let logs = recorded.logs();
        let [request, response] = logs.as_slice() else {
            panic!("want two events, got {logs:?}");
        };
        for r in &logs {
            assert_eq!(r.event_name, event::ENCORE_PAYLOAD);
            assert_eq!(r.trace_id, ctx.trace_id().to_bytes());
            assert_eq!(r.span_id, ctx.span_id().to_bytes());
            assert!(!truncated(r));
            let keys: Vec<_> = r.attributes.iter().map(|kv| kv.key.as_str()).collect();
            assert_eq!(
                keys,
                [attr::ENCORE_PAYLOAD_KIND, attr::ENCORE_PAYLOAD_TRUNCATED],
                "no headers, no size"
            );
        }
        assert_eq!(kind(request), encore_payload_kind::REQUEST);
        assert_eq!(
            body(request),
            Some(&Value::StringValue("{\"id\":1}".into()))
        );
        assert_eq!(kind(response), encore_payload_kind::RESPONSE);
        assert_eq!(body(response), Some(&Value::StringValue("ok".into())));

        let spans = recorded.spans();
        let span = &spans[0];
        assert_eq!(
            strs(span, "http.request.header.content-type"),
            Some(vec!["application/json".into()])
        );
        assert_eq!(
            strs(span, "http.request.header.content-length"),
            Some(vec!["8".into()])
        );
        assert_eq!(
            strs(span, "http.request.header.x-tag"),
            Some(vec!["a".into(), "b".into()])
        );
        assert_eq!(
            strs(span, "http.response.header.content-type"),
            Some(vec!["text/plain".into()])
        );
    }

    #[test]
    fn refused_calls_apply_endpoint_redaction_under_the_gateway_resource() {
        for (path, expected, sensitive) in [
            (
                "/accounts/acc-7/pay?otp=123",
                "/accounts/REDACTED/pay",
                false,
            ),
            ("/secret/acc-7", "/secret/{id}", true),
        ] {
            let (edge, recorded) = tracer(1.0);
            let req = request(
                "POST",
                path,
                &[
                    ("x-encore-service", " users "),
                    ("x-api-key", "secret"),
                    ("user-agent", "secret"),
                ],
            );
            let mut span = edge.start_refused(&req, peer(), SystemTime::now());
            span.reject(rejection::UNAUTHENTICATED);
            span.end(401, None);
            let spans = recorded.spans();
            let span = server(&spans);
            assert_eq!(recorded.service_of(span).as_deref(), Some(EDGE_SERVICE));
            assert_eq!(str_attr(span, attr::URL_PATH), Some(expected));
            assert!(!span.name.contains("acc-7"));
            assert_eq!(
                strs(span, "http.request.header.x-api-key"),
                (!sensitive).then(|| vec![REDACTED.to_string()])
            );
            if sensitive {
                assert_eq!(str_attr(span, attr::USER_AGENT_ORIGINAL), None);
                assert_eq!(strs(span, "http.request.header.user-agent"), None);
            }
            assert!(recorded.logs().is_empty());
        }
    }

    #[test]
    fn a_body_past_the_max_size_is_truncated() {
        let (edge, recorded) = tracer(1.0);
        let req = request("POST", "/x", &[]);
        let mut span = start(&edge, &req, peer(), SystemTime::now(), Some(users()));
        span.request_body(&[b'a'; MAX_PAYLOAD_SIZE - 1]);
        span.request_body(b"bc");
        // A character cut at the limit is left out.
        let mut sent = vec![b'a'; MAX_PAYLOAD_SIZE - 1];
        sent.extend_from_slice("é".as_bytes());
        let resp = response(200, &[]);
        span.upstream_response(&resp);
        span.response_body(&sent);
        span.record_exchange(Some(&resp));
        span.end(200, None);

        let logs = recorded.logs();
        let text = |r: &LogRecord| match body(r) {
            Some(Value::StringValue(s)) => s.clone(),
            other => panic!("want text, got {other:?}"),
        };
        assert_eq!(text(&logs[0]), "a".repeat(MAX_PAYLOAD_SIZE - 1) + "b");
        assert!(truncated(&logs[0]));
        assert_eq!(text(&logs[1]), "a".repeat(MAX_PAYLOAD_SIZE - 1));
        assert!(truncated(&logs[1]));
    }

    #[test]
    fn a_binary_body_is_bytes_and_no_body_no_event() {
        let (edge, recorded) = tracer(1.0);
        let req = request("POST", "/x", &[]);
        let mut span = start(&edge, &req, peer(), SystemTime::now(), Some(users()));
        span.request_body(&[0xff, 0x00, 0x01]);
        span.record_exchange(Some(&response(204, &[])));
        span.end(204, None);

        let logs = recorded.logs();
        let [request] = logs.as_slice() else {
            panic!("want the request's event only, got {logs:?}");
        };
        assert_eq!(kind(request), encore_payload_kind::REQUEST);
        assert_eq!(
            body(request),
            Some(&Value::BytesValue(vec![0xff, 0x00, 0x01]))
        );
    }

    #[test]
    fn credentials_are_redacted() {
        let (edge, recorded) = tracer(1.0);
        let req = request(
            "GET",
            "/x",
            &[
                ("authorization", "Bearer secret"),
                ("proxy-authorization", "Basic secret"),
                ("cookie", "session=secret"),
                ("x-encore-meta-svc-auth", "secret"),
                ("x-encore-meta-authdata", "{\"secret\":1}"),
                ("x-encore-meta-ctx-user", "eyJpZCI6MX0"),
                ("x-encore-auth", "signature"),
                ("accept", "*/*"),
            ],
        );
        let mut span = start(&edge, &req, peer(), SystemTime::now(), Some(users()));
        span.record_exchange(Some(&response(200, &[("set-cookie", "a=secret")])));
        span.end(200, None);

        let spans = recorded.spans();
        let span = &spans[0];
        for name in [
            "authorization",
            "proxy-authorization",
            "cookie",
            "x-encore-meta-svc-auth",
            "x-encore-meta-authdata",
            "x-encore-meta-ctx-user",
            "x-encore-auth",
        ] {
            assert_eq!(
                strs(span, &format!("http.request.header.{name}")),
                Some(vec![REDACTED.to_string()]),
                "{name}"
            );
        }
        assert_eq!(
            strs(span, "http.request.header.accept"),
            Some(vec!["*/*".into()])
        );
        assert_eq!(
            strs(span, "http.response.header.set-cookie"),
            Some(vec![REDACTED.to_string()])
        );
    }

    #[test]
    fn configured_headers_are_redacted_too() {
        let (edge, recorded) = tracer(1.0);
        let edge = edge.with_redacted_headers(["X-Api-Key", "x-session", "user-agent"]);
        let req = request(
            "GET",
            "/x",
            &[
                ("x-api-key", "secret"),
                ("user-agent", "secret"),
                ("authorization", "Bearer secret"),
                ("accept", "*/*"),
            ],
        );
        let mut span = start(&edge, &req, peer(), SystemTime::now(), Some(users()));
        span.record_exchange(Some(&response(200, &[("x-session", "secret")])));
        span.end(200, None);

        let spans = recorded.spans();
        let span = &spans[0];
        for key in [
            "http.request.header.x-api-key",
            "http.request.header.user-agent",
            "http.request.header.authorization",
            "http.response.header.x-session",
        ] {
            assert_eq!(strs(span, key), Some(vec![REDACTED.to_string()]), "{key}");
        }
        assert_eq!(str_attr(span, attr::USER_AGENT_ORIGINAL), Some(REDACTED));
        assert_eq!(
            strs(span, "http.request.header.accept"),
            Some(vec!["*/*".into()])
        );
    }

    #[test]
    fn local_credentials_are_recorded_as_sent() {
        let (edge, recorded) = tracer(1.0);
        let edge = edge
            .with_credentials(Credentials::Recorded)
            .with_redacted_headers(["x-api-key"]);
        let req = request(
            "GET",
            "/x",
            &[
                ("authorization", "Bearer secret"),
                ("cookie", "session=secret"),
                ("x-api-key", "secret"),
            ],
        );
        let mut span = start(&edge, &req, peer(), SystemTime::now(), Some(users()));
        span.record_exchange(Some(&response(200, &[("set-cookie", "a=secret")])));
        span.end(200, None);

        let spans = recorded.spans();
        let span = &spans[0];
        assert_eq!(
            strs(span, "http.request.header.authorization"),
            Some(vec!["Bearer secret".into()])
        );
        assert_eq!(
            strs(span, "http.request.header.cookie"),
            Some(vec!["session=secret".into()])
        );
        assert_eq!(
            strs(span, "http.request.header.x-api-key"),
            Some(vec!["secret".into()])
        );
        assert_eq!(
            strs(span, "http.response.header.set-cookie"),
            Some(vec!["a=secret".into()])
        );
    }

    #[test]
    fn an_upgraded_exchange_captures_no_body() {
        let (edge, recorded) = tracer(1.0);
        let req = request(
            "GET",
            "/ws",
            &[("connection", "upgrade"), ("upgrade", "websocket")],
        );
        let mut span = start(&edge, &req, peer(), SystemTime::now(), Some(users()));
        span.request_body(b"frame");
        span.response_body(b"frame");
        span.record_exchange(Some(&response(101, &[("upgrade", "websocket")])));
        span.end(101, None);

        assert!(recorded.logs().is_empty());
        assert_eq!(
            strs(&recorded.spans()[0], "http.response.header.upgrade"),
            Some(vec!["websocket".into()])
        );
    }

    #[test]
    fn a_retry_captures_the_resent_body_once() {
        let (edge, recorded) = tracer(1.0);
        let req = request("POST", "/x", &[]);
        let mut span = start(&edge, &req, peer(), SystemTime::now(), Some(users()));
        span.start_upstream("POST", Some("users"), true, false, "127.0.0.1:4000", "/x");
        span.request_body(b"hello");
        span.start_upstream("POST", Some("users"), true, false, "127.0.0.1:4000", "/x");
        span.request_body(b"hello");
        span.record_exchange(Some(&response(200, &[])));
        span.end(200, None);

        let logs = recorded.logs();
        assert_eq!(kind(&logs[0]), encore_payload_kind::REQUEST);
        assert_eq!(body(&logs[0]), Some(&Value::StringValue("hello".into())));
    }

    #[test]
    fn without_a_response_there_is_no_response_event() {
        let (edge, recorded) = tracer(1.0);
        let req = request("POST", "/x", &[]);
        let mut span = start(&edge, &req, peer(), SystemTime::now(), Some(users()));
        span.request_body(b"in");
        span.response_body(b"partial");
        span.record_exchange(None);
        span.end(0, None);

        let logs = recorded.logs();
        assert_eq!(logs.len(), 1);
        assert_eq!(kind(&logs[0]), encore_payload_kind::REQUEST);
    }

    #[test]
    fn an_unsampled_trace_records_nothing() {
        let (edge, recorded) = tracer(0.0);
        let req = request("POST", "/x", &[]);
        let mut span = call(&edge, &req);
        assert!(!span.span_context().is_sampled());
        span.request_body(b"body");
        span.record_exchange(Some(&response(200, &[])));
        span.end(200, None);
        assert!(recorded.items().is_empty());
    }

    #[test]
    fn no_body_is_captured_for_a_pipeline_without_payload_events() {
        let edge = EdgeTracer::new(ResourceConfig::default(), |_| Pipeline::unexported(1.0));
        let req = request("POST", "/x", &[]);
        let mut span = start(&edge, &req, peer(), SystemTime::now(), Some(users()));
        span.request_body(b"body");
        assert!(span.exchange.is_none());
    }

    use body as body_of;

    /// Records an exchange of `req` routed to `matched`, `request` and
    /// `response` its bodies, the response with `headers`; returns its
    /// payload events and its span.
    fn exchange(
        req: &RequestHeader,
        matched: Option<Matched<'_>>,
        request: &[&[u8]],
        response: &[&[u8]],
        headers: &[(&str, &str)],
    ) -> (Vec<LogRecord>, Span) {
        let (edge, recorded) = tracer(1.0);
        let mut span = start(&edge, req, peer(), SystemTime::now(), matched);
        for chunk in request {
            span.request_body(chunk);
        }
        let resp = response_with(200, headers);
        span.upstream_response(&resp);
        for chunk in response {
            span.response_body(chunk);
        }
        span.record_exchange(Some(&resp));
        span.end(200, None);
        let spans = recorded.spans();
        (recorded.logs(), server(&spans).clone())
    }

    fn response_with(status: u16, headers: &[(&str, &str)]) -> ResponseHeader {
        response(status, headers)
    }

    /// Why `record` carries no content, if it says.
    fn withheld(record: &LogRecord) -> Option<&str> {
        match log_attr(record, attr::ENCORE_PAYLOAD_WITHHELD) {
            Some(Value::StringValue(s)) => Some(s),
            None => None,
            other => panic!("want a reason, got {other:?}"),
        }
    }

    /// A gRPC message frame of `payload`, compressed when `flags` is 1.
    fn frame(flags: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![flags];
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn no_body_is_captured_without_a_spec_describing_it() {
        let orders = Matched {
            service: "orders",
            route: "/x",
        };
        // A passthrough, an unknown endpoint, a service declaring no
        // endpoints, and a request handed to no service.
        for (path, matched) in [
            ("/proxy/x", Some(users())),
            ("/anon/x", Some(users())),
            ("/x", Some(orders)),
            ("/x", None),
        ] {
            let req = request("POST", path, &[("content-type", "text/plain")]);
            let (logs, span) = exchange(&req, matched, &[b"in"], &[b"out"], &[]);
            assert!(logs.is_empty(), "{path} {matched:?}: {logs:?}");
            assert_eq!(
                strs(&span, "http.request.header.content-type"),
                Some(vec!["text/plain".into()]),
                "headers are recorded regardless"
            );
        }
    }

    #[test]
    fn a_sensitive_user_agent_is_redacted_in_every_attribute() {
        let (edge, recorded) = tracer(1.0);
        let routes = vec![pb::hosted_service::Route {
            path: "/agent".into(),
            methods: vec!["GET".into()],
            endpoint: Some(pb::Endpoint {
                name: "Agent".into(),
                handler: String::new(),
                body_limit: None,
                recording: Some(Recording::Redaction(pb::Redaction {
                    request_headers: vec!["User-Agent".into()],
                    ..Default::default()
                })),
                ..Default::default()
            }),
        }];
        edge.inner.routes.set([("users", routes.as_slice())]);
        let req = request("GET", "/agent", &[("user-agent", "secret")]);
        let mut span = start(&edge, &req, peer(), SystemTime::now(), Some(users()));
        span.record_exchange(Some(&response(200, &[])));
        span.end(200, None);
        let spans = recorded.spans();
        let span = server(&spans);
        assert_eq!(
            strs(span, "http.request.header.user-agent"),
            Some(vec![REDACTED.into()])
        );
        assert_eq!(str_attr(span, attr::USER_AGENT_ORIGINAL), Some(REDACTED));
    }

    #[test]
    fn a_sensitive_endpoint_records_no_headers_payloads_or_values() {
        let (edge, recorded) = tracer(1.0);
        let req = request(
            "POST",
            "/secret/42?token=secret",
            &[("content-type", "text/plain"), ("user-agent", "curl/8")],
        );
        let matched = Matched {
            service: "users",
            route: "/secret/{id}",
        };
        let mut span = start(&edge, &req, peer(), SystemTime::now(), Some(matched));
        span.request_body(b"in");
        span.start_upstream(
            "POST",
            Some("users"),
            true,
            false,
            "10.0.0.1:8080",
            "/secret/42?token=secret",
        );
        span.response_body(b"out");
        span.record_exchange(Some(&response(200, &[("content-type", "text/plain")])));
        span.end(200, None);

        assert!(recorded.logs().is_empty());
        let spans = recorded.spans();
        let edge_span = server(&spans);
        let headers: Vec<_> = edge_span
            .attributes
            .iter()
            .filter(|kv| {
                kv.key.starts_with("http.request.header.")
                    || kv.key.starts_with("http.response.header.")
            })
            .collect();
        assert!(headers.is_empty(), "{headers:?}");
        assert_eq!(str_attr(edge_span, attr::URL_PATH), Some("/secret/{id}"));
        assert_eq!(str_attr(edge_span, attr::USER_AGENT_ORIGINAL), None);
        // What stays.
        assert_eq!(str_attr(edge_span, attr::HTTP_REQUEST_METHOD), Some("POST"));
        assert_eq!(str_attr(edge_span, attr::HTTP_ROUTE), Some("/secret/{id}"));
        assert_eq!(
            i64_attr(edge_span, attr::HTTP_RESPONSE_STATUS_CODE),
            Some(200)
        );
        assert_eq!(edge_span.name, "POST /secret/{id}");
        let upstream = testing::clients(&spans)[0];
        assert_eq!(
            str_attr(upstream, attr::URL_FULL),
            Some("http://10.0.0.1:8080/secret/{id}")
        );
        assert_eq!(
            str_attr(upstream, attr::ENCORE_ENDPOINT_NAME),
            Some("Secret")
        );
    }

    #[test]
    fn a_sensitive_endpoints_call_and_platform_spans_record_no_values() {
        let route = sensitive(charge());
        let (edge, recorded) = super::tracer(1.0);
        let edge = edge.with_routes(EndpointRoutes::new([("billing", &[route][..])]));
        let req = request("POST", "/charge?card=1", &[("x-card", "4242")]);
        let mut spans = vec![
            edge.start_call(&req, "billing", "/charge", peer(), SystemTime::now()),
            edge.start_platform(&req, "billing", peer(), SystemTime::now()),
        ];
        for span in &mut spans {
            span.request_body(b"in");
        }
        for mut span in spans {
            span.record_exchange(Some(&response(200, &[("x-card", "4242")])));
            span.end(200, None);
        }
        assert!(recorded.logs().is_empty());
        for span in recorded.spans() {
            assert_eq!(
                strs(&span, "http.request.header.x-card"),
                None,
                "{}",
                span.name
            );
            assert_eq!(
                strs(&span, "http.response.header.x-card"),
                None,
                "{}",
                span.name
            );
            assert_eq!(str_attr(&span, attr::URL_PATH), Some("/charge"));
        }
    }

    #[test]
    fn an_openapi_operations_sensitive_values_are_redacted_wherever_recorded() {
        let (edge, recorded) = tracer(1.0);
        let edge = edge.with_credentials(Credentials::Recorded);
        let path = "/accounts/acc-7/pay";
        let query = "?filter%5Bssn%5D=1&filter[ssn]=2&otp=9&page=2&otpx=3";
        let req = request(
            "POST",
            &format!("{path}{query}"),
            &[
                ("content-type", "application/json"),
                ("X-Api-Key", "k-1"),
                ("cookie", "theme=dark; session=s-1"),
            ],
        );
        let matched = Matched {
            service: "users",
            route: "/accounts/{account}/pay",
        };
        let mut span = start(&edge, &req, peer(), SystemTime::now(), Some(matched));
        span.request_body(br#"{"card": "4242", "amount": 1}"#);
        span.start_upstream(
            "POST",
            Some("users"),
            true,
            false,
            "10.0.0.1:8080",
            &format!("{path}{query}"),
        );
        let resp = response(
            200,
            &[
                ("content-type", "application/json"),
                ("set-token", "t-1"),
                ("set-cookie", "session=s-2; Path=/; HttpOnly"),
            ],
        );
        span.upstream_response(&resp);
        span.response_body(br#"{"card": "5555"}"#);
        span.record_exchange(Some(&resp));
        span.end(200, None);

        let logs = recorded.logs();
        let [sent, received] = logs.as_slice() else {
            panic!("{logs:?}");
        };
        assert_eq!(
            body(sent),
            Some(&Value::StringValue(
                r#"{"card": "[REDACTED]", "amount": 1}"#.into()
            ))
        );
        assert_eq!(
            body(received),
            Some(&Value::StringValue(r#"{"card": "[REDACTED]"}"#.into()))
        );
        let spans = recorded.spans();
        let server = super::server(&spans);
        assert_eq!(
            str_attr(server, attr::URL_PATH),
            Some("/accounts/REDACTED/pay")
        );
        // Header names are matched whatever their case.
        assert_eq!(
            strs(server, "http.request.header.x-api-key"),
            Some(vec!["[REDACTED]".into()])
        );
        assert_eq!(
            strs(server, "http.request.header.cookie"),
            Some(vec!["theme=dark; session=[REDACTED]".into()])
        );
        assert_eq!(
            strs(server, "http.response.header.set-token"),
            Some(vec!["[REDACTED]".into()])
        );
        assert_eq!(
            strs(server, "http.response.header.set-cookie"),
            Some(vec!["session=[REDACTED]; Path=/; HttpOnly".into()])
        );
        let client = testing::clients(&spans)[0];
        assert_eq!(
            str_attr(client, attr::URL_FULL),
            Some(
                "http://10.0.0.1:8080/accounts/REDACTED/pay\
                 ?filter%5Bssn%5D=REDACTED&filter[ssn]=REDACTED&otp=REDACTED&page=2&otpx=3"
            )
        );
    }

    #[test]
    fn a_stream_is_withheld_where_values_are_redacted() {
        let grpc = request(
            "POST",
            "/protected",
            &[("content-type", "application/grpc")],
        );
        let message = [&[(1 << 3) | 2, 2][..], b"pw"].concat();
        let two = [frame(0, &message), frame(0, &message)].concat();
        let (logs, _) = exchange(&grpc, Some(users()), &[&two[..3], &two[3..]], &[], &[]);
        let [sent] = logs.as_slice() else {
            panic!("{logs:?}");
        };
        assert_eq!(withheld(sent), Some("streaming"));
        assert_eq!(body(sent), None);
    }

    #[test]
    fn where_nothing_is_sensitive_a_body_is_recorded_as_sent_unread() {
        let message = [&[(1 << 3) | 2, 2][..], b"pw"].concat();
        let one = frame(0, &message);
        let watch = request("POST", "/users.Users/Watch", &[]);
        let (logs, _) = exchange(&watch, Some(users()), &[&one], &[], &[]);
        assert_eq!(withheld(&logs[0]), None);
        let as_sent = String::from_utf8(one.clone()).unwrap();
        assert_eq!(body_of(&logs[0]), Some(&Value::StringValue(as_sent)));
    }

    #[test]
    fn a_stream_is_withheld_whatever_the_route() {
        let message = [&[(1 << 3) | 2, 2][..], b"pw"].concat();
        let two = [frame(0, &message), frame(0, &message)].concat();
        // Frames, where nothing is sensitive: counted, not read.
        let watch = request("POST", "/users.Users/Watch", &[]);
        let (logs, _) = exchange(&watch, Some(users()), &[&two], &[], &[]);
        assert_eq!(withheld(&logs[0]), Some("streaming"));
        // Server-sent events, by the content type the service gives them.
        let sse = [("content-type", "text/event-stream; charset=utf-8")];
        for path in ["/users.Users/Watch", "/protected"] {
            let req = request("GET", path, &[]);
            let (logs, _) = exchange(&req, Some(users()), &[], &[b"data: 1\n\n"], &sse);
            let [received] = logs.as_slice() else {
                panic!("{path}: {logs:?}");
            };
            assert_eq!(kind(received), encore_payload_kind::RESPONSE);
            assert_eq!(withheld(received), Some("streaming"), "{path}");
        }
    }

    #[test]
    fn grpc_web_text_is_redacted_and_encoded_again() {
        // A frame of field 1, `pw`, in base64, and that redacted. No content
        // type says it is.
        let req = request("POST", "/protected", &[]);
        let (logs, _) = exchange(&req, Some(users()), &[b"AAAAAAQKAnB3"], &[], &[]);
        let want = "AAAAAAwKCltSRURBQ1RFRF0=";
        assert_eq!(body(&logs[0]), Some(&Value::StringValue(want.into())));
    }

    #[test]
    fn a_body_whose_values_cannot_be_redacted_is_withheld_with_its_reason() {
        let reason = |headers: &[(&str, &str)], body: &[u8]| {
            let req = request("POST", "/protected", headers);
            let (logs, _) = exchange(&req, Some(users()), &[body], &[], &[]);
            let [event] = logs.as_slice() else {
                panic!("{logs:?}");
            };
            assert_eq!(body_of(event), None, "{headers:?}");
            withheld(event).map(str::to_string)
        };
        let br = [
            ("content-type", "application/json"),
            ("content-encoding", "br"),
        ];
        assert_eq!(reason(&br, b"\x1f\x8b").as_deref(), Some("compressed"));
        let grpc = [("content-type", "application/grpc")];
        assert_eq!(
            reason(&grpc, &frame(1, b"zz")).as_deref(),
            Some("compressed")
        );
        let large = vec![b' '; MAX_PAYLOAD_SIZE + 1];
        assert_eq!(reason(&[], &large).as_deref(), Some("too_large"));
        assert_eq!(reason(&[], b"a,b").as_deref(), Some("unrecognized"));
        assert_eq!(
            reason(&[("content-type", "application/json")], b"{\"secret\":").as_deref(),
            Some("unrecognized")
        );
        // A frame cut short.
        assert_eq!(
            reason(&grpc, &frame(0, b"abc")[..6]).as_deref(),
            Some("malformed")
        );
        // Compressed first, whatever else.
        let two = [frame(1, b"a"), frame(0, b"b")].concat();
        assert_eq!(reason(&grpc, &two).as_deref(), Some("compressed"));
    }

    #[test]
    fn json_labelled_grpc_is_redacted_as_json() {
        let req = request(
            "POST",
            "/protected",
            &[("content-type", "application/grpc")],
        );
        let (logs, _) = exchange(&req, Some(users()), &[br#"{"secret":"s"}"#], &[], &[]);
        assert_eq!(
            body(&logs[0]),
            Some(&Value::StringValue(r#"{"secret":"[REDACTED]"}"#.into()))
        );
    }

    #[test]
    fn sensitive_values_are_redacted_in_the_recorded_copy() {
        let matched = users();
        let json = request(
            "POST",
            "/protected",
            &[("content-type", "application/json; charset=utf-8")],
        );
        let (logs, _) = exchange(
            &json,
            Some(matched),
            &[br#"{"secret": "s1", "#, br#""other": 1}"#],
            &[br#"{"secret":{"a":1}}"#],
            &[("content-type", "application/json")],
        );
        let [sent, received] = logs.as_slice() else {
            panic!("{logs:?}");
        };
        assert_eq!(
            body(sent),
            Some(&Value::StringValue(
                r#"{"secret": "[REDACTED]", "other": 1}"#.into()
            ))
        );
        assert_eq!(
            body(received),
            Some(&Value::StringValue(r#"{"secret":"[REDACTED]"}"#.into()))
        );

        let grpc = request(
            "POST",
            "/protected",
            &[("content-type", "application/grpc+proto")],
        );
        let message = [&[(1 << 3) | 2, 2][..], b"pw", &[(2 << 3), 7]].concat();
        let (logs, _) = exchange(&grpc, Some(matched), &[&frame(0, &message)], &[], &[]);
        let redacted = [&[(1 << 3) | 2, 10][..], b"[REDACTED]", &[(2 << 3), 7]].concat();
        // Its bytes are UTF-8, so it is text.
        let want = String::from_utf8(frame(0, &redacted)).unwrap();
        assert_eq!(body(&logs[0]), Some(&Value::StringValue(want)));
    }

    #[test]
    fn an_unmarked_direction_is_recorded_as_sent_whatever_its_format() {
        let req = request("GET", "/request-only", &[]);
        let headers = [("content-encoding", "gzip")];
        let gzip = |bytes: &[u8]| {
            use std::io::Write;
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            e.write_all(bytes).unwrap();
            e.finish().unwrap()
        };
        let json = gzip(br#"{"secret":"s"}"#);
        let (logs, _) = exchange(&req, Some(users()), &[], &[&json], &headers);
        let [response] = logs.as_slice() else {
            panic!("{logs:?}");
        };
        assert_eq!(withheld(response), None);
        assert_eq!(
            body_of(response),
            Some(&Value::StringValue(r#"{"secret":"s"}"#.into()))
        );
        // Neither JSON nor protobuf: recorded too.
        let csv = gzip(b"a,b");
        let (logs, _) = exchange(&req, Some(users()), &[], &[&csv], &headers);
        assert_eq!(withheld(&logs[0]), None);
        assert_eq!(body_of(&logs[0]), Some(&Value::StringValue("a,b".into())));
    }

    #[test]
    fn an_endpoint_without_a_recording_records_no_bodies() {
        let req = request("POST", "/proxy/x", &[("content-type", "application/json")]);
        let (logs, span) = exchange(&req, Some(users()), &[b"{}"], &[b"{}"], &[]);
        assert!(logs.is_empty(), "{logs:?}");
        assert!(
            span.attributes
                .iter()
                .any(|kv| kv.key == "http.request.header.content-type"),
            "headers are recorded regardless"
        );
    }

    #[test]
    fn a_calls_span_captures_through_the_proxy_trait() {
        let (edge, recorded) = tracer(1.0);
        let req = request("POST", "/billing/charge", &[("content-type", "text/plain")]);
        let mut span = encore_runtime_proxy::CallTracer::start(
            &edge,
            &req,
            "billing",
            "/charge",
            peer(),
            SystemTime::now(),
        )
        .unwrap();
        span.request_body(b"in");
        let resp = response(200, &[]);
        span.upstream_response(&resp);
        span.response_body(b"out");
        span.record_exchange(Some(&resp));
        span.end(200, None);

        let logs = recorded.logs();
        assert_eq!(body(&logs[0]), Some(&Value::StringValue("in".into())));
        assert_eq!(body(&logs[1]), Some(&Value::StringValue("out".into())));
        assert_eq!(
            strs(&recorded.spans()[0], "http.request.header.content-type"),
            Some(vec!["text/plain".into()])
        );
    }
}

mod upstream {
    use encore_telemetry::otlp::trace::v1::Span;

    use super::*;
    use crate::edge::testing::{CLIENT, clients, server};

    fn refused() -> Box<pingora::Error> {
        pingora::Error::explain(ErrorType::ConnectRefused, "nothing listens").into_up()
    }

    fn is_error(span: &Span) -> bool {
        span.status.as_ref().is_some_and(|s| s.code == 2)
    }

    #[test]
    fn the_upstream_request_is_a_client_span_under_the_edge_span() {
        let (edge, recorded) = tracer(1.0);
        let trace = trace_id_with(3);
        let req = request(
            "GET",
            "/users/42?full=1",
            &[
                ("traceparent", &traceparent(trace, "01")),
                ("tracestate", "vendor=abc"),
                ("authorization", "Bearer secret"),
            ],
        );
        let mut span = start(&edge, &req, peer(), SystemTime::now(), Some(users()));
        span.start_upstream(
            "GET",
            Some("users"),
            true,
            false,
            "users.internal:8080",
            "/users/42?full=1&sig=s3cr3t",
        );
        let mut upstream = request("GET", "/users/42", &[]);
        span.inject(&mut upstream).unwrap();
        span.upstream_response(&status_header(200));
        span.end_upstream(None);
        span.end(200, None);

        let spans = recorded.spans();
        assert_eq!(spans.len(), 2, "{spans:?}");
        let (s, c) = (server(&spans), clients(&spans)[0]);
        assert_eq!(c.kind, CLIENT);
        assert_eq!(c.name, "GET /users/{id}");
        assert_eq!(trace_id(c), trace);
        assert_eq!(parent_id(c), Some(span_id(s)));
        assert_eq!(recorded.service_of(c).as_deref(), Some("api"));
        assert_eq!(recorded.scope_of(s), RUNTIME);
        assert_eq!(recorded.scope_of(c), RUNTIME);
        for (key, want) in [
            (attr::HTTP_REQUEST_METHOD, "GET"),
            (
                "url.full",
                "http://users.internal:8080/users/42?full=1&sig=REDACTED",
            ),
            (attr::SERVER_ADDRESS, "users.internal"),
        ] {
            assert_eq!(str_attr(c, key), Some(want), "{key}");
        }
        assert_eq!(i64_attr(c, attr::SERVER_PORT), Some(8080));
        assert_eq!(i64_attr(c, attr::HTTP_RESPONSE_STATUS_CODE), Some(200));
        assert_eq!(i64_attr(c, "http.request.resend_count"), None);
        assert_eq!(str_attr(c, attr::ERROR_TYPE), None);
        assert!(!is_error(c));
        // Headers and payloads are the edge span's.
        assert!(
            !c.attributes
                .iter()
                .any(|kv| kv.key.starts_with("http.request.header.")),
            "{c:?}"
        );

        // The upstream continues the trace under the client span.
        assert_eq!(
            header_str(&upstream, TRACEPARENT),
            Some(format!("00-{trace}-{}-01", span_id(c)).as_str())
        );
        assert_eq!(header_str(&upstream, TRACESTATE), Some("vendor=abc"));
    }

    #[test]
    fn a_4xx_or_5xx_from_upstream_is_the_client_spans_error() {
        for status in [404, 503] {
            let (edge, recorded) = tracer(1.0);
            let mut span = start(
                &edge,
                &request("GET", "/users/1", &[]),
                peer(),
                SystemTime::now(),
                Some(users()),
            );
            span.start_upstream(
                "GET",
                Some("users"),
                true,
                false,
                "127.0.0.1:4000",
                "/users/1",
            );
            span.upstream_response(&status_header(status));
            span.end_upstream(None);
            span.end(status, None);

            let spans = recorded.spans();
            let c = clients(&spans)[0];
            assert_eq!(
                str_attr(c, attr::ERROR_TYPE),
                Some(status.to_string().as_str())
            );
            assert!(is_error(c), "{status}");
            assert_eq!(is_error(server(&spans)), status >= 500, "{status}");
        }
    }

    #[test]
    fn each_attempt_has_its_client_span_and_a_retry_counts_its_resends() {
        let (edge, recorded) = tracer(1.0);
        let mut span = start(
            &edge,
            &request("POST", "/users/1", &[]),
            peer(),
            SystemTime::now(),
            Some(users()),
        );
        span.start_upstream(
            "POST",
            Some("users"),
            true,
            false,
            "127.0.0.1:4000",
            "/users/1",
        );
        span.end_upstream(Some(&refused()));
        span.start_upstream(
            "POST",
            Some("users"),
            true,
            true,
            "users.example.com",
            "/users/1",
        );
        let mut upstream = request("POST", "/users/1", &[]);
        span.inject(&mut upstream).unwrap();
        span.upstream_response(&status_header(201));
        span.end_upstream(None);
        span.end(201, None);

        let spans = recorded.spans();
        let attempts = clients(&spans);
        let [failed, retried] = attempts.as_slice() else {
            panic!("{spans:?}")
        };
        assert_eq!(str_attr(failed, attr::ERROR_TYPE), Some("ConnectRefused"));
        assert!(is_error(failed));
        assert_eq!(i64_attr(failed, attr::HTTP_RESPONSE_STATUS_CODE), None);
        assert_eq!(i64_attr(failed, "http.request.resend_count"), None);

        assert_eq!(i64_attr(retried, "http.request.resend_count"), Some(1));
        assert_eq!(
            str_attr(retried, "url.full"),
            Some("https://users.example.com/users/1")
        );
        assert_eq!(i64_attr(retried, attr::SERVER_PORT), Some(443));
        assert!(!is_error(retried));
        assert_eq!(
            header_str(&upstream, TRACEPARENT).map(str::to_string),
            Some(format!("00-{}-{}-01", trace_id(retried), span_id(retried)))
        );
        let s = server(&spans);
        for attempt in attempts {
            assert_eq!(parent_id(attempt), Some(span_id(s)));
        }
    }

    #[test]
    fn an_open_attempt_ends_with_the_edge_span() {
        let (edge, recorded) = tracer(1.0);
        let mut span = start(
            &edge,
            &request("GET", "/users/1", &[]),
            peer(),
            SystemTime::now(),
            Some(users()),
        );
        span.start_upstream(
            "GET",
            Some("users"),
            true,
            false,
            "127.0.0.1:4000",
            "/users/1",
        );
        let reset = pingora::Error::explain(ErrorType::ConnectionClosed, "reset").into_up();
        span.end(502, Some(&reset));

        let spans = recorded.spans();
        let c = clients(&spans)[0];
        assert_eq!(str_attr(c, attr::ERROR_TYPE), Some("ConnectionClosed"));
        assert!(is_error(c));
        assert_ne!(c.end_time_unix_nano, 0);
    }

    #[test]
    fn a_downstream_failure_is_not_the_upstreams() {
        let (edge, recorded) = tracer(1.0);
        let mut span = start(
            &edge,
            &request("GET", "/users/1", &[]),
            peer(),
            SystemTime::now(),
            Some(users()),
        );
        span.start_upstream(
            "GET",
            Some("users"),
            true,
            false,
            "127.0.0.1:4000",
            "/users/1",
        );
        span.upstream_response(&status_header(200));
        let gone = pingora::Error::explain(ErrorType::WriteError, "client left").into_down();
        span.end_upstream(Some(&gone));
        span.end(200, Some(&gone));

        let spans = recorded.spans();
        let c = clients(&spans)[0];
        assert_eq!(str_attr(c, attr::ERROR_TYPE), None);
        assert!(!is_error(c));
    }

    #[test]
    fn an_unknown_method_names_the_client_span_http() {
        let (edge, recorded) = tracer(1.0);
        let mut span = start(
            &edge,
            &request("PURGE", "/users/1", &[]),
            peer(),
            SystemTime::now(),
            None,
        );
        span.start_upstream(
            "PURGE",
            Some("users"),
            true,
            false,
            "[::1]:4000",
            "/users/1",
        );
        span.end_upstream(None);
        span.end(200, None);
        let spans = recorded.spans();
        let c = clients(&spans)[0];
        assert_eq!(c.name, "HTTP");
        assert_eq!(str_attr(c, attr::HTTP_REQUEST_METHOD), Some("_OTHER"));
        assert_eq!(str_attr(c, attr::SERVER_ADDRESS), Some("::1"));
        assert_eq!(str_attr(c, "url.full"), Some("http://[::1]:4000/users/1"));
    }

    #[test]
    fn a_client_span_without_its_service_is_named_by_its_method() {
        let (edge, recorded) = tracer(1.0);
        let mut span = start(
            &edge,
            &request("GET", "/users/1", &[]),
            peer(),
            SystemTime::now(),
            None,
        );
        span.start_upstream("GET", None, true, false, "127.0.0.1:4000", "/users/1");
        span.end_upstream(None);
        span.end(200, None);
        let spans = recorded.spans();
        let client = clients(&spans)[0];
        assert_eq!(client.name, "GET");
        assert_eq!(str_attr(client, attr::ENCORE_TARGET_SERVICE_NAME), None);
        assert_eq!(
            str_attr(clients(&spans)[0], attr::ENCORE_ENDPOINT_NAME),
            None
        );
    }

    #[test]
    fn an_unsampled_attempt_propagates_its_own_ids_and_records_nothing() {
        let (edge, recorded) = tracer(0.0);
        let mut span = start(
            &edge,
            &request(
                "GET",
                "/users/1",
                &[
                    ("traceparent", &traceparent(trace_id_with(1), "01")),
                    ("tracestate", "vendor=abc"),
                ],
            ),
            peer(),
            SystemTime::now(),
            Some(users()),
        );
        let edge_span = span.span_context().span_id();
        span.start_upstream(
            "GET",
            Some("users"),
            true,
            false,
            "127.0.0.1:4000",
            "/users/1",
        );
        let mut upstream = request("GET", "/users/1", &[]);
        span.inject(&mut upstream).unwrap();
        let sent = header_str(&upstream, TRACEPARENT).unwrap().to_string();
        let ctx = SpanContext::parse_traceparent(&sent, None).unwrap();
        assert_eq!(ctx.trace_id(), span.span_context().trace_id());
        assert_ne!(ctx.span_id(), edge_span);
        assert!(!ctx.is_sampled());
        assert_eq!(span.tracestate().as_deref(), Some("vendor=abc"));
        assert!(matches!(span.capture, Capture::Nothing));
        span.upstream_response(&status_header(503));

        // Starting another attempt ends the previous one.
        span.start_upstream(
            "GET",
            Some("users"),
            true,
            false,
            "127.0.0.1:4001",
            "/users/1",
        );
        let retry = span.upstream_context();
        assert_eq!(retry.trace_id(), ctx.trace_id());
        assert_ne!(retry.span_id(), ctx.span_id());
        assert_ne!(retry.span_id(), edge_span);
        assert!(!retry.is_sampled());
        assert_eq!(span.tracestate().as_deref(), Some("vendor=abc"));
        let mut resp = status_header(200);
        resp.append_header("set-cookie", "session=abc").unwrap();
        span.upstream_response(&resp);
        span.record_exchange(Some(&resp));
        span.end_upstream(None);
        assert_eq!(span.upstream_context(), span.span_context());
        span.end(200, None);
        assert!(recorded.items().is_empty());
    }

    #[test]
    fn a_calls_upstream_leg_goes_through_the_proxy_trait() {
        let (edge, recorded) = tracer(1.0);
        let edge = edge.with_routes(EndpointRoutes::new([("billing", &[][..])]));
        let req = request("POST", "/billing/charge", &[]);
        let mut span = encore_runtime_proxy::CallTracer::start(
            &edge,
            &req,
            "billing",
            "/charge",
            peer(),
            SystemTime::now(),
        )
        .unwrap();
        span.start_upstream("POST", "billing", false, "127.0.0.1:4000", "/charge");
        let mut upstream = request("POST", "/charge", &[]);
        span.inject(&mut upstream).unwrap();
        span.upstream_response(&status_header(200));
        span.end_upstream(None);
        span.end(200, None);

        let spans = recorded.spans();
        let (s, c) = (server(&spans), clients(&spans)[0]);
        assert_eq!(c.name, "POST");
        assert_eq!(parent_id(c), Some(span_id(s)));
        assert_eq!(recorded.service_of(c).as_deref(), Some("billing"));
        assert_eq!(
            header_str(&upstream, TRACEPARENT).map(str::to_string),
            Some(format!("00-{}-{}-01", trace_id(c), span_id(c)))
        );
    }
}

mod resource {
    use super::*;
    use crate::edge::testing::{clients, server};

    /// Sends `span` upstream once, to billing in the hop's container when
    /// `co_hosted`, and ends it.
    fn send(mut span: EdgeSpan, co_hosted: bool) {
        span.start_upstream(
            "POST",
            Some("billing"),
            co_hosted,
            false,
            "127.0.0.1:4000",
            "/charge",
        );
        span.upstream_response(&status_header(200));
        span.end(200, None);
    }

    /// The resource's `service.name` of the recorded `SERVER` span and its
    /// `CLIENT` span.
    fn recorded_as(recorded: &testing::Recorded) -> [Option<String>; 2] {
        let spans = recorded.spans();
        [server(&spans), clients(&spans)[0]].map(|s| recorded.service_of(s))
    }

    fn want(service: &str) -> [Option<String>; 2] {
        [Some(service.to_string()), Some(service.to_string())]
    }

    /// A tracer naming billing's endpoints.
    fn billing() -> (EdgeTracer, Arc<testing::Recorded>) {
        let (edge, recorded) = tracer(1.0);
        let routes = [charge()];
        let edge = edge.with_routes(EndpointRoutes::new([("billing", &routes[..])]));
        (edge, recorded)
    }

    #[test]
    fn an_edge_span_and_its_upstream_span_are_the_gateways() {
        let (edge, recorded) = billing();
        let req = request("POST", "/charge", &[]);
        send(start(&edge, &req, peer(), SystemTime::now(), None), true);
        assert_eq!(recorded_as(&recorded), want("api"));
        let spans = recorded.spans();
        // The endpoint of the service beside it, on its request to it alone.
        assert_eq!(str_attr(server(&spans), attr::ENCORE_ENDPOINT_NAME), None);
        assert_eq!(
            str_attr(clients(&spans)[0], attr::ENCORE_ENDPOINT_NAME),
            Some("Charge")
        );
    }

    #[test]
    fn a_request_for_another_container_names_no_endpoint() {
        let (edge, recorded) = billing();
        let req = request("POST", "/charge", &[]);
        send(start(&edge, &req, peer(), SystemTime::now(), None), false);
        let spans = recorded.spans();
        for span in [server(&spans), clients(&spans)[0]] {
            assert_eq!(str_attr(span, attr::ENCORE_ENDPOINT_NAME), None);
        }
    }

    #[test]
    fn a_call_and_its_upstream_span_are_the_services() {
        let (edge, recorded) = billing();
        send(call(&edge, &request("POST", "/billing/charge", &[])), true);
        assert_eq!(recorded_as(&recorded), want("billing"));
        let spans = recorded.spans();
        for span in [server(&spans), clients(&spans)[0]] {
            assert_eq!(str_attr(span, attr::ENCORE_ENDPOINT_NAME), Some("Charge"));
        }
        assert_eq!(str_attr(server(&spans), attr::HTTP_ROUTE), Some("/charge"));
        let durations = durations(&recorded);
        let [(service, point)] = durations.as_slice() else {
            panic!("{durations:?}")
        };
        assert_eq!(service, "billing");
        assert_eq!(
            point.get(attr::ENCORE_ENDPOINT_NAME).map(String::as_str),
            Some("Charge")
        );
    }

    #[test]
    fn a_refused_call_uses_the_gateway_resource() {
        for (addressed, service) in [
            (Some("ghost"), "encore-gateway"),
            (None, "encore-gateway"),
            (Some(""), "encore-gateway"),
        ] {
            let (edge, recorded) = tracer(1.0);
            let headers = addressed
                .map(|s| ("x-encore-service", s))
                .into_iter()
                .collect::<Vec<_>>();
            let req = request("POST", "/charge", &headers);
            let mut span = edge.start_refused(&req, peer(), SystemTime::now());
            span.reject(rejection::UNAUTHENTICATED);
            span.end(401, None);
            let spans = recorded.spans();
            let span = server(&spans);
            assert_eq!(recorded.service_of(span).as_deref(), Some(service));
            assert_eq!(str_attr(span, attr::ERROR_TYPE), Some("unauthenticated"));
        }
    }

    #[test]
    fn the_run_proxys_span_is_the_services() {
        let (edge, recorded) = billing();
        let req = request("POST", "/billing/charge", &[]);
        let mut span = encore_runtime_proxy::CallTracer::start(
            &edge,
            &req,
            "billing",
            "/charge",
            peer(),
            SystemTime::now(),
        )
        .unwrap();
        span.start_upstream("POST", "billing", false, "127.0.0.1:4000", "/charge");
        span.upstream_response(&status_header(200));
        span.end(200, None);
        assert_eq!(recorded_as(&recorded), want("billing"));
    }

    #[test]
    fn a_platform_request_is_the_services() {
        let (edge, recorded) = billing();
        let req = request("POST", "/charge", &[]);
        send(
            edge.start_platform(&req, "billing", peer(), SystemTime::now()),
            true,
        );
        assert_eq!(recorded_as(&recorded), want("billing"));
        let provider = edge.meter_provider("billing").unwrap();
        let scopes = encore_telemetry::testing::collect(&provider);
        let (scope, metric) =
            encore_telemetry::testing::find_metric(&scopes, metric::HTTP_SERVER_REQUEST_DURATION);
        assert_eq!(scope, "encore.runtime");
        assert_eq!(encore_telemetry::testing::histogram_points(metric).len(), 1);
    }
}

/// Every request duration recorded, with its resource's `service.name` and
/// attributes.
fn durations(recorded: &super::testing::Recorded) -> Vec<(String, BTreeMap<String, String>)> {
    recorded
        .durations()
        .iter()
        .map(|(service, point)| (service.clone(), point_attrs(point)))
        .collect()
}

fn attrs(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn edge_and_internal_durations_share_the_runtime_scope() {
    use encore_telemetry::testing::{collect, histogram_points};

    let (edge, recorded) = tracer(1.0);
    let req = request("GET", "/status", &[]);
    edge.start_entry(&req, "health", "/status", peer(), SystemTime::now())
        .end(200, None);
    edge.start_call(&req, "health", "/status", peer(), SystemTime::now())
        .end(200, None);

    let provider = edge.meter_provider("health").unwrap();
    let scopes = collect(&provider);
    let points: Vec<_> = scopes
        .iter()
        .flat_map(|scope| {
            scope
                .metrics
                .iter()
                .filter(|m| m.name == metric::HTTP_SERVER_REQUEST_DURATION)
                .flat_map(move |m| {
                    histogram_points(m)
                        .iter()
                        .map(move |p| (scope.scope.name(), p))
                })
        })
        .collect();
    let [(RUNTIME, point)] = points.as_slice() else {
        panic!("{points:?}");
    };
    assert_eq!(point.value.count, 2);
    assert_eq!(recorded.meter_resources(), 1);
}

#[test]
fn a_routed_requests_duration_is_recorded_under_the_gateway() {
    let (edge, recorded) = tracer(1.0);
    let received = SystemTime::now() - Duration::from_millis(30);
    let req = request(
        "GET",
        "/users/42",
        &[("host", "api.example.com"), ("x-forwarded-proto", "https")],
    );
    let mut span = start(&edge, &req, peer(), received, Some(users()));
    span.start_upstream(
        "GET",
        Some("users"),
        true,
        false,
        "10.0.0.1:8080",
        "/users/42",
    );
    span.upstream_response(&status_header(200));
    span.end(200, None);

    let points = recorded.durations();
    let [(service, point)] = points.as_slice() else {
        panic!("{points:?}")
    };
    // The resource of its span.
    assert_eq!(service, "api");
    assert_eq!(point.value.count, 1);
    assert!(point.value.sum >= 0.03, "{}", point.value.sum);
    assert_eq!(&*point.value.boundaries, &DURATION_BOUNDARIES[..]);
    assert_eq!(
        point_attrs(point),
        attrs(&[
            (attr::ENCORE_GATEWAY_NAME, "api"),
            (attr::ENCORE_TARGET_SERVICE_NAME, "users"),
            (attr::HTTP_REQUEST_METHOD, "GET"),
            (attr::HTTP_RESPONSE_STATUS_CODE, "200"),
            (attr::HTTP_ROUTE, "/users/{id}"),
            (attr::NETWORK_PROTOCOL_VERSION, "1.1"),
            (attr::URL_SCHEME, "https"),
        ])
    );
}

#[test]
fn the_scheme_is_http_or_https() {
    for (forwarded, want) in [
        ("HTTPS", "https"),
        ("http, https", "http"),
        ("gopher", "http"),
        ("x-1234567", "http"),
    ] {
        let (edge, recorded) = tracer(1.0);
        let req = request("GET", "/users/1", &[("x-forwarded-proto", forwarded)]);
        start(&edge, &req, peer(), SystemTime::now(), Some(users())).end(200, None);
        let spans = recorded.spans();
        assert_eq!(
            str_attr(&spans[0], attr::URL_SCHEME),
            Some(want),
            "{forwarded}"
        );
        let durations = durations(&recorded);
        let scheme = durations[0].1.get(attr::URL_SCHEME).map(String::as_str);
        assert_eq!(scheme, Some(want), "{forwarded}");
    }
}

#[test]
fn a_duration_is_measured_on_a_monotonic_clock() {
    let (edge, recorded) = tracer(1.0);
    // The wall clock stepped back since the request was received.
    let received = SystemTime::now() + Duration::from_secs(3600);
    let span = start(
        &edge,
        &request("GET", "/users/1", &[]),
        peer(),
        received,
        Some(users()),
    );
    std::thread::sleep(Duration::from_millis(20));
    span.end(200, None);
    let points = recorded.durations();
    let [(_, point)] = points.as_slice() else {
        panic!("{points:?}")
    };
    assert!(point.value.sum >= 0.02, "{}", point.value.sum);
}

#[test]
fn an_unsampled_requests_duration_is_recorded() {
    let (edge, recorded) = tracer(0.0);
    start(
        &edge,
        &request("GET", "/users/1", &[]),
        peer(),
        SystemTime::now(),
        Some(users()),
    )
    .end(200, None);
    assert!(recorded.spans().is_empty());
    assert_eq!(recorded.durations().len(), 1);
}

#[test]
fn a_sampled_requests_duration_has_its_span_as_exemplar() {
    for (ratio, sampled) in [(1.0, true), (0.0, false)] {
        let (edge, recorded) = tracer(ratio);
        start(
            &edge,
            &request("GET", "/users/1", &[]),
            peer(),
            SystemTime::now(),
            Some(users()),
        )
        .end(200, None);

        let points = recorded.durations();
        let [(_, point)] = points.as_slice() else {
            panic!("{points:?}")
        };
        let exemplars: Vec<_> = point
            .exemplars
            .iter()
            .map(|e| {
                (
                    e.trace_id.to_bytes().to_vec(),
                    e.span_id.to_bytes().to_vec(),
                )
            })
            .collect();
        let want = if sampled {
            let spans = recorded.spans();
            let span = server(&spans);
            vec![(span.trace_id.clone(), span.span_id.clone())]
        } else {
            vec![]
        };
        assert_eq!(exemplars, want, "ratio {ratio}");
    }
}

#[test]
fn a_request_no_service_answered_is_recorded_under_the_gateway() {
    let (edge, recorded) = tracer(1.0);
    let mut span = start(
        &edge,
        &request("GET", "/nope", &[]),
        peer(),
        SystemTime::now(),
        None,
    );
    span.reject(route_miss(RouteMiss::UnknownPath));
    span.end(404, None);
    // Refused credentials.
    let mut span = edge.start_refused(
        &request("POST", "/billing/charge", &[]),
        peer(),
        SystemTime::now(),
    );
    span.reject(rejection::UNAUTHENTICATED);
    span.end(401, None);

    let refused = recorded
        .spans()
        .into_iter()
        .find(|span| str_attr(span, attr::ERROR_TYPE) == Some("unauthenticated"))
        .unwrap();
    assert_eq!(recorded.scope_of(&refused), "encore.runtime");
    let provider = edge.meter_provider(EDGE_SERVICE).unwrap();
    let scopes = encore_telemetry::testing::collect(&provider);
    let (scope, metric) =
        encore_telemetry::testing::find_metric(&scopes, metric::HTTP_SERVER_REQUEST_DURATION);
    assert_eq!(scope, "encore.runtime");

    let mut got = durations(&recorded);
    got.extend(
        encore_telemetry::testing::histogram_points(metric)
            .iter()
            .map(|point| (EDGE_SERVICE.to_owned(), point_attrs(point))),
    );
    got.sort();
    assert_eq!(
        got,
        vec![
            (
                "api".to_string(),
                attrs(&[
                    (attr::ENCORE_GATEWAY_NAME, "api"),
                    (attr::ERROR_TYPE, "route_not_found"),
                    (attr::HTTP_REQUEST_METHOD, "GET"),
                    (attr::HTTP_RESPONSE_STATUS_CODE, "404"),
                    (attr::NETWORK_PROTOCOL_VERSION, "1.1"),
                    (attr::URL_SCHEME, "http"),
                ])
            ),
            (
                "encore-gateway".to_string(),
                attrs(&[
                    (attr::ERROR_TYPE, "unauthenticated"),
                    (attr::HTTP_REQUEST_METHOD, "POST"),
                    (attr::HTTP_RESPONSE_STATUS_CODE, "401"),
                    (attr::NETWORK_PROTOCOL_VERSION, "1.1"),
                    (attr::URL_SCHEME, "http"),
                ])
            ),
        ]
    );
}

#[test]
fn a_failed_forward_is_recorded_with_its_error_type() {
    let (edge, recorded) = tracer(1.0);
    let mut span = start(
        &edge,
        &request("GET", "/users/1", &[]),
        peer(),
        SystemTime::now(),
        Some(users()),
    );
    span.start_upstream(
        "GET",
        Some("users"),
        true,
        false,
        "10.0.0.1:8080",
        "/users/1",
    );
    let refused = pingora::Error::explain(ErrorType::ConnectRefused, "nothing listens").into_up();
    span.end(502, Some(&refused));
    let got = durations(&recorded);
    let [(service, attrs)] = got.as_slice() else {
        panic!("{got:?}")
    };
    assert_eq!(service, "api");
    assert_eq!(attrs[attr::ERROR_TYPE], "ConnectRefused");
    assert_eq!(attrs[attr::HTTP_RESPONSE_STATUS_CODE], "502");
}

#[test]
fn a_calls_duration_is_recorded_under_its_spans_resource() {
    let (edge, recorded) = tracer(1.0);
    let mut span = call(&edge, &request("POST", "/billing/charge", &[]));
    span.start_upstream(
        "POST",
        Some("billing"),
        true,
        false,
        "10.0.0.2:8080",
        "/charge",
    );
    span.end(200, None);
    // A call the run proxy sends to no service.
    encore_runtime_proxy::CallTracer::start(
        &edge,
        &request("GET", "/ghost/x", &[]),
        "ghost",
        "/x",
        peer(),
        SystemTime::now(),
    )
    .unwrap()
    .end(404, None);
    let mut got = durations(&recorded);
    got.sort();
    let services: Vec<_> = got.iter().map(|(s, _)| s.as_str()).collect();
    assert_eq!(services, ["billing", "encore-gateway"]);
    assert_eq!(
        got[0].1,
        attrs(&[
            (attr::ENCORE_TARGET_SERVICE_NAME, "billing"),
            (attr::HTTP_REQUEST_METHOD, "POST"),
            (attr::HTTP_RESPONSE_STATUS_CODE, "200"),
            (attr::NETWORK_PROTOCOL_VERSION, "1.1"),
            (attr::URL_SCHEME, "http"),
        ])
    );
}

#[test]
fn a_passthroughs_durations_have_its_template_at_the_edge_and_on_calls() {
    // `web` declares a passthrough at `/`; `python` declares nothing.
    let web = pb::hosted_service::Route {
        path: "/{*rest}".into(),
        methods: Vec::new(),
        endpoint: Some(pb::Endpoint {
            name: "web".into(),
            handler: String::new(),
            body_limit: None,
            recording: None,
            ..Default::default()
        }),
    };
    let (edge, recorded) = tracer(1.0);
    let edge = edge.with_routes(EndpointRoutes::new([
        ("web", &[web][..]),
        ("python", &[][..]),
    ]));
    let matched = Matched {
        service: "web",
        route: "/{*rest}",
    };
    let mut span = start(
        &edge,
        &request("GET", "/greetings", &[]),
        peer(),
        SystemTime::now(),
        Some(matched),
    );
    span.start_upstream(
        "GET",
        Some("web"),
        true,
        false,
        "10.0.0.1:8080",
        "/greetings",
    );
    span.end(200, None);
    // Through a container's listener or egress.
    let mut span = edge.start_call(
        &request("GET", "/", &[("x-encore-service", "web")]),
        "web",
        "/",
        peer(),
        SystemTime::now(),
    );
    span.start_upstream("GET", Some("web"), true, false, "10.0.0.1:8080", "/");
    span.end(200, None);
    // Through the run proxy, by the service's path prefix.
    for (path, service, rest) in [
        ("/web/greetings", "web", "/greetings"),
        ("/python/whoami", "python", "/whoami"),
    ] {
        let mut span = encore_runtime_proxy::CallTracer::start(
            &edge,
            &request("GET", path, &[]),
            service,
            rest,
            peer(),
            SystemTime::now(),
        )
        .unwrap();
        span.start_upstream("GET", service, false, "127.0.0.1:4000", rest);
        span.end(200, None);
    }
    let mut got: BTreeMap<(String, Option<String>), u64> = BTreeMap::new();
    for (service, point) in recorded.durations() {
        let attrs = point_attrs(&point);
        let route = attrs.get(attr::HTTP_ROUTE).cloned();
        *got.entry((service, route)).or_default() += point.value.count;
    }
    // The gateway's, and the two handed to `web`, by one route. The proxy's
    // prefix is not the service's route: a service declaring nothing has
    // none.
    assert_eq!(
        got.into_iter().collect::<Vec<_>>(),
        [
            (("api".to_string(), Some("/{*rest}".to_string())), 1),
            (("python".to_string(), None), 1),
            (("web".to_string(), Some("/{*rest}".to_string())), 2),
        ]
    );
}

#[test]
fn a_calls_duration_has_the_route_its_service_declares() {
    let (edge, recorded) = tracer(1.0);
    let edge = edge.with_routes(EndpointRoutes::new([("billing", &[charge()][..])]));
    let mut span = call(&edge, &request("POST", "/billing/charge", &[]));
    span.start_upstream(
        "POST",
        Some("billing"),
        true,
        false,
        "10.0.0.2:8080",
        "/charge",
    );
    span.end(200, None);
    // A path the service declares no endpoint at.
    let mut span = edge.start_call(
        &request("POST", "/billing/refund", &[]),
        "billing",
        "/refund",
        peer(),
        SystemTime::now(),
    );
    span.start_upstream(
        "POST",
        Some("billing"),
        true,
        false,
        "10.0.0.2:8080",
        "/refund",
    );
    span.end(404, None);
    let routes: Vec<_> = durations(&recorded)
        .into_iter()
        .map(|(_, attrs)| attrs.get(attr::HTTP_ROUTE).cloned())
        .collect();
    assert_eq!(routes.len(), 2);
    assert!(routes.contains(&Some("/charge".to_string())), "{routes:?}");
    assert!(routes.contains(&None), "{routes:?}");
    // The spans have the same.
    let mut spans: Vec<_> = recorded
        .spans()
        .iter()
        .filter(|s| s.kind == testing::SERVER)
        .map(|s| str_attr(s, attr::HTTP_ROUTE).map(str::to_string))
        .collect();
    spans.sort();
    assert_eq!(spans, [None, Some("/charge".to_string())]);
}

#[test]
fn without_meters_nothing_is_recorded() {
    let edge = EdgeTracer::new(ResourceConfig::default(), |_| Pipeline::noop());
    let span = start(
        &edge,
        &request("GET", "/users/1", &[]),
        peer(),
        SystemTime::now(),
        Some(users()),
    );
    assert!(span.duration.is_none());
    span.end(200, None);
}

#[test]
fn request_durations_take_the_otel_metric_variables() {
    let edge = EdgeConfig {
        traces: Vec::new(),
        metrics: metrics(),
        routes: EndpointRoutes::default(),
        head: 1.0.into(),
        resource: ResourceConfig::default(),
        credentials: Credentials::Redacted,
        redacted_headers: Vec::new(),
        check_propagation: false,
    };
    let env = |k: &str| match k {
        "OTEL_METRIC_EXPORT_INTERVAL" => Some("5000".into()),
        "OTEL_METRIC_EXPORT_TIMEOUT" => Some("2000".into()),
        "OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE" => Some("delta".into()),
        _ => None,
    };
    let (_, config) = edge.metrics_config(env);
    assert_eq!(
        config,
        MetricsConfig {
            temporality: Some(encore_telemetry::metrics::TemporalityPreference::Delta),
            interval: Duration::from_secs(5),
            interval_override: Some(Duration::from_secs(5)),
            export_timeout: Duration::from_secs(2),
        }
    );
}

#[test]
fn sensitive_query_names_are_decoded() {
    let names = vec!["token".into(), "pin code".into(), "filter".into()];
    assert_eq!(
        redact_query_with(
            "/pay?%74oken=secret&pin+code=1234&pin%20code=5678&%66ilter%5Bssn%5D=9&page=2",
            &names
        ),
        "/pay?%74oken=REDACTED&pin+code=REDACTED&pin%20code=REDACTED&%66ilter%5Bssn%5D=REDACTED&page=2"
    );
}

#[test]
fn refused_service_names_share_resources() {
    let (edge, _recorded) = tracer(1.0);
    for i in 0..64 {
        let service = format!("unknown-{i}");
        let req = request("POST", "/charge", &[("x-encore-service", &service)]);
        let mut span = edge.start_refused(&req, None, SystemTime::now());
        span.reject(rejection::UNAUTHENTICATED);
        span.end(401, None);
    }
    let pipelines = edge.inner.pipelines.lock().unwrap().len();
    let meters = edge
        .inner
        .meters
        .as_ref()
        .unwrap()
        .durations
        .lock()
        .unwrap()
        .len();
    assert!(
        pipelines <= 1 && meters <= 1,
        "retained {pipelines} pipelines and {meters} meter providers for 64 rejected names"
    );
}

#[test]
fn unknown_proxy_service_names_share_resources() {
    let (edge, _recorded) = tracer(1.0);
    for i in 0..64 {
        let service = format!("unknown-{i}");
        let req = request("GET", &format!("/{service}/x"), &[]);
        encore_runtime_proxy::CallTracer::start(
            &edge,
            &req,
            &service,
            "/x",
            None,
            SystemTime::now(),
        )
        .unwrap()
        .end(404, None);
        encore_runtime_proxy::CallTracer::count_broken(&edge, Verdict::Detached, &service);
    }
    assert_eq!(
        edge.inner
            .meters
            .as_ref()
            .unwrap()
            .broken
            .lock()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(edge.inner.pipelines.lock().unwrap().len(), 1);
    assert_eq!(
        edge.inner
            .meters
            .as_ref()
            .unwrap()
            .durations
            .lock()
            .unwrap()
            .len(),
        1
    );
}

/// The POST route `path` of the endpoint `name`, recorded as `recording`.
fn post_route(path: &str, name: &str, recording: Option<Recording>) -> pb::hosted_service::Route {
    pb::hosted_service::Route {
        path: path.into(),
        methods: vec!["POST".into()],
        endpoint: Some(pb::Endpoint {
            name: name.into(),
            recording,
            ..Default::default()
        }),
    }
}

/// `headers` as a header map.
fn header_map(headers: &[(&'static str, &str)]) -> http::HeaderMap {
    let mut map = http::HeaderMap::new();
    for (name, value) in headers {
        map.insert(*name, value.parse().unwrap());
    }
    map
}

#[test]
fn a_grpc_calls_span_has_its_status_and_fails_on_a_server_error() {
    let route = post_route(
        "/payments.v1.PaymentService/Charge",
        "payments.v1.PaymentService.Charge",
        None,
    );
    let (edge, recorded) = tracer(1.0);
    let edge = edge.with_routes(EndpointRoutes::new([("payments", &[route][..])]));
    let path = "/payments.v1.PaymentService/Charge";
    let call = |trailers: Option<&str>, headers: &[(&'static str, &str)]| {
        let req = request("POST", path, &[("content-type", "application/grpc")]);
        let mut span = edge.start_call(&req, "payments", path, peer(), SystemTime::now());
        if let Some(code) = trailers {
            span.response_trailers(&header_map(&[("grpc-status", code)]));
        }
        let mut resp = status_header(200);
        for (name, value) in headers {
            resp.insert_header(*name, *value).unwrap();
        }
        span.record_exchange(Some(&resp));
        span.end(200, None);
        let spans = recorded.spans();
        recorded.drain();
        server(&spans).clone()
    };

    // OK, in the trailers.
    let ok = call(Some("0"), &[]);
    assert_eq!(str_attr(&ok, attr::ENCORE_REQUEST_PROTOCOL), Some("grpc"));
    assert_eq!(i64_attr(&ok, attr::ENCORE_GRPC_STATUS_CODE), Some(0));
    assert_eq!(ok.status.as_ref().map_or(0, |st| st.code), 0);

    // A client's error, trailers-only: recorded, not failed.
    let invalid = call(None, &[("grpc-status", "3")]);
    assert_eq!(i64_attr(&invalid, attr::ENCORE_GRPC_STATUS_CODE), Some(3));
    assert_eq!(invalid.status.as_ref().map_or(0, |st| st.code), 0);

    // A server's error fails it.
    let internal = call(Some("13"), &[]);
    assert_eq!(i64_attr(&internal, attr::ENCORE_GRPC_STATUS_CODE), Some(13));
    assert_eq!(str_attr(&internal, attr::ERROR_TYPE), Some("INTERNAL"));
    assert_eq!(internal.status.as_ref().unwrap().code, 2);

    // Ended without a status.
    let none = call(None, &[]);
    assert_eq!(i64_attr(&none, attr::ENCORE_GRPC_STATUS_CODE), None);
}

#[test]
fn a_graphql_requests_span_has_its_operation_and_errors_unless_sensitive() {
    let open = post_route("/graphql", "graphql", None);
    let secret = post_route(
        "/admin/graphql",
        "admin",
        Some(Recording::Sensitive(pb::Sensitive {})),
    );
    let (edge, recorded) = tracer(1.0);
    let edge = edge.with_routes(EndpointRoutes::new([("catalog", &[open, secret][..])]));
    for path in ["/graphql", "/admin/graphql"] {
        let req = request("POST", path, &[("content-type", "application/json")]);
        let mut span = edge.start_call(&req, "catalog", path, peer(), SystemTime::now());
        span.request_body(br#"{"query":"mutation Rename { rename { id } }"}"#);
        let mut resp = status_header(200);
        resp.insert_header("content-type", "application/json")
            .unwrap();
        span.upstream_response(&resp);
        span.response_body(br#"{"data":null,"errors":[{"message":"no"}]}"#);
        span.record_exchange(Some(&resp));
        span.end(200, None);
    }
    let spans = recorded.spans();
    let of = |path: &str| {
        spans
            .iter()
            .find(|s| str_attr(s, attr::URL_PATH) == Some(path))
            .unwrap()
    };
    let open = of("/graphql");
    assert_eq!(
        str_attr(open, attr::ENCORE_REQUEST_PROTOCOL),
        Some("graphql")
    );
    assert_eq!(
        str_attr(open, attr::ENCORE_GRAPHQL_OPERATION_TYPE),
        Some("mutation")
    );
    assert_eq!(
        str_attr(open, attr::ENCORE_GRAPHQL_OPERATION_NAME),
        Some("Rename")
    );
    assert_eq!(i64_attr(open, attr::ENCORE_GRAPHQL_ERROR_COUNT), Some(1));

    let secret = of("/admin/graphql");
    assert_eq!(
        str_attr(secret, attr::ENCORE_REQUEST_PROTOCOL),
        Some("graphql")
    );
    assert_eq!(str_attr(secret, attr::ENCORE_GRAPHQL_OPERATION_TYPE), None);
    assert_eq!(str_attr(secret, attr::ENCORE_GRAPHQL_OPERATION_NAME), None);
    assert_eq!(i64_attr(secret, attr::ENCORE_GRAPHQL_ERROR_COUNT), None);
}

#[test]
fn a_relayed_graphql_request_says_its_protocol_but_records_nothing_of_it() {
    let (edge, recorded) = tracer(1.0);
    let req = request("POST", "/graphql", &[("content-type", "application/json")]);
    let mut span = edge.start(
        &req,
        peer(),
        SystemTime::now(),
        Some("/graphql"),
        Some("api"),
        Some("catalog"),
        Capture::Nothing,
        None,
    );
    span.request_body(br#"{"query":"mutation Rename { rename { id } }"}"#);
    span.record_exchange(Some(&status_header(200)));
    span.end(200, None);
    let spans = recorded.spans();
    let s = server(&spans);
    assert_eq!(str_attr(s, attr::ENCORE_REQUEST_PROTOCOL), Some("graphql"));
    assert_eq!(str_attr(s, attr::ENCORE_GRAPHQL_OPERATION_NAME), None);
}

#[test]
fn a_plain_requests_span_has_no_protocol() {
    let (edge, recorded) = tracer(1.0);
    let req = request("POST", "/search", &[("content-type", "application/json")]);
    let mut span = start(&edge, &req, peer(), SystemTime::now(), None);
    span.request_body(br#"{"query":"red shoes"}"#);
    span.record_exchange(Some(&status_header(200)));
    span.end(200, None);
    let spans = recorded.spans();
    assert_eq!(
        str_attr(server(&spans), attr::ENCORE_REQUEST_PROTOCOL),
        None
    );
}

#[test]
fn a_request_with_a_grpc_content_type_is_a_grpc_call() {
    let (edge, recorded) = tracer(1.0);
    let req = request(
        "POST",
        "/pkg.Svc/Do",
        &[("content-type", "application/grpc+proto")],
    );
    let mut span = start(&edge, &req, peer(), SystemTime::now(), None);
    span.response_trailers(&header_map(&[("grpc-status", "5")]));
    span.record_exchange(Some(&status_header(200)));
    span.end(200, None);
    let spans = recorded.spans();
    let s = server(&spans);
    assert_eq!(str_attr(s, attr::ENCORE_REQUEST_PROTOCOL), Some("grpc"));
    assert_eq!(i64_attr(s, attr::ENCORE_GRPC_STATUS_CODE), Some(5));
}
