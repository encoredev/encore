//! Serving a gateway program on the SDK core's runtime.
//!
//! Binds the gateway at the address specified by the environment with its
//! configured middleware and integrates it with graceful shutdown. Used both by
//! [`crate::host::Host`] for language bindings and directly by Rust gateway
//! programs.

use std::time::Duration;

use encore_gateway::GatewayError;
use encore_gateway::container::DrainHandle;
use encore_gateway::middleware::MiddlewareSpec;
use encore_gateway::program::{self, Listen, Program, ProgramEnv};
use encore_sdk_core::encore::runtime::v1 as pb;
use encore_sdk_core::shutdown::{Hold, Serving};
use tokio::sync::watch;

use crate::host::Error;

/// Binds the gateway `cfg` hosts where `env` says, with `specs` as its
/// Middleware, and serves it on `handle` until the shutdown stops
/// `serving`; `stopped` is called once it has stopped, with why: `Ok` when
/// the shutdown stopped it, the error when serving failed. Returns once it is
/// listening, with where.
///
/// A program that owns the container's external port drains first
/// (`encore_gateway::program`, "Stopping"): it holds the shutdown back
/// ([`Serving::hold`]) while it drains, from the shutdown's beginning — the
/// supervisor's first SIGTERM — until the host stops waiting for it — the
/// second — or its drain budget is spent. Only then does the shutdown stop
/// it, and its deadline start; the infrastructure its Middleware uses stays
/// up meanwhile.
pub fn serve(
    cfg: &pb::RuntimeConfig,
    env: &ProgramEnv,
    handle: &tokio::runtime::Handle,
    serving: &Serving,
    specs: Vec<MiddlewareSpec>,
    stopped: impl FnOnce(Result<(), GatewayError>) + Send + 'static,
) -> Result<Listen, Error> {
    let program = {
        let _entered = handle.enter();
        Program::bind(cfg, env, specs)?
    };
    let listen = program.listen().clone();
    let name = program.name().to_string();
    let stopping = serving.stopping();
    let draining = program
        .drain_handle()
        .map(|drain| (serving.hold(), drain, program::drain_budget()));
    serving.spawn(handle, async move {
        let (stop, shutdown) = watch::channel(false);
        let served = program.serve(shutdown);
        tokio::pin!(served);
        let told_to_stop = async {
            if let Some((hold, drain, budget)) = draining {
                drain_first(hold, drain, budget).await;
            }
            stopping.cancelled().await
        };
        let result = tokio::select! {
            result = &mut served => result,
            _ = told_to_stop => {
                let _ = stop.send(true);
                served.await
            }
        };
        if let Err(err) = &result {
            log::error!("gateway {name} failed: {err}");
        }
        stopped(result);
    });
    Ok(listen)
}

/// Drains the gateway once the shutdown begins, until the host stops waiting
/// for it or `budget` is spent, then lets the shutdown proceed by dropping
/// `hold`.
async fn drain_first(hold: Hold, drain: DrainHandle, budget: Duration) {
    hold.begun().cancelled().await;
    drain.start();
    log::info!(
        "draining gateway for up to {}s; healthz reports unavailable while in-flight requests \
         complete",
        budget.as_secs()
    );
    tokio::select! {
        _ = hold.hurried().cancelled_owned() => {}
        _ = tokio::time::sleep(budget) => log::info!("gateway drain budget elapsed"),
    }
    log::info!("stopping gateway");
}
