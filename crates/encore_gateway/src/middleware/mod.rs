//! Middleware: application code a gateway runs on the public requests it
//! serves (ADR 0001).
//!
//! A gateway program registers its Middleware once, at startup, each as a
//! [`MiddlewareSpec`]: a name, an [`Interest`] — the hooks it takes, the
//! requests it matches, the parts of a request it reads — and the
//! [`Middleware`] that handles them, implemented in Rust or by a language
//! binding forwarding the hooks over the FFI. [`Chain::compile`] compiles a
//! gateway's Middleware against its routes; each routed request the chain
//! has Middleware for gets a [`ChainRun`], which the gateway's pingora
//! phases drive:
//!
//! | Pingora phase | [`ChainRun`] |
//! |---|---|
//! | `request_filter`, once routed | [`Chain::start`], then [`ChainRun::run_request`]: the `request` hooks, in order; may answer the request |
//! | `request_body_filter` | [`ChainRun::request_body`]: counted, and observed |
//! | `upstream_request_filter` | none: the gateway writes the Request Context [`RequestOutcome::Continue`] carried |
//! | `response_filter` | [`ChainRun::run_response`]: the `response` hooks, in reverse order |
//! | `response_body_filter` | [`ChainRun::response_body`]: counted, and observed |
//! | `logging` | [`ChainRun::complete`]: the `complete` hooks, queued off the request path ([`CompleteQueue`]) |
//!
//! A Middleware is called only at the hooks it takes, for the requests it
//! matches, and is shown only what it reads; a request no Middleware matches
//! gets no run, and never leaves Rust. Every match is partially evaluated
//! against every route at startup, so what is left per request is a lookup
//! by route and the residuals of the Middleware that may match it.
//!
//! Middleware may not touch Encore's headers — `x-encore-*`, the trace
//! context, a call's signature — nor those framing the message, nor CORS's,
//! which the gateway's policy decides after every Middleware. Request
//! Context reaches services only as metadata the gateway writes from what
//! the `request` hooks set.

use std::any::Any;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use serde::{Deserialize, Serialize};

mod chain;
pub(crate) mod hosted;
mod interest;
pub(crate) mod predicate;
mod queue;
mod view;

#[cfg(test)]
pub(crate) mod testing;
#[cfg(test)]
mod tests;

pub use chain::{
    Chain, ChainRun, CompleteFacts, Failure, FailureKind, HookCall, HookOutcome, RequestFacts,
    RequestOutcome,
};
pub use interest::{
    Cond, FieldMatch, Hook, Hooks, Interest, Match, PathMatch, ReadSet, Reads, RouteMatch,
};
pub use predicate::cookies;
pub use queue::CompleteQueue;
pub use view::{
    AttributeValue, Completed, Continue, Decision, HeaderEdit, REJECTED_BY_GATEWAY, Rejection,
    RequestId, RequestView, ResponseView, TraceContext,
};

/// Why a hook failed, which its Middleware's [`OnError`] handles: as an
/// error; as the Middleware being overloaded — unable to take the hook now,
/// as its in-flight limit makes it; or as the hook having timed out where
/// the binding runs it. A fail-closed Middleware answers the last two with
/// 503 rather than 500. A `String` converts to an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookError {
    kind: HookErrorKind,
    message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HookErrorKind {
    Failed,
    Overloaded,
    TimedOut,
}

impl HookError {
    /// The hook failed.
    pub fn failed(message: impl Into<String>) -> Self {
        HookError {
            kind: HookErrorKind::Failed,
            message: message.into(),
        }
    }

    /// The hook could not be taken now: the Middleware is behind.
    pub fn overloaded(message: impl Into<String>) -> Self {
        HookError {
            kind: HookErrorKind::Overloaded,
            message: message.into(),
        }
    }

    /// The hook ran out of time where the binding runs it: as if the
    /// Middleware's timeout had passed here, which a binding that times its
    /// hooks by the same deadline reports a moment before.
    pub fn timed_out(message: impl Into<String>) -> Self {
        HookError {
            kind: HookErrorKind::TimedOut,
            message: message.into(),
        }
    }

    /// Whether it is [`Self::overloaded`].
    pub fn is_overloaded(&self) -> bool {
        self.kind == HookErrorKind::Overloaded
    }

    /// Whether it is [`Self::timed_out`].
    pub fn is_timed_out(&self) -> bool {
        self.kind == HookErrorKind::TimedOut
    }

    /// What went wrong.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl From<String> for HookError {
    fn from(message: String) -> Self {
        HookError::failed(message)
    }
}

impl From<&str> for HookError {
    fn from(message: &str) -> Self {
        HookError::failed(message)
    }
}

impl std::fmt::Display for HookError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Application code a gateway runs on the requests it matches.
///
/// Only the hooks in its [`Interest::hooks`] are ever called; the others may
/// be left to their defaults. Per-request state is the implementation's to
/// keep, keyed by [`RequestId`]: [`Self::on_finish`] says when to drop it.
// `async_trait` marks each boxed future `#[must_use]`, which recent clippy
// reports as doubled on every trait it expands.
#[allow(clippy::double_must_use)]
#[async_trait]
pub trait Middleware: Send + Sync + 'static {
    /// Before the request is forwarded: let it through, edited, or answer it.
    ///
    /// An `Err` is a failure, handled by the Middleware's [`OnError`]; it is
    /// never how a request is refused, which is [`Decision::Respond`].
    async fn on_request(&self, req: &RequestView) -> Result<Decision, HookError> {
        let _ = req;
        Ok(Decision::proceed())
    }

    /// The response's header, before it is written: edits to its headers.
    /// An `Err` drops them, and is logged.
    async fn on_response(
        &self,
        req: RequestId,
        resp: &ResponseView,
    ) -> Result<Vec<HeaderEdit>, HookError> {
        let _ = (req, resp);
        Ok(Vec::new())
    }

    /// A chunk of the request body; `end` with the last. Called on the
    /// request path, so it must not block: a binding enqueues it.
    fn on_request_body(&self, req: RequestId, chunk: &Bytes, end: bool) {
        let _ = (req, chunk, end);
    }

    /// A chunk of the response body, as [`Self::on_request_body`].
    fn on_response_body(&self, req: RequestId, chunk: &Bytes, end: bool) {
        let _ = (req, chunk, end);
    }

    /// The request is done. Called from the [`CompleteQueue`]'s worker, off
    /// the request path, but one call at a time: it must not block either.
    fn on_complete(&self, done: &Completed) {
        let _ = done;
    }

    /// Called last for a request, once, if any other hook was called for it.
    fn on_finish(&self, req: RequestId) {
        let _ = req;
    }
}

/// What a Middleware's `request` hook failing does to the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OnError {
    /// Refuse it: 503 for a timeout or an overload, 500 otherwise. What an
    /// authenticating Middleware needs, so its failure lets no one in.
    #[default]
    FailClosed,
    /// Let it through, as if the hook had, untouched.
    FailOpen,
}

/// A Middleware, as a gateway program registers it.
#[derive(Clone)]
pub struct MiddlewareSpec {
    /// Kebab-case, and unique in the chain: what logs and spans name it by.
    pub name: String,
    pub interest: Interest,
    /// How long its `request` and `response` hooks may take.
    pub timeout: Duration,
    /// How many requests may be in its `request` hook at once; unlimited
    /// when none. A request over the limit is a failure, `overloaded`.
    pub max_concurrency: Option<usize>,
    pub on_error: OnError,
    pub handler: Arc<dyn Middleware>,
}

impl MiddlewareSpec {
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

    /// `handler`, registered as `name` with `interest` and the defaults.
    pub fn new(name: impl Into<String>, interest: Interest, handler: Arc<dyn Middleware>) -> Self {
        MiddlewareSpec {
            name: name.into(),
            interest,
            timeout: Self::DEFAULT_TIMEOUT,
            max_concurrency: None,
            on_error: OnError::default(),
            handler,
        }
    }

    /// `handler`, registered as a binding states it in JSON:
    ///
    /// ```json
    /// {"name": "auth", "interest": {…}, "timeoutMs": 2000, "maxConcurrency": 100, "onError": "failOpen"}
    /// ```
    ///
    /// with [`Interest`]'s JSON for `interest`, and everything but `name` and
    /// `interest` optional.
    pub fn from_json(json: &str, handler: Arc<dyn Middleware>) -> Result<Self, Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Spec {
            name: String,
            interest: Interest,
            #[serde(default)]
            timeout_ms: Option<u64>,
            #[serde(default)]
            max_concurrency: Option<usize>,
            #[serde(default)]
            on_error: OnError,
        }
        let spec: Spec = serde_json::from_str(json).map_err(Error::Json)?;
        Ok(MiddlewareSpec {
            name: spec.name,
            interest: spec.interest,
            timeout: spec
                .timeout_ms
                .map_or(Self::DEFAULT_TIMEOUT, Duration::from_millis),
            max_concurrency: spec.max_concurrency,
            on_error: spec.on_error,
            handler,
        })
    }
}

impl std::fmt::Debug for MiddlewareSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MiddlewareSpec")
            .field("name", &self.name)
            .field("interest", &self.interest)
            .field("timeout", &self.timeout)
            .field("max_concurrency", &self.max_concurrency)
            .field("on_error", &self.on_error)
            .finish_non_exhaustive()
    }
}

/// Why a gateway's Middleware cannot be registered.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("middleware name {0:?} is not kebab-case")]
    InvalidName(String),
    #[error("two middleware are named {0:?}")]
    DuplicateName(String),
    #[error("middleware {middleware}: {message}")]
    InvalidInterest { middleware: String, message: String },
    #[error("invalid middleware spec: {0}")]
    Json(#[source] serde_json::Error),
}

/// Whether `name` is kebab-case: lowercase words of letters and digits,
/// starting with a letter, joined by single hyphens. What Middleware are
/// named in.
fn is_kebab_case(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_lowercase())
        && name.split('-').all(|word| {
            !word.is_empty()
                && word
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

/// A future's output, or the message of its panic. A Middleware panicking
/// in Rust — or a binding reporting an exception as one — fails its hook
/// rather than the request's task.
struct CatchUnwind<F>(F);

impl<F: Future + Unpin> Future for CatchUnwind<F> {
    type Output = Result<F::Output, String>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match catch_unwind(AssertUnwindSafe(|| Pin::new(&mut self.0).poll(cx))) {
            Ok(Poll::Ready(output)) => Poll::Ready(Ok(output)),
            Ok(Poll::Pending) => Poll::Pending,
            Err(panic) => Poll::Ready(Err(panic_message(panic))),
        }
    }
}

/// What a panic said.
fn panic_message(panic: Box<dyn Any + Send>) -> String {
    match panic.downcast::<String>() {
        Ok(message) => *message,
        Err(panic) => match panic.downcast::<&'static str>() {
            Ok(message) => message.to_string(),
            Err(_) => "panicked".to_string(),
        },
    }
}
