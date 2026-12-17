use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use bytes::Bytes;
use pingora::http::{RequestHeader, ResponseHeader};
use tokio::sync::Notify;

use super::predicate::{Pred, Probe, RouteFacts};
use super::*;
use crate::router::{Route, Router};
use encore_reqauth::reqctx;

fn route(path: &str, methods: &[&str], service: &str) -> Route {
    Route {
        path: path.to_string(),
        methods: methods.iter().map(|m| m.to_string()).collect(),
        service: service.to_string(),
        service_path: String::new(),
    }
}

fn json<T: serde::de::DeserializeOwned>(s: &str) -> T {
    serde_json::from_str(s).unwrap_or_else(|err| panic!("{s}: {err}"))
}

// --- Interest as JSON ---------------------------------------------------

#[test]
fn an_interest_round_trips_through_json() {
    let source = r#"{
        "hooks": ["request", "requestBody", "response", "responseBody", "complete"],
        "match": {"all": [
            {"service": ["users", "billing"]},
            {"anyOf": [
                {"route": {"method": "GET", "template": "/users/{id}"}},
                {"route": {"template": "/billing"}},
                {"method": ["POST"]}
            ]},
            {"not": {"path": {"prefix": "/admin"}}},
            {"path": {"exact": "/x"}},
            {"path": {"glob": "/users/*/posts/**"}},
            {"header": {"name": "authorization", "cond": {"present": true}}},
            {"header": {"name": "x-debug", "cond": {"absent": true}}},
            {"query": {"name": "v", "cond": {"equals": "2"}}},
            {"query": {"name": "lang", "cond": {"oneOf": ["en", "sv"]}}},
            {"cookie": {"name": "session", "cond": {"prefix": "s_"}}},
            {"cookie": {"name": "plan", "cond": {"regex": "pro|team"}}}
        ]},
        "reads": {"headers": ["authorization"], "query": ["*"], "cookies": ["session"], "responseHeaders": []}
    }"#;
    let interest: Interest = json(source);
    assert_eq!(interest.hooks, Hooks::ALL);
    assert_eq!(interest.reads.query, ReadSet::All);
    assert_eq!(
        interest.reads.headers,
        ReadSet::Names(vec!["authorization".to_string()])
    );
    let Some(Match::All(ms)) = &interest.matches else {
        panic!("{interest:?}");
    };
    assert_eq!(
        ms[5],
        Match::Header(FieldMatch {
            name: "authorization".to_string(),
            cond: Cond::Present
        })
    );

    let encoded = serde_json::to_value(&interest).unwrap();
    assert_eq!(
        encoded,
        serde_json::from_str::<serde_json::Value>(source).unwrap()
    );
    let decoded: Interest = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, interest);
}

#[test]
fn an_interest_without_a_match_or_reads_matches_everything_and_reads_nothing() {
    let interest: Interest = json(r#"{"hooks": ["complete"]}"#);
    assert_eq!(interest.matches, None);
    assert_eq!(interest.reads, Reads::default());
    assert!(interest.reads.headers.is_empty());
    assert_eq!(
        serde_json::to_string(&interest).unwrap(),
        r#"{"hooks":["complete"],"reads":{"headers":[],"query":[],"cookies":[],"responseHeaders":[]}}"#
    );
}

#[test]
fn an_interest_refuses_what_it_does_not_know() {
    for bad in [
        // A misspelt `match` must not widen it to every request.
        r#"{"hooks": ["request"], "matches": {"service": ["a"]}}"#,
        r#"{"hooks": ["sometimes"]}"#,
        r#"{"hooks": ["request"], "match": {"service": ["a"], "method": ["GET"]}}"#,
        r#"{"hooks": ["request"], "match": {"header": {"name": "a", "cond": {"present": false}}}}"#,
        r#"{"hooks": ["request"], "match": {"header": {"name": "a", "cond": {"equals": "x", "prefix": "y"}}}}"#,
        r#"{"hooks": ["request"], "reads": {"header": ["a"]}}"#,
    ] {
        assert!(serde_json::from_str::<Interest>(bad).is_err(), "{bad}");
    }
}

#[test]
fn a_spec_reads_from_json_with_defaults() {
    let handler: Arc<dyn Middleware> = Arc::new(Noop);
    let spec = MiddlewareSpec::from_json(
        r#"{"name": "auth", "interest": {"hooks": ["request"]}}"#,
        handler.clone(),
    )
    .unwrap();
    assert_eq!(spec.name, "auth");
    assert_eq!(spec.timeout, MiddlewareSpec::DEFAULT_TIMEOUT);
    assert_eq!(spec.max_concurrency, None);
    assert_eq!(spec.on_error, OnError::FailClosed);

    let spec = MiddlewareSpec::from_json(
        r#"{"name": "auth", "interest": {"hooks": ["request"]}, "timeoutMs": 250,
            "maxConcurrency": 8, "onError": "failOpen"}"#,
        handler.clone(),
    )
    .unwrap();
    assert_eq!(spec.timeout, Duration::from_millis(250));
    assert_eq!(spec.max_concurrency, Some(8));
    assert_eq!(spec.on_error, OnError::FailOpen);

    assert!(matches!(
        MiddlewareSpec::from_json(r#"{"name": "auth"}"#, handler),
        Err(Error::Json(_))
    ));
}

// --- Partial evaluation -------------------------------------------------

/// What partial evaluation leaves of `m` for `route` at `method`.
fn partial(m: &str, route: &Route, method: Option<&str>) -> &'static str {
    let pred = Pred::compile(&json(m)).unwrap();
    match pred.partial(&RouteFacts::new(route, method)) {
        Pred::True => "true",
        Pred::False => "false",
        _ => "residual",
    }
}

#[test]
fn partial_evaluation_decides_what_a_route_knows() {
    let user = route("/users/{id}", &["GET", "DELETE"], "users");
    let any = route("/graphql", &[], "gql");
    let admin = route("/admin/stats", &["GET"], "admin");
    let files = route("/files/{*path}", &["GET"], "files");
    let page = route("/site/{*rest}", &["GET", "HEAD"], "site");
    let ping = route("/ping", &["HEAD"], "ping");

    let header_a = r#"{"header": {"name": "a", "cond": {"present": true}}}"#;
    let cases: &[(String, &Route, Option<&str>, &str)] = &[
        // Service.
        (
            r#"{"service": ["users"]}"#.into(),
            &user,
            Some("GET"),
            "true",
        ),
        (
            r#"{"service": ["billing"]}"#.into(),
            &user,
            Some("GET"),
            "false",
        ),
        // Route: parameter names do not matter; a method does.
        (
            r#"{"route": {"template": "/users/{userId}"}}"#.into(),
            &user,
            Some("GET"),
            "true",
        ),
        (
            r#"{"route": {"method": "DELETE", "template": "/users/{x}"}}"#.into(),
            &user,
            Some("GET"),
            "false",
        ),
        (
            r#"{"route": {"method": "delete", "template": "/users/{x}"}}"#.into(),
            &user,
            Some("DELETE"),
            "true",
        ),
        (
            r#"{"route": {"template": "/users"}}"#.into(),
            &user,
            Some("GET"),
            "false",
        ),
        (
            r#"{"route": {"method": "POST", "template": "/graphql"}}"#.into(),
            &any,
            None,
            "residual",
        ),
        // Method: known for a route listing its methods, not otherwise.
        (
            r#"{"method": ["GET", "PUT"]}"#.into(),
            &user,
            Some("GET"),
            "true",
        ),
        (r#"{"method": ["PUT"]}"#.into(), &user, Some("GET"), "false"),
        (r#"{"method": ["POST"]}"#.into(), &any, None, "residual"),
        // GET takes HEAD, which services answer with the GET handler; not
        // the other way around. A route made from a GET endpoint lists HEAD
        // beside it, as `page` does.
        (r#"{"method": ["GET"]}"#.into(), &page, Some("HEAD"), "true"),
        (
            r#"{"method": ["HEAD"]}"#.into(),
            &page,
            Some("GET"),
            "false",
        ),
        (
            r#"{"route": {"method": "GET", "template": "/site/{*rest}"}}"#.into(),
            &page,
            Some("HEAD"),
            "true",
        ),
        (
            r#"{"not": {"method": ["GET"]}}"#.into(),
            &page,
            Some("HEAD"),
            "false",
        ),
        // A route answering only HEAD has no GET handler for it to stand for.
        (
            r#"{"method": ["GET"]}"#.into(),
            &ping,
            Some("HEAD"),
            "false",
        ),
        (
            r#"{"route": {"method": "GET", "template": "/ping"}}"#.into(),
            &ping,
            Some("HEAD"),
            "false",
        ),
        (
            r#"{"method": ["HEAD"]}"#.into(),
            &ping,
            Some("HEAD"),
            "true",
        ),
        // A literal template's path is known, trailing slash and all.
        (
            r#"{"path": {"exact": "/admin/stats"}}"#.into(),
            &admin,
            Some("GET"),
            "true",
        ),
        (
            r#"{"path": {"exact": "/admin/stats/"}}"#.into(),
            &admin,
            Some("GET"),
            "true",
        ),
        (
            r#"{"path": {"exact": "/admin"}}"#.into(),
            &admin,
            Some("GET"),
            "false",
        ),
        (
            r#"{"path": {"prefix": "/admin"}}"#.into(),
            &admin,
            Some("GET"),
            "true",
        ),
        (
            r#"{"path": {"prefix": "/adm"}}"#.into(),
            &admin,
            Some("GET"),
            "false",
        ),
        (
            r#"{"path": {"prefix": "/"}}"#.into(),
            &admin,
            Some("GET"),
            "true",
        ),
        (
            r#"{"path": {"glob": "/*/stats"}}"#.into(),
            &admin,
            Some("GET"),
            "true",
        ),
        (
            r#"{"path": {"glob": "/admin/**"}}"#.into(),
            &admin,
            Some("GET"),
            "true",
        ),
        (
            r#"{"path": {"glob": "/*"}}"#.into(),
            &admin,
            Some("GET"),
            "false",
        ),
        // A template with parameters: its leading literals decide a prefix
        // they cover, and paths it cannot have.
        (
            r#"{"path": {"prefix": "/users"}}"#.into(),
            &user,
            Some("GET"),
            "true",
        ),
        (
            r#"{"path": {"prefix": "/orders"}}"#.into(),
            &user,
            Some("GET"),
            "false",
        ),
        (
            r#"{"path": {"prefix": "/users/1"}}"#.into(),
            &user,
            Some("GET"),
            "residual",
        ),
        (
            r#"{"path": {"prefix": "/users/1/posts"}}"#.into(),
            &user,
            Some("GET"),
            "false",
        ),
        (
            r#"{"path": {"exact": "/users/1"}}"#.into(),
            &user,
            Some("GET"),
            "residual",
        ),
        (
            r#"{"path": {"exact": "/users"}}"#.into(),
            &user,
            Some("GET"),
            "false",
        ),
        (
            r#"{"path": {"exact": "/users/1/x"}}"#.into(),
            &user,
            Some("GET"),
            "false",
        ),
        (
            r#"{"path": {"exact": "/orders/1"}}"#.into(),
            &user,
            Some("GET"),
            "false",
        ),
        (
            r#"{"path": {"exact": "/files"}}"#.into(),
            &files,
            Some("GET"),
            "residual",
        ),
        (
            r#"{"path": {"exact": "/files/a/b/c"}}"#.into(),
            &files,
            Some("GET"),
            "residual",
        ),
        (
            r#"{"path": {"exact": "/other/a"}}"#.into(),
            &files,
            Some("GET"),
            "false",
        ),
        (
            r#"{"path": {"prefix": "/files/a"}}"#.into(),
            &files,
            Some("GET"),
            "residual",
        ),
        (
            r#"{"path": {"glob": "/users/*"}}"#.into(),
            &user,
            Some("GET"),
            "residual",
        ),
        // Headers, query and cookies are only known per request.
        (header_a.into(), &admin, Some("GET"), "residual"),
        (
            r#"{"query": {"name": "a", "cond": {"present": true}}}"#.into(),
            &admin,
            Some("GET"),
            "residual",
        ),
        (
            r#"{"cookie": {"name": "a", "cond": {"present": true}}}"#.into(),
            &admin,
            Some("GET"),
            "residual",
        ),
        // Combinators simplify around what is known.
        (r#"{"all": []}"#.into(), &admin, Some("GET"), "true"),
        (r#"{"anyOf": []}"#.into(), &admin, Some("GET"), "false"),
        (
            format!(r#"{{"all": [{{"service": ["admin"]}}, {header_a}]}}"#),
            &admin,
            Some("GET"),
            "residual",
        ),
        (
            format!(r#"{{"all": [{{"service": ["x"]}}, {header_a}]}}"#),
            &admin,
            Some("GET"),
            "false",
        ),
        (
            format!(r#"{{"anyOf": [{{"service": ["admin"]}}, {header_a}]}}"#),
            &admin,
            Some("GET"),
            "true",
        ),
        (
            format!(r#"{{"anyOf": [{{"service": ["x"]}}, {header_a}]}}"#),
            &admin,
            Some("GET"),
            "residual",
        ),
        (
            r#"{"not": {"service": ["x"]}}"#.into(),
            &admin,
            Some("GET"),
            "true",
        ),
        (
            format!(r#"{{"not": {header_a}}}"#),
            &admin,
            Some("GET"),
            "residual",
        ),
    ];
    for (m, route, method, want) in cases {
        assert_eq!(
            partial(m, route, *method),
            *want,
            "{m} on {} {method:?}",
            route.path
        );
    }
}

#[test]
fn compiling_refuses_invalid_matches() {
    for bad in [
        r#"{"header": {"name": "a", "cond": {"regex": "("}}}"#,
        r#"{"header": {"name": "bad name", "cond": {"present": true}}}"#,
        r#"{"method": ["G E T"]}"#,
        r#"{"path": {"prefix": "admin"}}"#,
        r#"{"path": {"glob": "/users/a*"}}"#,
        r#"{"route": {"template": "users"}}"#,
        r#"{"query": {"name": "", "cond": {"present": true}}}"#,
        // A client's to send, until the gateway strips it after matching.
        r#"{"header": {"name": "x-encore-service", "cond": {"absent": true}}}"#,
        r#"{"not": {"header": {"name": "X-Encore-Meta-Ctx-User", "cond": {"present": true}}}}"#,
        r#"{"header": {"name": "x_encore_meta_ctx_user", "cond": {"present": true}}}"#,
    ] {
        assert!(Pred::compile(&json(bad)).is_err(), "{bad}");
    }
}

// --- Residual evaluation ------------------------------------------------

fn header(method: &str, uri: &str, headers: &[(&str, &str)]) -> RequestHeader {
    let mut req = RequestHeader::build(method, uri.as_bytes(), None).unwrap();
    for (name, value) in headers {
        req.append_header(name.to_string(), *value).unwrap();
    }
    req
}

/// Whether `m` holds for the request, evaluated as a residual.
fn holds(m: &str, req: &RequestHeader) -> bool {
    let pred = Pred::compile(&json(m)).unwrap();
    let probe = Probe::new(
        req.method.as_str(),
        req.uri.path(),
        &req.headers,
        req.uri.query(),
    );
    pred.eval(&probe)
}

#[test]
fn residuals_evaluate_headers_query_and_cookies() {
    let req = header(
        "POST",
        "/users/1/posts/2?v=2&lang=sv&q=a+b%21&flag&v=3",
        &[
            ("Authorization", "Bearer abc"),
            ("X-Multi", "one"),
            ("X-Multi", "two"),
            ("Cookie", "session=s_123; plan=\"pro\""),
            ("Cookie", "other=1"),
        ],
    );
    let cases: &[(&str, bool)] = &[
        (
            r#"{"header": {"name": "authorization", "cond": {"present": true}}}"#,
            true,
        ),
        (
            r#"{"header": {"name": "AUTHORIZATION", "cond": {"prefix": "Bearer "}}}"#,
            true,
        ),
        (
            r#"{"header": {"name": "authorization", "cond": {"equals": "bearer abc"}}}"#,
            false,
        ),
        (
            r#"{"header": {"name": "x-none", "cond": {"absent": true}}}"#,
            true,
        ),
        (
            r#"{"header": {"name": "authorization", "cond": {"absent": true}}}"#,
            false,
        ),
        (
            r#"{"header": {"name": "x-multi", "cond": {"equals": "two"}}}"#,
            true,
        ),
        (
            r#"{"header": {"name": "x-multi", "cond": {"oneOf": ["three", "one"]}}}"#,
            true,
        ),
        // A regex matches the whole value.
        (
            r#"{"header": {"name": "authorization", "cond": {"regex": "Bearer [a-z]+"}}}"#,
            true,
        ),
        (
            r#"{"header": {"name": "authorization", "cond": {"regex": "Bearer"}}}"#,
            false,
        ),
        (
            r#"{"header": {"name": "authorization", "cond": {"regex": "abc|Bearer abc"}}}"#,
            true,
        ),
        (r#"{"query": {"name": "v", "cond": {"equals": "3"}}}"#, true),
        (
            r#"{"query": {"name": "q", "cond": {"equals": "a b!"}}}"#,
            true,
        ),
        (
            r#"{"query": {"name": "flag", "cond": {"present": true}}}"#,
            true,
        ),
        (
            r#"{"query": {"name": "Flag", "cond": {"present": true}}}"#,
            false,
        ),
        (
            r#"{"query": {"name": "lang", "cond": {"oneOf": ["en"]}}}"#,
            false,
        ),
        (
            r#"{"cookie": {"name": "session", "cond": {"prefix": "s_"}}}"#,
            true,
        ),
        (
            r#"{"cookie": {"name": "plan", "cond": {"equals": "pro"}}}"#,
            true,
        ),
        (
            r#"{"cookie": {"name": "other", "cond": {"present": true}}}"#,
            true,
        ),
        (
            r#"{"cookie": {"name": "missing", "cond": {"absent": true}}}"#,
            true,
        ),
        (r#"{"method": ["POST"]}"#, true),
        (r#"{"method": ["GET"]}"#, false),
    ];
    for (m, want) in cases {
        assert_eq!(holds(m, &req), *want, "{m}");
    }
}

#[test]
fn residuals_evaluate_paths_by_segment() {
    let cases: &[(&str, &str, bool)] = &[
        (r#"{"path": {"prefix": "/admin"}}"#, "/admin", true),
        (r#"{"path": {"prefix": "/admin"}}"#, "/admin/", true),
        (r#"{"path": {"prefix": "/admin"}}"#, "/admin/users/1", true),
        (
            r#"{"path": {"prefix": "/admin"}}"#,
            "/administrators",
            false,
        ),
        (r#"{"path": {"prefix": "/admin/"}}"#, "/admin", true),
        (r#"{"path": {"exact": "/admin"}}"#, "/admin/", true),
        (r#"{"path": {"exact": "/admin"}}"#, "/admin/x", false),
        (r#"{"path": {"exact": "/"}}"#, "/", true),
        (
            r#"{"path": {"glob": "/users/*/posts"}}"#,
            "/users/1/posts",
            true,
        ),
        (
            r#"{"path": {"glob": "/users/*/posts"}}"#,
            "/users/posts",
            false,
        ),
        (
            r#"{"path": {"glob": "/users/*/posts"}}"#,
            "/users/1/2/posts",
            false,
        ),
        (r#"{"path": {"glob": "/users/**"}}"#, "/users", true),
        (r#"{"path": {"glob": "/users/**"}}"#, "/users/1/2/3", true),
        (r#"{"path": {"glob": "/**/posts/*"}}"#, "/a/b/posts/7", true),
        (r#"{"path": {"glob": "/**/posts/*"}}"#, "/posts/7", true),
        (r#"{"path": {"glob": "/**/posts/*"}}"#, "/a/posts", false),
        (r#"{"path": {"glob": "/**/**/x"}}"#, "/x", true),
        (r#"{"path": {"glob": "/**"}}"#, "/", true),
        (r#"{"path": {"glob": "/"}}"#, "/a", false),
        (r#"{"path": {"glob": "/a/**/a"}}"#, "/a", false),
        (r#"{"path": {"glob": "/a/**/a"}}"#, "/a/a", true),
        (r#"{"path": {"glob": "/a/*/b"}}"#, "/a//b", true),
        // Interior runs must match in order without consuming the suffix.
        (r#"{"path": {"glob": "/**/a/**/b/**/c"}}"#, "/b/a/c", false),
        (r#"{"path": {"glob": "/**/a/**/b/**/c"}}"#, "/a/a/b/c", true),
        (r#"{"path": {"glob": "/**/a/*/**/b"}}"#, "/a/b", false),
        (r#"{"path": {"glob": "/**/a/*/**/b"}}"#, "/x/a/y/b/", true),
        (r#"{"path": {"glob": "/**/a/b/**"}}"#, "/a/a/b/c", true),
    ];
    for (m, path, want) in cases {
        assert_eq!(holds(m, &header("GET", path, &[])), *want, "{m} on {path}");
    }
}

// --- Running a chain ----------------------------------------------------

type Log = Arc<Mutex<Vec<String>>>;

/// What a test Middleware's `request` hook does.
#[derive(Clone)]
enum Act {
    Pass(Continue),
    Respond(Rejection),
    Fail,
    /// Fails as having run out of time where its binding runs it.
    TimedOut,
    Panic,
    Sleep(Duration),
    /// Waits to be notified, then lets the request through.
    Wait(Arc<Notify>),
}

/// A Middleware that does what it is told, and logs each call as
/// `<name>:<hook>`.
struct Mw {
    name: &'static str,
    log: Log,
    act: Act,
    response: Vec<HeaderEdit>,
    seen: Mutex<Vec<RequestView>>,
    responses: Mutex<Vec<ResponseView>>,
    completed: Mutex<Vec<Completed>>,
}

impl Mw {
    fn new(name: &'static str, log: &Log, act: Act) -> Arc<Self> {
        Mw::responding(name, log, act, Vec::new())
    }

    fn responding(name: &'static str, log: &Log, act: Act, response: Vec<HeaderEdit>) -> Arc<Self> {
        Arc::new(Mw {
            name,
            log: log.clone(),
            act,
            response,
            seen: Mutex::default(),
            responses: Mutex::default(),
            completed: Mutex::default(),
        })
    }

    fn pass(name: &'static str, log: &Log) -> Arc<Self> {
        Mw::new(name, log, Act::Pass(Continue::default()))
    }

    fn with_response(name: &'static str, log: &Log, edits: Vec<HeaderEdit>) -> Arc<Self> {
        Mw::responding(name, log, Act::Pass(Continue::default()), edits)
    }

    fn record(&self, hook: &str) {
        self.log
            .lock()
            .unwrap()
            .push(format!("{}:{hook}", self.name));
    }

    fn seen(&self) -> Vec<RequestView> {
        self.seen.lock().unwrap().clone()
    }

    fn completed(&self) -> Vec<Completed> {
        self.completed.lock().unwrap().clone()
    }
}

#[async_trait]
impl Middleware for Mw {
    async fn on_request(&self, req: &RequestView) -> Result<Decision, HookError> {
        self.record("request");
        self.seen.lock().unwrap().push(req.clone());
        match &self.act {
            Act::Pass(cont) => Ok(Decision::Continue(cont.clone())),
            Act::Respond(rejection) => Ok(Decision::Respond(rejection.clone())),
            Act::Fail => Err("no".into()),
            Act::TimedOut => Err(HookError::timed_out("ran out of time")),
            Act::Panic => panic!("boom"),
            Act::Sleep(d) => {
                tokio::time::sleep(*d).await;
                Ok(Decision::proceed())
            }
            Act::Wait(notify) => {
                notify.notified().await;
                Ok(Decision::proceed())
            }
        }
    }

    async fn on_response(
        &self,
        _req: RequestId,
        resp: &ResponseView,
    ) -> Result<Vec<HeaderEdit>, HookError> {
        self.record("response");
        self.responses.lock().unwrap().push(resp.clone());
        Ok(self.response.clone())
    }

    fn on_request_body(&self, _req: RequestId, chunk: &Bytes, end: bool) {
        self.record(&format!("request_body({},{end})", chunk.len()));
    }

    fn on_response_body(&self, _req: RequestId, chunk: &Bytes, end: bool) {
        self.record(&format!("response_body({},{end})", chunk.len()));
    }

    fn on_complete(&self, done: &Completed) {
        self.record("complete");
        self.completed.lock().unwrap().push(done.clone());
    }

    fn on_finish(&self, _req: RequestId) {
        self.record("finish");
    }
}

struct Noop;
impl Middleware for Noop {}

fn spec(mw: &Arc<Mw>, hooks: Hooks) -> MiddlewareSpec {
    let interest = Interest {
        hooks,
        matches: None,
        reads: Reads::default(),
    };
    MiddlewareSpec::new(mw.name, interest, mw.clone())
}

fn matching(mut spec: MiddlewareSpec, m: &str) -> MiddlewareSpec {
    spec.interest.matches = Some(json(m));
    spec
}

fn reading(mut spec: MiddlewareSpec, reads: &str) -> MiddlewareSpec {
    spec.interest.reads = json(reads);
    spec
}

fn routes() -> Vec<Route> {
    vec![
        route("/users/{id}", &["GET", "POST"], "users"),
        route("/admin/{*rest}", &["GET"], "admin"),
        route("/graphql", &[], "gql"),
    ]
}

struct Gw {
    chain: Chain,
    router: Router,
    warnings: Vec<String>,
}

impl Gw {
    fn new(specs: Vec<MiddlewareSpec>) -> Self {
        let queue = CompleteQueue::start(
            &tokio::runtime::Handle::current(),
            CompleteQueue::DEFAULT_CAPACITY,
        );
        Gw::with_queue(specs, queue)
    }

    fn with_queue(specs: Vec<MiddlewareSpec>, queue: CompleteQueue) -> Self {
        let routes = routes();
        let (chain, warnings) = Chain::compile(specs, &routes, queue).unwrap();
        let (router, _) = Router::build(&routes);
        Gw {
            chain,
            router,
            warnings,
        }
    }

    fn start(&self, req: &RequestHeader) -> Option<ChainRun> {
        let routed = self
            .router
            .resolve(req.method.as_str(), req.uri.path())
            .unwrap();
        self.chain.start(
            &routed,
            req,
            RequestFacts {
                gateway: "api",
                host: Some("example.com"),
                client_ip: Some("10.0.0.1".parse().unwrap()),
                trace: Some(TraceContext {
                    traceparent: "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"
                        .to_string(),
                    tracestate: None,
                }),
                received: SystemTime::now(),
                started: Instant::now(),
            },
        )
    }

    /// Waits for the queued `complete` hooks to be called.
    async fn drain(&self) {
        assert!(self.chain.shutdown(Duration::from_secs(5)).await);
    }
}

fn log() -> Log {
    Log::default()
}

fn entries(log: &Log) -> Vec<String> {
    log.lock().unwrap().clone()
}

fn done(status: u16) -> CompleteFacts {
    CompleteFacts {
        status,
        ..CompleteFacts::default()
    }
}

#[tokio::test]
async fn hooks_read_selected_query_and_cookie_pairs_in_wire_order() {
    let log = log();
    let selected = Mw::pass("selected", &log);
    let all = Mw::pass("all", &log);
    let gw = Gw::new(vec![
        reading(
            spec(&selected, Hooks::REQUEST),
            r#"{"query":["a b","id","id"],"cookies":["session","theme"]}"#,
        ),
        reading(
            spec(&all, Hooks::REQUEST),
            r#"{"query":["*"],"cookies":["*"]}"#,
        ),
    ]);
    let mut req = header(
        "GET",
        "/users/1?%69d=x+y&other=%20&a+b=%2B&&id&id=%zz&ID=skip",
        &[
            ("cookie", r#"session="a"; other=skip; broken; theme=dark"#),
            ("cookie", "Session=skip; session=b=c"),
        ],
    );
    let mut run = gw.start(&req).unwrap();
    assert!(matches!(
        run.run_request(&mut req).await,
        RequestOutcome::Continue { .. }
    ));
    let pairs = |items: &[(&str, &str)]| {
        items
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect::<Vec<_>>()
    };
    let view = &selected.seen()[0];
    assert_eq!(
        view.query,
        pairs(&[("id", "x y"), ("a b", "+"), ("id", ""), ("id", "%zz")])
    );
    assert_eq!(
        view.cookies,
        pairs(&[("session", "a"), ("theme", "dark"), ("session", "b=c")])
    );
    let view = &all.seen()[0];
    assert_eq!(view.query.len(), 6);
    assert_eq!(view.cookies.len(), 5);
}

#[tokio::test]
async fn request_hooks_run_in_order_and_a_response_stops_them() {
    let log = log();
    let a = Mw::pass("a", &log);
    let b = Mw::new(
        "b",
        &log,
        Act::Respond(Rejection::error(401, "unauthenticated", "who are you")),
    );
    let c = Mw::pass("c", &log);
    let gw = Gw::new(vec![
        spec(&a, Hooks::REQUEST | Hooks::COMPLETE),
        spec(&b, Hooks::REQUEST | Hooks::COMPLETE),
        spec(&c, Hooks::REQUEST | Hooks::COMPLETE),
    ]);

    let mut req = header("GET", "/users/1", &[]);
    let mut run = gw.start(&req).unwrap();
    assert_eq!(run.matched().collect::<Vec<_>>(), ["a", "b", "c"]);
    let outcome = run.run_request(&mut req).await;
    let RequestOutcome::Respond {
        rejection,
        by,
        failure,
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    assert_eq!((rejection.status, by.as_str(), failure), (401, "b", None));
    assert_eq!(run.rejected_by(), Some("b"));
    assert_eq!(entries(&log), ["a:request", "b:request"]);

    let calls = run.take_calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].outcome, HookOutcome::Ok);
    assert_eq!(calls[1].outcome, HookOutcome::Responded { status: 401 });
    assert_eq!(&*calls[1].middleware, "b");
    assert_eq!(calls[1].hook, Hook::Request);

    // `complete` reaches c too, which the request never reached.
    run.complete(&req, done(401));
    gw.drain().await;
    assert_eq!(
        entries(&log)[2..],
        [
            "a:complete",
            "b:complete",
            "c:complete",
            "a:finish",
            "b:finish",
            "c:finish"
        ]
    );
    let completed = c.completed();
    assert_eq!(completed[0].rejected_by.as_deref(), Some("b"));
    assert_eq!(completed[0].status, 401);
}

#[tokio::test]
async fn later_middleware_see_earlier_edits_and_context() {
    let log = log();
    let a = Mw::new(
        "a",
        &log,
        Act::Pass(Continue {
            header_edits: vec![
                HeaderEdit::Set {
                    name: "X-User".to_string(),
                    value: "42".to_string(),
                },
                HeaderEdit::Remove {
                    name: "authorization".to_string(),
                },
                HeaderEdit::Add {
                    name: "x-tag".to_string(),
                    value: "two".to_string(),
                },
            ],
            context: vec![("user".to_string(), Some("eyJpZCI6NDJ9".to_string()))],
            attributes: vec![("user.id".to_string(), AttributeValue::Int(42))],
            skip: Hooks::NONE,
        }),
    );
    let b = Mw::pass("b", &log);
    let gw = Gw::new(vec![
        reading(
            spec(&a, Hooks::REQUEST),
            r#"{"headers": ["authorization"]}"#,
        ),
        reading(
            spec(&b, Hooks::REQUEST),
            r#"{"headers": ["*"], "query": ["v"]}"#,
        ),
    ]);

    let mut req = header(
        "GET",
        "/users/7?v=1&w=2",
        &[
            ("authorization", "Bearer t"),
            ("x-tag", "one"),
            ("x-encore-meta-userid", "forged"),
            ("x_encore_meta_ctx_user", "forged"),
        ],
    );
    let mut run = gw.start(&req).unwrap();
    let outcome = run.run_request(&mut req).await;
    assert_eq!(
        outcome,
        RequestOutcome::Continue {
            context: vec![("user".to_string(), "eyJpZCI6NDJ9".to_string())],
            attributes: vec![("user.id".to_string(), AttributeValue::Int(42))],
        }
    );

    let a_saw = &a.seen()[0];
    assert_eq!(
        a_saw.headers,
        [("authorization".to_string(), "Bearer t".to_string())]
    );
    assert_eq!(a_saw.params, [("id".to_string(), "7".to_string())]);
    assert_eq!(a_saw.route, "/users/{id}");
    assert_eq!(a_saw.service, "users");
    assert_eq!(a_saw.gateway, "api");
    assert_eq!(a_saw.path, "/users/7");
    assert!(a_saw.query.is_empty() && a_saw.context.is_empty());
    assert!(a_saw.trace.is_some());

    let b_saw = &b.seen()[0];
    let mut headers = b_saw.headers.clone();
    headers.sort();
    // As a left them, and never Encore's own, in either spelling.
    assert_eq!(
        headers,
        [
            ("x-tag".to_string(), "one".to_string()),
            ("x-tag".to_string(), "two".to_string()),
            ("x-user".to_string(), "42".to_string()),
        ]
    );
    assert_eq!(b_saw.query, [("v".to_string(), "1".to_string())]);
    assert_eq!(
        b_saw.context,
        [("user".to_string(), "eyJpZCI6NDJ9".to_string())]
    );
    assert_eq!(a_saw.id, b_saw.id);

    // The edits are on the request pingora forwards.
    assert_eq!(req.headers.get("x-user").unwrap(), "42");
    assert!(req.headers.get("authorization").is_none());
    assert_eq!(req.headers.get_all("x-tag").iter().count(), 2);
}

#[tokio::test]
async fn request_ids_are_unique() {
    let log = log();
    let a = Mw::pass("a", &log);
    let gw = Gw::new(vec![spec(&a, Hooks::REQUEST)]);
    let req = header("GET", "/users/1", &[]);
    let (one, two) = (gw.start(&req).unwrap(), gw.start(&req).unwrap());
    assert_ne!(one.id(), two.id());
}

#[tokio::test]
async fn response_hooks_run_in_reverse_for_those_that_let_the_request_through() {
    let log = log();
    let tag = |name: &str| {
        vec![HeaderEdit::Add {
            name: "x-order".to_string(),
            value: name.to_string(),
        }]
    };
    let a = Mw::with_response("a", &log, tag("a"));
    let b = Mw::with_response("b", &log, tag("b"));
    let c = Mw::with_response("c", &log, tag("c"));
    let gw = Gw::new(vec![
        spec(&a, Hooks::REQUEST | Hooks::RESPONSE),
        // Takes no `request` hook, so is never refused one.
        spec(&b, Hooks::RESPONSE),
        reading(
            spec(&c, Hooks::REQUEST | Hooks::RESPONSE),
            r#"{"responseHeaders": ["x-order"]}"#,
        ),
    ]);

    let mut req = header("GET", "/users/1", &[]);
    let mut run = gw.start(&req).unwrap();
    run.run_request(&mut req).await;
    let mut resp = ResponseHeader::build(200, None).unwrap();
    run.run_response(&mut resp).await;
    assert_eq!(
        entries(&log),
        [
            "a:request",
            "c:request",
            "c:response",
            "b:response",
            "a:response"
        ]
    );
    let order: Vec<_> = resp.headers.get_all("x-order").iter().collect();
    assert_eq!(order, ["c", "b", "a"]);
    let c_saw = c.responses.lock().unwrap()[0].clone();
    assert_eq!(c_saw.status, 200);
    assert!(c_saw.headers.is_empty());
    let calls = run.take_calls();
    assert_eq!(calls.len(), 5);
    assert!(calls[2..].iter().all(|c| c.hook == Hook::Response));

    // One that answered the request, and those after it, are not shown the
    // response; one without a `request` hook is.
    let log = Log::default();
    let a = Mw::with_response("a", &log, tag("a"));
    let r = Mw::new(
        "r",
        &log,
        Act::Respond(Rejection::error(403, "permission_denied", "no")),
    );
    let c = Mw::with_response("c", &log, tag("c"));
    let d = Mw::with_response("d", &log, tag("d"));
    let gw = Gw::new(vec![
        spec(&a, Hooks::REQUEST | Hooks::RESPONSE),
        spec(&r, Hooks::REQUEST | Hooks::RESPONSE),
        spec(&c, Hooks::REQUEST | Hooks::RESPONSE),
        spec(&d, Hooks::RESPONSE),
    ]);
    let mut run = gw.start(&req).unwrap();
    run.run_request(&mut req).await;
    let mut resp = ResponseHeader::build(403, None).unwrap();
    run.run_response(&mut resp).await;
    assert_eq!(
        entries(&log),
        ["a:request", "r:request", "d:response", "a:response"]
    );
}

#[tokio::test]
async fn editing_a_protected_header_is_a_failure() {
    for protected in [
        "x-encore-meta-userid",
        "X-Encore-Meta-Ctx-User",
        "x_encore_meta_ctx_user",
        "X_Encore-Meta_Ctx-User",
        "x-encore-service",
        "traceparent",
        "tracestate",
        "content-length",
        "access-control-allow-origin",
    ] {
        let log = log();
        let edits = vec![
            HeaderEdit::Set {
                name: "x-fine".to_string(),
                value: "1".to_string(),
            },
            HeaderEdit::Set {
                name: protected.to_string(),
                value: "forged".to_string(),
            },
        ];
        let mw = Mw::new(
            "mw",
            &log,
            Act::Pass(Continue {
                header_edits: edits,
                ..Continue::default()
            }),
        );
        let gw = Gw::new(vec![spec(&mw, Hooks::REQUEST)]);
        let mut req = header("GET", "/users/1", &[]);
        let mut run = gw.start(&req).unwrap();
        let RequestOutcome::Respond {
            rejection, failure, ..
        } = run.run_request(&mut req).await
        else {
            panic!("{protected}");
        };
        assert_eq!(rejection.status, 500, "{protected}");
        assert_eq!(rejection.code.as_deref(), Some("internal"));
        assert_eq!(failure.unwrap().kind, FailureKind::Invalid);
        // Nothing of a refused answer is applied.
        assert!(req.headers.get("x-fine").is_none());

        // Open, the request goes on, untouched.
        let open = MiddlewareSpec {
            on_error: OnError::FailOpen,
            ..spec(&mw, Hooks::REQUEST)
        };
        let gw = Gw::new(vec![open]);
        let mut run = gw.start(&req).unwrap();
        assert!(matches!(
            run.run_request(&mut req).await,
            RequestOutcome::Continue { .. }
        ));
        assert!(req.headers.get("x-fine").is_none());
        assert!(req.headers.get(protected).is_none());
    }

    // Nor may a response hook, whose edits are dropped.
    let log = log();
    let mw = Mw::with_response(
        "mw",
        &log,
        vec![
            HeaderEdit::Set {
                name: "x-fine".to_string(),
                value: "1".to_string(),
            },
            HeaderEdit::Remove {
                name: "x-encore-anything".to_string(),
            },
        ],
    );
    let gw = Gw::new(vec![spec(&mw, Hooks::RESPONSE)]);
    let req = header("GET", "/users/1", &[]);
    let mut run = gw.start(&req).unwrap();
    let mut resp = ResponseHeader::build(200, None).unwrap();
    run.run_response(&mut resp).await;
    assert!(resp.headers.get("x-fine").is_none());
    assert!(matches!(
        run.take_calls()[0].outcome,
        HookOutcome::Failed(Failure {
            kind: FailureKind::Invalid,
            ..
        })
    ));
}

#[tokio::test]
async fn rejections_are_checked_and_written_as_encore_errors() {
    let rejection = Rejection {
        headers: vec![("www-authenticate".to_string(), "Bearer".to_string())],
        ..Rejection::error(401, "unauthenticated", "who \"are\" you")
    };
    let (resp, body) = rejection.response().unwrap();
    assert_eq!(resp.status.as_u16(), 401);
    assert_eq!(resp.headers.get("www-authenticate").unwrap(), "Bearer");
    assert_eq!(
        resp.headers.get("content-type").unwrap(),
        "application/json"
    );
    assert_eq!(
        body,
        Bytes::from_static(
            br#"{"code":"unauthenticated","message":"who \"are\" you","details":null}"#
        )
    );
    assert_eq!(
        resp.headers.get("content-length").unwrap(),
        &body.len().to_string()
    );

    let plain = Rejection {
        status: 429,
        code: None,
        message: String::new(),
        headers: vec![],
        body: Some(Bytes::from_static(b"slow down")),
    };
    let (resp, body) = plain.response().unwrap();
    assert_eq!((resp.status.as_u16(), &body[..]), (429, &b"slow down"[..]));

    for bad in [
        Rejection::error(99, "internal", "x"),
        Rejection::error(400, "nope", "x"),
        Rejection {
            body: Some(Bytes::new()),
            ..Rejection::error(400, "internal", "x")
        },
        Rejection {
            headers: vec![("x-encore-meta-userid".to_string(), "x".to_string())],
            ..Rejection::error(400, "internal", "x")
        },
    ] {
        let log = log();
        let mw = Mw::new("mw", &log, Act::Respond(bad.clone()));
        let gw = Gw::new(vec![spec(&mw, Hooks::REQUEST)]);
        let mut req = header("GET", "/users/1", &[]);
        let mut run = gw.start(&req).unwrap();
        let RequestOutcome::Respond {
            rejection, failure, ..
        } = run.run_request(&mut req).await
        else {
            panic!("{bad:?}");
        };
        assert_eq!(rejection.status, 500, "{bad:?}");
        assert_eq!(failure.unwrap().kind, FailureKind::Invalid, "{bad:?}");
    }
}

/// How a request goes when Middleware `a`, `b`, `c`… set the Request
/// Context fields given, in turn.
async fn setting_context(sets: Vec<(&str, Option<String>)>) -> RequestOutcome {
    let log = log();
    let names = ["a", "b", "c", "d"];
    let mws: Vec<_> = sets
        .into_iter()
        .zip(names)
        .map(|((field, value), name)| {
            let act = Act::Pass(Continue {
                context: vec![(field.to_string(), value)],
                ..Continue::default()
            });
            Mw::new(name, &log, act)
        })
        .collect();
    let gw = Gw::new(mws.iter().map(|m| spec(m, Hooks::REQUEST)).collect());
    let mut req = header("GET", "/users/1", &[]);
    let mut run = gw.start(&req).unwrap();
    run.run_request(&mut req).await
}

fn failure_kind(outcome: RequestOutcome) -> Option<FailureKind> {
    match outcome {
        RequestOutcome::Respond { failure, .. } => failure.map(|f| f.kind),
        RequestOutcome::Continue { .. } => None,
    }
}

#[tokio::test]
async fn request_context_is_checked_against_its_limits() {
    let max = "a".repeat(reqctx::MAX_FIELD_SIZE);
    assert_eq!(
        setting_context(vec![("user", Some(max.clone()))]).await,
        RequestOutcome::Continue {
            context: vec![("user".to_string(), max.clone())],
            attributes: vec![],
        }
    );
    let over = "a".repeat(reqctx::MAX_FIELD_SIZE + 4);
    assert_eq!(
        failure_kind(setting_context(vec![("user", Some(over))]).await),
        Some(FailureKind::Invalid)
    );
    // All of a request's fields together.
    assert_eq!(
        failure_kind(
            setting_context(vec![
                ("one", Some(max.clone())),
                ("two", Some(max.clone())),
                ("three", Some("e30".to_string())),
            ])
            .await
        ),
        Some(FailureKind::Invalid)
    );
    // Unsetting one makes room.
    let outcome = setting_context(vec![
        ("one", Some(max.clone())),
        ("two", Some(max.clone())),
        ("one", None),
        ("three", Some("e30".to_string())),
    ])
    .await;
    let RequestOutcome::Continue { context, .. } = outcome else {
        panic!("{outcome:?}");
    };
    let names: Vec<_> = context.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["three", "two"]);

    for bad_name in ["User", "user_id", "-user", "user-", "1user", ""] {
        assert_eq!(
            failure_kind(setting_context(vec![(bad_name, Some("e30".to_string()))]).await),
            Some(FailureKind::Invalid),
            "{bad_name:?}"
        );
    }
    // A value goes out in a header, as base64url without padding, which the
    // service decodes.
    for bad_value in ["{\"id\":1}", "e30=", "e"] {
        assert_eq!(
            failure_kind(setting_context(vec![("user", Some(bad_value.to_string()))]).await),
            Some(FailureKind::Invalid),
            "{bad_value:?}"
        );
    }
}

/// How a request goes when its only Middleware does `act`.
async fn failing(act: Act, on_error: OnError) -> RequestOutcome {
    let log = log();
    let mw = Mw::new("mw", &log, act);
    let spec = MiddlewareSpec {
        timeout: Duration::from_millis(50),
        on_error,
        ..spec(&mw, Hooks::REQUEST)
    };
    let gw = Gw::new(vec![spec]);
    let mut req = header("GET", "/users/1", &[]);
    let mut run = gw.start(&req).unwrap();
    run.run_request(&mut req).await
}

#[tokio::test]
async fn failures_follow_on_error() {
    let cases = [
        (
            Act::Sleep(Duration::from_secs(10)),
            FailureKind::Timeout,
            503,
            "unavailable",
        ),
        (Act::Fail, FailureKind::Error, 500, "internal"),
        // A binding's own timeout is the gateway's: retryable.
        (Act::TimedOut, FailureKind::Timeout, 503, "unavailable"),
        (Act::Panic, FailureKind::Panic, 500, "internal"),
    ];
    for (act, kind, status, code) in cases {
        let RequestOutcome::Respond {
            rejection,
            by,
            failure,
        } = failing(act.clone(), OnError::FailClosed).await
        else {
            panic!("{kind:?}");
        };
        assert_eq!(failure.unwrap().kind, kind);
        assert_eq!(by, "mw");
        assert_eq!(
            (rejection.status, rejection.code.as_deref()),
            (status, Some(code))
        );

        assert!(
            matches!(
                failing(act, OnError::FailOpen).await,
                RequestOutcome::Continue { .. }
            ),
            "{kind:?}"
        );
    }
}

#[tokio::test]
async fn a_middleware_at_its_limit_is_overloaded() {
    for on_error in [OnError::FailClosed, OnError::FailOpen] {
        let log = log();
        let notify = Arc::new(Notify::new());
        let mw = Mw::new("mw", &log, Act::Wait(notify.clone()));
        let gw = Gw::new(vec![MiddlewareSpec {
            max_concurrency: Some(1),
            on_error,
            ..spec(&mw, Hooks::REQUEST)
        }]);

        let mut first_req = header("GET", "/users/1", &[]);
        let mut first = gw.start(&first_req).unwrap();
        let mut first_done = Box::pin(first.run_request(&mut first_req));
        // Into the hook, where it waits, holding the one place.
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut first_done)
                .await
                .is_err()
        );

        let mut req = header("GET", "/users/2", &[]);
        let mut second = gw.start(&req).unwrap();
        match (on_error, second.run_request(&mut req).await) {
            (
                OnError::FailClosed,
                RequestOutcome::Respond {
                    rejection, failure, ..
                },
            ) => {
                assert_eq!(failure.unwrap().kind, FailureKind::Overloaded);
                assert_eq!(rejection.status, 503);
            }
            (OnError::FailOpen, RequestOutcome::Continue { .. }) => {}
            (on_error, outcome) => panic!("{on_error:?}: {outcome:?}"),
        }

        notify.notify_one();
        assert!(matches!(first_done.await, RequestOutcome::Continue { .. }));
    }
}

#[tokio::test]
async fn skipped_hooks_are_not_called() {
    let log = log();
    let a = Mw::new(
        "a",
        &log,
        Act::Pass(Continue {
            skip: Hooks::RESPONSE | Hooks::COMPLETE | Hooks::RESPONSE_BODY,
            ..Continue::default()
        }),
    );
    let b = Mw::pass("b", &log);
    let gw = Gw::new(vec![spec(&a, Hooks::ALL), spec(&b, Hooks::ALL)]);
    let mut req = header("POST", "/users/1", &[]);
    let mut run = gw.start(&req).unwrap();
    run.run_request(&mut req).await;
    run.request_body(Some(&Bytes::from_static(b"abc")), false);
    run.request_body(None, true);
    let mut resp = ResponseHeader::build(200, None).unwrap();
    run.run_response(&mut resp).await;
    run.response_body(Some(&Bytes::from_static(b"hello")), true);
    run.complete(&req, done(200));
    gw.drain().await;

    assert_eq!(
        entries(&log),
        [
            "a:request",
            "b:request",
            "a:request_body(3,false)",
            "b:request_body(3,false)",
            "a:request_body(0,true)",
            "b:request_body(0,true)",
            "b:response",
            "b:response_body(5,true)",
            "b:complete",
            "a:finish",
            "b:finish",
        ]
    );
    let completed = &b.completed()[0];
    assert_eq!(
        (completed.request_body_size, completed.response_body_size),
        (3, 5)
    );
    assert_eq!(completed.request.hooks, Hooks::ALL);
    // A request hook is shown every hook it takes.
    assert_eq!(a.seen()[0].hooks, Hooks::ALL);
}

#[tokio::test]
async fn complete_reaches_complete_only_middleware_and_gateway_rejections() {
    let log = log();
    let billing = Mw::pass("billing", &log);
    let gw = Gw::new(vec![reading(
        spec(&billing, Hooks::COMPLETE),
        r#"{"headers": ["x-tenant"], "cookies": ["*"]}"#,
    )]);
    let req = header(
        "GET",
        "/users/1",
        &[("x-tenant", "acme"), ("cookie", "a=1; b=2")],
    );
    let run = gw.start(&req).unwrap();
    run.complete(
        &req,
        CompleteFacts {
            status: 404,
            error: Some("unknown service".to_string()),
            rejected_by_gateway: true,
            upstream_duration: None,
        },
    );
    gw.drain().await;
    assert_eq!(entries(&log), ["billing:complete", "billing:finish"]);
    let completed = &billing.completed()[0];
    assert_eq!(completed.rejected_by.as_deref(), Some(REJECTED_BY_GATEWAY));
    assert_eq!(completed.error.as_deref(), Some("unknown service"));
    assert_eq!(completed.status, 404);
    assert_eq!(
        completed.request.headers,
        [("x-tenant".to_string(), "acme".to_string())]
    );
    assert_eq!(completed.request.cookies.len(), 2);
}

#[tokio::test]
async fn on_finish_is_called_once_for_each_middleware_called() {
    let log = log();
    let a = Mw::pass("a", &log);
    let b = Mw::new(
        "b",
        &log,
        Act::Respond(Rejection::error(403, "permission_denied", "no")),
    );
    let c = Mw::pass("c", &log);
    let gw = Gw::new(vec![
        spec(&a, Hooks::REQUEST | Hooks::RESPONSE),
        spec(&b, Hooks::REQUEST),
        // Never reached, and takes no `complete`: never called.
        spec(&c, Hooks::REQUEST | Hooks::RESPONSE),
    ]);
    let mut req = header("GET", "/users/1", &[]);
    let mut run = gw.start(&req).unwrap();
    run.run_request(&mut req).await;
    let mut resp = ResponseHeader::build(403, None).unwrap();
    run.run_response(&mut resp).await;
    run.complete(&req, done(403));
    gw.drain().await;
    assert_eq!(
        entries(&log),
        [
            "a:request",
            "b:request",
            "a:response",
            "a:finish",
            "b:finish"
        ]
    );

    // A run dropped before it completes still finishes.
    let log = Log::default();
    let a = Mw::pass("a", &log);
    let gw = Gw::new(vec![spec(&a, Hooks::REQUEST | Hooks::COMPLETE)]);
    let mut req = header("GET", "/users/1", &[]);
    let mut run = gw.start(&req).unwrap();
    run.run_request(&mut req).await;
    drop(run);
    assert_eq!(entries(&log), ["a:request", "a:finish"]);
}

#[test]
fn a_full_queue_drops_and_counts_and_still_finishes() {
    // A runtime nothing drives: its worker takes nothing until it is.
    let idle = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let queue = CompleteQueue::start(idle.handle(), 1);

    let log = log();
    let billing = Mw::pass("billing", &log);
    let body = Mw::pass("body", &log);
    let gw = Gw::with_queue(
        vec![
            spec(&billing, Hooks::COMPLETE),
            spec(&body, Hooks::REQUEST_BODY | Hooks::COMPLETE),
        ],
        queue.clone(),
    );

    let req = header("GET", "/users/1", &[]);
    for _ in 0..3 {
        let mut run = gw.start(&req).unwrap();
        run.request_body(None, true);
        run.complete(&req, done(200));
    }
    // One request queued; the others' two events each dropped, and the
    // Middleware called before them finished at once.
    assert_eq!(queue.dropped(), 4);
    assert_eq!(gw.chain.dropped_completions(), 4);
    let count = |entry: &str| entries(&log).iter().filter(|e| *e == entry).count();
    assert_eq!(count("body:finish"), 2);
    assert_eq!(count("billing:finish"), 0);

    assert!(idle.block_on(queue.shutdown(Duration::from_secs(5))));
    assert_eq!(billing.completed().len(), 1);
    assert_eq!(body.completed().len(), 1);
    assert_eq!(count("body:finish"), 3);
    assert_eq!(count("billing:finish"), 1);

    // Shut down, it takes no more.
    let run = gw.start(&req).unwrap();
    run.complete(&req, done(200));
    assert_eq!(queue.dropped(), 6);
}

#[tokio::test]
async fn only_matching_middleware_are_called() {
    let log = log();
    let users = Mw::pass("users", &log);
    let authed = Mw::pass("authed", &log);
    let admin = Mw::pass("admin", &log);
    let posts = Mw::pass("posts", &log);
    let gw = Gw::new(vec![
        matching(spec(&users, Hooks::REQUEST), r#"{"service": ["users"]}"#),
        matching(
            spec(&authed, Hooks::REQUEST),
            r#"{"header": {"name": "authorization", "cond": {"present": true}}}"#,
        ),
        matching(
            spec(&admin, Hooks::REQUEST),
            r#"{"path": {"prefix": "/admin"}}"#,
        ),
        matching(
            spec(&posts, Hooks::REQUEST),
            r#"{"all": [{"route": {"template": "/graphql"}}, {"method": ["POST"]}]}"#,
        ),
    ]);
    assert!(gw.warnings.is_empty(), "{:?}", gw.warnings);

    let names = |req: &RequestHeader| -> Vec<String> {
        gw.start(req)
            .map(|run| run.matched().map(str::to_string).collect())
            .unwrap_or_default()
    };
    assert_eq!(names(&header("GET", "/users/1", &[])), ["users"]);
    assert_eq!(
        names(&header("GET", "/users/1", &[("authorization", "x")])),
        ["users", "authed"]
    );
    assert_eq!(names(&header("GET", "/admin/x", &[])), ["admin"]);
    assert_eq!(names(&header("POST", "/graphql", &[])), ["posts"]);
    // None matches: no run, and nothing leaves Rust.
    assert!(gw.start(&header("GET", "/graphql", &[])).is_none());
}

/// A request is routed and matched as a gateway takes it: checked, then
/// routed and matched with its segments decoded. Every path either
/// gets the answer its decoded form does, or is refused, so a request
/// cannot reach a route while missing the Middleware on the path its
/// service serves (ADR 0009).
#[tokio::test]
async fn path_matches_see_the_path_services_route_on() {
    let routes = vec![
        route("/py/site/{*path}", &["GET"], "py"),
        route("/py/admin", &["GET"], "py"),
    ];
    let log = log();
    let prefix = Mw::pass("prefix", &log);
    let exact = Mw::pass("exact", &log);
    let glob = Mw::pass("glob", &log);
    let admin = Mw::pass("admin", &log);
    let specs = vec![
        matching(
            spec(&prefix, Hooks::REQUEST),
            r#"{"path": {"prefix": "/py/site/secure"}}"#,
        ),
        matching(
            spec(&exact, Hooks::REQUEST),
            r#"{"path": {"exact": "/py/site/secure/data"}}"#,
        ),
        matching(
            spec(&glob, Hooks::REQUEST),
            r#"{"path": {"glob": "/py/*/secure/**"}}"#,
        ),
        // Decided by the literal route, before any request.
        matching(
            spec(&admin, Hooks::REQUEST),
            r#"{"path": {"exact": "/py/admin"}}"#,
        ),
    ];
    let queue = CompleteQueue::start(
        &tokio::runtime::Handle::current(),
        CompleteQueue::DEFAULT_CAPACITY,
    );
    let (chain, _) = Chain::compile(specs, &routes, queue).unwrap();
    let (router, _) = Router::build(&routes);

    let matched = |path: &str| -> Result<Vec<String>, &'static str> {
        crate::request_path::check(path)?;
        let req = header("GET", path, &[]);
        let routed = router.resolve("GET", path).unwrap();
        let facts = RequestFacts {
            gateway: "api",
            host: None,
            client_ip: None,
            trace: None,
            received: SystemTime::now(),
            started: Instant::now(),
        };
        Ok(chain
            .start(&routed, &req, facts)
            .map(|run| run.matched().map(str::to_string).collect())
            .unwrap_or_default())
    };

    let all = ["prefix", "exact", "glob"];
    let cases: &[(&str, Result<&[&str], ()>)] = &[
        ("/py/site/secure/data", Ok(&all)),
        ("/py/site/secure/data/", Ok(&all)),
        // Needless escapes of unreserved chars, encoded slashes, backslashes,
        // dot segments, and duplicate slashes are all refused by default.
        ("/py/site/%73ecure/data", Err(())),
        ("/py/site/%73ecure/data/", Err(())),
        ("/py/%73ite/secure/d%61ta", Err(())),
        ("/py/site/secure%2Fdata", Err(())),
        ("/py/site/secure%2fdata/", Err(())),
        ("/py/site/secure%5Cdata", Err(())),
        ("/py/site//secure/data", Err(())),
        ("/py/site/x/..%2Fsecure/data", Err(())),
        ("/py/site/x/%2E%2E/secure/data", Err(())),
        // Still case-sensitive.
        ("/py/site/SECURE/data", Ok(&[])),
        ("/py/site/%53ECURE/data", Err(())),
        // Decoded once, as services decode it: `%73ecure`, not `secure`.
        ("/py/site/%2573ecure/data", Ok(&[])),
        ("/py/site/secure%252Fdata", Ok(&[])),
        ("/py/admin", Ok(&["admin"])),
        ("/py/%61dmin/", Err(())),
    ];
    for (path, want) in cases {
        let got = matched(path);
        match want {
            Ok(want) => assert_eq!(
                got,
                Ok(want.iter().map(|s| s.to_string()).collect()),
                "{path}"
            ),
            Err(()) => assert!(got.is_err(), "{path}: {got:?}"),
        }
        // The answer its decoded form gets, where that is a path of its own.
        let decoded = crate::request_path::decoded(path);
        if got.is_ok() && !decoded.contains('%') {
            assert_eq!(got, matched(&decoded), "{path} and {decoded}");
        }
    }
}

#[tokio::test]
async fn compiling_warns_of_what_the_gateway_does_not_serve() {
    let log = log();
    let a = Mw::pass("a", &log);
    let b = Mw::pass("b", &log);
    let gw = Gw::new(vec![
        matching(
            spec(&a, Hooks::REQUEST),
            r#"{"anyOf": [{"service": ["ghost", "users"]}, {"route": {"template": "/nowhere"}}]}"#,
        ),
        matching(spec(&b, Hooks::REQUEST), r#"{"path": {"prefix": "/nope"}}"#),
    ]);
    assert_eq!(gw.warnings.len(), 3, "{:?}", gw.warnings);
    assert!(gw.warnings[0].contains("\"ghost\""), "{:?}", gw.warnings);
    assert!(gw.warnings[1].contains("/nowhere"), "{:?}", gw.warnings);
    assert!(
        gw.warnings[2].contains("middleware b: matches no request"),
        "{:?}",
        gw.warnings
    );
}

#[tokio::test]
async fn compiling_refuses_invalid_specs() {
    let log = log();
    let mw = Mw::pass("auth", &log);
    let compile = |specs: Vec<MiddlewareSpec>| {
        let queue = CompleteQueue::start(&tokio::runtime::Handle::current(), 16);
        Chain::compile(specs, &routes(), queue).err()
    };

    let named = MiddlewareSpec {
        name: "Auth".to_string(),
        ..spec(&mw, Hooks::REQUEST)
    };
    assert!(matches!(compile(vec![named]), Some(Error::InvalidName(_))));
    assert!(matches!(
        compile(vec![spec(&mw, Hooks::REQUEST), spec(&mw, Hooks::COMPLETE)]),
        Some(Error::DuplicateName(_))
    ));
    let invalid = [
        matching(
            spec(&mw, Hooks::REQUEST),
            r#"{"header": {"name": "a", "cond": {"regex": "[unclosed"}}}"#,
        ),
        spec(&mw, Hooks::NONE),
        reading(
            spec(&mw, Hooks::REQUEST),
            r#"{"headers": ["x-encore-meta-userid"]}"#,
        ),
        reading(
            spec(&mw, Hooks::REQUEST),
            r#"{"headers": ["x_encore_meta_ctx_user"]}"#,
        ),
        MiddlewareSpec {
            max_concurrency: Some(0),
            ..spec(&mw, Hooks::REQUEST)
        },
        MiddlewareSpec {
            timeout: Duration::ZERO,
            ..spec(&mw, Hooks::REQUEST)
        },
    ];
    for spec in invalid {
        let debug = format!("{spec:?}");
        assert!(
            matches!(compile(vec![spec]), Some(Error::InvalidInterest { .. })),
            "{debug}"
        );
    }
}

#[test]
fn hooks_are_a_set() {
    let hooks = Hooks::REQUEST | Hooks::COMPLETE;
    assert!(hooks.contains(Hooks::REQUEST) && !hooks.contains(Hooks::RESPONSE));
    assert_eq!(hooks.difference(Hooks::REQUEST), Hooks::COMPLETE);
    assert_eq!(
        hooks.iter().collect::<Vec<_>>(),
        [Hook::Request, Hook::Complete]
    );
    assert_eq!(format!("{hooks:?}"), r#"{"request", "complete"}"#);
    assert_eq!(Hook::ALL.into_iter().collect::<Hooks>(), Hooks::ALL);
}

#[test]
fn a_chain_without_middleware_starts_no_runs() {
    let chain = Chain::none();
    assert!(chain.is_empty());
    let (router, _) = Router::build(&routes());
    let req = header("GET", "/users/1", &[]);
    let routed = router.resolve("GET", "/users/1").unwrap();
    let facts = RequestFacts {
        gateway: "api",
        host: None,
        client_ip: None,
        trace: None,
        received: SystemTime::now(),
        started: Instant::now(),
    };
    assert!(chain.start(&routed, &req, facts).is_none());
}

/// A run lives in pingora's per-request context, and its hooks are awaited
/// in pingora's phases, so both must be `Send`, and the run `Sync`.
#[allow(dead_code)]
fn a_run_fits_in_a_pingora_context(
    run: &mut ChainRun,
    req: &mut RequestHeader,
    resp: &mut ResponseHeader,
) {
    fn send<T: Send>(_: T) {}
    fn send_sync<T: Send + Sync>() {}
    send_sync::<ChainRun>();
    send_sync::<Chain>();
    send(run.run_request(req));
    send(run.run_response(resp));
}

#[tokio::test]
async fn a_method_match_holds_however_the_client_spells_the_method() {
    // The router routes `post` as `POST`, so a policy scoped to `POST` must
    // see it too: on a route answering every method, where the method is a
    // residual, and on one that lists its methods.
    let log = log();
    let mw = Mw::pass("posts", &log);
    let gw = Gw::new(vec![matching(
        spec(&mw, Hooks::REQUEST),
        r#"{"method": ["POST"]}"#,
    )]);
    for uri in ["/graphql", "/users/1"] {
        let mut req = header("post", uri, &[]);
        let mut run = gw
            .start(&req)
            .expect("the POST-scoped Middleware matches `post`");
        run.run_request(&mut req).await;
        assert!(gw.start(&header("get", uri, &[])).is_none());
    }
    let seen = mw.seen();
    assert_eq!(seen.len(), 2);
    assert!(seen.iter().all(|v| v.method == "POST"), "{seen:?}");
}

#[tokio::test]
async fn a_get_match_holds_for_head() {
    // A service answers HEAD with its GET handler, so HEAD must not get past
    // a Middleware scoped to GET. On a route answering every method the
    // method is a residual, evaluated per request.
    let log = log();
    let mw = Mw::pass("gets", &log);
    let gw = Gw::new(vec![matching(
        spec(&mw, Hooks::REQUEST),
        r#"{"method": ["GET"]}"#,
    )]);
    let mut req = header("HEAD", "/graphql", &[]);
    let mut run = gw
        .start(&req)
        .expect("the GET-scoped Middleware matches HEAD");
    run.run_request(&mut req).await;
    assert!(gw.start(&header("POST", "/graphql", &[])).is_none());
    let seen = mw.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].method, "HEAD");
}

/// The codes a Rejection may have are the SDK core's, which the gateway
/// doesn't link: checked against the tables its tests write.
#[test]
fn the_error_codes_are_the_cores() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../encore_sdk_core/src/api/testdata/error_tables.json"
    );
    let tables: serde_json::Value = json(&std::fs::read_to_string(path).unwrap());
    let mut want: Vec<&str> = tables["http_status"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    let mut got = super::view::ERROR_CODES.to_vec();
    want.sort();
    got.sort();
    assert_eq!(got, want);
}
