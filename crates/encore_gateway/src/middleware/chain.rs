//! A gateway's Middleware, compiled against its routes ([`Chain`]), and
//! run for one request ([`ChainRun`]).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue};
use pingora::http::{RequestHeader, ResponseHeader};
use tokio::sync::Semaphore;

use super::interest::{Hook, Hooks, ReadSet, Reads};
use super::predicate::{
    Pred, Probe, RouteFacts, field_name, header_name, header_value, parse_cookies, parse_query,
};
use super::queue::CompleteQueue;
use super::view::{
    AttributeValue, Completed, Continue, Decision, ERROR_CODES, HeaderEdit, REJECTED_BY_GATEWAY,
    Rejection, RequestId, RequestView, ResponseView, TraceContext,
};
use super::{
    CatchUnwind, Error, HookError, Middleware, MiddlewareSpec, OnError, is_kebab_case,
    panic_message,
};
use crate::router::{Route, Routed, normalize};
use encore_reqauth::reqctx;

/// The headers that are Encore's: its call metadata, Request Context and
/// signatures among them. A client's are stripped and the gateway writes its
/// own, so a Middleware is neither shown them nor allowed to edit them.
const ENCORE_HEADER_PREFIX: &str = "x-encore-";

/// Whether `name` (lowercase) is Encore's, or one of its headers spelled with
/// `_` for `-`, which a WSGI app reads as the same header and the gateway
/// strips as it does Encore's own.
pub(crate) fn encores(name: &str) -> bool {
    name.starts_with(ENCORE_HEADER_PREFIX) || encore_reqauth::is_underscored_encore_header(name)
}

/// The other headers a Middleware may not edit: the trace context, which the
/// edge span owns, and those framing the message, which pingora owns — a
/// `content-length` that disagrees with the body corrupts the connection.
const PROTECTED_HEADERS: &[&str] = &[
    "traceparent",
    "tracestate",
    "content-length",
    "transfer-encoding",
    "connection",
    "keep-alive",
    "proxy-connection",
    "te",
    "trailer",
    "upgrade",
];

/// The prefix of the CORS headers, which the gateway's CORS policy, applied
/// after every Middleware, decides alone.
const CORS_HEADER_PREFIX: &str = "access-control-";

/// Whether a Middleware may not edit the header `name` (lowercase).
fn protected(name: &str) -> bool {
    encores(name) || name.starts_with(CORS_HEADER_PREFIX) || PROTECTED_HEADERS.contains(&name)
}

/// The id of the next request a chain starts, process-wide.
static NEXT_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

/// A gateway's Middleware, in order, compiled against its routes.
///
/// Clones share it. A chain with no Middleware starts no runs, so a stock
/// gateway pays one lookup per request for having one.
#[derive(Clone)]
pub struct Chain {
    inner: Arc<Inner>,
}

struct Inner {
    entries: Vec<Arc<Entry>>,
    /// By [`crate::router::RouteId`].
    routes: Vec<RouteCandidates>,
    queue: Option<CompleteQueue>,
}

/// One registered Middleware.
pub(super) struct Entry {
    pub name: Arc<str>,
    hooks: Hooks,
    /// Header names lowercase.
    reads: Reads,
    timeout: Duration,
    /// Its in-flight limit for `request`, when it has one.
    limit: Option<Semaphore>,
    on_error: OnError,
    pub handler: Arc<dyn Middleware>,
}

impl Entry {
    /// Its `on_finish`, a panic logged.
    pub fn finish(&self, id: RequestId) {
        let called =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.handler.on_finish(id)));
        if let Err(panic) = called {
            tracing::error!(
                middleware = %self.name,
                request_id = id.0,
                error = %panic_message(panic),
                "middleware finish hook panicked"
            );
        }
    }

    /// Its `request` hook, within its in-flight limit and deadline.
    async fn request(&self, view: &RequestView) -> Result<Decision, Failure> {
        let _permit = match &self.limit {
            Some(limit) => Some(limit.try_acquire().map_err(|_| Failure {
                kind: FailureKind::Overloaded,
                message: "too many requests in its request hook at once".to_string(),
            })?),
            None => None,
        };
        let called = CatchUnwind(self.handler.on_request(view));
        match tokio::time::timeout(self.timeout, called).await {
            Err(_) => Err(self.timed_out()),
            Ok(Err(panic)) => Err(Failure::panicked(panic)),
            Ok(Ok(Err(error))) => Err(Failure::of(error)),
            Ok(Ok(Ok(decision))) => Ok(decision),
        }
    }

    /// Its `response` hook, within its deadline.
    async fn response(
        &self,
        id: RequestId,
        view: &ResponseView,
    ) -> Result<Vec<HeaderEdit>, Failure> {
        let called = CatchUnwind(self.handler.on_response(id, view));
        match tokio::time::timeout(self.timeout, called).await {
            Err(_) => Err(self.timed_out()),
            Ok(Err(panic)) => Err(Failure::panicked(panic)),
            Ok(Ok(Err(error))) => Err(Failure::of(error)),
            Ok(Ok(Ok(edits))) => Ok(edits),
        }
    }

    fn timed_out(&self) -> Failure {
        Failure {
            kind: FailureKind::Timeout,
            message: format!("took longer than {:?}", self.timeout),
        }
    }
}

/// The method of a preflight.
const OPTIONS: &str = "OPTIONS";

/// The Middleware that may match a route's requests at one method, in order.
#[derive(Default)]
struct RouteCandidates {
    /// For a route listing its methods, by method (uppercase).
    by_method: HashMap<String, Vec<Candidate>>,
    /// For a route answering every method.
    any_method: Vec<Candidate>,
}

struct Candidate {
    /// Its index in [`Inner::entries`].
    entry: usize,
    /// What a request must satisfy besides being routed here; none when
    /// every request does.
    residual: Option<Pred>,
}

impl Chain {
    /// A chain with no Middleware: a stock gateway's.
    pub fn none() -> Self {
        Chain {
            inner: Arc::new(Inner {
                entries: Vec::new(),
                routes: Vec::new(),
                queue: None,
            }),
        }
    }

    /// Compiles `specs`, in the order they run, against the gateway's
    /// `routes`, calling `complete` hooks from `queue`.
    ///
    /// `routes` must be the routes the gateway's [`crate::Router`] is built
    /// from, in the same order: a request's route id is its index there.
    ///
    /// Every match is partially evaluated against every route and method, so
    /// a request costs a lookup by its route, and the residuals of the
    /// Middleware that may match it. Returns the chain with warnings: a match
    /// naming a service or route the gateway does not serve, and a
    /// Middleware no request can reach. They are likely mistakes, but an app
    /// whose gateway exposes less than its Middleware covers still serves.
    pub fn compile(
        specs: Vec<MiddlewareSpec>,
        routes: &[Route],
        queue: CompleteQueue,
    ) -> Result<(Self, Vec<String>), Error> {
        let mut warnings = Vec::new();
        let services: HashSet<&str> = routes.iter().map(|r| r.service.as_str()).collect();
        let templates: HashSet<String> = routes.iter().map(|r| normalize(&r.path)).collect();

        let mut names = HashSet::new();
        let mut entries = Vec::with_capacity(specs.len());
        let mut preds = Vec::with_capacity(specs.len());
        for spec in specs {
            if !is_kebab_case(&spec.name) {
                return Err(Error::InvalidName(spec.name));
            }
            if !names.insert(spec.name.clone()) {
                return Err(Error::DuplicateName(spec.name));
            }
            let invalid = |message: String| Error::InvalidInterest {
                middleware: spec.name.clone(),
                message,
            };
            if spec.interest.hooks.is_empty() {
                return Err(invalid("it takes no hooks".to_string()));
            }
            if spec.timeout.is_zero() {
                return Err(invalid("its timeout is zero".to_string()));
            }
            if spec.max_concurrency == Some(0) {
                return Err(invalid("its max concurrency is zero".to_string()));
            }
            let pred = match &spec.interest.matches {
                Some(m) => Pred::compile(m).map_err(invalid)?,
                None => Pred::True,
            };
            let reads = compile_reads(&spec.interest.reads).map_err(invalid)?;

            let (mut named_services, mut named_routes) = (Vec::new(), Vec::new());
            pred.names(&mut named_services, &mut named_routes);
            for service in named_services {
                if !services.contains(service) {
                    warnings.push(format!(
                        "middleware {}: matches service {service:?}, which has no route on this \
                         gateway",
                        spec.name
                    ));
                }
            }
            for route in named_routes {
                if !templates.contains(route) {
                    warnings.push(format!(
                        "middleware {}: matches route {route:?}, which this gateway does not \
                         serve",
                        spec.name
                    ));
                }
            }

            entries.push(Arc::new(Entry {
                name: spec.name.into(),
                hooks: spec.interest.hooks,
                reads,
                timeout: spec.timeout,
                limit: spec.max_concurrency.map(Semaphore::new),
                on_error: spec.on_error,
                handler: spec.handler,
            }));
            preds.push(pred);
        }

        let mut reached = vec![false; entries.len()];
        let mut candidates = |facts: &RouteFacts, reaching: bool| -> Vec<Candidate> {
            preds
                .iter()
                .enumerate()
                .filter_map(|(entry, pred)| {
                    let residual = match pred.partial(facts) {
                        Pred::False => return None,
                        Pred::True => None,
                        residual => Some(residual),
                    };
                    reached[entry] |= reaching;
                    Some(Candidate { entry, residual })
                })
                .collect()
        };
        let compiled = routes
            .iter()
            .map(|route| {
                let mut compiled = RouteCandidates::default();
                if route.methods.is_empty() {
                    compiled.any_method = candidates(&RouteFacts::new(route, None), true);
                }
                for method in &route.methods {
                    let method = method.to_ascii_uppercase();
                    let list = candidates(&RouteFacts::new(route, Some(&method)), true);
                    compiled.by_method.insert(method, list);
                }
                // A preflight is routed to a route of its path when the
                // gateway's CORS is off (gateway ADR 0006), whatever methods
                // the route lists. With CORS on the gateway answers each
                // itself, so one never arrives: what only it would reach is
                // no reason not to warn.
                if !route.methods.is_empty() && !compiled.by_method.contains_key(OPTIONS) {
                    let list = candidates(&RouteFacts::new(route, Some(OPTIONS)), false);
                    compiled.by_method.insert(OPTIONS.to_string(), list);
                }
                compiled
            })
            .collect();

        if !routes.is_empty() {
            for (entry, reached) in entries.iter().zip(reached) {
                if !reached {
                    warnings.push(format!(
                        "middleware {}: matches no request this gateway serves",
                        entry.name
                    ));
                }
            }
        }

        let chain = Chain {
            inner: Arc::new(Inner {
                entries,
                routes: compiled,
                queue: Some(queue),
            }),
        };
        Ok((chain, warnings))
    }

    /// Whether the chain has no Middleware.
    pub fn is_empty(&self) -> bool {
        self.inner.entries.is_empty()
    }

    /// The Middleware's names, in order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.inner.entries.iter().map(|e| &*e.name)
    }

    /// The run of the Middleware matching `req`, routed as `routed`; none
    /// when no Middleware matches it, and the request never leaves Rust.
    ///
    /// Matches are evaluated once, here, against the request as the client
    /// sent it, its path decoded as the router matched it: a Middleware's
    /// edits do not change which others are called.
    pub fn start(
        &self,
        routed: &Routed<'_>,
        req: &RequestHeader,
        facts: RequestFacts<'_>,
    ) -> Option<ChainRun> {
        let route = self.inner.routes.get(routed.id.0)?;
        // In upper case, as the router routed it and every `Method` match is
        // spelled: a policy scoped to `POST` must see `post` too.
        let method = req.method.as_str().to_ascii_uppercase();
        let method = method.as_str();
        let candidates = match route.by_method.get(method) {
            Some(candidates) => candidates,
            None if route.by_method.is_empty() => &route.any_method,
            None => return None,
        };
        if candidates.is_empty() {
            return None;
        }

        // The path as the router matched it, so a request cannot match a
        // route while missing a Middleware on the path its service serves.
        let path = crate::request_path::decoded(req.uri.path());
        let probe = Probe::new(method, &path, &req.headers, req.uri.query());
        let slots: Vec<Slot> = candidates
            .iter()
            .filter(|c| c.residual.as_ref().is_none_or(|r| r.eval(&probe)))
            .map(|c| Slot {
                entry: self.inner.entries[c.entry].clone(),
                state: State::Pending,
                skip: Hooks::NONE,
                called: false,
            })
            .collect();
        if slots.is_empty() {
            return None;
        }

        let id = RequestId(NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed));
        Some(ChainRun {
            queue: self.inner.queue.clone(),
            request: RequestInfo {
                id,
                gateway: facts.gateway.to_string(),
                service: routed.service.to_string(),
                route: routed.route.to_string(),
                method: method.to_string(),
                path: req.uri.path().to_string(),
                host: facts.host.map(str::to_string),
                client_ip: facts.client_ip,
                params: routed
                    .params
                    .iter()
                    .map(|(name, value)| (name.to_string(), value.clone()))
                    .collect(),
                trace: facts.trace,
                received: facts.received,
                started: facts.started,
            },
            slots,
            context: BTreeMap::new(),
            calls: Vec::new(),
            rejected_by: None,
            request_body_size: 0,
            response_body_size: 0,
            done: false,
        })
    }

    /// How many `complete` events have been dropped, their queue being full.
    pub fn dropped_completions(&self) -> u64 {
        self.inner.queue.as_ref().map_or(0, CompleteQueue::dropped)
    }

    /// Stops queueing `complete` hooks and waits, up to `timeout`, for those
    /// queued to be called. Whether they all were.
    pub async fn shutdown(&self, timeout: Duration) -> bool {
        match &self.inner.queue {
            Some(queue) => queue.shutdown(timeout).await,
            None => true,
        }
    }
}

/// `reads`, validated, with header names lowercase.
fn compile_reads(reads: &Reads) -> Result<Reads, String> {
    let headers = |set: &ReadSet| -> Result<ReadSet, String> {
        match set {
            ReadSet::All => Ok(ReadSet::All),
            ReadSet::Names(names) => {
                let names = names
                    .iter()
                    .map(|n| header_name(n))
                    .collect::<Result<Vec<_>, _>>()?;
                if let Some(name) = names.iter().find(|n| encores(n)) {
                    return Err(format!("{name} is Encore's, and cannot be read"));
                }
                Ok(ReadSet::Names(names))
            }
        }
    };
    let fields = |set: &ReadSet| -> Result<ReadSet, String> {
        if let ReadSet::Names(names) = set {
            for name in names {
                field_name(name)?;
            }
        }
        Ok(set.clone())
    };
    Ok(Reads {
        headers: headers(&reads.headers)?,
        query: fields(&reads.query)?,
        cookies: fields(&reads.cookies)?,
        response_headers: headers(&reads.response_headers)?,
    })
}

/// What a gateway knows of a routed request besides its header and route.
#[derive(Debug, Clone)]
pub struct RequestFacts<'a> {
    pub gateway: &'a str,
    pub host: Option<&'a str>,
    pub client_ip: Option<IpAddr>,
    /// The trace of its edge span.
    pub trace: Option<TraceContext>,
    pub received: SystemTime,
    /// When the gateway took it, which its duration is measured from.
    pub started: Instant,
}

/// What a gateway knows of a request once it is done.
#[derive(Debug, Clone, Default)]
pub struct CompleteFacts {
    /// The status written to the client; 0 when none was.
    pub status: u16,
    pub error: Option<String>,
    /// Whether the gateway answered the request itself, after it was routed:
    /// a service it has no address for, say. A Middleware's answer is the
    /// run's to know.
    pub rejected_by_gateway: bool,
    pub upstream_duration: Option<Duration>,
}

/// What the `request` hooks decided.
#[derive(Debug, Clone, PartialEq)]
pub enum RequestOutcome {
    /// Forward the request.
    Continue {
        /// The Request Context fields to send the service, encoded, by name:
        /// each in the [`reqctx::header_name`] of its name. Written after the
        /// client's `x-encore-meta-*` headers are stripped, and before the
        /// request is signed.
        context: Vec<(String, String)>,
        /// Attributes for the edge span, in the order they were given.
        attributes: Vec<(String, AttributeValue)>,
    },
    /// Answer the request with `rejection` instead: `by` decided to, or
    /// failed and fails closed.
    Respond {
        rejection: Rejection,
        by: String,
        failure: Option<Failure>,
    },
}

/// How a Middleware's hook failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub kind: FailureKind,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// It did not answer by its deadline.
    Timeout,
    /// Its in-flight limit was reached.
    Overloaded,
    /// It returned an error.
    Error,
    /// It panicked, or its binding reported an exception as one.
    Panic,
    /// It answered with something the gateway refuses: an edit to a
    /// protected header, an invalid Request Context field, a rejection with
    /// an invalid status or code.
    Invalid,
}

impl FailureKind {
    pub fn name(self) -> &'static str {
        match self {
            FailureKind::Timeout => "timeout",
            FailureKind::Overloaded => "overloaded",
            FailureKind::Error => "error",
            FailureKind::Panic => "panic",
            FailureKind::Invalid => "invalid",
        }
    }
}

impl Failure {
    fn panicked(panic: String) -> Self {
        Failure {
            kind: FailureKind::Panic,
            message: panic,
        }
    }

    fn invalid(message: impl Into<String>) -> Self {
        Failure {
            kind: FailureKind::Invalid,
            message: message.into(),
        }
    }

    /// What a request is answered with when a Middleware failing closed
    /// fails it: unavailable for a Middleware that is slow or saturated,
    /// which a client may retry, and an internal error otherwise. The
    /// message names neither the Middleware nor the failure, which only the
    /// log and the edge span get.
    /// A hook's failure, as its error says.
    fn of(error: HookError) -> Self {
        Failure {
            kind: if error.is_overloaded() {
                FailureKind::Overloaded
            } else if error.is_timed_out() {
                FailureKind::Timeout
            } else {
                FailureKind::Error
            },
            message: error.message,
        }
    }

    pub fn rejection(&self) -> Rejection {
        match self.kind {
            FailureKind::Timeout | FailureKind::Overloaded => {
                Rejection::error(503, "unavailable", "the service is currently unavailable")
            }
            _ => Rejection::error(500, "internal", "an internal error occurred"),
        }
    }
}

/// One call of a Middleware's hook, for a child span of the request's edge
/// span (`middleware <name> <hook>`). Recorded for `request` and `response`;
/// the body hooks are observations too small for spans, and `complete` runs
/// after the edge span has ended.
#[derive(Debug, Clone, PartialEq)]
pub struct HookCall {
    pub middleware: Arc<str>,
    pub hook: Hook,
    pub start: SystemTime,
    pub duration: Duration,
    pub outcome: HookOutcome,
}

#[derive(Debug, Clone, PartialEq)]
pub enum HookOutcome {
    /// It let the request through, or edited the response.
    Ok,
    /// It answered the request with `status`.
    Responded { status: u16 },
    /// It failed. A `request` hook's failure was handled by its `on_error`;
    /// a `response` hook's edits were dropped.
    Failed(Failure),
}

/// The run of a gateway's Middleware for one request, from its routing to its
/// logging. It lives in the request's pingora context, and each method is
/// called from the phase its doc names.
pub struct ChainRun {
    queue: Option<CompleteQueue>,
    request: RequestInfo,
    /// The Middleware matching the request, in order.
    slots: Vec<Slot>,
    /// The Request Context fields set, encoded.
    context: BTreeMap<String, String>,
    calls: Vec<HookCall>,
    rejected_by: Option<Arc<str>>,
    request_body_size: u64,
    response_body_size: u64,
    /// Whether [`Self::complete`] has run.
    done: bool,
}

/// What every view of the request shares.
struct RequestInfo {
    id: RequestId,
    gateway: String,
    service: String,
    route: String,
    method: String,
    path: String,
    host: Option<String>,
    client_ip: Option<IpAddr>,
    params: Vec<(String, String)>,
    trace: Option<TraceContext>,
    received: SystemTime,
    started: Instant,
}

/// A Middleware matching the request.
struct Slot {
    entry: Arc<Entry>,
    state: State,
    /// The hooks its `request` hook skipped.
    skip: Hooks,
    /// Whether any of its hooks has been called, so it is owed `on_finish`.
    called: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Its `request` hook has not been called.
    Pending,
    /// Its `request` hook let the request through, or failed open.
    Passed,
    /// Its `request` hook answered the request, or failed closed.
    Answered,
}

impl Slot {
    /// Whether `hook` is still to be called for the request.
    fn active(&self, hook: Hooks) -> bool {
        self.hooks().contains(hook)
    }

    fn hooks(&self) -> Hooks {
        self.entry.hooks.difference(self.skip)
    }

    /// Whether it let the request through: its `request` hook did, or it
    /// has none. Only those are shown the request's bodies and response.
    fn let_through(&self) -> bool {
        self.state == State::Passed || !self.entry.hooks.contains(Hooks::REQUEST)
    }
}

impl ChainRun {
    pub fn id(&self) -> RequestId {
        self.request.id
    }

    /// The names of the Middleware matching the request, in order.
    pub fn matched(&self) -> impl Iterator<Item = &str> {
        self.slots.iter().map(|s| &*s.entry.name)
    }

    /// The Middleware that answered the request, when one did.
    pub fn rejected_by(&self) -> Option<&str> {
        self.rejected_by.as_deref()
    }

    /// The hook calls made since the last call, for their spans.
    pub fn take_calls(&mut self) -> Vec<HookCall> {
        std::mem::take(&mut self.calls)
    }

    /// From `request_filter`, once the request is routed: runs the `request`
    /// hooks in order, until one answers the request.
    ///
    /// Each is shown `req` as the Middleware before it left it, and its
    /// header edits are made to `req` itself, which pingora copies to the
    /// request it sends upstream. A hook that fails — or answers with
    /// something the gateway refuses, such as an edit to a protected header —
    /// is handled by its `on_error`: closed, the request is answered with
    /// [`Failure::rejection`]; open, it goes on as if the hook had let it
    /// through untouched.
    pub async fn run_request(&mut self, req: &mut RequestHeader) -> RequestOutcome {
        let mut attributes = Vec::new();
        for i in 0..self.slots.len() {
            let entry = self.slots[i].entry.clone();
            if !entry.hooks.contains(Hooks::REQUEST) {
                continue;
            }
            let view = self.view(&self.slots[i], req);
            self.slots[i].called = true;

            let start = SystemTime::now();
            let timer = Instant::now();
            let decided = match entry.request(&view).await {
                Ok(Decision::Continue(cont)) => self.accept(cont, req).map(|(attrs, skip)| {
                    attributes.extend(attrs);
                    self.slots[i].skip = skip;
                    None
                }),
                Ok(Decision::Respond(rejection)) => {
                    check_rejection(&rejection).map(|()| Some(rejection))
                }
                Err(failure) => Err(failure),
            };
            let outcome = match &decided {
                Ok(None) => HookOutcome::Ok,
                Ok(Some(rejection)) => HookOutcome::Responded {
                    status: rejection.status,
                },
                Err(failure) => HookOutcome::Failed(failure.clone()),
            };
            self.calls.push(HookCall {
                middleware: entry.name.clone(),
                hook: Hook::Request,
                start,
                duration: timer.elapsed(),
                outcome,
            });

            match decided {
                Ok(None) => self.slots[i].state = State::Passed,
                Ok(Some(rejection)) => {
                    self.slots[i].state = State::Answered;
                    self.rejected_by = Some(entry.name.clone());
                    return RequestOutcome::Respond {
                        rejection,
                        by: entry.name.to_string(),
                        failure: None,
                    };
                }
                Err(failure) => {
                    self.log_failure(&entry, Hook::Request, &failure);
                    match entry.on_error {
                        OnError::FailOpen => self.slots[i].state = State::Passed,
                        OnError::FailClosed => {
                            self.slots[i].state = State::Answered;
                            self.rejected_by = Some(entry.name.clone());
                            return RequestOutcome::Respond {
                                rejection: failure.rejection(),
                                by: entry.name.to_string(),
                                failure: Some(failure),
                            };
                        }
                    }
                }
            }
        }
        RequestOutcome::Continue {
            context: self.context(),
            attributes,
        }
    }

    /// The Request Context fields set, encoded, by name.
    pub fn context(&self) -> Vec<(String, String)> {
        self.context
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// Checks a `request` hook's `cont` whole, then applies it: its header
    /// edits to `req`, its Request Context to the run. Its attributes and
    /// skipped hooks are returned. Nothing of a refused one is applied.
    fn accept(
        &mut self,
        cont: Continue,
        req: &mut RequestHeader,
    ) -> Result<(Vec<(String, AttributeValue)>, Hooks), Failure> {
        let edits = check_edits(&cont.header_edits)?;
        let context = if cont.context.is_empty() {
            None
        } else {
            Some(self.next_context(&cont.context)?)
        };
        apply_edits(req, edits)?;
        if let Some(context) = context {
            self.context = context;
        }
        Ok((cont.attributes, cont.skip))
    }

    /// The Request Context with `changes` made, if it is within its limits.
    fn next_context(
        &self,
        changes: &[(String, Option<String>)],
    ) -> Result<BTreeMap<String, String>, Failure> {
        let mut next = self.context.clone();
        for (name, value) in changes {
            if !reqctx::valid_name(name) {
                return Err(Failure::invalid(format!(
                    "{name:?} is not a Request Context field name"
                )));
            }
            let Some(value) = value else {
                next.remove(name);
                continue;
            };
            // The service decodes what it is sent, so the gateway sends
            // nothing it could not.
            let base64url = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_');
            if !value.bytes().all(base64url) || reqctx::decode(value).is_err() {
                return Err(Failure::invalid(format!(
                    "Request Context field {name} is not encoded as base64url without padding"
                )));
            }
            if value.len() > reqctx::MAX_FIELD_SIZE {
                return Err(Failure::invalid(format!(
                    "Request Context field {name} takes {} bytes encoded, more than the \
                     {} a field may",
                    value.len(),
                    reqctx::MAX_FIELD_SIZE
                )));
            }
            next.insert(name.clone(), value.clone());
        }
        let total: usize = next.values().map(String::len).sum();
        if total > reqctx::MAX_FIELDS_SIZE {
            return Err(Failure::invalid(format!(
                "the request's Request Context would take {total} bytes encoded, more than \
                 the {} a request's may",
                reqctx::MAX_FIELDS_SIZE
            )));
        }
        Ok(next)
    }

    /// From `response_filter`, before CORS: runs the `response` hooks in
    /// reverse order, each editing `resp`'s headers, for the Middleware that
    /// let the request through.
    ///
    /// A hook that fails has its edits dropped; the response is on its way,
    /// and `on_error` is for the request.
    pub async fn run_response(&mut self, resp: &mut ResponseHeader) {
        for i in (0..self.slots.len()).rev() {
            let slot = &self.slots[i];
            if !slot.active(Hooks::RESPONSE) || !slot.let_through() {
                continue;
            }
            let entry = slot.entry.clone();
            let view = ResponseView {
                status: resp.status.as_u16(),
                headers: read_headers(&resp.headers, &entry.reads.response_headers),
            };
            self.slots[i].called = true;

            let start = SystemTime::now();
            let timer = Instant::now();
            let edited = match entry.response(self.request.id, &view).await {
                Ok(edits) => check_edits(&edits).and_then(|edits| apply_edits(resp, edits)),
                Err(failure) => Err(failure),
            };
            let outcome = match edited {
                Ok(()) => HookOutcome::Ok,
                Err(failure) => {
                    self.log_failure(&entry, Hook::Response, &failure);
                    HookOutcome::Failed(failure)
                }
            };
            self.calls.push(HookCall {
                middleware: entry.name.clone(),
                hook: Hook::Response,
                start,
                duration: timer.elapsed(),
                outcome,
            });
        }
    }

    /// From `request_body_filter`, for every chunk: counts it, and shows it
    /// to the `request_body` hooks of the Middleware that let the request
    /// through.
    pub fn request_body(&mut self, chunk: Option<&Bytes>, end: bool) {
        self.request_body_size += chunk.map_or(0, |c| c.len() as u64);
        self.body(Hook::RequestBody, chunk, end);
    }

    /// From `response_body_filter`, for every chunk: counts it, and shows it
    /// to the `response_body` hooks of the Middleware that let the request
    /// through.
    pub fn response_body(&mut self, chunk: Option<&Bytes>, end: bool) {
        self.response_body_size += chunk.map_or(0, |c| c.len() as u64);
        self.body(Hook::ResponseBody, chunk, end);
    }

    fn body(&mut self, hook: Hook, chunk: Option<&Bytes>, end: bool) {
        static EMPTY: Bytes = Bytes::new();
        let chunk = chunk.unwrap_or(&EMPTY);
        let id = self.request.id;
        for slot in &mut self.slots {
            if !slot.active(hook.into()) || !slot.let_through() {
                continue;
            }
            slot.called = true;
            let handler = &slot.entry.handler;
            let called = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match hook {
                Hook::RequestBody => handler.on_request_body(id, chunk, end),
                _ => handler.on_response_body(id, chunk, end),
            }));
            if let Err(panic) = called {
                // Not logged from `self`, which the loop holds.
                tracing::error!(
                    middleware = %slot.entry.name,
                    hook = hook.name(),
                    request_id = id.0,
                    error = %panic_message(panic),
                    "middleware hook panicked"
                );
            }
        }
    }

    /// From `logging`, once the request is done: queues its `complete` hooks
    /// — for every Middleware matching it that takes one, whether or not the
    /// request reached it — and then its `on_finish`es, for every Middleware
    /// called at all. `req` is the request as forwarded.
    pub fn complete(mut self, req: &RequestHeader, facts: CompleteFacts) {
        self.done = true;
        let rejected_by = match &self.rejected_by {
            Some(name) => Some(name.to_string()),
            None => facts
                .rejected_by_gateway
                .then(|| REJECTED_BY_GATEWAY.to_string()),
        };
        let duration = self.request.started.elapsed();

        let mut complete = Vec::new();
        // Each with whether it was called before `complete`.
        let mut finish = Vec::new();
        for slot in &self.slots {
            let completes = slot.active(Hooks::COMPLETE);
            if completes {
                let done = Completed {
                    request: self.view(slot, req),
                    status: facts.status,
                    rejected_by: rejected_by.clone(),
                    error: facts.error.clone(),
                    received: self.request.received,
                    duration,
                    upstream_duration: facts.upstream_duration,
                    request_body_size: self.request_body_size,
                    response_body_size: self.response_body_size,
                };
                complete.push((slot.entry.clone(), done));
            }
            if slot.called || completes {
                finish.push((slot.entry.clone(), slot.called));
            }
        }

        let id = self.request.id;
        match &self.queue {
            Some(queue) if !complete.is_empty() => queue.push(id, complete, finish),
            _ => {
                for (entry, _) in finish {
                    entry.finish(id);
                }
            }
        }
    }

    /// The request as `slot`'s Middleware is shown it, with `req`'s headers.
    fn view(&self, slot: &Slot, req: &RequestHeader) -> RequestView {
        let info = &self.request;
        let reads = &slot.entry.reads;
        let pick = |pairs: Vec<(String, String)>, set: &ReadSet| match set {
            ReadSet::All => pairs,
            ReadSet::Names(names) => pairs
                .into_iter()
                .filter(|(name, _)| names.contains(name))
                .collect(),
        };
        RequestView {
            id: info.id,
            gateway: info.gateway.clone(),
            service: info.service.clone(),
            route: info.route.clone(),
            method: info.method.clone(),
            path: info.path.clone(),
            host: info.host.clone(),
            client_ip: info.client_ip,
            params: info.params.clone(),
            headers: read_headers(&req.headers, &reads.headers),
            query: if reads.query.is_empty() {
                Vec::new()
            } else {
                pick(parse_query(req.uri.query()), &reads.query)
            },
            cookies: if reads.cookies.is_empty() {
                Vec::new()
            } else {
                pick(parse_cookies(&req.headers), &reads.cookies)
            },
            trace: info.trace.clone(),
            context: self.context(),
            hooks: slot.hooks(),
        }
    }

    fn log_failure(&self, entry: &Entry, hook: Hook, failure: &Failure) {
        let handling = match (hook, entry.on_error) {
            (Hook::Request, OnError::FailClosed) => "the request is refused",
            (Hook::Request, OnError::FailOpen) => "the request goes on without it",
            _ => "its edits are dropped",
        };
        tracing::warn!(
            middleware = %entry.name,
            hook = hook.name(),
            request_id = self.request.id.0,
            gateway = %self.request.gateway,
            route = %self.request.route,
            failure = failure.kind.name(),
            error = %failure.message,
            "middleware failed; {handling}"
        );
    }
}

impl Drop for ChainRun {
    /// A run dropped before it completed — its request abandoned in some way
    /// pingora does not log — still owes its Middleware their `on_finish`.
    fn drop(&mut self) {
        if self.done {
            return;
        }
        for slot in &self.slots {
            if slot.called {
                slot.entry.finish(self.request.id);
            }
        }
    }
}

/// The headers in `headers` that `set` reads, never Encore's own.
fn read_headers(headers: &HeaderMap, set: &ReadSet) -> Vec<(String, String)> {
    match set {
        ReadSet::All => headers
            .iter()
            .filter(|(name, _)| !encores(name.as_str()))
            .map(|(name, value)| (name.as_str().to_string(), header_value(value).into_owned()))
            .collect(),
        ReadSet::Names(names) => names
            .iter()
            .flat_map(|name| {
                headers
                    .get_all(name.as_str())
                    .iter()
                    .map(move |value| (name.clone(), header_value(value).into_owned()))
            })
            .collect(),
    }
}

/// A header edit, checked.
struct CheckedEdit {
    /// As the Middleware spelled it, which HTTP/1 sends.
    name: String,
    lowercase: HeaderName,
    /// None for a removal; `Some((value, replace))` otherwise.
    value: Option<(HeaderValue, bool)>,
}

/// `edits`, if every one is to a header a Middleware may edit, with a valid
/// name and value.
fn check_edits(edits: &[HeaderEdit]) -> Result<Vec<CheckedEdit>, Failure> {
    edits
        .iter()
        .map(|edit| {
            let name = edit.name();
            let lowercase = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| Failure::invalid(format!("invalid header name {name:?}")))?;
            if protected(lowercase.as_str()) {
                return Err(Failure::invalid(format!(
                    "edited {lowercase}, which middleware may not"
                )));
            }
            let value = |value: &str, replace| {
                HeaderValue::from_str(value)
                    .map(|v| Some((v, replace)))
                    .map_err(|_| Failure::invalid(format!("invalid value for header {lowercase}")))
            };
            let value = match edit {
                HeaderEdit::Set { value: v, .. } => value(v, true)?,
                HeaderEdit::Add { value: v, .. } => value(v, false)?,
                HeaderEdit::Remove { .. } => None,
            };
            Ok(CheckedEdit {
                name: name.to_string(),
                lowercase,
                value,
            })
        })
        .collect()
}

/// A request's or response's header, as pingora keeps it: with the case its
/// names were sent in, which edits must go through.
trait EditHeaders {
    fn insert(&mut self, name: String, value: HeaderValue) -> pingora::Result<()>;
    fn append(&mut self, name: String, value: HeaderValue) -> pingora::Result<()>;
    fn remove(&mut self, name: &HeaderName);
}

impl EditHeaders for RequestHeader {
    fn insert(&mut self, name: String, value: HeaderValue) -> pingora::Result<()> {
        self.insert_header(name, value)
    }
    fn append(&mut self, name: String, value: HeaderValue) -> pingora::Result<()> {
        self.append_header(name, value).map(|_| ())
    }
    fn remove(&mut self, name: &HeaderName) {
        self.remove_header(name);
    }
}

impl EditHeaders for ResponseHeader {
    fn insert(&mut self, name: String, value: HeaderValue) -> pingora::Result<()> {
        self.insert_header(name, value)
    }
    fn append(&mut self, name: String, value: HeaderValue) -> pingora::Result<()> {
        self.append_header(name, value).map(|_| ())
    }
    fn remove(&mut self, name: &HeaderName) {
        self.remove_header(name);
    }
}

fn apply_edits(target: &mut impl EditHeaders, edits: Vec<CheckedEdit>) -> Result<(), Failure> {
    for edit in edits {
        let applied = match edit.value {
            Some((value, true)) => target.insert(edit.name, value),
            Some((value, false)) => target.append(edit.name, value),
            None => {
                target.remove(&edit.lowercase);
                Ok(())
            }
        };
        applied.map_err(|err| Failure::invalid(format!("editing {}: {err}", edit.lowercase)))?;
    }
    Ok(())
}

/// Whether the gateway can answer with `rejection`.
fn check_rejection(rejection: &Rejection) -> Result<(), Failure> {
    if !(200..=599).contains(&rejection.status) {
        return Err(Failure::invalid(format!(
            "answered with status {}",
            rejection.status
        )));
    }
    if let Some(code) = &rejection.code {
        if !ERROR_CODES.contains(&code.as_str()) {
            return Err(Failure::invalid(format!(
                "answered with {code:?}, which is not an Encore error code"
            )));
        }
        if rejection.body.is_some() {
            return Err(Failure::invalid(
                "answered with both an error code and a body",
            ));
        }
    }
    for (name, value) in &rejection.headers {
        let lowercase = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| Failure::invalid(format!("invalid header name {name:?}")))?;
        if protected(lowercase.as_str()) {
            return Err(Failure::invalid(format!(
                "answered with {lowercase}, which middleware may not set"
            )));
        }
        HeaderValue::from_str(value)
            .map_err(|_| Failure::invalid(format!("invalid value for header {lowercase}")))?;
    }
    Ok(())
}
