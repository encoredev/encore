//! A gateway program's Middleware, implemented by a language binding that
//! pulls their hook events ([`Host::next`]) and answers them
//! ([`Host::reply`]), rather than being called into per hook (ADR 0001,
//! "Bindings").
//!
//! Each registered Middleware is a [`Forwarder`]: its hooks queue an event
//! for the binding, and the `request` and `response` hooks wait for the
//! answer, as long as the Middleware's timeout lets them; the chain fails
//! the hook after that, and a late answer is dropped. The other hooks
//! return at once, as the chain requires of them.
//!
//! One queue holds the events of every Middleware and request, in the order
//! they happened, so the events of one request reach a binding in its
//! lifecycle's order. A binding pulling with several threads keeps that
//! order across them by the batches' sequence numbers ([`crate::packed`]).
//!
//! The queue is bounded, so a binding that stops or falls behind cannot make
//! public traffic grow the gateway's memory without end:
//!
//! - what the request path does not wait for — body chunks over
//!   [`BODY_BYTES_LIMIT`] queued, `complete` events over [`COMPLETE_LIMIT`] —
//!   is dropped, counted and logged, as the gateway's own complete queue
//!   drops what it cannot hold;
//! - a `request` or `response` hook past [`HOOK_LIMIT`] events queued is not
//!   queued: it fails at once as overloaded, which its Middleware's
//!   `on_error` answers (503, failing closed). A hook that times out leaves
//!   its event queued, so without the bound a stalled binding would collect
//!   one per request;
//! - a request the binding was not told of is not told of later either: its
//!   body chunks, `complete` and `finish` events are dropped too;
//! - `finish` events of the requests it was told of are never dropped: a
//!   binding must hear them to drop a request's state, and there are no more
//!   of them than of the requests it was told of.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use encore_gateway::middleware::{
    Completed, Decision, HeaderEdit, HookError, Hooks, Middleware, MiddlewareSpec, RequestId,
    RequestView, ResponseView,
};
use encore_gateway::program::{Listen, ProgramEnv};
use encore_sdk_core::encore::runtime::v1 as pb;
use encore_sdk_core::shutdown::Serving;
use encore_telemetry::propagation;
use tokio::sync::oneshot;

use crate::packed::{self, Event, Payload, Reply};

/// The most body chunk bytes queued for a binding at once.
pub const BODY_BYTES_LIMIT: usize = 64 << 20;

/// The most `complete` events queued for a binding at once.
pub const COMPLETE_LIMIT: usize = 64 << 10;

/// The most `request` and `response` events queued for a binding at once.
pub const HOOK_LIMIT: usize = 16 << 10;

/// What [`Host::next_events`] found.
#[derive(Debug)]
pub enum Events {
    /// Events, in the order they were queued, and the batch's sequence
    /// number: 0, 1, 2, … in the order batches were taken, so a binding
    /// taking them with several threads hands them on in order.
    Batch { sequence: u64, events: Vec<Event> },
    /// None came in time.
    Timeout,
    /// The gateway stopped and every event was taken: none will come.
    Closed,
}

/// What [`Host::next`] found.
#[derive(Debug)]
pub enum Next {
    /// A packed batch of events.
    Batch(Vec<u8>),
    /// None came in time.
    Timeout,
    /// The gateway stopped and every event was taken: none will come.
    Closed,
}

/// Errors returned when registering middleware or serving a gateway.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Spec(#[from] encore_gateway::middleware::Error),
    #[error("middleware must be registered before serving the gateway")]
    Serving,
    #[error("the gateway has already been served")]
    Served,
    #[error(transparent)]
    Gateway(#[from] encore_gateway::GatewayError),
}

/// A gateway program's Middleware, as a binding registers them, and the
/// events of their hooks.
pub struct Host {
    shared: Arc<Shared>,
    /// Until served.
    specs: Mutex<Option<Vec<MiddlewareSpec>>>,
}

struct Shared {
    queue: Mutex<Queue>,
    ready: Condvar,
    /// The hooks waiting for the binding's answer, by event id, with when
    /// each began waiting.
    waiting: Mutex<HashMap<u64, (Waiter, Instant)>>,
    next_event: AtomicU64,
    dropped: AtomicU64,
    /// Whether views carry the propagation mark (ADR 0003), as the slice's
    /// `check_propagation` says.
    mark: AtomicBool,
}

#[derive(Default)]
struct Queue {
    events: VecDeque<Event>,
    /// The next batch's sequence number.
    batch: u64,
    /// Set once the gateway has stopped.
    closed: bool,
    body_bytes: usize,
    completes: usize,
    /// The `request` and `response` events queued.
    hooks: usize,
    /// The requests, by Middleware and request id, whose `request` event
    /// was not queued, until their `finish`: the binding hears nothing of
    /// them.
    untold: HashSet<(u32, u64)>,
}

enum Waiter {
    Request(oneshot::Sender<Reply<Decision>>),
    Response(oneshot::Sender<Reply<Vec<HeaderEdit>>>),
}

/// A binding's answer to a hook, of either kind.
enum Answer {
    Request(Reply<Decision>),
    Response(Reply<Vec<HeaderEdit>>),
}

impl Waiter {
    /// Hands the hook `answer`. One of the other kind's fails it, and is an
    /// error: the binding answered a `response` event as a `request` one, or
    /// the other way round.
    fn answer(self, answer: Answer) -> Result<bool, String> {
        match (self, answer) {
            (Waiter::Request(tx), Answer::Request(reply)) => _ = tx.send(reply),
            (Waiter::Response(tx), Answer::Response(reply)) => _ = tx.send(reply),
            (waiter, _) => {
                let err = "its binding answered the hook as another kind of hook".to_string();
                waiter.fail(err.clone());
                return Err(err);
            }
        }
        Ok(true)
    }

    /// Fails the hook, with why.
    fn fail(self, err: String) {
        match self {
            Waiter::Request(tx) => _ = tx.send(Reply::Error(err)),
            Waiter::Response(tx) => _ = tx.send(Reply::Error(err)),
        }
    }
}

impl Default for Host {
    fn default() -> Self {
        Self::new()
    }
}

impl Host {
    pub fn new() -> Self {
        Host {
            shared: Arc::new(Shared {
                queue: Mutex::new(Queue::default()),
                ready: Condvar::new(),
                waiting: Mutex::new(HashMap::new()),
                next_event: AtomicU64::new(1),
                dropped: AtomicU64::new(0),
                mark: AtomicBool::new(false),
            }),
            specs: Mutex::new(Some(Vec::new())),
        }
    }

    /// Registers a Middleware, as [`MiddlewareSpec::from_json`] states it,
    /// after those registered before. Returns its id, which its events name.
    /// Names and interests are checked when the gateway is served.
    ///
    /// A Middleware taking `response` or a body hook without `request` is
    /// called at `request` too, without waiting for it: the binding learns
    /// of the request it will be shown the rest of.
    pub fn register(&self, spec_json: &str) -> Result<u32, Error> {
        let mut specs = self.specs.lock().expect("specs lock poisoned");
        let Some(specs) = specs.as_mut() else {
            return Err(Error::Serving);
        };
        let id = specs.len() as u32;
        let placeholder = Arc::new(Forwarder {
            id,
            shared: Arc::clone(&self.shared),
            observe_request: false,
        });
        let mut spec = MiddlewareSpec::from_json(spec_json, placeholder)?;
        let hooks = spec.interest.hooks;
        let observe_request = !hooks.contains(Hooks::REQUEST)
            && [Hooks::REQUEST_BODY, Hooks::RESPONSE, Hooks::RESPONSE_BODY]
                .into_iter()
                .any(|hook| hooks.contains(hook));
        if observe_request {
            spec.interest.hooks = hooks | Hooks::REQUEST;
        }
        spec.handler = Arc::new(Forwarder {
            id,
            shared: Arc::clone(&self.shared),
            observe_request,
        });
        specs.push(spec);
        Ok(id)
    }

    /// Binds the gateway `cfg` hosts where `env` says, with the Middleware
    /// registered, and serves it on `handle` until the shutdown stops
    /// `serving`. Returns once it is listening, with where.
    ///
    /// A program that owns the container's external port drains first
    /// (`encore_gateway::program`, "Stopping"): it holds the shutdown back
    /// ([`Serving::hold`]) while it drains, from the shutdown's beginning — the
    /// supervisor's first SIGTERM — until the host stops waiting for it — the
    /// second — or its drain budget is spent. Only then does the shutdown
    /// stop it, and its deadline start; the infrastructure its Middleware
    /// uses stays up meanwhile.
    pub fn serve(
        &self,
        cfg: &pb::RuntimeConfig,
        env: &ProgramEnv,
        handle: &tokio::runtime::Handle,
        serving: &Serving,
    ) -> Result<Listen, Error> {
        let specs = self
            .specs
            .lock()
            .expect("specs lock poisoned")
            .take()
            .ok_or(Error::Served)?;
        let check_propagation = cfg
            .deployment
            .as_ref()
            .and_then(|d| d.observability.as_ref())
            .and_then(|o| o.telemetry.as_ref())
            .is_some_and(|t| t.check_propagation);
        self.shared.mark.store(check_propagation, Ordering::Relaxed);
        let shared = Arc::clone(&self.shared);
        crate::serve::serve(cfg, env, handle, serving, specs, move |_| shared.close())
    }

    /// Waits up to `timeout` for events, and takes up to `max` of them, at
    /// least one, packed: what a binding over the C ABI is given.
    pub fn next(&self, max: usize, timeout: Duration) -> Next {
        match self.next_events(max, timeout) {
            Events::Batch { sequence, events } => {
                Next::Batch(packed::encode_batch(sequence, &events))
            }
            Events::Timeout => Next::Timeout,
            Events::Closed => Next::Closed,
        }
    }

    /// [`next`](Self::next), unpacked: for a binding in Rust, as the Python
    /// SDK's, which hands the events on as its own objects.
    pub fn next_events(&self, max: usize, timeout: Duration) -> Events {
        let queue = self.shared.queue.lock().expect("queue lock poisoned");
        let (mut queue, _) = self
            .shared
            .ready
            .wait_timeout_while(queue, timeout, |q| q.events.is_empty() && !q.closed)
            .expect("queue lock poisoned");
        if queue.events.is_empty() {
            return if queue.closed {
                Events::Closed
            } else {
                Events::Timeout
            };
        }
        let n = queue.events.len().min(max.max(1));
        let events: Vec<Event> = queue.events.drain(..n).collect();
        for event in &events {
            match &event.payload {
                Payload::RequestBody { chunk, .. } | Payload::ResponseBody { chunk, .. } => {
                    queue.body_bytes -= chunk.len()
                }
                Payload::Complete(_) => queue.completes -= 1,
                Payload::Request(_) | Payload::Response { .. } => queue.hooks -= 1,
                _ => {}
            }
        }
        let sequence = queue.batch;
        queue.batch += 1;
        // More for another puller.
        if !queue.events.is_empty() {
            self.shared.ready.notify_one();
        }
        drop(queue);
        Events::Batch { sequence, events }
    }

    /// Answers the event `event_id` with the packed reply `reply`. `Ok(false)`
    /// when no hook waits for it any more: it timed out. A reply that does
    /// not decode fails the hook, and is an error.
    pub fn reply(&self, event_id: u64, reply: &[u8]) -> Result<bool, String> {
        let Some(waiter) = self.waiter(event_id) else {
            return Ok(false);
        };
        let decoded = match &waiter {
            Waiter::Request(_) => packed::decode_request_reply(reply).map(Answer::Request),
            Waiter::Response(_) => packed::decode_response_reply(reply).map(Answer::Response),
        };
        match decoded {
            Ok(answer) => waiter.answer(answer),
            Err(err) => {
                let err = format!("its binding's reply is invalid: {err}");
                waiter.fail(err.clone());
                Err(err)
            }
        }
    }

    /// Answers the `request` event `event_id` with `reply`: [`reply`](Self::reply),
    /// unpacked. `Ok(false)` when no hook waits for it any more. An event
    /// that is not a `request` event's fails its hook, and is an error.
    pub fn answer_request(&self, event_id: u64, reply: Reply<Decision>) -> Result<bool, String> {
        match self.waiter(event_id) {
            None => Ok(false),
            Some(waiter) => waiter.answer(Answer::Request(reply)),
        }
    }

    /// Answers the `response` event `event_id` with `reply`, as
    /// [`answer_request`](Self::answer_request) does a `request` event.
    pub fn answer_response(
        &self,
        event_id: u64,
        reply: Reply<Vec<HeaderEdit>>,
    ) -> Result<bool, String> {
        match self.waiter(event_id) {
            None => Ok(false),
            Some(waiter) => waiter.answer(Answer::Response(reply)),
        }
    }

    /// The hook waiting for the answer to `event_id`, no longer waiting.
    fn waiter(&self, event_id: u64) -> Option<Waiter> {
        self.shared
            .waiting
            .lock()
            .expect("waiting lock poisoned")
            .remove(&event_id)
            .map(|(waiter, _)| waiter)
    }

    /// How long the hook of `event_id` has waited for its answer; None once
    /// it waits no more, answered or given up on, as when its Middleware's
    /// timeout passed. A binding times the hook by what is left of that
    /// timeout, and does not run one no longer waited for.
    pub fn waited(&self, event_id: u64) -> Option<Duration> {
        self.shared
            .waiting
            .lock()
            .expect("waiting lock poisoned")
            .get(&event_id)
            .map(|(_, since)| since.elapsed())
    }

    /// How many body chunks and `complete` events were dropped, the binding
    /// not keeping up.
    pub fn dropped(&self) -> u64 {
        self.shared.dropped.load(Ordering::Relaxed)
    }
}

impl Shared {
    /// Queues `event` for the binding. `false` when it is not queued: the
    /// queue is over its bound for it, or its request was not told of.
    fn push(&self, event: Event) -> bool {
        let mut queue = self.queue.lock().expect("queue lock poisoned");
        let key = (event.middleware, event.request);
        if queue.untold.contains(&key) {
            if matches!(event.payload, Payload::Finish) {
                queue.untold.remove(&key);
            }
            return false;
        }
        let over = match &event.payload {
            Payload::RequestBody { chunk, .. } | Payload::ResponseBody { chunk, .. } => {
                let over = queue.body_bytes + chunk.len() > BODY_BYTES_LIMIT;
                if !over {
                    queue.body_bytes += chunk.len();
                }
                over
            }
            Payload::Complete(_) => {
                let over = queue.completes >= COMPLETE_LIMIT;
                if !over {
                    queue.completes += 1;
                }
                over
            }
            Payload::Request(_) | Payload::Response { .. } => {
                let over = queue.hooks >= HOOK_LIMIT;
                if over {
                    if matches!(event.payload, Payload::Request(_)) {
                        queue.untold.insert(key);
                    }
                } else {
                    queue.hooks += 1;
                }
                over
            }
            Payload::Finish => false,
        };
        if over {
            drop(queue);
            let total = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            // Each time the count reaches a power of two, so a binding that
            // stays behind is heard of without a line per event.
            if total.is_power_of_two() {
                log::warn!(
                    "the gateway's middleware are not keeping up: {total} hooks, body chunks \
                     and complete events have not been handed to them"
                );
            }
            return false;
        }
        queue.events.push_back(event);
        drop(queue);
        self.ready.notify_one();
        true
    }

    fn close(&self) {
        self.queue.lock().expect("queue lock poisoned").closed = true;
        self.ready.notify_all();
    }

    /// A new event id, waited for by `waiter`, until the guard is dropped.
    fn wait(self: &Arc<Self>, waiter: Waiter) -> (u64, WaitGuard) {
        let id = self.next_event.fetch_add(1, Ordering::Relaxed);
        self.waiting
            .lock()
            .expect("waiting lock poisoned")
            .insert(id, (waiter, Instant::now()));
        (
            id,
            WaitGuard {
                shared: Arc::clone(self),
                id,
            },
        )
    }
}

/// Stops waiting for an answer when the hook is over, answered or not: a
/// hook timing out drops its future, and with it this.
struct WaitGuard {
    shared: Arc<Shared>,
    id: u64,
}

impl Drop for WaitGuard {
    fn drop(&mut self) {
        self.shared
            .waiting
            .lock()
            .expect("waiting lock poisoned")
            .remove(&self.id);
    }
}

/// A registered Middleware: each hook an event for the binding.
pub struct Forwarder {
    id: u32,
    shared: Arc<Shared>,
    /// Whether the binding takes no `request` hook, and is told of the
    /// request without being waited for.
    observe_request: bool,
}

impl Forwarder {
    /// `view` as the binding is shown it: with the propagation check on, its
    /// trace carries the mark, as every request Encore hands a service's code
    /// does (ADR 0003), so the calls a hook makes with its context are
    /// judged as calls made for the request.
    fn shown(&self, view: &RequestView) -> RequestView {
        let mut view = view.clone();
        if self.shared.mark.load(Ordering::Relaxed)
            && let Some(trace) = &mut view.trace
        {
            trace.tracestate = Some(propagation::with_mark(
                trace.tracestate.as_deref(),
                !view.context.is_empty(),
            ));
        }
        view
    }

    fn push(&self, request: RequestId, event_id: u64, payload: Payload) -> bool {
        self.shared.push(Event {
            middleware: self.id,
            request: request.0,
            event_id,
            payload,
        })
    }
}

/// Why a hook is not handed to the binding: it is behind.
const BEHIND: &str = "its binding is not keeping up: too many hooks are waiting for it";

/// What a binding's failure is to the chain: an error, a timeout, or for a
/// panic, a panic, which the chain catches and reports as one.
fn failed<T>(reply: Reply<T>) -> Result<T, HookError> {
    match reply {
        Reply::Ok(v) => Ok(v),
        Reply::Error(message) => Err(HookError::failed(message)),
        Reply::Timeout(message) => Err(HookError::timed_out(message)),
        #[cfg(panic = "unwind")]
        Reply::Panic(message) => std::panic::resume_unwind(Box::new(message)),
        #[cfg(not(panic = "unwind"))]
        Reply::Panic(message) => Err(HookError::failed(format!("panicked: {message}"))),
    }
}

// `async_trait` marks each boxed future `#[must_use]`, which recent clippy
// reports as doubled on every trait it expands.
#[allow(clippy::double_must_use)]
#[async_trait]
impl Middleware for Forwarder {
    async fn on_request(&self, req: &RequestView) -> Result<Decision, HookError> {
        if self.observe_request {
            let _ = self.push(req.id, 0, Payload::Request(Box::new(self.shown(req))));
            return Ok(Decision::proceed());
        }
        let (tx, rx) = oneshot::channel();
        let (event_id, _guard) = self.shared.wait(Waiter::Request(tx));
        if !self.push(
            req.id,
            event_id,
            Payload::Request(Box::new(self.shown(req))),
        ) {
            return Err(HookError::overloaded(BEHIND));
        }
        match rx.await {
            Ok(reply) => failed(reply),
            Err(_) => Err("its binding dropped the hook".into()),
        }
    }

    async fn on_response(
        &self,
        req: RequestId,
        resp: &ResponseView,
    ) -> Result<Vec<HeaderEdit>, HookError> {
        let (tx, rx) = oneshot::channel();
        let (event_id, _guard) = self.shared.wait(Waiter::Response(tx));
        if !self.push(
            req,
            event_id,
            Payload::Response {
                status: resp.status,
                headers: resp.headers.clone(),
            },
        ) {
            return Err(HookError::overloaded(BEHIND));
        }
        match rx.await {
            Ok(reply) => failed(reply),
            Err(_) => Err("its binding dropped the hook".into()),
        }
    }

    fn on_request_body(&self, req: RequestId, chunk: &Bytes, end: bool) {
        let chunk = chunk.clone();
        let _ = self.push(req, 0, Payload::RequestBody { chunk, end });
    }

    fn on_response_body(&self, req: RequestId, chunk: &Bytes, end: bool) {
        let chunk = chunk.clone();
        let _ = self.push(req, 0, Payload::ResponseBody { chunk, end });
    }

    fn on_complete(&self, done: &Completed) {
        let done = Completed {
            request: self.shown(&done.request),
            ..done.clone()
        };
        let _ = self.push(done.request.id, 0, Payload::Complete(Box::new(done)));
    }

    fn on_finish(&self, req: RequestId) {
        let _ = self.push(req, 0, Payload::Finish);
    }
}

#[cfg(test)]
mod tests;
