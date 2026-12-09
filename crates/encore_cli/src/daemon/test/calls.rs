//! Where a test process's service calls go, and its requests to the app's
//! gateways and frontends: an endpoint that answers every request with an
//! error.
//!
//! No service runs under `encore test`; a test calls the app's code directly.
//! Its process still needs a base URL for every service, though: a module-level
//! client (`clients.service_client("billing")`) is made as the code is imported, and
//! a lookup with no URL fails there, before any test runs. So the test's
//! service discovery points each service at this endpoint, under the dev
//! dashboard's address, and a call that does reach it is answered with an error
//! that says what was called and that the test should mock the client instead.
//!
//! No gateway or frontend runs either, but the code a test calls may look one's
//! URL up (`env.gateway("api").url`), to build a link with it rather than to
//! request it. So each is given a URL here too, under a path of its own kind: a
//! gateway may have its hosting service's name.
//!
//! It is served beside the dashboard rather than on a listener of its own: the
//! daemon already serves HTTP there for as long as it runs, and the endpoint
//! starts nothing and reads nothing. It is outside the API's guard (see
//! [`web`](crate::daemon::api::web)): it has nothing to guard, and a call is
//! no browser's.

use axum::extract::Request;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;

/// The status a call is answered with: the call is not one this process can
/// make, so not one to retry either.
const STATUS: StatusCode = StatusCode::NOT_IMPLEMENTED;

/// What a test process is given a URL for that nothing serves under
/// `encore test`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Service,
    Gateway,
    Frontend,
}

impl Target {
    const ALL: [Target; 3] = [Target::Service, Target::Gateway, Target::Frontend];

    /// Where the endpoint answers requests to this kind, under the daemon's
    /// HTTP address: one named `name` is at `<address><path>/<name>`.
    fn path(self) -> &'static str {
        match self {
            Target::Service => "/__encore/test-calls",
            Target::Gateway => "/__encore/test-gateways",
            Target::Frontend => "/__encore/test-frontends",
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Target::Service => "service",
            Target::Gateway => "gateway",
            Target::Frontend => "frontend",
        }
    }

    /// The URL a test process reaches the one named `name` at, given the
    /// daemon's HTTP base (`http://127.0.0.1:9400`).
    pub fn url(self, http_base: &str, name: &str) -> String {
        format!(
            "{}{}/{}",
            http_base.trim_end_matches('/'),
            self.path(),
            crate::daemon::dash::url_segment(name)
        )
    }
}

/// The endpoint's routes: any method, at any path under each target's.
pub fn routes() -> axum::Router {
    let mut router = axum::Router::new();
    for target in Target::ALL {
        let path = target.path();
        let handler = any(move |request: Request| answer(target, request));
        router = router
            .route(path, handler.clone())
            .route(&format!("{path}/"), handler.clone())
            .route(&format!("{path}/{{*rest}}"), handler);
    }
    router
}

/// Answers a call with the error saying why it cannot be made.
async fn answer(target: Target, request: Request) -> Response {
    let rest = request
        .uri()
        .path()
        .strip_prefix(target.path())
        .unwrap_or_default()
        .trim_start_matches('/');
    let (name, path) = match rest.split_once('/') {
        Some((name, path)) => (name, format!("/{path}")),
        None => (rest, "/".to_string()),
    };
    let name = percent_decode(name);
    let method = request.method();
    let noun = target.noun();
    tracing::debug!(%name, %method, path, "encore test: a test called a {noun}");

    let called = if name.is_empty() {
        format!("{method} {path}")
    } else {
        format!("the {name:?} {noun} ({method} {path})")
    };
    let message = match target {
        Target::Service if name.is_empty() => format!(
            "service calls are not available under `encore test`: no service runs, \
             and this test called {called}. Mock the service's client in the test."
        ),
        Target::Service => format!(
            "service calls are not available under `encore test`: no service runs, \
             and this test called {called}. Mock the client for {name:?} in the test."
        ),
        Target::Gateway | Target::Frontend => format!(
            "{noun}s are not served under `encore test`: no {noun} runs, and this test \
             called {called}. Stub what sends the request in the test, or send it from \
             a system test, where the app runs."
        ),
    };
    let body = serde_json::json!({
        "code": "unimplemented",
        "message": message,
        "details": null,
    });
    (
        STATUS,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

/// `segment` with its `%XX` escapes decoded, as [`Target::url`] escaped it.
fn percent_decode(segment: &str) -> String {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let hex = |b: u8| (b as char).to_digit(16);
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push((high * 16 + low) as u8);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Method;
    use tower::ServiceExt;

    /// Sends `method` to `path`, returning the status, the content type and
    /// the body, which is null for a HEAD: it has none.
    async fn call(method: Method, path: &str) -> (StatusCode, String, serde_json::Value) {
        let head = method == Method::HEAD;
        let request = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .body(Body::from("{\"x\":1}"))
            .unwrap();
        let response = routes().oneshot(request).await.unwrap();
        let status = response.status();
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        if head {
            assert!(body.is_empty(), "{path}");
            return (status, content_type, serde_json::Value::Null);
        }
        (status, content_type, serde_json::from_slice(&body).unwrap())
    }

    #[test]
    fn a_url_is_the_name_under_its_kind_s_path() {
        for (target, url) in [
            (
                Target::Service,
                "http://127.0.0.1:9400/__encore/test-calls/billing",
            ),
            (
                Target::Gateway,
                "http://127.0.0.1:9400/__encore/test-gateways/billing",
            ),
            (
                Target::Frontend,
                "http://127.0.0.1:9400/__encore/test-frontends/billing",
            ),
        ] {
            assert_eq!(target.url("http://127.0.0.1:9400", "billing"), url);
            assert_eq!(target.url("http://127.0.0.1:9400/", "billing"), url);
        }
    }

    #[tokio::test]
    async fn a_request_to_a_gateway_or_frontend_is_answered_with_an_error_naming_it() {
        for (path, called) in [
            (
                "/__encore/test-gateways/api/webhooks/stripe",
                "the \"api\" gateway (POST /webhooks/stripe)",
            ),
            (
                "/__encore/test-gateways/api",
                "the \"api\" gateway (POST /)",
            ),
            (
                "/__encore/test-frontends/web/login",
                "the \"web\" frontend (POST /login)",
            ),
            ("/__encore/test-frontends", "POST /"),
        ] {
            let (status, content_type, body) = call(Method::POST, path).await;
            assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{path}");
            assert_eq!(content_type, "application/json", "{path}");
            assert_eq!(body["code"], "unimplemented");
            let message = body["message"].as_str().unwrap();
            assert!(message.contains("`encore test`"), "{message}");
            assert!(message.contains(&format!("called {called}.")), "{message}");
            assert!(message.contains("system test"), "{message}");
        }
    }

    #[tokio::test]
    async fn every_call_is_answered_with_an_error_naming_the_service_and_path() {
        for method in [
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::HEAD,
            Method::OPTIONS,
        ] {
            for (path, service, called) in [
                (
                    "/__encore/test-calls/billing/invoices/42",
                    "billing",
                    "/invoices/42",
                ),
                (
                    "/__encore/test-calls/billing/invoices?x=1",
                    "billing",
                    "/invoices",
                ),
                ("/__encore/test-calls/billing/", "billing", "/"),
                ("/__encore/test-calls/billing", "billing", "/"),
                ("/__encore/test-calls/my%20svc/a", "my svc", "/a"),
            ] {
                let (status, content_type, body) = call(method.clone(), path).await;
                assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{method} {path}");
                assert_eq!(content_type, "application/json", "{method} {path}");
                if method == Method::HEAD {
                    continue;
                }
                assert_eq!(body["code"], "unimplemented");
                assert_eq!(body["details"], serde_json::Value::Null);
                let message = body["message"].as_str().unwrap();
                assert!(message.contains("`encore test`"), "{message}");
                assert!(message.contains(&format!("{service:?}")), "{message}");
                assert!(
                    message.contains(&format!("({method} {called})")),
                    "{message}"
                );
                assert!(message.contains("Mock the client"), "{message}");
            }
        }
    }

    #[tokio::test]
    async fn a_call_with_no_service_is_answered_too() {
        for path in ["/__encore/test-calls", "/__encore/test-calls/"] {
            let (status, _, body) = call(Method::GET, path).await;
            assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
            assert_eq!(body["code"], "unimplemented");
        }
    }
}
