//! Starting and stopping an app's services and frontends ahead of what needs
//! them: `sessions_open`'s `services` and `frontends`, and `services_stop`.
//!
//! A service the session starts this way is started as a request to it would
//! start it, and like one is stopped again once nothing has used it for the
//! idle time: no MCP client keeps anything up, since nothing says when it has
//! gone. One stopped starts again when something next needs it.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::task::JoinSet;

use encore_lib::settings::ResolvedSettings;
use encore_lib::svcset;

use super::{MAX_WAIT, Tools, text};
use crate::daemon::pb::{self, RunUnitState, run_command};
use crate::daemon::workspace::Workspace;

/// How long `services_stop` waits for what it stops to be down.
const STOP_WAIT: Duration = Duration::from_secs(10);

/// The services and frontends a tool call names.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Units {
    pub services: Vec<String>,
    pub frontends: Vec<String>,
}

impl Units {
    pub fn is_empty(&self) -> bool {
        self.services.is_empty() && self.frontends.is_empty()
    }

    fn all(&self) -> impl Iterator<Item = &String> {
        self.services.iter().chain(&self.frontends)
    }
}

impl Tools {
    /// The services `services` selects — a service-set expression, with the
    /// app's aliases — and the frontends `frontends` names, as of the
    /// session's parse. A name the app has no service or frontend by is an
    /// error, as is an expression that selects none.
    pub(super) async fn units(
        &self,
        app_root: &str,
        workspace: &Workspace,
        args: &Map<String, Value>,
    ) -> Result<Units, String> {
        let expr = text(args, "services");
        let frontends = names(args, "frontends")?;
        if expr.is_none() && frontends.is_empty() {
            return Ok(Units::default());
        }
        let meta = workspace
            .control()
            .meta()
            .await
            .ok_or("the session has not parsed the app")?;
        let mut units = Units::default();
        if let Some(expr) = expr {
            let settings = ResolvedSettings::for_app(Path::new(app_root))
                .map_err(|err| format!("load the app's settings: {err}"))?;
            let parsed = settings
                .parse_service_set(&expr)
                .map_err(|err| format!("`services`: {err}"))?;
            units.services =
                svcset::eval(&parsed, &meta.data).map_err(|err| format!("`services`: {err}"))?;
            if units.services.is_empty() {
                return Err(format!(
                    "`services` expression {expr:?} matched no services"
                ));
            }
        }
        let declared = meta.data.resources.as_ref().map(|r| &r.frontends);
        for name in frontends {
            if !declared.is_some_and(|frontends| frontends.contains_key(&name)) {
                return Err(format!("frontend {name:?} not found"));
            }
            if !units.frontends.contains(&name) {
                units.frontends.push(name);
            }
        }
        Ok(units)
    }

    /// Stops the services and frontends `services` and `frontends` name, in
    /// the app's open session, and waits a moment for them to be down.
    pub(super) async fn services_stop(&self, args: &Map<String, Value>) -> Result<String, String> {
        let app_root = self.app_root()?;
        let workspace = self
            .daemon
            .workspaces
            .get(Path::new(&app_root))
            .ok_or("no session is open for this app; nothing is running")?;
        let units = self.units(&app_root, &workspace, args).await?;
        if units.is_empty() {
            return Err("specify what to stop: `services`, `frontends`, or both".into());
        }
        let mut changed = workspace.hub().changes();
        for name in units.all() {
            let stop = run_command::Cmd::Stop(pb::RunStop { unit: name.clone() });
            workspace
                .control()
                .command(pb::RunCommand { cmd: Some(stop) })
                .await;
        }
        let up = || -> Vec<String> {
            let state = workspace.state();
            let mut up: Vec<String> = units
                .all()
                .filter(|name| {
                    state
                        .services
                        .iter()
                        .any(|unit| &unit.name == *name && running(unit.state))
                })
                .cloned()
                .collect();
            up.sort();
            up
        };
        let _ = tokio::time::timeout(STOP_WAIT, async {
            while !up().is_empty() {
                if changed.changed().await.is_err() {
                    break;
                }
            }
        })
        .await;
        let still = up();
        let mut stopped: Vec<&String> = units.all().filter(|name| !still.contains(name)).collect();
        stopped.sort();
        let mut out = String::new();
        if !stopped.is_empty() {
            let names: Vec<&str> = stopped.iter().map(|name| name.as_str()).collect();
            out.push_str(&format!("stopped: {}\n", names.join(", ")));
        }
        if !still.is_empty() {
            out.push_str(&format!(
                "still stopping after {} s: {} (`status` says when they are down)\n",
                STOP_WAIT.as_secs(),
                still.join(", ")
            ));
        }
        out.push_str(
            "stopped units restart automatically on demand, or you can start them now with \
             `sessions_open` (`services`/`frontends`)\n",
        );
        Ok(out)
    }
}

/// Starts each of `units` now, at once, and waits for each to be up or to
/// have failed, allowing up to [`MAX_WAIT`] each for startup and for catching
/// up with edits made during startup. Returns what to say of them, and
/// whether every one is up.
pub(super) async fn start(workspace: &Arc<Workspace>, units: &Units) -> (String, bool) {
    let deadline = tokio::time::Instant::now() + MAX_WAIT;
    let mut starts = JoinSet::new();
    for (name, frontend) in units
        .services
        .iter()
        .map(|name| (name, false))
        .chain(units.frontends.iter().map(|name| (name, true)))
    {
        let workspace = workspace.clone();
        let name = name.clone();
        starts.spawn(async move {
            let control = workspace.control();
            let started = match frontend {
                false => {
                    tokio::time::timeout_at(deadline, control.start_service(&name, "warm")).await
                }
                true => tokio::time::timeout_at(deadline, control.start_frontend(&name)).await,
            };
            (name, started)
        });
    }
    let (mut started, mut failed, mut waiting) = (Vec::new(), Vec::new(), Vec::new());
    while let Some(joined) = starts.join_next().await {
        let Ok((name, outcome)) = joined else {
            continue;
        };
        match outcome {
            Ok(Ok(())) => started.push(name),
            Ok(Err(why)) => failed.push((name, why)),
            Err(_) => waiting.push(name),
        }
    }
    started.sort();
    failed.sort();
    waiting.sort();
    // A unit already starting when selected could have been building the previous
    // revision. Wait for the selected units' current builds before reporting readiness.
    let mut building = Vec::new();
    if !started.is_empty() {
        let settled = tokio::time::timeout(MAX_WAIT, async {
            let build = workspace.control().rebuild(started.clone()).await?;
            build.outcome.await.ok()
        })
        .await;
        match settled {
            Ok(Some(stale)) => {
                started.retain(|name| !stale.contains(name));
                failed.extend(
                    stale
                        .into_iter()
                        .map(|name| (name, "could not build current source".to_owned())),
                );
            }
            Ok(None) => failed.extend(
                started
                    .drain(..)
                    .map(|name| (name, "session ended".to_owned())),
            ),
            Err(_) => building.append(&mut started),
        }
    }
    let mut out = String::new();
    if !started.is_empty() {
        out.push_str(&format!("started: {}\n", started.join(", ")));
    }
    for (name, why) in &failed {
        out.push_str(&format!("failed to start {name}: {why}\n"));
    }
    if !waiting.is_empty() {
        out.push_str(&format!(
            "still starting after {} s: {} (`status` says how they are doing)\n",
            MAX_WAIT.as_secs(),
            waiting.join(", ")
        ));
    }
    if !building.is_empty() {
        out.push_str(&format!(
            "still checking or building current source after {} s: {} (`status` says how they are doing)\n",
            MAX_WAIT.as_secs(),
            building.join(", ")
        ));
    }
    (
        out,
        failed.is_empty() && waiting.is_empty() && building.is_empty(),
    )
}

/// Whether a unit in `state` is up, or on its way up or down.
fn running(state: i32) -> bool {
    matches!(
        RunUnitState::try_from(state),
        Ok(RunUnitState::Building
            | RunUnitState::Starting
            | RunUnitState::Active
            | RunUnitState::Reloading
            | RunUnitState::Stopping)
    )
}

/// The names argument `key` gives: an array of strings, or, as some hosts
/// send every argument, one string of names separated by commas or spaces.
fn names(args: &Map<String, Value>, key: &str) -> Result<Vec<String>, String> {
    let names: Vec<String> = match args.get(key) {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::String(name) => Ok(name.trim().to_string()),
                _ => Err(format!("`{key}` is a list of names")),
            })
            .collect::<Result<_, _>>()?,
        Some(Value::String(list)) => list
            .split(|c: char| c == ',' || c.is_whitespace())
            .map(str::to_string)
            .collect(),
        Some(_) => return Err(format!("`{key}` is a list of names")),
    };
    Ok(names.into_iter().filter(|name| !name.is_empty()).collect())
}

/// The tools of this module.
pub(super) fn tools() -> Vec<Value> {
    vec![json!({
        "name": "services_stop",
        "description": "Stop specific services or frontends in the active session immediately \
            instead of waiting for them to go idle. Stopped services restart on their next \
            request, and frontends restart when opened. Use `sessions_open` with `services` or \
            `frontends` to start them again, or `sessions_stop` to stop the entire session.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "services": { "type": "string", "description": SERVICES_ARG },
                "frontends": { "type": "array", "items": { "type": "string" }, "description": "Frontends, by name." }
            }
        },
        "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
    })]
}

/// What a tool's `services` argument is.
pub(super) const SERVICES_ARG: &str = "A service-set expression selecting services, as \
    `encore run` takes: \"users | billing\", \"lang(go)\", \"frontend::\" (a service and what \
    it calls), \"all()\", or an alias from the app's settings.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_reads_a_list_or_one_string_of_names() {
        let args = |value: Value| json!({ "frontends": value }).as_object().unwrap().clone();
        assert_eq!(
            names(&args(json!(["web", " admin "])), "frontends").unwrap(),
            ["web", "admin"]
        );
        assert_eq!(
            names(&args(json!("web, admin")), "frontends").unwrap(),
            ["web", "admin"]
        );
        assert!(names(&args(Value::Null), "frontends").unwrap().is_empty());
        assert!(names(&Map::new(), "frontends").unwrap().is_empty());
        assert!(names(&args(json!([1])), "frontends").is_err());
        assert!(names(&args(json!(1)), "frontends").is_err());
    }
}
