//! `encore policy`: the app's policies, and what they make of it. Every
//! subcommand is a client of the daemon's `Policies` service, which reads the
//! app's parse without serving it.

use std::io::IsTerminal;

use clap::Subcommand;
use console::style;
use encore_daemon_api as v3;
use v3::__buffa::oneof::eval_policy_response::Result as EvalResult;

use crate::{daemon_api, find_app_root, print_table, runtime, said, workspace};

#[derive(Subcommand)]
pub enum PolicyCommands {
    /// Check the app against its policies
    ///
    /// Prints any unreadable policies and any policy violations in the app.
    /// Exits non-zero if any finding blocks deployment (an unreadable policy
    /// or a "deny" policy violation). "warn" findings are printed without
    /// failing the command.
    Check {
        /// Print the report as JSON
        #[arg(long)]
        json: bool,
    },
    /// List the app's policies
    ///
    /// Lists each valid policy declared by the app, where it is defined,
    /// and how many subjects violate it.
    #[command(alias = "ls")]
    List {
        /// Print the list as JSON
        #[arg(long)]
        json: bool,
    },
    /// Evaluate a CEL expression against the app
    ///
    /// Type-checks and evaluates a single CEL expression for a subject and
    /// prints the result. Useful for testing expressions or debugging policy
    /// violations.
    ///
    ///   encore policy eval 'self.access' --subject 'resource_link:reports->postgres_database:ledger'
    #[command(verbatim_doc_comment)]
    Eval {
        /// CEL expression to evaluate (same syntax as a policy's `match` or `require`)
        expression: String,
        /// Subject bound to `self` (for example, "service:billing"); omit to access only `app` and `domain`
        #[arg(long)]
        subject: Option<String>,
        /// Domain ID bound to `domain` (defaults to the app root)
        #[arg(long, default_value = "")]
        domain: String,
        /// Print the result as JSON
        #[arg(long)]
        json: bool,
    },
}

pub fn run(cmd: PolicyCommands) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let policies = &api.policies;
        let ws = || workspace(&app_root, None);
        match cmd {
            PolicyCommands::Check { json } => {
                let checked = policies
                    .check(v3::CheckPoliciesRequest {
                        workspace: ws(),
                        ..Default::default()
                    })
                    .await
                    .map_err(said)?
                    .into_owned();
                let report = checked.report.as_option().cloned().unwrap_or_default();
                let blocking = report.findings.iter().filter(|f| f.blocking).count();
                if json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    print_report(&report);
                }
                if blocking > 0 {
                    std::process::exit(1);
                }
                Ok(())
            }
            PolicyCommands::List { json } => {
                let listed = policies
                    .list(v3::ListPoliciesRequest {
                        workspace: ws(),
                        ..Default::default()
                    })
                    .await
                    .map_err(said)?
                    .into_owned();
                if json {
                    println!("{}", serde_json::to_string_pretty(&listed)?);
                    return Ok(());
                }
                if listed.policies.is_empty() {
                    println!("the app declares no policies");
                    return Ok(());
                }
                let rows = listed
                    .policies
                    .iter()
                    .map(|p| {
                        vec![
                            p.name.clone(),
                            if p.domain.is_empty() {
                                "(app)".to_string()
                            } else {
                                p.domain.clone()
                            },
                            p.effect.clone(),
                            p.subjects.join(", "),
                            match p.violations {
                                0 => "passes".to_string(),
                                1 => "1 violation".to_string(),
                                n => format!("{n} violations"),
                            },
                            format!("{}:{}", p.file, p.line),
                        ]
                    })
                    .collect();
                print_table(
                    &[
                        "POLICY", "DOMAIN", "EFFECT", "SUBJECTS", "STATUS", "DECLARED",
                    ],
                    rows,
                );
                Ok(())
            }
            PolicyCommands::Eval {
                expression,
                subject,
                domain,
                json,
            } => {
                let evaluated = policies
                    .eval(v3::EvalPolicyRequest {
                        workspace: ws(),
                        expression,
                        subject,
                        domain,
                        ..Default::default()
                    })
                    .await
                    .map_err(said)?
                    .into_owned();
                if json {
                    println!("{}", serde_json::to_string_pretty(&evaluated)?);
                    if matches!(evaluated.result, Some(EvalResult::Error(_))) {
                        std::process::exit(1);
                    }
                    return Ok(());
                }
                match evaluated.result {
                    Some(EvalResult::Value(value)) => {
                        // Pretty-printed, when it is JSON with structure.
                        let shown = serde_json::from_str::<serde_json::Value>(&value)
                            .ok()
                            .filter(|v| v.is_object() || v.is_array())
                            .and_then(|v| serde_json::to_string_pretty(&v).ok())
                            .unwrap_or(value);
                        println!("{shown}");
                        eprintln!("{}", style(format!("({})", evaluated.r#type)).dim());
                        Ok(())
                    }
                    Some(EvalResult::Error(error)) => {
                        eprintln!("{} {error}", style("error:").red().bold());
                        std::process::exit(1);
                    }
                    None => Ok(()),
                }
            }
        }
    })
}

/// Prints a policy report: each finding, rendered with its source, then a
/// summary.
fn print_report(report: &v3::PolicyReport) {
    let color = std::io::stdout().is_terminal();
    for finding in &report.findings {
        let text = if color {
            &finding.rendered
        } else {
            &finding.plain
        };
        println!("{}", text.trim_end());
        println!();
    }
    println!("{}", summary(report));
}

/// One line saying what a policy report found.
pub fn summary(report: &v3::PolicyReport) -> String {
    let blocking = report.findings.iter().filter(|f| f.blocking).count();
    match (report.findings.len(), report.policies) {
        (0, 0) => "the app declares no policies".to_string(),
        (0, 1) => "the app's policy holds".to_string(),
        (0, n) => format!("all {n} of the app's policies hold"),
        (found, _) => format!(
            "{found} policy {}, {blocking} blocking",
            if found == 1 { "finding" } else { "findings" }
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(blocking: bool) -> v3::PolicyFinding {
        v3::PolicyFinding {
            blocking,
            ..Default::default()
        }
    }

    #[test]
    fn summarizes_a_report() {
        let report = |findings: Vec<v3::PolicyFinding>, policies| v3::PolicyReport {
            findings,
            policies,
            ..Default::default()
        };
        assert_eq!(summary(&report(vec![], 0)), "the app declares no policies");
        assert_eq!(
            summary(&report(vec![], 3)),
            "all 3 of the app's policies hold"
        );
        assert_eq!(
            summary(&report(vec![finding(true), finding(false)], 2)),
            "2 policy findings, 1 blocking"
        );
    }
}
