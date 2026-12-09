//! The app's gateway, served with three Middleware.
//!
//! `Authenticate` takes a bearer token, `alice-token` or `bob-token`, tells
//! the service who the request is for in `x-user`, and answers the others
//! 401. `Moved` answers a route that moved with a redirect. `Billing` logs
//! each request once it is done, with who it was for.

use encore::ErrCode;
use encore::gateway::{
    self, Completed, ContinueExt as _, Decision, HookError, Hooks, Middleware, RequestExt as _,
    RequestView, async_trait, matcher,
};

struct Authenticate;

#[async_trait]
impl Middleware for Authenticate {
    async fn on_request(&self, req: &RequestView) -> Result<Decision, HookError> {
        let token = req.header("authorization").unwrap_or_default();
        let user = match token.strip_prefix("Bearer ") {
            Some("alice-token") => "alice",
            Some("bob-token") => "bob",
            _ => {
                return Ok(gateway::reject(
                    ErrCode::Unauthenticated,
                    "missing or unknown token",
                ));
            }
        };
        // Replaces whatever the client sent.
        Ok(gateway::proceed()
            .set_header("x-user", user)
            .attribute("user.id", user)
            .into())
    }
}

struct Moved;

#[async_trait]
impl Middleware for Moved {
    async fn on_request(&self, _req: &RequestView) -> Result<Decision, HookError> {
        Ok(gateway::respond(308, [("location", "/users/me")], ""))
    }
}

struct Billing;

impl Middleware for Billing {
    fn on_complete(&self, done: &Completed) {
        log::info!(
            "billed {} for {} {}: {} in {:.1}ms",
            done.request.header("x-user").unwrap_or("no one"),
            done.request.method,
            done.request.path,
            done.status,
            done.duration.as_secs_f64() * 1000.0,
        );
    }
}

#[tokio::main]
async fn main() -> Result<(), gateway::Error> {
    use tracing_subscriber::prelude::*;
    tracing::subscriber::set_global_default(
        tracing_subscriber::registry().with(encore::telemetry::tracing::layer()),
    )
    .expect("install tracing subscriber");
    tracing_log::LogTracer::init().expect("install log bridge");
    gateway::serve([
        gateway::register("authenticate", Hooks::REQUEST, Authenticate),
        gateway::register("moved", Hooks::REQUEST, Moved).matching(matcher::path("/users/old")),
        gateway::register("billing", Hooks::COMPLETE, Billing),
    ])
    .await
}
