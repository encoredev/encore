//! The `api` gateway's Middleware, run on its public, routed requests and on
//! nothing else.

use std::sync::Arc;

use super::*;
use crate::middleware::testing::{Log, Scripted, add, set};
use crate::middleware::{
    AttributeValue, Continue, Decision, HeaderEdit, Hooks, MiddlewareSpec, OnError, Rejection,
};

fn log() -> Log {
    Log::default()
}

fn entries(log: &Log) -> Vec<String> {
    log.lock().unwrap().clone()
}

/// A Request Context value, `{"id":42}`, as a Middleware sets it.
const USER: &str = "eyJpZCI6NDJ9";

/// A Middleware setting `user`, editing the request, and giving the edge
/// span an attribute.
fn authenticating(log: &Log) -> Arc<Scripted> {
    Arc::new(Scripted::new("auth", log).continuing(Continue {
        header_edits: vec![
            set("x-user-id", "42"),
            HeaderEdit::Remove {
                name: "authorization".to_string(),
            },
        ],
        context: vec![("user".to_string(), Some(USER.to_string()))],
        attributes: vec![(
            "app.tenant".to_string(),
            AttributeValue::String("acme".to_string()),
        )],
        skip: Hooks::NONE,
    }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_middlewares_answer_is_written_with_cors_and_reaches_no_service() {
    let log = log();
    let auth = Arc::new(
        Scripted::new("auth", &log).deciding(Decision::Respond(Rejection::error(
            401,
            "unauthenticated",
            "no token",
        ))),
    );
    let meter = Arc::new(Scripted::new("meter", &log));
    let mut setup = Setup::new().await;
    setup.middleware = vec![
        auth.spec(Hooks::REQUEST, "{}"),
        meter.spec(Hooks::COMPLETE, "{}"),
    ];
    let gw = setup.serve().await;

    let resp = send(
        gw.external,
        "GET /users/1 HTTP/1.1\r\nhost: api.example.com\r\norigin: https://app.example.com\r\n",
    )
    .await;
    assert_eq!(status(&resp), "401", "{resp}");
    assert_eq!(body(&resp), error("unauthenticated", "no token"));
    assert!(
        resp.to_lowercase()
            .contains("access-control-allow-origin: https://app.example.com"),
        "{resp}"
    );
    assert_eq!(setup.users.count(), 0);

    let completed = meter.completed(1).await;
    assert_eq!(completed[0].status, 401);
    assert_eq!(completed[0].rejected_by.as_deref(), Some("auth"));
    assert_eq!(completed[0].request.service, "users");

    let spans = edge_spans(&gw, 2).await;
    let edge = server(&spans);
    assert_eq!(attr(edge, "error.type"), Some("middleware_rejected"));
    assert_eq!(attr(edge, "encore.middleware"), Some("auth"));
    // Named as on every answer to a request with a span.
    assert_eq!(
        header_value(&resp, "x-encore-trace-id"),
        Some(hex(&edge.trace_id).as_str()),
        "{resp}"
    );
    let hook = spans
        .iter()
        .find(|s| s.name == "middleware auth request")
        .expect("the hook's span");
    assert_eq!(hook.parent_span_id, edge.span_id);
    assert_eq!(hook.trace_id, edge.trace_id);
    assert_eq!(status_code_of(hook), Some(401));
    assert_eq!(gw.spans.scope_of(edge), encore_telemetry::scope::RUNTIME);
    assert_eq!(gw.spans.scope_of(hook), encore_telemetry::scope::RUNTIME);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edits_and_request_context_reach_the_service_and_the_mark_says_so() {
    let log = log();
    let auth = authenticating(&log);
    let mut setup = Setup::new().await;
    setup.check_propagation = true;
    setup.middleware = vec![auth.spec(Hooks::REQUEST, r#"{"headers": ["authorization"]}"#)];
    let gw = setup.serve().await;

    // A client cannot set Request Context: its fields are stripped, and
    // only the Middleware's go on.
    let resp = send(
        gw.external,
        "GET /users/1 HTTP/1.1\r\nhost: api.example.com\r\nauthorization: Bearer t\r\n\
         x-encore-meta-ctx-user: e30\r\nx-encore-meta-ctx-plan: e30\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let head = setup.users.only_raw();
    assert!(
        head.contains(&format!("x-encore-meta-ctx-user: {USER}\r\n")),
        "{head}"
    );
    assert!(!head.contains("x-encore-meta-ctx-plan"), "{head}");
    assert!(head.to_lowercase().contains("x-user-id: 42"), "{head}");
    assert!(!head.to_lowercase().contains("authorization"), "{head}");
    assert_eq!(tracestate_of(&head.to_lowercase()), Some("encore=rc"));

    let seen = auth.seen.lock().unwrap()[0].clone();
    assert_eq!(seen.gateway, "api");
    assert_eq!(seen.route, "/users/{id}");
    assert_eq!(seen.params, [("id".to_string(), "1".to_string())]);
    assert_eq!(
        seen.headers,
        [("authorization".to_string(), "Bearer t".to_string())]
    );

    let spans = edge_spans(&gw, 3).await;
    assert_eq!(attr(server(&spans), "app.tenant"), Some("acme"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_context_relayed_to_another_container_is_signed() {
    let log = log();
    let auth = authenticating(&log);
    let mut setup = Setup::signing().await;
    setup.middleware = vec![auth.spec(Hooks::REQUEST, "{}")];
    let gw = setup.serve().await;

    let resp = send(
        gw.external,
        "POST /orders HTTP/1.1\r\nhost: api.example.com\r\ncontent-length: 0\r\n\
         x-encore-meta-ctx-plan: e30\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let head = setup.orders.only_raw();
    let field = format!("x-encore-meta-ctx-user: {USER}\r\n");
    assert!(head.contains(&field), "{head}");
    assert!(!head.contains("x-encore-meta-ctx-plan"), "{head}");
    assert!(verifies(&head, 2, "orders"), "{head}");
    // The signature covers the field: without it, or with another value,
    // the call is refused there.
    assert!(!verifies(&head.replace(&field, ""), 2, "orders"));
    assert!(!verifies(
        &head.replace(&field, "x-encore-meta-ctx-user: e30\r\n"),
        2,
        "orders"
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_public_routed_requests_reach_middleware() {
    let log = log();
    let all = Arc::new(Scripted::new("all", &log));
    let mut setup = Setup::signing().await;
    setup.middleware = vec![all.spec(Hooks::ALL, "{}")];
    let gw = setup.serve().await;

    // A verified call from another container.
    let resp = send(gw.external, &verified_call("")).await;
    assert_eq!(status(&resp), "200", "{resp}");
    // A push, relayed to the container its service runs in.
    let resp = send(
        gw.external,
        "POST /__encore/pubsub/push/sub:ship HTTP/1.1\r\nhost: container-b\r\n\
         content-length: 0\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    // A preflight, a route miss, a wrong method, healthz.
    for head in [
        "OPTIONS /users/1 HTTP/1.1\r\nhost: api.example.com\r\n\
         origin: https://app.example.com\r\naccess-control-request-method: GET\r\n",
        "GET /nowhere HTTP/1.1\r\nhost: api.example.com\r\n",
        "DELETE /users/1 HTTP/1.1\r\nhost: api.example.com\r\n",
        "GET /__encore/healthz HTTP/1.1\r\nhost: api.example.com\r\n",
    ] {
        send(gw.external, head).await;
    }
    // Through egress.
    let resp = send(gw.egress, "GET /users/3 HTTP/1.1\r\nhost: 127.0.0.1\r\n").await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert!(entries(&log).is_empty(), "{:?}", entries(&log));

    // A public, routed request does.
    let resp = send(
        gw.external,
        "GET /users/1 HTTP/1.1\r\nhost: api.example.com\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    all.completed(1).await;
    let calls = entries(&log);
    for hook in ["all:request", "all:response", "all:complete"] {
        assert!(calls.iter().any(|c| c == hook), "{calls:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn response_hooks_edit_in_reverse_order() {
    let log = log();
    let outer =
        Arc::new(Scripted::new("outer", &log).editing_responses(vec![add("x-order", "outer")]));
    let inner =
        Arc::new(Scripted::new("inner", &log).editing_responses(vec![add("x-order", "inner")]));
    let mut setup = Setup::new().await;
    setup.middleware = vec![
        outer.spec(Hooks::REQUEST | Hooks::RESPONSE, "{}"),
        inner.spec(Hooks::RESPONSE, "{}"),
    ];
    let gw = setup.serve().await;

    let resp = send(
        gw.external,
        "GET /users/1 HTTP/1.1\r\nhost: api.example.com\r\norigin: https://app.example.com\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let lower = resp.to_lowercase();
    let order: Vec<&str> = lower
        .lines()
        .filter_map(|l| l.strip_prefix("x-order: "))
        .collect();
    assert_eq!(order, ["inner", "outer"], "{resp}");
    // And CORS after them.
    assert!(
        lower.contains("access-control-allow-origin: https://app.example.com"),
        "{resp}"
    );

    let spans = edge_spans(&gw, 5).await;
    let edge = server(&spans);
    for name in [
        "middleware outer request",
        "middleware inner response",
        "middleware outer response",
    ] {
        let span = spans.iter().find(|s| s.name == name).expect(name);
        assert_eq!(span.parent_span_id, edge.span_id, "{name}");
        assert!(!is_error(span), "{name}");
    }
}

/// A Middleware that takes a second, deadlined at 50ms, failing `on_error`.
fn slow(log: &Log, on_error: OnError) -> MiddlewareSpec {
    let slow = Arc::new(Scripted::new("slow", log).taking(Duration::from_secs(1)));
    MiddlewareSpec {
        timeout: Duration::from_millis(50),
        on_error,
        ..slow.spec(Hooks::REQUEST, "{}")
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_middleware_past_its_deadline_fails_closed_or_open() {
    let log = log();
    let mut setup = Setup::new().await;
    setup.middleware = vec![slow(&log, OnError::FailClosed)];
    let gw = setup.serve().await;
    let resp = send(
        gw.external,
        "GET /users/1 HTTP/1.1\r\nhost: api.example.com\r\norigin: https://app.example.com\r\n",
    )
    .await;
    assert_eq!(status(&resp), "503", "{resp}");
    assert_eq!(
        body(&resp),
        error("unavailable", "the service is currently unavailable")
    );
    assert!(
        resp.to_lowercase()
            .contains("access-control-allow-origin: https://app.example.com"),
        "{resp}"
    );
    assert_eq!(setup.users.count(), 0);
    let spans = edge_spans(&gw, 2).await;
    let edge = server(&spans);
    assert_eq!(attr(edge, "error.type"), Some("middleware_failed"));
    assert_eq!(attr(edge, "encore.middleware.failure"), Some("timeout"));
    let hook = spans
        .iter()
        .find(|s| s.name == "middleware slow request")
        .unwrap();
    assert!(is_error(hook));

    let mut setup = Setup::new().await;
    setup.middleware = vec![slow(&log, OnError::FailOpen)];
    let gw = setup.serve().await;
    let resp = send(
        gw.external,
        "GET /users/1 HTTP/1.1\r\nhost: api.example.com\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert_eq!(setup.users.count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn complete_reaches_middleware_for_requests_that_failed_upstream() {
    let log = log();
    let meter = Arc::new(Scripted::new("meter", &log));
    let mut setup = Setup::new().await;
    // Nothing listens where users is said to be.
    setup.users.addr = unreachable();
    setup.middleware = vec![meter.spec(Hooks::REQUEST_BODY | Hooks::COMPLETE, "{}")];
    let gw = setup.serve().await;

    let resp = send(
        gw.external,
        "GET /users/1 HTTP/1.1\r\nhost: api.example.com\r\n",
    )
    .await;
    assert_eq!(status(&resp), "502", "{resp}");
    let completed = meter.completed(1).await;
    assert_eq!(completed[0].status, 502);
    assert!(completed[0].error.is_some(), "{completed:?}");
    assert_eq!(completed[0].rejected_by, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn response_hooks_see_the_gateways_own_error_responses() {
    let log = log();
    let headers =
        Arc::new(Scripted::new("headers", &log).editing_responses(vec![add("x-policy", "set")]));
    let meter = Arc::new(Scripted::new("meter", &log));
    let mut setup = Setup::new().await;
    // Nothing listens where users is said to be, so the gateway answers 502.
    setup.users.addr = unreachable();
    setup.middleware = vec![
        headers.spec(Hooks::RESPONSE, "{}"),
        meter.spec(Hooks::RESPONSE_BODY | Hooks::COMPLETE, "{}"),
    ];
    let gw = setup.serve().await;

    let resp = send(
        gw.external,
        "GET /users/1 HTTP/1.1\r\nhost: api.example.com\r\norigin: https://app.example.com\r\n",
    )
    .await;
    assert_eq!(status(&resp), "502", "{resp}");
    let lower = resp.to_lowercase();
    assert!(lower.contains("x-policy: set"), "{resp}");
    assert!(
        lower.contains("access-control-allow-origin: https://app.example.com"),
        "{resp}"
    );
    let completed = meter.completed(1).await;
    assert!(completed[0].response_body_size > 0, "{completed:?}");
    assert!(
        entries(&log).iter().any(|c| c == "meter:response_body"),
        "{:?}",
        entries(&log)
    );
}

/// With the `api` gateway's CORS off, a preflight is the service's: routed to
/// the service serving its path, though no endpoint declares `OPTIONS`,
/// through Middleware, and answered with the service's CORS headers alone,
/// as every other answer is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_cors_off_a_preflight_reaches_middleware_and_the_service() {
    let log = log();
    let all = Arc::new(Scripted::new("all", &log));
    let mut setup = Setup::new().await;
    setup.users = Recorder::sending(
        "users",
        "access-control-allow-origin: https://mine.example\r\nvary: origin\r\n",
    )
    .await;
    setup.cors = Some(pb::gateway::Cors {
        disabled: true,
        ..Default::default()
    });
    setup.middleware = vec![all.spec(Hooks::REQUEST, "{}")];
    let gw = setup.serve().await;

    for head in [
        "OPTIONS /users/1 HTTP/1.1\r\nhost: api.example.com\r\n\
         origin: https://app.example.com\r\naccess-control-request-method: PATCH\r\n",
        "GET /users/1 HTTP/1.1\r\nhost: api.example.com\r\norigin: https://app.example.com\r\n",
    ] {
        let resp = send(gw.external, head).await;
        assert_eq!(status(&resp), "200", "{resp}");
        let lower = resp.to_lowercase();
        assert_eq!(
            lower.matches("access-control-").count(),
            1,
            "only the service's: {resp}"
        );
        assert!(
            lower.contains("access-control-allow-origin: https://mine.example"),
            "{resp}"
        );
        assert_eq!(lower.matches("vary:").count(), 1, "{resp}");
    }
    let seen = setup.users.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(seen[0].starts_with("OPTIONS /users/1 "), "{seen:?}");
    let requests: Vec<String> = entries(&log)
        .into_iter()
        .filter(|e| e.ends_with(":request"))
        .collect();
    assert_eq!(requests, ["all:request", "all:request"]);

    // A route miss is still the gateway's, with no CORS of its own.
    let resp = send(
        gw.external,
        "OPTIONS /nowhere HTTP/1.1\r\nhost: api.example.com\r\norigin: https://app.example.com\r\n",
    )
    .await;
    assert_eq!(status(&resp), "404", "{resp}");
    assert!(!resp.to_lowercase().contains("access-control-"), "{resp}");
}

/// A Middleware guarding a path sees every request its service would serve
/// there, however valid escapes are encoded, and non-canonical or ambiguous
/// paths reach neither it nor the service under the default policy (ADR 0009).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_path_is_matched_decoded_and_sent_as_it_arrived() {
    let log = log();
    let guard = Arc::new(Scripted::new("guard", &log).deciding(Decision::Respond(
        Rejection::error(401, "unauthenticated", "no token"),
    )));
    let mut spec = guard.spec(Hooks::REQUEST, "{}");
    spec.interest.matches =
        Some(serde_json::from_str(r#"{"path": {"prefix": "/users/a:b"}}"#).unwrap());
    let mut setup = Setup::new().await;
    setup.middleware = vec![spec];
    let gw = setup.serve().await;

    for path in ["/users/a:b", "/users/a%3Ab", "/users/a%3ab/"] {
        let resp = send(
            gw.external,
            &format!("GET {path} HTTP/1.1\r\nhost: api.example.com\r\n"),
        )
        .await;
        assert_eq!(status(&resp), "401", "{path}: {resp}");
    }
    for path in [
        "/users/1%2Fx",
        "/users/1%5Cx",
        "/users/%2E%2E",
        "/users/1%",
        "/users//1",
        "/users/%31",
        "/%75sers/1",
        "/users/1%00",
        "/users/%ff",
    ] {
        let resp = send(
            gw.external,
            &format!("GET {path} HTTP/1.1\r\nhost: api.example.com\r\n"),
        )
        .await;
        assert_eq!(status(&resp), "400", "{path}: {resp}");
        assert!(
            resp.contains(r#""code":"invalid_argument""#),
            "{path}: {resp}"
        );
    }
    let requests = entries(&log)
        .iter()
        .filter(|e| *e == "guard:request")
        .count();
    assert_eq!(requests, 3, "{:?}", entries(&log));

    // Sent on as it arrived.
    let resp = send(
        gw.external,
        "GET /users/2%3a?q=%2F HTTP/1.1\r\nhost: api.example.com\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let seen = setup.users.seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(seen[0].starts_with("GET /users/2%3a?q=%2F "), "{seen:?}");
}

/// With `encoded_slashes` and `duplicate_slashes` set to `normalize`, the
/// container gateway rewrites `%2F` and `//` before routing, Middleware, and
/// forwarding so guarded paths cannot be bypassed and unexposed sub-routes
/// cannot be smuggled (ADR 0009).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn normalized_paths_match_middleware_and_forward_normalized() {
    use pb::gateway::paths::Action;

    let log = log();
    let guard = Arc::new(Scripted::new("guard", &log).deciding(Decision::Respond(
        Rejection::error(401, "unauthenticated", "no token"),
    )));
    let mut spec = guard.spec(Hooks::REQUEST, "{}");
    spec.interest.matches =
        Some(serde_json::from_str(r#"{"path": {"prefix": "/site/secure"}}"#).unwrap());

    let mut setup = Setup::new().await;
    setup.users_routes.push((
        route("/site/{*rest}", "GET", "users"),
        service_route("/site/{*rest}", "GET", "Site"),
    ));
    setup.paths = Some(pb::gateway::Paths {
        encoded_slashes: Action::Normalize as i32,
        duplicate_slashes: Action::Normalize as i32,
    });
    setup.middleware = vec![spec];
    let gw = setup.serve().await;

    // `%2F` and `//` normalize to `/site/secure/data` -> guard catches them.
    for path in [
        "/site/secure%2Fdata",
        "/site//secure//data",
        "//site%2F%2Fsecure%2fdata",
    ] {
        let resp = send(
            gw.external,
            &format!("GET {path} HTTP/1.1\r\nhost: api.example.com\r\n"),
        )
        .await;
        assert_eq!(status(&resp), "401", "{path}: {resp}");
    }

    // `/users/1%2Finternal` normalizes to `/users/1/internal` -> 404 (does not
    // match `/users/{id}`).
    let resp = send(
        gw.external,
        "GET /users/1%2Finternal HTTP/1.1\r\nhost: api.example.com\r\n",
    )
    .await;
    assert_eq!(status(&resp), "404", "{resp}");

    // Unprotected normalized path reaches upstream already normalized, query kept.
    let resp = send(
        gw.external,
        "GET /site//public%2Fpage?q=%2F HTTP/1.1\r\nhost: api.example.com\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let seen = setup.users.seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(
        seen[0].starts_with("GET /site/public/page?q=%2F "),
        "{seen:?}"
    );
}
