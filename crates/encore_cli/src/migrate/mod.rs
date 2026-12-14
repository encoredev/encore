//! `encore migrate`: moving an existing backend onto the Encore Cloud SDK, or
//! upgrading an Encore v1 app to v2, with a coding agent doing the work in
//! the daemon (`daemon/migrate`, see its DESIGN.md). The migration is followed
//! and driven from the dev dashboard: `encore migrate` opens it there. The
//! checkout has to be an Encore app first: a v2 app (`encore app init`),
//! which is what the dashboard shows it under, or a v1 app.
//!
//! The subcommands are for scripts: how it stands, answering a question,
//! pausing and going on, without the dashboard.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail};
use clap::{Args, Subcommand};
use console::style;
use encore_daemon_api as v3;

use crate::daemon::migrate::record::{
    CheckWhy, Question, Record, ResourceStatus, Stage, is_v1, v1_answered,
};
use crate::{daemon_api, runtime, said, workspace};

#[derive(Args)]
pub struct MigrateArgs {
    #[command(subcommand)]
    command: Option<MigrateCommands>,
}

#[derive(Subcommand)]
enum MigrateCommands {
    /// Show migration progress
    ///
    /// Prints the current migration status in plain text, suitable for scripts and CI.
    Status {
        /// Output the migration record as JSON
        #[arg(long)]
        json: bool,
    },
    /// Answer a migration question
    ///
    /// Answer an open question from the CLI using an option number, label, or
    /// freeform text.
    Answer {
        /// Question ID, as shown by `encore migrate status`
        question: String,
        /// Option number or label (for example `1` or `Keep it`), or a custom answer
        #[arg(required = true, num_args = 1..)]
        answer: Vec<String>,
    },
    /// Pause the migration
    ///
    /// Stops active agents after canceling the current turn. Run
    /// `encore migrate resume` or use the dev dashboard to continue.
    Pause,
    /// Resume a paused migration
    Resume,
    /// Mark the migration complete
    ///
    /// Keeps unmigrated services as they are. Only allowed between phases;
    /// starting another phase resumes the migration.
    Complete,
}

pub fn run(args: MigrateArgs) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    // An Encore app, or nothing to show the migration under.
    let cwd = std::env::current_dir()?;
    let root = app_root(&cwd)?;
    runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let ws = || workspace(&root, None);
        match args.command {
            None => open(&api, &root).await,
            Some(MigrateCommands::Status { json }) => status(&api, &root, json).await,
            Some(MigrateCommands::Answer { question, answer }) => {
                answer_now(&api, &root, &question, &answer.join(" ")).await
            }
            Some(MigrateCommands::Pause) => {
                api.migrations
                    .pause(v3::PauseMigrationRequest {
                        workspace: ws(),
                        ..Default::default()
                    })
                    .await
                    .map_err(said)?;
                println!(
                    "Paused. Run `encore migrate resume` or use the dev dashboard to continue."
                );
                Ok(())
            }
            Some(MigrateCommands::Resume) => {
                api.migrations
                    .resume(v3::ResumeMigrationRequest {
                        workspace: ws(),
                        ..Default::default()
                    })
                    .await
                    .map_err(said)?;
                println!("Resumed. Run `encore migrate` to view progress in the dev dashboard.");
                Ok(())
            }
            Some(MigrateCommands::Complete) => {
                let got = api
                    .migrations
                    .complete(v3::CompleteMigrationRequest {
                        workspace: ws(),
                        ..Default::default()
                    })
                    .await
                    .map_err(said)?
                    .into_owned();
                let left = record_of(&got).not_moved().join(", ");
                match left.is_empty() {
                    true => println!("The migration is complete."),
                    false => println!("The migration is complete. Services not migrated: {left}."),
                }
                Ok(())
            }
        }
    })
}

/// The app around `start`: an Encore v2 app's root, or an Encore v1 app's
/// (its `encore.app`, beside a `go.mod` or `package.json` requiring Encore
/// v1's SDK), which the migration upgrades.
fn app_root(start: &Path) -> anyhow::Result<PathBuf> {
    use encore_lib::paths::RootError;
    match encore_lib::paths::find_app_root(start) {
        Ok((root, _)) => Ok(root),
        Err(RootError::LegacyManifest { path, beside }) => match Path::new(&path).parent() {
            Some(root) if crate::v1::is_v1_upgrade_root(root) => Ok(root.to_path_buf()),
            _ => Err(RootError::LegacyManifest { path, beside }.into()),
        },
        Err(err) => Err(err.into()),
    }
}

/// Opens the dashboard on the migration, having handed the daemon this
/// shell's environment for the agent to start in.
async fn open(api: &crate::daemon::api::Client, root: &Path) -> anyhow::Result<()> {
    let opened = api
        .migrations
        .open(v3::OpenMigrationRequest {
            workspace: workspace(root, None),
            environ: std::env::vars().map(|(k, v)| format!("{k}={v}")).collect(),
            ..Default::default()
        })
        .await
        .map_err(said)?
        .into_owned();
    let url = opened.dashboard_url;
    if url.is_empty() {
        bail!("the Encore daemon is not serving a dev dashboard");
    }
    let link = style(&url).underlined().to_string();
    let v1 = crate::v1::encore_v1_sdks(root) != (false, false);
    let shown = crate::browser::open(&url);
    println!("{}", opened_text(opened.started, shown, v1, &link));
    Ok(())
}

/// What `encore migrate` says once it has opened the dashboard (`shown`) or
/// not, for a migration `started` or not, of an Encore v1 app (`v1`) or not.
fn opened_text(started: bool, shown: bool, v1: bool, link: &str) -> String {
    match (started, shown, v1) {
        (true, true, _) => format!("Opened your migration in the dev dashboard: {link}"),
        (true, false, _) => format!("Your migration is open in the dev dashboard. Open {link}"),
        (false, true, true) => {
            format!("Opened the upgrade to Encore v2 in the dev dashboard: {link}")
        }
        (false, false, true) => {
            format!("Start upgrading this app to Encore v2 in the dev dashboard. Open {link}")
        }
        (false, true, false) => {
            format!("Opened the Encore Cloud SDK migration in the dev dashboard: {link}")
        }
        (false, false, false) => {
            format!(
                "Start migrating this app to the Encore Cloud SDK in the dev dashboard. Open {link}"
            )
        }
    }
}

fn record_of(m: &v3::Migration) -> Record {
    serde_json::from_str(&m.record_json).unwrap_or_default()
}

fn app_name(root: &Path) -> String {
    root.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "app".to_string())
}

fn dim(s: &str) -> String {
    style(s).dim().to_string()
}

/// The questions and permission requests open, with how to answer each.
fn waiting_on_you(record: &Record, permissions: &[v3::MigrationPermission]) -> String {
    let mut out = String::new();
    for q in record.questions.iter().filter(|q| q.open()) {
        let about = q
            .info
            .service
            .as_deref()
            .map(|s| format!(" ({s})"))
            .unwrap_or_default();
        out.push_str(&format!("? {}{about}  [{}]\n", q.info.title, q.info.id));
        for (i, c) in q.info.options.iter().enumerate() {
            let suggested = if c.suggested { "  (suggested)" } else { "" };
            out.push_str(&format!("    {}. {}{suggested}\n", i + 1, c.label));
        }
        out.push_str(&format!(
            "  answer with: encore migrate answer {} <number | text>\n",
            q.info.id
        ));
    }
    if !permissions.is_empty() {
        out.push_str(&format!(
            "! {} permission {} waiting: respond in `encore migrate` or the dev dashboard\n",
            permissions.len(),
            if permissions.len() == 1 {
                "request is"
            } else {
                "requests are"
            }
        ));
    }
    out
}

// ---- without attaching ---------------------------------------------------------

async fn status(api: &crate::daemon::api::Client, root: &Path, json: bool) -> anyhow::Result<()> {
    let got = api
        .migrations
        .get(v3::GetMigrationRequest {
            workspace: workspace(root, None),
            ..Default::default()
        })
        .await
        .map_err(said)?
        .into_owned();
    let record = record_of(&got);
    let state = got.state.as_option().cloned().unwrap_or_default();
    if json {
        let out = serde_json::json!({
            "app_root": got.app_root,
            "started": got.started,
            "state": state.state,
            "session": state.session,
            "sessions": state.sessions,
            "doing": state.doing,
            "error": state.error,
            "dashboard_url": got.dashboard_url,
            "permissions_waiting": got.permissions.len(),
            "record": record,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    if !got.started {
        println!(
            "No migration has been started in {}. Run `encore migrate` to start one.",
            root.display()
        );
        return Ok(());
    }
    println!(
        "{}",
        status_header(
            &app_name(root),
            &record,
            &state.state,
            &state.doing,
            &state.sessions
        )
    );
    if !state.error.is_empty() {
        println!("error: {}", state.error);
    }
    if let Some(l) = stopped_line(&record, &state.state) {
        println!("{l}");
    }
    println!();
    for l in services_table(&record) {
        println!("{}", console::strip_ansi_codes(&l));
    }
    let waiting = waiting_on_you(&record, &got.permissions);
    if !waiting.is_empty() {
        println!();
        print!("{waiting}");
    }
    Ok(())
}

/// What to do about a v1 upgrade that is stopped before it is done.
fn stopped_line(record: &Record, state: &str) -> Option<&'static str> {
    (state == "stopped" && is_v1(record) && !record.finished())
        .then_some("Run `encore migrate resume` to continue.")
}

/// The status line: the app, and what its migration is doing.
fn status_header(
    app: &str,
    record: &Record,
    state: &str,
    doing: &str,
    sessions: &[String],
) -> String {
    let v1 = is_v1(record);
    let what = match state {
        "working" if !doing.is_empty() && v1 => doing.to_string(),
        "working" if !doing.is_empty() => format!("{doing} the phase"),
        "working" if !sessions.is_empty() => {
            format!("working on {}", sessions.join(", "))
        }
        "waiting" => match (record.current_phase(), record.next_phase()) {
            (None, Some(_)) if !record.finished() => {
                "waiting for you to start the next phase".to_string()
            }
            _ => "waiting for input".to_string(),
        },
        other => other.to_string(),
    };
    match v1 {
        true if state == "done" => format!("{app}: done"),
        true => format!("{app}: migrating, {what}"),
        false => format!("{app} · migrating to the Encore Cloud SDK · {what}"),
    }
}

async fn answer_now(
    api: &crate::daemon::api::Client,
    root: &Path,
    id: &str,
    answer: &str,
) -> anyhow::Result<()> {
    let got = api
        .migrations
        .get(v3::GetMigrationRequest {
            workspace: workspace(root, None),
            ..Default::default()
        })
        .await
        .map_err(said)?
        .into_owned();
    let record = record_of(&got);
    let q = record.question(id).ok_or_else(|| {
        anyhow!(
            "no question found with ID {id:?}; run `encore migrate status` to list open questions"
        )
    })?;
    let (option, text) = match pick(q, answer) {
        Some(option) => (option, String::new()),
        None => (String::new(), answer.to_string()),
    };
    api.migrations
        .answer(v3::AnswerMigrationRequest {
            workspace: workspace(root, None),
            question: id.to_string(),
            option: option.clone(),
            text: text.clone(),
            from: "terminal".to_string(),
            ..Default::default()
        })
        .await
        .map_err(said)?;
    let chosen = q
        .info
        .options
        .iter()
        .find(|c| c.id == option)
        .map(|c| c.label.clone());
    println!(
        "Answered “{}”: {}",
        q.info.title,
        chosen.unwrap_or(format!("“{text}”"))
    );
    Ok(())
}

/// The option `answer` names: by its id, its number, or its label.
fn pick(q: &Question, answer: &str) -> Option<String> {
    let answer = answer.trim();
    let options = &q.info.options;
    if let Some(c) = options.iter().find(|c| c.id == answer) {
        return Some(c.id.clone());
    }
    if let Ok(n) = answer.parse::<usize>() {
        return options.get(n.checked_sub(1)?).map(|c| c.id.clone());
    }
    options
        .iter()
        .find(|c| c.label.eq_ignore_ascii_case(answer))
        .map(|c| c.id.clone())
}

/// The services as the third terminal screen has them: whether each runs on
/// `encore run`, how much of its infra is swapped, its last verify, and what
/// is happening to it.
fn services_table(record: &Record) -> Vec<String> {
    let v1 = is_v1(record);
    let mut names: Vec<String> = record
        .plan
        .as_ref()
        .map(|p| p.services().cloned().collect())
        .unwrap_or_default();
    let later: Vec<String> = record
        .plan
        .as_ref()
        .map(|p| p.later.clone())
        .unwrap_or_default();
    names.extend(later.iter().cloned());
    let mut rows = Vec::new();
    for name in &names {
        let Some(s) = record.services.get(name) else {
            continue;
        };
        let resources: Vec<_> = record.resources_of(name).collect();
        let swapped = resources
            .iter()
            .filter(|r| {
                matches!(
                    r.status,
                    ResourceStatus::Swapped | ResourceStatus::Kept | ResourceStatus::Skipped
                )
            })
            .count();
        let baseline = record.baseline(name);
        let run = match baseline {
            Some(c) if c.info.starts.ok => format!(
                "{} {}",
                style("✓").green(),
                s.info
                    .port
                    .map(|p| format!(":{p}"))
                    .unwrap_or_else(|| "starts".into())
            ),
            Some(_) => format!("{} won't start", style("✗").red()),
            None => dim("–"),
        };
        let verify = record
            .checks
            .iter()
            .rev()
            .find(|c| c.info.service == *name && c.info.why == CheckWhy::Verify)
            .map(|c| match c.info.passed {
                true => format!("{} passes", style("✓").green()),
                false => format!("{} fails", style("✗").red()),
            })
            .unwrap_or_else(|| dim("–"));
        let open = record
            .questions
            .iter()
            .find(|q| q.open() && q.info.service.as_deref() == Some(name.as_str()));
        let phase = match record.phase_of(name) {
            Some((i, _)) => format!("{}", i + 1),
            None => dim("–"),
        };
        let now = if later.contains(name) {
            dim("later")
        } else if let Some(q) = open {
            format!(
                "{}",
                style(format!("▲ waiting for input: {}", q.info.title)).yellow()
            )
        } else if !record.moving(name) {
            dim("waiting for its phase")
        } else {
            match (s.stage, s.merged) {
                (Stage::Done, true) => "merged".to_string(),
                (Stage::Done, false) => "done in worktree".to_string(),
                (Stage::Found, _) => "starting".to_string(),
                (stage, _) => stage.name().to_string(),
            }
        };
        let infra = match resources.len() {
            0 => dim("none"),
            n => format!("{swapped} of {n}"),
        };
        if v1 {
            let baseline = match record.v1_baseline(name) {
                Some(b) if b.detail.is_empty() => {
                    let n = b.smoke.iter().filter(|r| v1_answered(r.status)).count();
                    let tests = match b.tests {
                        Some(t) if t.ran > 0 => ", tests",
                        _ => "",
                    };
                    match (n, tests) {
                        (0, "") => dim("none"),
                        (0, _) => "tests".to_string(),
                        _ => format!("{n} request{}{tests}", if n == 1 { "" } else { "s" }),
                    }
                }
                _ => dim("none"),
            };
            let check = record
                .checks
                .iter()
                .rev()
                .find(|c| {
                    c.info.service == *name
                        && matches!(c.info.why, CheckWhy::Parses | CheckWhy::Phase(_))
                })
                .map(|c| match c.info.passed {
                    true => format!("{}", style("passed").green()),
                    false => format!("{}", style("failed").red()),
                })
                .unwrap_or_else(|| dim("–"));
            rows.push(vec![name.clone(), phase, baseline, check, now]);
            continue;
        }
        rows.push(vec![name.clone(), phase, run, infra, verify, now]);
    }
    let headers: &[&str] = match v1 {
        true => &["SERVICE", "PHASE", "BASELINE", "CHECK", "NOW"],
        false => &["SERVICE", "PHASE", "RUN", "INFRA", "VERIFY", "NOW"],
    };
    let mut widths: Vec<usize> = headers.iter().map(|h| h.len()).collect();
    for r in &rows {
        for (i, c) in r.iter().enumerate() {
            widths[i] = widths[i].max(console::measure_text_width(c));
        }
    }
    let line = |cells: Vec<String>| {
        let mut out = String::new();
        for (i, c) in cells.iter().enumerate() {
            out.push_str(c);
            if i + 1 < cells.len() {
                out.push_str(&" ".repeat(widths[i] - console::measure_text_width(c) + 3));
            }
        }
        out
    };
    let mut out = vec![dim(&line(headers.iter().map(|h| h.to_string()).collect()))];
    out.extend(rows.into_iter().map(line));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::migrate::record::{Blocks, Choice, QuestionInfo, QuestionKind};

    #[test]
    fn an_encore_v1_app_is_offered_the_upgrade_to_v2() {
        let text = opened_text(false, true, true, "u");
        assert!(text.contains("upgrade to Encore v2"), "{text}");
        let text = opened_text(false, false, true, "u");
        assert!(text.contains("upgrading this app to Encore v2"), "{text}");
        assert!(opened_text(false, true, false, "u").contains("Encore Cloud SDK"));
    }

    #[test]
    fn an_encore_v1_app_is_an_app_to_migrate() {
        let dir = tempfile::tempdir().unwrap();
        let root = encore_lib::paths::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("users")).unwrap();
        assert!(app_root(&root.join("users")).is_err());
        std::fs::write(root.join("encore.app"), "{}").unwrap();
        let err = app_root(&root.join("users")).unwrap_err().to_string();
        assert!(err.contains("encore.app.json"), "{err}");
        std::fs::write(
            root.join("go.mod"),
            "module shop\n\nrequire encore.dev v1.46.1\n",
        )
        .unwrap();
        assert_eq!(app_root(&root.join("users")).unwrap(), root);
        std::fs::remove_file(root.join("encore.app")).unwrap();
        std::fs::write(root.join("encore.app.json"), "{}").unwrap();
        assert_eq!(app_root(&root.join("users")).unwrap(), root);
    }

    #[test]
    fn a_started_v1_upgrade_is_resumed_once_the_sdk_is_gone_from_the_deps() {
        use crate::daemon::migrate::record::{Event, Journal, Line};
        let dir = tempfile::tempdir().unwrap();
        let root = encore_lib::paths::canonicalize(dir.path()).unwrap();
        std::fs::write(root.join("encore.app"), "{}").unwrap();
        std::fs::write(root.join("go.mod"), "module shop\n").unwrap();
        let err = app_root(&root).unwrap_err().to_string();
        assert!(err.contains("encore.app.json"), "{err}");
        let started = |target: &str| Line {
            at: 1,
            event: Event::MigrationStarted {
                target: target.into(),
                lang: None,
                playbook: 1,
                agent: "claude-acp".into(),
            },
        };
        Journal::at(&root).append(&[started("infra-sdk")]).unwrap();
        assert!(app_root(&root).is_err());
        std::fs::remove_dir_all(root.join(".encore")).unwrap();
        Journal::at(&root).append(&[started("v1-upgrade")]).unwrap();
        assert_eq!(app_root(&root).unwrap(), root);
    }

    #[test]
    fn a_finished_v1_upgrade_says_done() {
        let r = record_json("v1-upgrade");
        assert_eq!(status_header("shop", &r, "done", "", &[]), "shop: done");
        assert_eq!(
            status_header("shop", &r, "paused", "", &[]),
            "shop: migrating, paused"
        );
    }

    #[test]
    fn an_answer_names_an_option_by_id_number_or_label_else_is_words() {
        let q = Question {
            info: QuestionInfo {
                id: "q-1".into(),
                kind: QuestionKind::Agent,
                session: "orders".into(),
                service: None,
                resource: None,
                title: "Keep the Procfile?".into(),
                body: String::new(),
                options: vec![
                    Choice {
                        id: "keep".into(),
                        label: "Keep it".into(),
                        detail: String::new(),
                        suggested: true,
                    },
                    Choice {
                        id: "remove".into(),
                        label: "Remove it".into(),
                        detail: String::new(),
                        suggested: false,
                    },
                ],
                blocks: Blocks::Service,
                irreversible: false,
                replaces: None,
            },
            asked_at: 0,
            answer: None,
            answered_at: None,
            replaced_by: None,
        };
        assert_eq!(pick(&q, "remove").as_deref(), Some("remove"));
        assert_eq!(pick(&q, "2").as_deref(), Some("remove"));
        assert_eq!(pick(&q, "keep IT").as_deref(), Some("keep"));
        assert_eq!(pick(&q, "3"), None);
        assert_eq!(pick(&q, "only on staging"), None);
    }

    fn record_json(target: &str) -> Record {
        serde_json::from_value(serde_json::json!({
            "target": target,
            "started_at": 1,
            "plan": {"phases": [{"id": "ph-1", "services": ["slack", "users"], "why": ""}]},
            "services": {
                "slack": {"name": "slack", "root": "slack", "language": "go", "stage": "found", "smoke": []},
                "users": {"name": "users", "root": "users", "language": "go", "stage": "found", "smoke": []},
            },
            "v1_baselines": {
                "slack": {"smoke": [
                    {"path": "/a", "status": 200}, {"path": "/b", "status": 200}
                ], "tests": {"passed": true, "ran": 3}},
                "users": {"smoke": [
                    {"path": "/c", "status": 200}, {"path": "/d", "status": 0},
                    {"path": "/e", "status": 503}
                ], "tests": null},
            },
            "checks": [{
                "id": "c1", "service": "slack", "why": "parses",
                "starts": {"ok": true},
                "smoke": {"passed": 0, "total": 0},
                "passed": true, "at": 2,
            }],
        }))
        .unwrap()
    }

    fn plain(lines: Vec<String>) -> Vec<String> {
        lines
            .iter()
            .map(|l| console::strip_ansi_codes(l).to_string())
            .collect()
    }

    #[test]
    fn v1_status_header() {
        let r = record_json("v1-upgrade");
        let header = status_header("shop", &r, "working", "running the app on Encore v1", &[]);
        assert_eq!(header, "shop: migrating, running the app on Encore v1");
    }

    #[test]
    fn v1_status_columns() {
        let table = plain(services_table(&record_json("v1-upgrade")));
        let cells: Vec<Vec<&str>> = table
            .iter()
            .map(|l| {
                l.split("   ")
                    .map(str::trim)
                    .filter(|c| !c.is_empty())
                    .collect()
            })
            .collect();
        assert_eq!(cells[0], ["SERVICE", "PHASE", "BASELINE", "CHECK", "NOW"]);
        assert_eq!(cells[1][2], "2 requests, tests");
        assert_eq!(cells[1][3], "passed");
        assert_eq!(cells[2][2], "1 request");
        assert_eq!(cells[2][3], "–");
    }

    #[test]
    fn v1_status_shows_no_baseline_when_the_app_did_not_start() {
        let mut r = record_json("v1-upgrade");
        for b in r.v1_baselines.values_mut() {
            b.detail = "exit status 1".into();
            for s in &mut b.smoke {
                s.status = 0;
            }
        }
        let table = plain(services_table(&r));
        for row in &table[1..] {
            let cells: Vec<&str> = row
                .split("   ")
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .collect();
            assert_eq!(cells[2], "none", "{row}");
        }
    }

    #[test]
    fn stopped_status_says_why() {
        let r = record_json("v1-upgrade");
        assert_eq!(
            stopped_line(&r, "stopped"),
            Some("Run `encore migrate resume` to continue.")
        );
        assert_eq!(
            status_header("shop", &r, "stopped", "", &[]),
            "shop: migrating, stopped"
        );
        assert_eq!(stopped_line(&r, "waiting"), None);
        assert_eq!(stopped_line(&record_json("infra-sdk"), "stopped"), None);
    }

    #[test]
    fn infra_sdk_status_is_unchanged() {
        let r = record_json("infra-sdk");
        assert_eq!(
            status_header("shop", &r, "working", "merging", &[]),
            "shop · migrating to the Encore Cloud SDK · merging the phase"
        );
        assert_eq!(
            status_header("shop", &r, "done", "", &[]),
            "shop · migrating to the Encore Cloud SDK · done"
        );
        let table = plain(services_table(&r));
        assert_eq!(
            table[0].split_whitespace().collect::<Vec<_>>(),
            ["SERVICE", "PHASE", "RUN", "INFRA", "VERIFY", "NOW"]
        );
        assert_eq!(
            table[1].split_whitespace().collect::<Vec<_>>(),
            [
                "slack", "1", "–", "none", "–", "waiting", "for", "its", "phase"
            ]
        );
    }
}
