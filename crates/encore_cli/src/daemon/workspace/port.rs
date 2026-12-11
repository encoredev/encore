//! A session's app port: chosen when the session opens, and its own until it
//! closes (ADR 0009).
//!
//! The port is the one the workspace's last session had, if it is free; else
//! `run.listen`'s (4000 unless set); else the first free one above that. The
//! interface is `run.listen`'s. A client that opens the session with
//! `--listen` or `--port` ([`Wanted`]) has the session listen there instead,
//! and one that names a port that is taken is refused rather than given
//! another: it asked for that one.

use std::net::{IpAddr, SocketAddr, TcpListener};

use encore_lib::settings::listen::{self, ListenAddrError, ListenSpec};

/// How far above `run.listen`'s port a free one is looked for, before the OS
/// is left to pick one.
const SCAN: u16 = 1000;

/// What a client's `--listen` and `--port` say of the app port, applied over
/// `run.listen` when the client opens the session: the interface and the
/// port, each if a flag names it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Wanted {
    /// The interface `--listen` names.
    pub host: Option<IpAddr>,
    /// The port `--port` or `--listen` names; a port in `--listen` wins.
    pub port: Option<u16>,
    /// The flags as given (`--port 4100`), for a message to repeat.
    pub flags: Vec<String>,
}

impl Wanted {
    /// Reads the flags as given, unparsed: `listen` entries are a host or a
    /// host:port pair, `port` entries a port. One naming a gateway, or two
    /// for the app port, is an error; so is a host that does not resolve.
    /// `configured` is `run.listen`, which an error naming a gateway names
    /// the app port of.
    pub fn parse(
        configured: &str,
        listen: &[String],
        port: &[String],
    ) -> Result<Self, ListenAddrError> {
        // The checks a plan makes: one entry for the app port, and none
        // naming a gateway.
        listen::plan(configured, listen, port)?;
        let bare = |entries: Vec<listen::ListenEntry>| {
            entries
                .into_iter()
                .find(|entry| entry.gateway.is_none())
                .map(|entry| entry.spec)
        };
        let listen_spec = bare(listen::parse_entries(listen, false)?);
        let port_spec = bare(listen::parse_entries(port, true)?);
        let host = match &listen_spec {
            Some(spec) => Some(
                ListenSpec {
                    host: spec.host.clone(),
                    port: None,
                }
                .to_socket_addr()?
                .ip(),
            ),
            None => None,
        };
        let flags = listen
            .iter()
            .map(|value| format!("--listen {value}"))
            .chain(port.iter().map(|value| format!("--port {value}")))
            .collect();
        let port = listen_spec
            .as_ref()
            .and_then(|spec| spec.port)
            .or(port_spec.and_then(|spec| spec.port));
        Ok(Self { host, port, flags })
    }

    /// Whether the flags say anything of the app port.
    pub fn is_empty(&self) -> bool {
        self.host.is_none() && self.port.is_none()
    }

    /// Whether a session whose app port is at `addr` is somewhere else than
    /// these flags say.
    pub fn differs(&self, addr: SocketAddr) -> bool {
        let port = self
            .port
            .is_some_and(|port| port != 0 && port != addr.port());
        let host = self.host.is_some_and(|host| host != addr.ip());
        port || host
    }
}

/// Binds the app port of a session being opened, as the module docs say:
/// `configured` is `run.listen`, `wanted` what the opening client's flags
/// say, and `last` the port the workspace's last session had. An error says
/// why the port the client asked for cannot be had.
pub fn bind(configured: &str, wanted: &Wanted, last: Option<u16>) -> Result<TcpListener, String> {
    // The setting is read leniently: a malformed one is for the run to
    // complain of, and the app is served all the same.
    let setting = ListenSpec::parse(configured).ok();
    let configured_ip = setting
        .as_ref()
        .and_then(|spec| {
            ListenSpec {
                host: spec.host.clone(),
                port: None,
            }
            .to_socket_addr()
            .ok()
        })
        .map(|addr| addr.ip());
    let ip = wanted
        .host
        .or(configured_ip)
        .unwrap_or(IpAddr::from([127, 0, 0, 1]));

    if let Some(port) = wanted.port {
        return TcpListener::bind((ip, port)).map_err(|err| {
            if err.kind() == std::io::ErrorKind::AddrInUse {
                super::usage::app_port_taken();
            }
            let free = (1..=10)
                .filter_map(|offset| port.checked_add(offset))
                .find(|&port| TcpListener::bind((ip, port)).is_ok());
            match free {
                Some(free) if port != 0 => format!(
                    "could not listen on {} for the app: {err} (port {free} is free)",
                    SocketAddr::new(ip, port)
                ),
                _ => format!(
                    "could not listen on {} for the app: {err}",
                    SocketAddr::new(ip, port)
                ),
            }
        });
    }

    let configured_port = setting.and_then(|spec| spec.port).unwrap_or(4000);
    let candidates = last
        .into_iter()
        .chain(match configured_port {
            // The OS's to pick, as the setting says.
            0 => None,
            port => Some(port),
        })
        .chain((1..=SCAN).filter_map(|offset| match configured_port {
            0 => None,
            port => port.checked_add(offset),
        }))
        .filter(|&port| port != 0);
    for port in candidates {
        if let Ok(listener) = TcpListener::bind((ip, port)) {
            return Ok(listener);
        }
    }
    TcpListener::bind((ip, 0)).map_err(|err| format!("could not listen on {ip} for the app: {err}"))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    /// A port nothing listens on a moment ago, with the `width` above it free
    /// too, so that a test can count on the next ones up.
    ///
    /// The run is not one the OS would hand out for port 0: macOS and Windows
    /// hand those out in turn, so the ports above one it just handed out go
    /// to the next tests in the binary to bind port 0, before the test has
    /// bound them. The runs are below the OS's range for those (from 32768 on
    /// Linux, 49152 on macOS and Windows), and each caller's is its own: they
    /// step through the range from a start of the process's own.
    fn free_run(width: u16) -> u16 {
        const LOW: u32 = 20_000;
        const STEP: u32 = 16;
        const RUNS: u32 = (32_000 - LOW) / STEP;
        static NEXT: AtomicU32 = AtomicU32::new(0);
        assert!(u32::from(width) < STEP);
        let start = std::process::id();
        for _ in 0..50 {
            let run = start.wrapping_add(NEXT.fetch_add(1, Ordering::Relaxed)) % RUNS;
            let base = u16::try_from(LOW + run * STEP).unwrap();
            let all_free = (0..=width).all(|offset| {
                base.checked_add(offset)
                    .is_some_and(|port| TcpListener::bind(("127.0.0.1", port)).is_ok())
            });
            if all_free {
                return base;
            }
        }
        panic!("no run of {width} free ports in fifty tries");
    }

    fn port_of(listener: &TcpListener) -> u16 {
        listener.local_addr().unwrap().port()
    }

    #[test]
    fn the_flags_say_the_interface_and_the_port() {
        let wanted = Wanted::parse("127.0.0.1:4000", &[], &strings(&["4100"])).unwrap();
        assert_eq!((wanted.host, wanted.port), (None, Some(4100)));
        assert_eq!(wanted.flags, ["--port 4100"]);

        let wanted = Wanted::parse(
            "127.0.0.1:4000",
            &strings(&["0.0.0.0"]),
            &strings(&["4100"]),
        )
        .unwrap();
        assert_eq!(wanted.host, Some(IpAddr::from([0, 0, 0, 0])));
        assert_eq!(wanted.port, Some(4100));

        // A port in `--listen` wins over `--port`.
        let wanted = Wanted::parse(
            "127.0.0.1:4000",
            &strings(&["127.0.0.1:4200"]),
            &strings(&["4100"]),
        )
        .unwrap();
        assert_eq!(wanted.port, Some(4200));

        assert!(
            Wanted::parse("127.0.0.1:4000", &[], &[])
                .unwrap()
                .is_empty()
        );
        assert!(Wanted::parse("127.0.0.1:4000", &[], &strings(&["api=4001"])).is_err());
    }

    #[test]
    fn a_session_elsewhere_than_the_flags_say_differs() {
        let at: SocketAddr = "127.0.0.1:4000".parse().unwrap();
        let wanted = |listen: &[&str], port: &[&str]| {
            Wanted::parse("127.0.0.1:4000", &strings(listen), &strings(port)).unwrap()
        };
        assert!(!wanted(&[], &[]).differs(at));
        assert!(!wanted(&[], &["4000"]).differs(at));
        assert!(wanted(&[], &["4100"]).differs(at));
        assert!(!wanted(&["127.0.0.1"], &[]).differs(at));
        assert!(wanted(&["0.0.0.0"], &[]).differs(at));
        // Any port will do.
        assert!(!wanted(&[], &["0"]).differs(at));
    }

    #[test]
    fn the_last_sessions_port_is_taken_again_when_free() {
        let base = free_run(3);
        let configured = format!("127.0.0.1:{base}");
        let last = base + 2;
        let listener = bind(&configured, &Wanted::default(), Some(last)).unwrap();
        assert_eq!(port_of(&listener), last);
    }

    #[test]
    fn without_a_last_port_the_settings_port_is_taken() {
        let base = free_run(3);
        let listener = bind(&format!("127.0.0.1:{base}"), &Wanted::default(), None).unwrap();
        assert_eq!(port_of(&listener), base);
        assert_eq!(
            listener.local_addr().unwrap().ip(),
            IpAddr::from([127, 0, 0, 1])
        );
    }

    #[test]
    fn a_taken_port_moves_up_to_the_next_free_one() {
        let base = free_run(3);
        let configured = format!("127.0.0.1:{base}");
        // The last session's port and the settings' are both taken.
        let _last = TcpListener::bind(("127.0.0.1", base + 3)).unwrap();
        let _setting = TcpListener::bind(("127.0.0.1", base)).unwrap();
        let listener = bind(&configured, &Wanted::default(), Some(base + 3)).unwrap();
        assert_eq!(port_of(&listener), base + 1);
    }

    #[test]
    fn a_port_asked_for_is_taken_or_refused() {
        let base = free_run(3);
        let configured = format!("127.0.0.1:{base}");
        let wanted = Wanted::parse(&configured, &[], &strings(&[&(base + 2).to_string()])).unwrap();
        // Over the last session's port.
        let listener = bind(&configured, &wanted, Some(base + 1)).unwrap();
        assert_eq!(port_of(&listener), base + 2);

        // Taken: refused, saying what is free instead.
        let said = bind(&configured, &wanted, None).unwrap_err();
        assert!(said.contains(&format!("127.0.0.1:{}", base + 2)), "{said}");
        assert!(said.contains("is free"), "{said}");
    }

    #[test]
    fn a_setting_without_a_port_has_the_os_pick_one() {
        let listener = bind("127.0.0.1:0", &Wanted::default(), None).unwrap();
        assert_ne!(port_of(&listener), 0);
    }
}
