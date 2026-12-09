//! `encore env` — the app's environments on Encore Cloud.
//!
//! `list` shows each environment with its type, where it runs, what it is
//! doing and the URL it serves the app at: the names `--env` takes elsewhere,
//! for `encore logs`, `encore deploy` and `encore postgres`.

use std::path::Path;

use clap::{Args, Subcommand};
use console::Style;
use encore_lib::manifest::ManifestError;
use encore_lib::paths::RootError;
use encore_platform::env::{self as cloud_env, Listed};
use encore_platform::{AuthError, PlatformError};

use crate::located::Located;
use crate::report::{Hint, Out, Streams};
use crate::session::Session;

/// The `encore env` subcommands.
#[derive(Subcommand)]
pub enum EnvCommands {
    /// List environments.
    ///
    /// The app's environments on the Encore Platform, production first: each one's
    /// name, type, where it runs, what it is doing, and its primary, gateway and static frontend URLs.
    #[command(alias = "ls")]
    List(List),
}

/// The arguments `encore env list` takes.
#[derive(Debug, Default, Args)]
pub struct List {
    /// The app, defaulting to the one in this directory.
    #[arg(long, value_name = "SLUG")]
    pub app: Option<String>,

    /// Print the environments as JSON.
    #[arg(long)]
    pub json: bool,
}

/// Runs an `encore env` subcommand.
pub fn run(cmd: EnvCommands) -> anyhow::Result<()> {
    let cwd = std::env::current_dir()?;
    let result = match cmd {
        EnvCommands::List(args) => list(&cwd, &args),
    };
    match result {
        Ok(()) => Ok(()),
        Err(err) => crate::report::fail(&err),
    }
}

/// What went wrong listing environments.
#[derive(Debug, thiserror::Error)]
pub enum EnvError {
    #[error(transparent)]
    Root(#[from] RootError),

    #[error(transparent)]
    Manifest(#[from] ManifestError),

    #[error(transparent)]
    Auth(#[from] AuthError),

    #[error(transparent)]
    Platform(#[from] PlatformError),

    /// The directory is an Encore app, but not one on Encore Cloud, so it has
    /// no environments there.
    #[error("this app is not linked to the Encore Platform")]
    NotLinked,

    /// The platform's `app_not_found`: an `--app` typo, or an
    /// `encore.app.json` naming an app this account cannot see.
    #[error("no app named {app:?} on the Encore Platform")]
    NoSuchApp { app: String },

    /// Everything that is not this command's own failure — today only building
    /// the tokio runtime, which is `anyhow` all the way down.
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl Hint for EnvError {
    fn hint(&self) -> Option<&str> {
        match self {
            EnvError::NotLinked => Some(
                "run `encore platform link` to connect this app to the Encore Platform, or pass --app",
            ),
            EnvError::NoSuchApp { .. } => {
                Some("the Platform Dashboard lists the apps you can reach")
            }
            EnvError::Root(err) => err.hint(),
            EnvError::Auth(err) => err.hint(),
            EnvError::Platform(err) => err.hint(),
            EnvError::Manifest(_) | EnvError::Other(_) => None,
        }
    }
}

/// Where the environments come from. A trait so the command can be tested
/// without a platform.
trait Platform {
    fn envs(&self, app: &str) -> Result<Vec<Listed>, PlatformError>;
}

impl Platform for Session {
    fn envs(&self, app: &str) -> Result<Vec<Listed>, PlatformError> {
        self.runtime
            .block_on(cloud_env::list(&self.client, &self.token, app))
    }
}

/// Runs `encore env list`.
fn list(cwd: &Path, args: &List) -> Result<(), EnvError> {
    let app = match &args.app {
        Some(app) => app.clone(),
        None => Located::find::<EnvError>(cwd)?
            .app_id
            .ok_or(EnvError::NotLinked)?,
    };
    let cloud = Session::connect::<EnvError>()?;
    execute(&app, args, &cloud, &mut Streams::detect())
}

fn execute(
    app: &str,
    args: &List,
    platform: &dyn Platform,
    out: &mut dyn Out,
) -> Result<(), EnvError> {
    let envs = platform.envs(app).map_err(|err| match err.code() {
        Some("app_not_found") => EnvError::NoSuchApp {
            app: app.to_owned(),
        },
        _ => EnvError::Platform(err),
    })?;

    if args.json {
        let all: Vec<_> = envs
            .iter()
            .map(|env| {
                serde_json::json!({
                    "id": env.id,
                    "name": env.name,
                    "type": env.kind,
                    "cloud": env.cloud,
                    "state": env.state,
                    "url": url(env),
                    "static_frontends": env.static_frontends,
                    "gateway_urls": env.gateway_urls,
                })
            })
            .collect();
        out.line(&serde_json::Value::Array(all).to_string());
        return Ok(());
    }
    if envs.is_empty() {
        out.notice(&format!("{app} has no environments."));
        return Ok(());
    }

    let styled = out.styling().out;
    let header = Row {
        name: "NAME".into(),
        kind: "TYPE".into(),
        cloud: "CLOUD".into(),
        state: ("STATE".into(), Style::new()),
        url: "URL".into(),
    };
    let rows: Vec<Row> = envs.iter().map(Row::of).collect();
    let widths = Widths::of(std::iter::once(&header).chain(&rows));
    out.line(
        &Style::new()
            .dim()
            .force_styling(styled)
            .apply_to(header.render(&widths, false))
            .to_string(),
    );
    for (row, env) in rows.iter().zip(&envs) {
        out.line(&row.render(&widths, styled));
        show_routes(env, out);
    }
    Ok(())
}

pub(crate) fn show_routes(env: &Listed, out: &mut dyn Out) {
    for (name, url) in &env.gateway_urls {
        out.line(&format!("  gateway {name}  {url}"));
    }
    for frontend in &env.static_frontends {
        let url = if frontend.url.is_empty() {
            "pending"
        } else {
            &frontend.url
        };
        out.line(&format!("  frontend {}  {url}", frontend.name));
    }
}

/// One environment as the table shows it.
struct Row {
    name: String,
    kind: String,
    cloud: String,
    state: (String, Style),
    url: String,
}

impl Row {
    fn of(env: &Listed) -> Self {
        let or_dash = |s: &str| match s {
            "" => "-".to_owned(),
            s => s.to_owned(),
        };
        Row {
            name: env.name.clone(),
            kind: or_dash(&env.kind),
            cloud: or_dash(cloud_name(&env.cloud)),
            state: state(&env.state),
            url: or_dash(&url(env)),
        }
    }

    fn render(&self, widths: &Widths, styled: bool) -> String {
        // Padded before styling, so escapes do not count towards the width.
        let state = format!("{:<w$}", self.state.0, w = widths.state);
        let state = self.state.1.clone().force_styling(styled).apply_to(state);
        format!(
            "{:<name$}  {:<kind$}  {:<cloud$}  {state}  {}",
            self.name,
            self.kind,
            self.cloud,
            self.url,
            name = widths.name,
            kind = widths.kind,
            cloud = widths.cloud,
        )
        .trim_end()
        .to_owned()
    }
}

/// Where the environment serves the app, empty when it does not yet. The
/// platform sends the host alone, having stripped the `https://`.
fn url(env: &Listed) -> String {
    match env.route.as_str() {
        "" => String::new(),
        route if route.contains("://") => route.to_owned(),
        route => format!("https://{route}"),
    }
}

/// How the table names where an environment runs.
fn cloud_name(cloud: &str) -> &str {
    match cloud {
        cloud_env::ENCORE_CLOUD => "Encore Cloud",
        "gcp" => "GCP",
        "aws" => "AWS",
        "azure" => "Azure",
        other => other,
    }
}

/// What an environment is doing, in words, and how to colour it.
fn state(state: &str) -> (String, Style) {
    let words = match state {
        "" => "-".to_owned(),
        state => state.replace('_', " "),
    };
    let style = match state {
        "ready" => Style::new().green(),
        "deploy_failed" | "build_failed" => Style::new().red(),
        "deploying" | "building" => Style::new().yellow(),
        _ => Style::new().dim(),
    };
    (words, style)
}

/// The width of each column but the last.
struct Widths {
    name: usize,
    kind: usize,
    cloud: usize,
    state: usize,
}

impl Widths {
    fn of<'a>(rows: impl Iterator<Item = &'a Row>) -> Self {
        let mut widths = Widths {
            name: 0,
            kind: 0,
            cloud: 0,
            state: 0,
        };
        for row in rows {
            let len = |s: &str| s.chars().count();
            widths.name = widths.name.max(len(&row.name));
            widths.kind = widths.kind.max(len(&row.kind));
            widths.cloud = widths.cloud.max(len(&row.cloud));
            widths.state = widths.state.max(len(&row.state.0));
        }
        widths
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::Collected;

    struct Scripted(Result<Vec<Listed>, fn() -> PlatformError>);

    impl Platform for Scripted {
        fn envs(&self, _app: &str) -> Result<Vec<Listed>, PlatformError> {
            match &self.0 {
                Ok(envs) => Ok(envs.clone()),
                Err(make) => Err(make()),
            }
        }
    }

    fn env(name: &str, kind: &str, cloud: &str, state: &str, route: &str) -> Listed {
        Listed {
            id: format!("env_{name}"),
            name: name.into(),
            kind: kind.into(),
            cloud: cloud.into(),
            state: state.into(),
            route: route.into(),
            static_frontends: vec![],
            gateway_urls: Default::default(),
        }
    }

    fn envs() -> Vec<Listed> {
        vec![
            env(
                "production",
                "production",
                "gcp",
                "ready",
                "prod-shop.encr.app",
            ),
            env("pr-12", "ephemeral", "encore", "deploy_failed", ""),
        ]
    }

    #[test]
    fn lists_environments_as_a_table() {
        let mut out = Collected::default();
        execute("shop", &List::default(), &Scripted(Ok(envs())), &mut out).unwrap();
        assert_eq!(
            out.lines,
            [
                "NAME        TYPE        CLOUD         STATE          URL",
                "production  production  GCP           ready          https://prod-shop.encr.app",
                "pr-12       ephemeral   Encore Cloud  deploy failed  -",
            ]
        );
    }

    #[test]
    fn lists_each_frontend_with_its_actual_url() {
        let mut envs = envs();
        envs[0].static_frontends.push(cloud_env::StaticFrontend {
            name: "web".into(),
            url: "https://custom.example".into(),
        });
        let mut out = Collected::default();
        execute("shop", &List::default(), &Scripted(Ok(envs)), &mut out).unwrap();
        assert_eq!(out.lines[2], "  frontend web  https://custom.example");
    }

    #[test]
    fn prints_json_for_a_script() {
        let mut out = Collected::default();
        let args = List {
            json: true,
            ..List::default()
        };
        execute("shop", &args, &Scripted(Ok(envs())), &mut out).unwrap();
        let json: serde_json::Value = serde_json::from_str(&out.text()).unwrap();
        assert_eq!(
            json[1],
            serde_json::json!({
                "id": "env_pr-12",
                "name": "pr-12",
                "type": "ephemeral",
                "cloud": "encore",
                "state": "deploy_failed",
                "url": "",
                "static_frontends": [],
                "gateway_urls": {},
            })
        );
    }

    #[test]
    fn says_so_when_there_are_none() {
        let mut out = Collected::default();
        execute("shop", &List::default(), &Scripted(Ok(vec![])), &mut out).unwrap();
        assert!(out.lines.is_empty());
        assert_eq!(out.notices, ["shop has no environments."]);
    }

    #[test]
    fn names_an_app_the_platform_does_not_know() {
        fn not_found() -> PlatformError {
            PlatformError::Api(encore_platform::ApiError {
                status: 404,
                code: "app_not_found".into(),
                detailed_error: String::new(),
                detail: None,
            })
        }
        let err = execute(
            "nope",
            &List::default(),
            &Scripted(Err(not_found)),
            &mut Collected::default(),
        )
        .unwrap_err();
        assert!(matches!(err, EnvError::NoSuchApp { ref app } if app == "nope"));
    }
}
