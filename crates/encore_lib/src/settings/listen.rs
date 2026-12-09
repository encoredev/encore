//! The address `encore run`'s app port listens on.
//!
//! Three inputs decide it, in increasing precedence: the app's `run.listen`
//! setting, the `--port` flag, and the `--listen` flag. [`plan`] folds them
//! into a [`ListenPlan`], so the precedence is stated once rather than
//! re-derived by every caller.
//!
//! The app port serves every service, gateway and frontend of the app by
//! name: `<name>.localhost:<port>`, and a service's or gateway's
//! `localhost:<port>/<name>` (workspace ADR 0008). Gateways have no ports of
//! their own, and an entry naming one (`--port api=4001`) is an error saying
//! where the gateway is instead.
//!
//! Binding a wildcard interface (`0.0.0.0`, `::`) makes the app reachable from
//! other machines, but a wildcard is not itself a dialable destination — see
//! [`advertised`] for the address to hand to clients.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};

/// An error resolving a listen address.
#[derive(Debug, thiserror::Error)]
pub enum ListenAddrError {
    /// The address is neither a host nor a host:port pair.
    #[error("invalid listen address {addr:?}: {reason}")]
    Parse { addr: String, reason: String },
    /// The host is a name, and looking it up failed.
    #[error("cannot resolve listen host {host:?}: {source}")]
    Resolve {
        host: String,
        #[source]
        source: std::io::Error,
    },
    /// The host is a name that resolved to no addresses at all.
    #[error("listen host {host:?} resolved to no addresses")]
    NoAddresses { host: String },
    /// A flag gives a gateway a port of its own, which gateways no longer
    /// have: `--port api=4001`. `port` is the app port the flags give.
    #[error("{flag} {name}=…: {}", gateway_urls_instead(name, *port))]
    GatewayPort {
        flag: String,
        name: String,
        port: u16,
    },
}

fn parse_err(addr: &str, reason: impl Into<String>) -> ListenAddrError {
    ListenAddrError::Parse {
        addr: addr.to_string(),
        reason: reason.into(),
    }
}

/// A listen address as a user writes it: an interface, with an optional port.
///
/// Kept separate from [`SocketAddr`] because the two flags each specify only
/// part of an address — `--listen 0.0.0.0` says nothing about the port, and
/// `--port 4000` says nothing about the interface — so they must be overlaid
/// before anything is resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListenSpec {
    /// The interface to bind: an IP literal or a hostname. A bare `":4000"`
    /// yields `0.0.0.0`, matching how Go's `net` package reads it.
    pub host: String,
    /// The port, when the input carried one.
    pub port: Option<u16>,
}

impl ListenSpec {
    /// Parses `"host"`, `"host:port"`, or `":port"`.
    ///
    /// IPv6 literals must be bracketed when they carry a port (`"[::]:4000"`),
    /// as elsewhere; a bare `"::"` or `"::1"` is recognized as a host.
    pub fn parse(addr: &str) -> Result<Self, ListenAddrError> {
        let addr = addr.trim();
        if addr.is_empty() {
            return Err(parse_err(addr, "the address is empty"));
        }

        // A bare IP literal, checked first so an unbracketed IPv6 address is not
        // mistaken for a host:port pair.
        if addr.parse::<IpAddr>().is_ok() {
            return Ok(Self {
                host: addr.to_string(),
                port: None,
            });
        }

        // "1.2.3.4:4000" or "[::]:4000".
        if let Ok(sock) = addr.parse::<SocketAddr>() {
            return Ok(Self {
                host: sock.ip().to_string(),
                port: Some(sock.port()),
            });
        }

        // A bracketed IPv6 host with no port ("[::1]").
        if let Some(inner) = addr.strip_prefix('[').and_then(|a| a.strip_suffix(']')) {
            return match inner.parse::<Ipv6Addr>() {
                Ok(ip) => Ok(Self {
                    host: ip.to_string(),
                    port: None,
                }),
                Err(err) => Err(parse_err(addr, format!("invalid IPv6 address: {err}"))),
            };
        }

        // Anything left is a hostname, optionally with a port. More than one
        // colon means an unbracketed IPv6 literal, which is ambiguous with
        // host:port, so it is rejected rather than guessed at.
        match addr.split(':').count() {
            1 => Ok(Self {
                host: addr.to_string(),
                port: None,
            }),
            2 => {
                let (host, port) = addr.rsplit_once(':').expect("two colon-separated parts");
                let port = port
                    .parse::<u16>()
                    .map_err(|err| parse_err(addr, format!("invalid port {port:?}: {err}")))?;
                Ok(Self {
                    // A bare ":4000" means every interface.
                    host: if host.is_empty() { "0.0.0.0" } else { host }.to_string(),
                    port: Some(port),
                })
            }
            _ => Err(parse_err(
                addr,
                "expected a host or a host:port pair (bracket IPv6 literals, e.g. \"[::]:4000\")",
            )),
        }
    }

    /// Resolves to a bindable address, looking the host up when it is a name
    /// rather than an IP literal. An absent port becomes 0, letting the OS
    /// assign one.
    pub fn to_socket_addr(&self) -> Result<SocketAddr, ListenAddrError> {
        let port = self.port.unwrap_or(0);
        if let Ok(ip) = self.host.parse::<IpAddr>() {
            return Ok(SocketAddr::new(ip, port));
        }
        (self.host.as_str(), port)
            .to_socket_addrs()
            .map_err(|source| ListenAddrError::Resolve {
                host: self.host.clone(),
                source,
            })?
            .next()
            .ok_or_else(|| ListenAddrError::NoAddresses {
                host: self.host.clone(),
            })
    }
}

/// Resolves the app port's bind address from the configured default and the
/// `--listen` / `--port` flags.
///
/// `configured` is the app's `run.listen` value; `listen` and `port` are the
/// flags, `None` when not passed. Precedence matches the legacy CLI: `--listen`
/// replaces the interface and, when it carries one, the port; `--port` replaces
/// just the port, so a port inside `--listen` wins over it.
pub fn resolve(
    configured: &str,
    listen: Option<&str>,
    port: Option<u16>,
) -> Result<SocketAddr, ListenAddrError> {
    let mut spec = ListenSpec::parse(configured)?;
    if let Some(port) = port {
        spec.port = Some(port);
    }
    if let Some(listen) = listen {
        let flag = ListenSpec::parse(listen)?;
        spec.host = flag.host;
        if let Some(port) = flag.port {
            spec.port = Some(port);
        }
    }
    spec.to_socket_addr()
}

/// One `--listen` / `--port` entry: an address, optionally prefixed with a
/// name (`api=4001`).
///
/// A name was how a gateway was given a port of its own. Gateways have none
/// any more (workspace ADR 0008): an entry with one is parsed only to be
/// refused with the URLs that replace it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListenEntry {
    pub gateway: Option<String>,
    pub spec: ListenSpec,
}

/// Where a run listens: the address of its app port.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListenPlan {
    /// The run's fully-resolved base address, from the settings plus the
    /// flags: the app port's, which serves every service, gateway and
    /// frontend by name. A frontend's fallback port is on its interface.
    pub base_addr: SocketAddr,
}

impl ListenPlan {
    /// The interface the app is reached on.
    pub fn base_ip(&self) -> IpAddr {
        self.base_addr.ip()
    }

    /// Where the app port binds: the base address itself.
    pub fn app_addr(&self) -> SocketAddr {
        self.base_addr
    }
}

/// Parses one `--listen`/`--port` entry, which may be prefixed with a name:
/// `4000`, `0.0.0.0:4000`, `admin=4001`, `admin=0.0.0.0:4001`.
///
/// The `=` is unambiguous — a hostname cannot contain one — so a prefixed and a
/// bare entry are always told apart.
fn parse_entry(entry: &str, bare_is_port_only: bool) -> Result<ListenEntry, ListenAddrError> {
    let entry = entry.trim();
    let (gateway, rest) = match entry.split_once('=') {
        Some((name, rest)) => {
            let name = name.trim();
            if name.is_empty() {
                return Err(parse_err(entry, "the gateway name before \"=\" is empty"));
            }
            (Some(name.to_string()), rest.trim())
        }
        None => (None, entry),
    };
    // A `--port` value is a bare port; a `--listen` value is a host or
    // host:port. Parsing a port as a host would silently accept "4000" as a
    // hostname, so `--port` says which shape it expects.
    let spec = if bare_is_port_only {
        let port = rest
            .parse::<u16>()
            .map_err(|err| parse_err(entry, format!("invalid port {rest:?}: {err}")))?;
        ListenSpec {
            host: String::new(),
            port: Some(port),
        }
    } else {
        ListenSpec::parse(rest)?
    };
    Ok(ListenEntry { gateway, spec })
}

/// Splits raw flag values on commas and parses each entry, so a single flag
/// may carry several (`--port 4000,api=4001`) and may also be repeated.
pub fn parse_entries(
    values: &[String],
    bare_is_port_only: bool,
) -> Result<Vec<ListenEntry>, ListenAddrError> {
    let mut out = Vec::new();
    for value in values {
        for entry in value.split(',') {
            if entry.trim().is_empty() {
                continue;
            }
            out.push(parse_entry(entry, bare_is_port_only)?);
        }
    }
    Ok(out)
}

/// What replaces a port of gateway `name`'s own: its URLs on the app port,
/// `port`. For the errors that refuse one.
pub fn gateway_urls_instead(name: &str, port: u16) -> String {
    format!(
        "gateways have no ports of their own any more: gateway {name} is at \
         http://{name}.localhost:{port}, or http://localhost:{port}/{name}"
    )
}

/// Builds the run's [`ListenPlan`] from the app's `run.listen` setting and the
/// raw `--listen` / `--port` flag values.
///
/// `--listen` replaces the interface and, when it carries one, the port;
/// `--port` replaces just the port. Giving two values for the same flag is an
/// error rather than a silent last-wins, since there is only one address to
/// apply them to. An entry naming a gateway (`--port api=4001`) is an error
/// naming the gateway's URLs on the app port, which replace it.
pub fn plan(
    configured: &str,
    listen: &[String],
    port: &[String],
) -> Result<ListenPlan, ListenAddrError> {
    let listen_entries = parse_entries(listen, false)?;
    let port_entries = parse_entries(port, true)?;

    let bare =
        |entries: &[ListenEntry], flag: &str| -> Result<Option<ListenSpec>, ListenAddrError> {
            let mut bare = entries.iter().filter(|e| e.gateway.is_none());
            let first = bare.next();
            if bare.next().is_some() {
                return Err(parse_err(
                    flag,
                    "given more than once; only one value can apply to the app port",
                ));
            }
            Ok(first.map(|e| e.spec.clone()))
        };

    // The base address: settings, then the bare --port, then the bare
    // --listen (whose port, if it has one, wins).
    let mut default = ListenSpec::parse(configured)?;
    if let Some(spec) = bare(&port_entries, "--port")? {
        default.port = spec.port;
    }
    if let Some(spec) = bare(&listen_entries, "--listen")? {
        default.host = spec.host;
        if spec.port.is_some() {
            default.port = spec.port;
        }
    }
    let base_addr = default.to_socket_addr()?;

    let named = [("--listen", &listen_entries), ("--port", &port_entries)]
        .into_iter()
        .flat_map(|(flag, entries)| entries.iter().map(move |e| (flag, e)))
        .find_map(|(flag, e)| Some((flag, e.gateway.as_deref()?)));
    if let Some((flag, name)) = named {
        return Err(ListenAddrError::GatewayPort {
            flag: flag.to_string(),
            name: name.to_string(),
            port: base_addr.port(),
        });
    }

    Ok(ListenPlan { base_addr })
}

/// The address clients use to reach a server bound to `addr`.
///
/// A wildcard bind (`0.0.0.0` or `::`) accepts connections on every interface
/// but is not a destination anything can connect to, so it is advertised as the
/// loopback address of the same family — the same substitution the Go daemon
/// makes for its own listeners. Any other address is already reachable and is
/// returned unchanged.
pub fn advertised(addr: SocketAddr) -> SocketAddr {
    if !addr.ip().is_unspecified() {
        return addr;
    }
    let ip = match addr.ip() {
        IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
    };
    SocketAddr::new(ip, addr.port())
}

/// Whether `addr` exposes the app beyond this machine.
///
/// True for every bind except loopback, so callers can warn that the app is
/// reachable from the network (local runs have permissive CORS and no auth).
pub fn is_externally_reachable(addr: SocketAddr) -> bool {
    !addr.ip().is_loopback()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(host: &str, port: Option<u16>) -> ListenSpec {
        ListenSpec {
            host: host.to_string(),
            port,
        }
    }

    #[test]
    fn parses_hosts_and_host_port_pairs() {
        assert_eq!(ListenSpec::parse("0.0.0.0").unwrap(), spec("0.0.0.0", None));
        assert_eq!(
            ListenSpec::parse("0.0.0.0:4000").unwrap(),
            spec("0.0.0.0", Some(4000))
        );
        assert_eq!(
            ListenSpec::parse("localhost").unwrap(),
            spec("localhost", None)
        );
        assert_eq!(
            ListenSpec::parse("localhost:4000").unwrap(),
            spec("localhost", Some(4000))
        );
        // A bare ":port" is every interface.
        assert_eq!(
            ListenSpec::parse(":4000").unwrap(),
            spec("0.0.0.0", Some(4000))
        );
        // Surrounding whitespace (e.g. from a settings file) is ignored.
        assert_eq!(
            ListenSpec::parse(" 127.0.0.1:80 ").unwrap(),
            spec("127.0.0.1", Some(80))
        );
    }

    #[test]
    fn parses_ipv6_literals() {
        assert_eq!(ListenSpec::parse("::").unwrap(), spec("::", None));
        assert_eq!(ListenSpec::parse("::1").unwrap(), spec("::1", None));
        assert_eq!(ListenSpec::parse("[::1]").unwrap(), spec("::1", None));
        assert_eq!(
            ListenSpec::parse("[::]:4000").unwrap(),
            spec("::", Some(4000))
        );
    }

    #[test]
    fn an_unbracketed_ipv6_literal_reads_as_a_host_not_a_host_port_pair() {
        // "::1:4000" is itself a valid IPv6 address, so the ambiguity with
        // host:port resolves in favour of the literal. Bracket it to attach a
        // port.
        assert_eq!(
            ListenSpec::parse("::1:4000").unwrap(),
            spec("::1:4000", None)
        );
        assert_eq!(
            ListenSpec::parse("[::1]:4000").unwrap(),
            spec("::1", Some(4000))
        );
    }

    #[test]
    fn rejects_malformed_addresses() {
        // More colons than a host:port pair, and not a valid IPv6 literal.
        assert!(matches!(
            ListenSpec::parse("myhost:4000:extra"),
            Err(ListenAddrError::Parse { .. })
        ));
        assert!(matches!(
            ListenSpec::parse("[not-an-ipv6]"),
            Err(ListenAddrError::Parse { .. })
        ));
        assert!(matches!(
            ListenSpec::parse("localhost:notaport"),
            Err(ListenAddrError::Parse { .. })
        ));
        assert!(matches!(
            ListenSpec::parse("localhost:99999"),
            Err(ListenAddrError::Parse { .. })
        ));
        assert!(matches!(
            ListenSpec::parse("  "),
            Err(ListenAddrError::Parse { .. })
        ));
    }

    #[test]
    fn resolve_uses_config_when_no_flags_are_given() {
        let addr = resolve("127.0.0.1:0", None, None).unwrap();
        assert_eq!(addr, "127.0.0.1:0".parse::<SocketAddr>().unwrap());
    }

    #[test]
    fn port_flag_overrides_only_the_port() {
        let addr = resolve("0.0.0.0:1", None, Some(4000)).unwrap();
        assert_eq!(addr, "0.0.0.0:4000".parse::<SocketAddr>().unwrap());
    }

    #[test]
    fn listen_flag_overrides_the_host_and_keeps_the_configured_port() {
        let addr = resolve("127.0.0.1:4000", Some("0.0.0.0"), None).unwrap();
        assert_eq!(addr, "0.0.0.0:4000".parse::<SocketAddr>().unwrap());
    }

    #[test]
    fn a_port_inside_listen_wins_over_the_port_flag() {
        let addr = resolve("127.0.0.1:0", Some("0.0.0.0:8080"), Some(4000)).unwrap();
        assert_eq!(addr, "0.0.0.0:8080".parse::<SocketAddr>().unwrap());
    }

    #[test]
    fn listen_and_port_flags_combine() {
        let addr = resolve("127.0.0.1:0", Some("0.0.0.0"), Some(4000)).unwrap();
        assert_eq!(addr, "0.0.0.0:4000".parse::<SocketAddr>().unwrap());
    }

    #[test]
    fn a_host_without_a_port_anywhere_becomes_os_assigned() {
        let addr = resolve("127.0.0.1", None, None).unwrap();
        assert_eq!(addr.port(), 0, "port 0 lets the OS assign one");
    }

    #[test]
    fn hostnames_are_resolved() {
        let addr = resolve("localhost:4000", None, None).unwrap();
        assert!(addr.ip().is_loopback(), "localhost resolves to loopback");
        assert_eq!(addr.port(), 4000);
    }

    fn vals(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn the_flags_set_the_app_port() {
        let plan = plan("127.0.0.1:0", &vals(&["0.0.0.0"]), &vals(&["4000"])).unwrap();
        assert_eq!(plan.base_addr, addr("0.0.0.0:4000"));
        assert_eq!(plan.app_addr(), addr("0.0.0.0:4000"));

        // The settings' address, without flags.
        let plan = super::plan("127.0.0.1:4000", &[], &[]).unwrap();
        assert_eq!(plan.app_addr(), addr("127.0.0.1:4000"));
    }

    /// A port of a gateway's own is refused with the URLs that replace it,
    /// on the app port the rest of the flags give.
    #[test]
    fn a_gateway_named_in_a_flag_is_refused_with_its_urls() {
        for (listen, port) in [
            (vec![], vec!["5000", "admin=4500"]),
            (vec!["admin=0.0.0.0:4001"], vec!["5000"]),
            (vec![], vec!["5000,admin=4500"]),
        ] {
            let err = plan("127.0.0.1:4000", &vals(&listen), &vals(&port)).unwrap_err();
            let text = err.to_string();
            assert!(
                text.contains("http://admin.localhost:5000")
                    && text.contains("http://localhost:5000/admin"),
                "{text}"
            );
        }
    }

    #[test]
    fn two_bare_values_for_one_flag_are_rejected() {
        // There is only one base address, so a silent last-wins would drop
        // a port the user asked for.
        let err = plan("127.0.0.1:0", &[], &vals(&["4000", "4001"])).unwrap_err();
        assert!(
            matches!(&err, ListenAddrError::Parse { reason, .. } if reason.contains("more than once")),
            "{err}"
        );
    }

    #[test]
    fn a_named_entry_needs_a_name() {
        assert!(matches!(
            plan("127.0.0.1:0", &[], &vals(&["=4000"])),
            Err(ListenAddrError::Parse { .. })
        ));
    }

    #[test]
    fn port_entries_reject_a_non_numeric_value() {
        // `--port` takes a port; without this "localhost" would parse as a
        // hostname and silently bind somewhere unexpected.
        assert!(matches!(
            plan("127.0.0.1:0", &[], &vals(&["localhost"])),
            Err(ListenAddrError::Parse { .. })
        ));
    }

    #[test]
    fn wildcard_binds_are_advertised_as_loopback() {
        let v4 = "0.0.0.0:4000".parse::<SocketAddr>().unwrap();
        assert_eq!(
            advertised(v4),
            "127.0.0.1:4000".parse::<SocketAddr>().unwrap()
        );

        let v6 = "[::]:4000".parse::<SocketAddr>().unwrap();
        assert_eq!(advertised(v6), "[::1]:4000".parse::<SocketAddr>().unwrap());
    }

    #[test]
    fn reachable_binds_are_advertised_unchanged() {
        for addr in ["127.0.0.1:4000", "192.168.1.5:4000"] {
            let addr = addr.parse::<SocketAddr>().unwrap();
            assert_eq!(advertised(addr), addr);
        }
    }

    #[test]
    fn only_loopback_is_not_externally_reachable() {
        let local = "127.0.0.1:4000".parse::<SocketAddr>().unwrap();
        assert!(!is_externally_reachable(local));

        for addr in ["0.0.0.0:4000", "192.168.1.5:4000", "[::]:4000"] {
            let addr = addr.parse::<SocketAddr>().unwrap();
            assert!(is_externally_reachable(addr), "{addr} is reachable");
        }
    }
}
