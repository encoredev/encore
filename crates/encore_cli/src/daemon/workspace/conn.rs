//! One client's attachment to a workspace: what it asked for, resolved against
//! the app's settings ([`ClientParams`]).

use std::collections::BTreeMap;
use std::sync::Arc;

use encore_lib::settings::listen;
use tonic::Status;

use super::port::Wanted;
use crate::daemon::pb::RunRequest;

/// What a client asked for when it attached, resolved against the app's
/// settings. Resolved before the stream is answered, so that a request that
/// makes no sense is refused rather than failing halfway.
pub struct ClientParams {
    /// The services it keeps up.
    pub service_set: Option<encore_lib::svcset::Expr>,
    /// Whether a change to the source is to be followed by a rebuild. The
    /// client is the one that asks for the rebuild; this is what it is told,
    /// so that the app's `run.watch` setting is read in one place.
    pub watch: bool,
    /// Where it wants the app port of a session it opens.
    pub ports: Wanted,
    /// Its environment, which the processes it starts run in over what the
    /// app's `.env` files set for each.
    pub env: Arc<BTreeMap<String, String>>,
}

impl ClientParams {
    /// Resolves what a client asked for, given as a [`RunRequest`].
    pub fn resolve(first: &RunRequest) -> Result<Self, Status> {
        let app_root = std::path::PathBuf::from(&first.app_root);
        // Resolve the app's config and let it produce the service set: the
        // explicit `--services` expression if given, otherwise the configured
        // `run.default-services` (default "all()"), parsed with the app's
        // `[svcset-aliases]`. An explicit expression is validated by the client
        // too, so this is also a defensive check.
        let config = encore_lib::settings::ResolvedSettings::for_app(&app_root)
            .map_err(|e| Status::internal(format!("load app config: {e}")))?;
        let service_set = config
            .service_set(&first.services)
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        // An explicit `--watch[=bool]` flag (the proto's optional `watch`)
        // wins; otherwise fall back to the app's `run.watch` config, which
        // defaults to true.
        let watch = first
            .watch
            .unwrap_or_else(|| config.run_watch().unwrap_or(true));
        // Where the client wants the app port of a session it opens: what
        // its `--listen`/`--port` flags say, over `run.listen`.
        let configured_listen = config
            .run_listen()
            .map_err(|e| Status::invalid_argument(format!("run.listen config: {e}")))?;
        let ports = Wanted::parse(&configured_listen, &first.listen, &first.port)
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        // A gateway's port of its own, which gateways no longer have: refused
        // with where the gateway is (workspace ADR 0008).
        let pinned = config
            .run_gateways()
            .map_err(|e| Status::invalid_argument(format!("[run.gateways] settings: {e}")))?;
        if let Some(name) = pinned.first() {
            return Err(Status::invalid_argument(format!(
                "[run.gateways.{name}] in the settings: {}; remove it",
                listen::gateway_urls_instead(name, configured_port(&configured_listen, &ports))
            )));
        }
        // The environment the app's processes start from, if this client is
        // the one to start them: the client's.
        let env = Arc::new(crate::daemon::app_environment(&app_root, &first.environ));
        Ok(Self {
            service_set,
            watch,
            ports,
            env,
        })
    }
}

/// The app port the flags and `run.listen` give, for a message to name: 4000
/// when neither says.
fn configured_port(configured: &str, ports: &Wanted) -> u16 {
    ports
        .port
        .or_else(|| listen::ListenSpec::parse(configured).ok()?.port)
        .unwrap_or(4000)
}

/// What a client asking for Sensitive Values to be redacted when `redact`,
/// or recorded otherwise, is told when the app is already running the other
/// way.
pub(crate) fn redaction_note(redact: bool) -> String {
    let (running, asked) = if redact {
        (
            "without redacting Sensitive Values",
            "run `encore run new --redact` to restart with redaction enabled",
        )
    } else {
        (
            "with Sensitive Values redacted",
            "run `encore run new` to restart without redaction",
        )
    };
    format!("the app is already running {running}; {asked}")
}

/// What a client is told when the app is running in an environment other than
/// the one it brought.
pub(crate) fn environment_note(differs: &[String]) -> String {
    const SHOWN: usize = 5;
    let mut names = differs
        .iter()
        .take(SHOWN)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if differs.len() > SHOWN {
        names.push_str(&format!(" and {} more", differs.len() - SHOWN));
    }
    format!(
        "the app is already running with its original environment ({names} \
         differ{} here and {} not applied); run `encore run new` to restart with your current \
         environment",
        if differs.len() == 1 { "s" } else { "" },
        if differs.len() == 1 { "is" } else { "are" },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A gateway's port of its own, in the settings or a flag, is refused
    /// with where the gateway is instead.
    #[test]
    fn a_port_for_a_gateway_is_refused_with_its_urls() {
        let dir = tempfile::tempdir().unwrap();
        let request = |port: &[&str]| RunRequest {
            app_root: dir.path().to_string_lossy().into_owned(),
            port: port.iter().map(|p| p.to_string()).collect(),
            ..Default::default()
        };
        let refused = |request: RunRequest| match ClientParams::resolve(&request) {
            Ok(_) => panic!("a port for a gateway was taken"),
            Err(status) => status.message().to_string(),
        };

        let said = refused(request(&["5000", "api=5001"]));
        assert!(
            said.contains("http://api.localhost:5000")
                && said.contains("http://localhost:5000/api"),
            "{said}"
        );

        std::fs::create_dir_all(dir.path().join(".encore")).unwrap();
        std::fs::write(
            dir.path().join(".encore/settings.toml"),
            "[run.gateways.admin]\nlisten = \":4002\"\n",
        )
        .unwrap();
        let said = refused(request(&[]));
        assert!(said.contains("[run.gateways.admin]"), "{said}");
        assert!(said.contains("http://admin.localhost:4000"), "{said}");
    }

    #[test]
    fn the_environment_note_names_what_differs() {
        let one = environment_note(&["NODE_ENV".to_string()]);
        assert!(
            one.contains("NODE_ENV differs here and is not applied"),
            "{one}"
        );
        let many: Vec<String> = (0..7).map(|i| format!("VAR{i}")).collect();
        let note = environment_note(&many);
        assert!(
            note.contains("VAR4 and 2 more differ here and are not applied"),
            "{note}"
        );
        assert!(note.contains("encore run new"), "{note}");
    }
}
