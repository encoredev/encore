//! A Middleware for testing a gateway end to end: it answers as scripted,
//! and records what it is called with.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;

use super::{
    CompleteQueue, Completed, Continue, Decision, HeaderEdit, HookError, Hooks, Interest,
    Middleware, MiddlewareSpec, Reads, RequestId, RequestView, ResponseView,
};

/// The calls of every Middleware of a test, in order, as `<name>:<hook>`.
pub(crate) type Log = Arc<Mutex<Vec<String>>>;

pub(crate) struct Scripted {
    name: &'static str,
    log: Log,
    decision: Decision,
    /// How long its `request` hook takes.
    delay: Duration,
    response_edits: Vec<HeaderEdit>,
    pub seen: Mutex<Vec<RequestView>>,
    pub completed: Mutex<Vec<Completed>>,
}

impl Scripted {
    /// One that lets every request through untouched.
    pub fn new(name: &'static str, log: &Log) -> Self {
        Scripted {
            name,
            log: Arc::clone(log),
            decision: Decision::proceed(),
            delay: Duration::ZERO,
            response_edits: Vec::new(),
            seen: Mutex::default(),
            completed: Mutex::default(),
        }
    }

    pub fn deciding(mut self, decision: Decision) -> Self {
        self.decision = decision;
        self
    }

    pub fn continuing(self, cont: Continue) -> Self {
        self.deciding(Decision::Continue(cont))
    }

    pub fn taking(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    pub fn editing_responses(mut self, edits: Vec<HeaderEdit>) -> Self {
        self.response_edits = edits;
        self
    }

    /// It, at `hooks`, matching every request, reading `reads` (JSON).
    pub fn spec(self: &Arc<Self>, hooks: Hooks, reads: &str) -> MiddlewareSpec {
        let interest = Interest {
            hooks,
            matches: None,
            reads: serde_json::from_str::<Reads>(reads).unwrap(),
        };
        MiddlewareSpec::new(self.name, interest, Arc::clone(self) as Arc<dyn Middleware>)
    }

    fn record(&self, hook: &str) {
        self.log
            .lock()
            .unwrap()
            .push(format!("{}:{hook}", self.name));
    }

    /// Its `complete` events, once there are `n`: they are delivered off
    /// the request path, after its response.
    pub async fn completed(&self, n: usize) -> Vec<Completed> {
        for _ in 0..250 {
            let completed = self.completed.lock().unwrap().clone();
            if completed.len() >= n {
                return completed;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{} never completed {n} requests", self.name)
    }
}

#[async_trait]
impl Middleware for Scripted {
    async fn on_request(&self, req: &RequestView) -> Result<Decision, HookError> {
        self.record("request");
        self.seen.lock().unwrap().push(req.clone());
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        Ok(self.decision.clone())
    }

    async fn on_response(
        &self,
        _req: RequestId,
        _resp: &ResponseView,
    ) -> Result<Vec<HeaderEdit>, HookError> {
        self.record("response");
        Ok(self.response_edits.clone())
    }

    fn on_request_body(&self, _req: RequestId, _chunk: &Bytes, _end: bool) {
        self.record("request_body");
    }

    fn on_response_body(&self, _req: RequestId, _chunk: &Bytes, _end: bool) {
        self.record("response_body");
    }

    fn on_complete(&self, done: &Completed) {
        self.record("complete");
        self.completed.lock().unwrap().push(done.clone());
    }

    fn on_finish(&self, _req: RequestId) {
        self.record("finish");
    }
}

/// A queue for a test's `complete` hooks.
pub(crate) fn queue() -> CompleteQueue {
    CompleteQueue::start(
        &tokio::runtime::Handle::current(),
        CompleteQueue::DEFAULT_CAPACITY,
    )
}

/// `name: value` as a header edit setting it.
pub(crate) fn set(name: &str, value: &str) -> HeaderEdit {
    HeaderEdit::Set {
        name: name.to_string(),
        value: value.to_string(),
    }
}

/// `name: value` as a header edit adding it.
pub(crate) fn add(name: &str, value: &str) -> HeaderEdit {
    HeaderEdit::Add {
        name: name.to_string(),
        value: value.to_string(),
    }
}
