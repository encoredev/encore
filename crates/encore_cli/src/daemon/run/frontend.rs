//! Building frontend units.
//!
//! A file-declared frontend (from `encore.frontend.json`) is run as its own
//! [`encore_procmgr`] [`Unit`] — its dev server, launched by its `dev`
//! strategy on a port of its own, its `dev.before` and `dev.after` around it. The browser never sees that port: it opens
//! the frontend's stable one (see [`super::ports`]), which the run binds and
//! forwards (see [`super::front`]), starting the dev server on the first
//! connection. Deliberately a separate executor from
//! [`ServiceExec`](super::stub::ServiceExec): a frontend is infra-free, so it
//! gets **no** runtime config, no service discovery, and no infra endpoints —
//! only its address ([`PORT_ENV`] + `ENCORE_LISTEN_ADDR`) and the URLs of the
//! gateways it lists (`ENCORE_GATEWAY_URL_<NAME>` and its prefixed variants,
//! parser ADR 0018).
//!
//! Frontend dev servers watch their own sources (HMR), so the run never
//! restarts a frontend on source changes — only when its unit definition
//! (command, root dir) changes (see the reload reconciliation in
//! [`super::state`]).

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use super::proc::ReservedPort;
use super::stub::{LISTEN_ADDR_ENV, PORT_ENV};
use encore_procmgr::{
    CommandSpec, ExecError, Probe, Readiness, RestartPolicy, Running, StartContext, Unit,
    UnitExecutor, UnitName, spawn_supervised,
};

/// The pause between attempts to connect to a frontend's dev server while it
/// starts.
const READY_INTERVAL: Duration = Duration::from_millis(50);

/// How long a frontend's dev server has to accept connections on its port
/// before its start fails. Dev servers listen within seconds even when their
/// first compile is lazy (Vite, Next.js and the like bind first and compile on
/// the first request), so two minutes leaves room for a slow first install or
/// a cold machine, while a dev server that ignores the port it was given fails
/// rather than leaving its start waiting for as long as it stays alive.
pub(super) const READY_TIMEOUT: Duration = Duration::from_secs(120);

/// The placeholder substituted with the allocated port in run-command tokens,
/// for tools that don't read [`PORT_ENV`], e.g.
/// `{"cmd": ["vite", "dev", "--port", "${port}"]}`.
pub const PORT_PLACEHOLDER: &str = "${port}";

/// The procmgr unit name for the frontend named `name`. Prefixed so frontends
/// share the unit namespace with services and infra without collisions.
pub(super) fn frontend_unit_name(name: &str) -> String {
    format!("frontend:{name}")
}

/// Replaces [`PORT_PLACEHOLDER`] in each command token with the actual port.
pub(super) fn substitute_port(cmd: &[String], port: u16) -> Vec<String> {
    let port = port.to_string();
    cmd.iter()
        .map(|token| token.replace(PORT_PLACEHOLDER, &port))
        .collect()
}

/// What a frontend's dev server is given in its environment beside its
/// gateways' URLs ([`gateway_env`]): its port and address.
pub(super) fn frontend_env(addr: SocketAddr) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert(PORT_ENV.to_string(), addr.port().to_string());
    env.insert(LISTEN_ADDR_ENV.to_string(), addr.to_string());
    env
}

/// The variables giving `frontend` the URL of each gateway it lists, as the
/// session has them: `http://<gateway>.localhost:<app_port>` (parser ADR
/// 0018). Made from the name and the app port alone, so a gateway not up yet,
/// or one that moves to another process, has the URL it will be reached at.
pub(super) fn gateway_env(
    frontend: &encore_parser::ir::Frontend,
    named_url: impl Fn(&str) -> String,
) -> Vec<(String, String)> {
    let urls = frontend
        .gateways
        .iter()
        .map(|gateway| (gateway.clone(), named_url(gateway)))
        .collect();
    encore_parser::frontend::gateway_url_env(frontend, &urls)
}

/// The readiness probe for a dev server told to listen on port `port`: it is
/// up once either loopback address accepts connections there. Dev servers
/// commonly listen on `localhost` rather than on the address they are given,
/// and `localhost` is `::1` on some machines (Node resolves it to IPv6 first
/// on macOS, so Vite's default does) and `127.0.0.1` on others. The browser
/// reaches it either way, at `http://localhost:<port>`.
pub(super) fn loopback_probe(port: u16) -> Probe {
    Probe::TcpAny(vec![
        SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
    ])
}

/// The URL a browser opens what listens on port `port` at — a front, which
/// listens on both loopback addresses. It says `localhost`, which is either.
pub(super) fn local_url(port: u16) -> String {
    format!("http://localhost:{port}")
}

/// Builds the [`Unit`] for the frontend named `name`, whose resolved `dev`
/// command listens on `addr` and launches in `working_dir` (the frontend's
/// root), after its `build` step if its strategy has one, with its
/// `dev_hooks` around it as a service's are ([`super::hooks`]). All run with
/// `env` (its gateways' URLs, [`gateway_env`]): a build step or a
/// `dev.before` may bake them into what the dev server serves. Like
/// services, the unit never restarts on its own. It has `ready_timeout`
/// (normally [`READY_TIMEOUT`]) to start listening on `addr`.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_frontend_unit(
    name: &str,
    addr: SocketAddr,
    env: Vec<(String, String)>,
    run: Vec<String>,
    build: Option<Vec<String>>,
    dev_hooks: &encore_parser::ir::Hooks,
    working_dir: Option<PathBuf>,
    ready_timeout: Duration,
) -> Unit {
    let exec = FrontendExec {
        frontend: name.to_string(),
        addr,
        run,
        reserved: Default::default(),
    };
    let mut unit = Unit::with_exec(
        UnitName::from(frontend_unit_name(name).as_str()),
        Arc::new(exec),
    );
    unit.working_dir = working_dir;
    unit.env.extend(env);
    unit.restart = RestartPolicy::Never;
    unit.exec_build = build.and_then(|argv| {
        let (program, args) = argv.split_first()?;
        Some(CommandSpec::new(program.clone(), args.to_vec()))
    });
    super::hooks::apply(&mut unit, dev_hooks);
    // Up once its dev server accepts connections, like a service: until then
    // it is starting, and what it writes is its startup output. One that never
    // does is stopped once its time is up, and its start fails (see
    // [`not_listening`]). The port was picked for it, and is its alone, as a
    // service's is: whatever else serves there is not its dev server, and
    // would pass for it.
    unit.readiness = Some(Readiness {
        probe: loopback_probe(addr.port()),
        timeout: Some(ready_timeout),
        interval: READY_INTERVAL,
        owned: true,
    });
    unit
}

/// Vite refuses to run two dev servers sharing the same cache and lock.
pub(super) fn vite_lock_hint(output: &std::collections::VecDeque<String>) -> Option<&'static str> {
    output.iter().any(|line| line.contains("Found another Vite dev process for this project")).then_some(
        "Vite's project cache is already in use. Give each Encore frontend instance its own cache in vite.config: cacheDir: process.env.PORT ? `node_modules/.vite-encore/${process.env.PORT}` : undefined",
    )
}

/// Why a frontend whose dev server never accepted connections on `port` did
/// not start: the usual cause is a dev server that picks its own port, either
/// a fixed one in its own config or one of its choosing.
pub(super) fn not_listening(port: u16) -> String {
    format!(
        "never listened on port {port}, the port it was given; \
         it may be listening on a different port, or ignoring {PORT_ENV}/{LISTEN_ADDR_ENV}"
    )
}

/// The run's output line for a frontend `name` that did not listen on `port`
/// within `timeout`: [`not_listening`], and what to do about it.
pub(super) fn not_listening_error(name: &str, port: u16, timeout: Duration) -> String {
    format!(
        "failed to start frontend {name}: after {}s it {} \
         (pass {PORT_PLACEHOLDER} in its dev command if it takes the port as a flag)",
        timeout.as_secs_f64(),
        not_listening(port),
    )
}

/// The [`UnitExecutor`] for a frontend: launches its dev server with only its
/// address in the environment, over the unit's (its gateways' URLs) — no
/// runtime config, by design (frontends are infra-free; see ADR 0002 in
/// `encore_parser`).
#[derive(Debug)]
pub(super) struct FrontendExec {
    frontend: String,
    addr: SocketAddr,
    run: Vec<String>,
    /// The port of `addr`, kept from everything else until the dev server is
    /// about to start ([`keep_port`]).
    reserved: std::sync::OnceLock<ReservedPort>,
}

/// Has the frontend unit `unit` keep `port`, the port of the address it was
/// built with, until its dev server is about to start.
pub(super) fn keep_port(unit: &Unit, port: ReservedPort) {
    if let Some(exec) = unit.exec.as_any().downcast_ref::<FrontendExec>() {
        let _ = exec.reserved.set(port);
    }
}

#[async_trait]
impl UnitExecutor for FrontendExec {
    async fn prepare(&self) {
        // Last before its process: the port is anyone's until it binds it.
        if let Some(port) = self.reserved.get() {
            port.release();
        }
    }

    async fn start(&self, cx: StartContext<'_>) -> Result<Running, ExecError> {
        let cmd = substitute_port(&self.run, self.addr.port());
        let Some((program, args)) = cmd.split_first() else {
            return Err(ExecError::new(format!(
                "frontend \"{}\" has no dev command; set \"dev\" in its encore.frontend.json",
                self.frontend
            )));
        };
        let mut spec = CommandSpec::new(program.clone(), args.to_vec());
        spec.env.extend(frontend_env(self.addr));
        spawn_supervised(&spec, &cx)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frontend_is_given_its_address_and_nothing_else() {
        let addr: SocketAddr = "127.0.0.1:5173".parse().unwrap();
        let env = frontend_env(addr);
        assert_eq!(env[PORT_ENV], "5173");
        assert_eq!(env[LISTEN_ADDR_ENV], "127.0.0.1:5173");
        assert_eq!(env.len(), 2);
    }

    #[test]
    fn a_frontend_is_given_the_urls_of_the_gateways_it_lists() {
        let fe = encore_parser::frontend::parse_config(
            r#"{ "name": "web", "lang": "typescript", "gateways": ["api", "edge-api"] }"#,
            "web/encore.frontend.json",
        )
        .unwrap();
        let env: BTreeMap<String, String> =
            gateway_env(&fe, |name| format!("http://{name}.localhost:4000"))
                .into_iter()
                .collect();
        assert_eq!(env["ENCORE_GATEWAY_URL_API"], "http://api.localhost:4000");
        assert_eq!(
            env["VITE_ENCORE_GATEWAY_URL_EDGE_API"],
            "http://edge-api.localhost:4000"
        );
        // Bare and under the five public prefixes, for each gateway.
        assert_eq!(env.len(), 2 * 6);

        // In the environment of its build step and its dev server alike.
        let unit = build_frontend_unit(
            "web",
            "127.0.0.1:5173".parse().unwrap(),
            env.clone().into_iter().collect(),
            vec!["vite".to_string()],
            Some(vec!["make".to_string()]),
            &Default::default(),
            None,
            READY_TIMEOUT,
        );
        assert_eq!(unit.env, env);

        // One listing none is given none.
        let fe = encore_parser::frontend::parse_config(
            r#"{ "name": "web", "lang": "typescript" }"#,
            "web/encore.frontend.json",
        )
        .unwrap();
        assert!(gateway_env(&fe, |name| format!("http://{name}.localhost:4000")).is_empty());
    }

    #[test]
    fn a_frontend_is_ready_on_either_loopback_address() {
        let unit = build_frontend_unit(
            "web",
            "127.0.0.1:5173".parse().unwrap(),
            Vec::new(),
            vec!["vite".to_string()],
            None,
            &Default::default(),
            None,
            READY_TIMEOUT,
        );
        assert_eq!(
            unit.readiness.unwrap().probe,
            Probe::TcpAny(vec![
                "127.0.0.1:5173".parse().unwrap(),
                "[::1]:5173".parse().unwrap(),
            ])
        );
        assert_eq!(local_url(5173), "http://localhost:5173");
    }

    /// Its `dev.before` runs ahead of its dev server and `dev.after` once it
    /// is down, as a service's do.
    #[test]
    fn a_frontends_dev_hooks_run_around_its_dev_server() {
        let fe = encore_parser::frontend::parse_config(
            r#"{ "name": "web", "lang": "typescript",
                "dev": { "before": "make icons",
                         "after": { "command": "make clean", "env": { "V": "1" } } } }"#,
            "web/encore.frontend.json",
        )
        .unwrap();
        let unit = build_frontend_unit(
            "web",
            "127.0.0.1:5173".parse().unwrap(),
            Vec::new(),
            vec!["vite".to_string()],
            None,
            &fe.dev_hooks,
            None,
            READY_TIMEOUT,
        );
        assert_eq!(unit.exec_build_pre, [CommandSpec::shell("make icons")]);
        let after = CommandSpec {
            env: [("V".to_string(), "1".to_string())].into(),
            ..CommandSpec::shell("make clean")
        };
        assert_eq!(unit.exec_stop_post.commands, [after]);
        assert_eq!(
            unit.exec_stop_post.exit_code_env.as_deref(),
            Some(super::super::hooks::EXIT_CODE_ENV)
        );
    }

    #[test]
    fn substitutes_the_port_placeholder() {
        let cmd = vec![
            "vite".to_string(),
            "dev".to_string(),
            "--port".to_string(),
            "${port}".to_string(),
            "--origin=http://localhost:${port}".to_string(),
        ];
        assert_eq!(
            substitute_port(&cmd, 4321),
            vec![
                "vite",
                "dev",
                "--port",
                "4321",
                "--origin=http://localhost:4321"
            ]
        );
        // Tokens without the placeholder pass through untouched.
        assert_eq!(substitute_port(&["npm".to_string()], 1), vec!["npm"]);
    }
}
