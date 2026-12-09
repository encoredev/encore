//! Container supervisor (PID 1) for images produced by `encore build`.
//!
//! Each image embeds its process manifest at `/encore/container.pb`
//! ([`ContainerSpec`](encore_runtimecfg::pb::ContainerSpec)), and receives its
//! runtime config at startup from the deployer. The supervisor coordinates both:
//!
//! 1. [`spec`] loads and validates the container spec.
//! 2. [`secrets`] fetches the app secrets held in an external vault that the
//!    hosted services are given, and puts their values in the runtime config.
//! 3. [`plan`] computes each process's listen address, environment (including
//!    its sliced runtime config), restart policy, readiness probes, and startup
//!    order.
//! 4. [`edge`] runs the container's in-process edge (build ADR 0007)—serving
//!    the gateway core on the external port, the egress endpoint, and the
//!    signing service for gateway programs—before starting child processes.
//! 5. [`supervise`] manages processes via `encore_procmgr`, logs lifecycle
//!    events via [`lifecycle`], and on `SIGTERM` drains processes in reverse
//!    dependency order before stopping the edge. If any unit gives up, the
//!    supervisor exits so the orchestrator can reschedule the container.
//!
//! The processes' output goes to process log files, which a log collector
//! (`encore_log_collector`) reads and prints again on the container's stdout
//! and stderr, labeled with each process, in the deploy target's console
//! encoder, and exports to the runtime config's log destinations. The
//! supervisor's own records join them in process ([`log`]). On the way
//! down, the collector reads every file to its end before the supervisor
//! exits.
//!
//! Nothing here links the daemon, the parser or the build pipeline, which is
//! why this is a binary of its own rather than a mode of the CLI.

pub mod edge;
pub mod lifecycle;
pub mod log;
pub mod plan;
pub mod secrets;
pub mod spec;
pub mod supervise;
