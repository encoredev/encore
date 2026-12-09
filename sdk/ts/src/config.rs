//! App config, for `@encore.dev/sdk/config`'s `config()`: a config's value
//! now, as JSON text with the core's placeholders for its secret fields, its
//! schema, and being told when the value changes. The SDK builds the value it
//! hands out from these.

use std::sync::Arc;

use encore_sdk_core::config::Revision;
use napi::threadsafe_function::{
    ErrorStrategy, ThreadSafeCallContext, ThreadsafeFunction, ThreadsafeFunctionCallMode,
};
use napi::{Env, JsFunction};
use napi_derive::napi;

/// A config's value at one point.
#[napi(object)]
pub struct ConfigRevision {
    /// Counts up from 0, the value the process started with.
    pub number: f64,
    /// The value, as JSON text, with a placeholder
    /// (`{"$encore_secret": "<name>"}`) for each secret field.
    pub value: String,
}

fn revision(rev: &Revision) -> ConfigRevision {
    ConfigRevision {
        number: rev.number as f64,
        value: serde_json::to_string(&rev.value).unwrap_or_else(|_| "{}".into()),
    }
}

#[napi]
pub struct Config {
    inner: Arc<encore_sdk_core::config::Config>,
    tokio: tokio::runtime::Handle,
}

impl Config {
    pub fn new(inner: Arc<encore_sdk_core::config::Config>, tokio: tokio::runtime::Handle) -> Self {
        Self { inner, tokio }
    }
}

#[napi]
impl Config {
    /// The value now.
    #[napi]
    pub fn current(&self) -> ConfigRevision {
        revision(&self.inner.current())
    }

    /// The revision number now, cheaper than [`Config::current`] for telling
    /// whether a cached value is still current.
    #[napi]
    pub fn revision(&self) -> f64 {
        self.inner.current().number as f64
    }

    /// The config's JSON Schema, as JSON text.
    #[napi]
    pub fn schema(&self) -> String {
        serde_json::to_string(self.inner.schema()).unwrap_or_else(|_| "{}".into())
    }

    /// Calls `handler` on the event loop with each revision the value gets
    /// from now on, the revision's own value with it: the value now may be a
    /// later one by the time the handler runs. Revisions that come faster
    /// than the watch sees them are coalesced to the latest; each is passed
    /// once, in order. Does not keep the process alive. Stop it with the
    /// returned watch's `stop`.
    #[napi(ts_args_type = "handler: (revision: ConfigRevision) => void")]
    pub fn on_change(&self, env: Env, handler: JsFunction) -> napi::Result<ConfigWatch> {
        // Unbounded: a call is never dropped, which would lose a revision for
        // good. The revisions come no faster than the config source is polled.
        let mut tsfn: ThreadsafeFunction<Arc<Revision>, ErrorStrategy::Fatal> = handler
            .create_threadsafe_function(0, |ctx: ThreadSafeCallContext<Arc<Revision>>| {
                Ok(vec![revision(&ctx.value)])
            })?;
        tsfn.unref(&env)?;
        let mut changes = self.inner.subscribe();
        // What it is now has been seen: only what comes after is a change.
        changes.mark_unchanged();
        let task = self.tokio.spawn(async move {
            while changes.changed().await.is_ok() {
                let revision = changes.borrow_and_update().clone();
                tsfn.call(revision, ThreadsafeFunctionCallMode::NonBlocking);
            }
        });
        Ok(ConfigWatch { task: Some(task) })
    }
}

/// Being told of a config's changes, until stopped.
#[napi]
pub struct ConfigWatch {
    task: Option<tokio::task::JoinHandle<()>>,
}

#[napi]
impl ConfigWatch {
    /// Stops the calls.
    #[napi]
    pub fn stop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

// Collecting a watch stops it, which is right at teardown. The SDK holds each
// watch until it is stopped, so collection never ends one sooner.
impl Drop for ConfigWatch {
    fn drop(&mut self) {
        self.stop();
    }
}
