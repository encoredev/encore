//! The policy tools: checking the app against its policies, listing them,
//! and trying an expression — through the API's `Policies` handlers, which
//! the CLI's `encore policy` calls too.
//!
//! Policies never stop an app from running: what they find is reported
//! beside the parse. So that an agent hears of it without asking, the tools
//! it calls as it works (`status`, `call`, `rebuild`, `metadata`, `test`)
//! end their answers with a warning while the app breaks a policy (see
//! [`Tools::policy_warning`]).

use std::path::Path;

use encore_daemon_api as v3;
use serde_json::{Map, Value, json};
use v3::__buffa::oneof::eval_policy_response::Result as EvalResult;

use super::{Tools, said, text};
use crate::daemon::api::workspace_at;
use crate::daemon::pb;

/// The most findings a warning names; the rest are counted.
const WARNING_FINDINGS: usize = 5;

impl Tools {
    fn policy_workspace(&self) -> Result<buffa::MessageField<v3::WorkspaceRef>, String> {
        Ok(workspace_at(Path::new(&self.app_root()?)))
    }

    pub(super) async fn policy_check(&self) -> Result<String, String> {
        let checked = self
            .api
            .policies_check(v3::CheckPoliciesRequest {
                workspace: self.policy_workspace()?,
                ..Default::default()
            })
            .await
            .map_err(said)?;
        let report = checked.report.as_option().cloned().unwrap_or_default();
        let mut out = format!("{}\n", crate::policy::summary(&report));
        for finding in &report.findings {
            out.push('\n');
            out.push_str(finding.plain.trim_end());
            out.push('\n');
        }
        if !report.findings.is_empty() {
            out.push_str(
                "\nBlocking findings (unreadable policies or violated \"deny\" policies) prevent \
                 deployment, though they never stop `encore run`. Use `policy_eval` to test an \
                 expression against a subject shown above.\n",
            );
        }
        Ok(out)
    }

    pub(super) async fn policy_list(&self) -> Result<String, String> {
        let listed = self
            .api
            .policies_list(v3::ListPoliciesRequest {
                workspace: self.policy_workspace()?,
                ..Default::default()
            })
            .await
            .map_err(said)?;
        if listed.policies.is_empty() {
            return Ok(
                "the app declares no policies (the `policies` lists of encore.app.json \
                       and the domains' encore.domain.json)\n"
                    .to_string(),
            );
        }
        let mut out = String::new();
        for p in &listed.policies {
            out.push_str(&format!(
                "{} ({}, {}) · subjects: {} · {} · {}:{}\n  require: {}\n",
                p.name,
                if p.domain.is_empty() {
                    "the app's"
                } else {
                    p.domain.as_str()
                },
                p.effect,
                p.subjects.join(", "),
                match p.violations {
                    0 => "holds".to_string(),
                    n => format!("{n} broken"),
                },
                p.file,
                p.line,
                p.require,
            ));
            if let Some(m) = &p.r#match {
                out.push_str(&format!("  match: {m}\n"));
            }
        }
        Ok(out)
    }

    pub(super) async fn policy_eval(&self, args: &Map<String, Value>) -> Result<String, String> {
        let expression = text(args, "expression")
            .ok_or("`expression` is required: a CEL expression, as a policy's `require`")?;
        let evaluated = self
            .api
            .policies_eval(v3::EvalPolicyRequest {
                workspace: self.policy_workspace()?,
                expression,
                subject: text(args, "subject"),
                domain: text(args, "domain").unwrap_or_default(),
                ..Default::default()
            })
            .await
            .map_err(said)?;
        match evaluated.result {
            Some(EvalResult::Value(value)) => Ok(format!("{value}\n({})\n", evaluated.r#type)),
            Some(EvalResult::Error(error)) => Err(error),
            None => Ok(String::new()),
        }
    }

    /// The warning a tool's answer ends with while the app, as its open
    /// session last took it, or else as its checkout's parse last found,
    /// breaks a policy: empty when it breaks none, or has not been parsed.
    pub(super) fn policy_warning(&self) -> String {
        let Ok(root) = self.app_root() else {
            return String::new();
        };
        let root = Path::new(&root);
        if let Some(workspace) = self.daemon.workspaces.get(root) {
            return policy_warning(workspace.state().policy_report.as_ref());
        }
        match self
            .daemon
            .workspaces
            .parse_if_any(root)
            .and_then(|p| p.current())
        {
            Some(revision) => policy_warning(Some(&revision.plain.policy)),
            None => String::new(),
        }
    }
}

/// A warning naming what a policy report found, for the end of a tool's
/// answer: empty when it found nothing.
pub(super) fn policy_warning(report: Option<&pb::RunPolicyReport>) -> String {
    let Some(report) = report.filter(|r| !r.findings.is_empty()) else {
        return String::new();
    };
    let blocking = report.findings.iter().filter(|f| f.blocking).count();
    let mut out = format!(
        "\nwarning: the app breaks its policies: {} {}, {blocking} blocking a deploy (the app \
         still runs; policy_check shows each with its source):\n",
        report.findings.len(),
        if report.findings.len() == 1 {
            "finding"
        } else {
            "findings"
        },
    );
    for f in report.findings.iter().take(WARNING_FINDINGS) {
        out.push_str(&format!("- {}\n", finding_line(f)));
    }
    if report.findings.len() > WARNING_FINDINGS {
        out.push_str(&format!(
            "- … and {} more\n",
            report.findings.len() - WARNING_FINDINGS
        ));
    }
    out
}

/// One finding on one line: its policy and effect, what breaks it, why, and
/// where.
fn finding_line(f: &pb::RunPolicyFinding) -> String {
    let invalid = f.kind == pb::run_policy_finding::Kind::Invalid as i32;
    let what = match (invalid, f.policy.as_str()) {
        (true, "") => "a policy that can't be read".to_string(),
        (true, name) => format!("policy {name} can't be read"),
        (false, name) => format!(
            "{name} ({}) on {}",
            if f.blocking { "deny" } else { "warn" },
            f.subject
        ),
    };
    let at = match (f.file.as_str(), f.line) {
        ("", _) => String::new(),
        (file, line) => format!(" [{file}:{line}]"),
    };
    format!("{what}: {}{at}", f.message)
}

/// What `status` says of the app's policies: `None` before a report.
pub(super) fn policy_json(report: Option<&pb::RunPolicyReport>) -> Option<Value> {
    let report = report?;
    let blocking = report.findings.iter().filter(|f| f.blocking).count();
    Some(json!({
        "policies": report.policies,
        "findings": report.findings.iter().map(|f| json!({
            "policy": f.policy,
            "domain": f.domain,
            "invalid": f.kind == pb::run_policy_finding::Kind::Invalid as i32,
            "blocking": f.blocking,
            "subject": f.subject,
            "message": f.message,
            "file": f.file,
            "line": f.line,
            // What `file`:`line` shows: the use or value that decided it.
            "label": f.label,
        })).collect::<Vec<_>>(),
        "blocking": blocking,
    }))
}

pub(super) fn tools() -> Vec<Value> {
    vec![
        json!({
            "name": "policy_check",
            "description": "Evaluate the app against its CEL policies (declared in `policies` within `encore.app.json` and `encore.domain.json`) and report any unreadable policies or violations with their source locations. Policy violations never block local runs, but blocking findings (unreadable policies or violated \"deny\" policies) prevent deployment.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "policy_list",
            "description": "List all readable policies in the app, including each policy's domain, effect, subjects, expressions, declaration location, and violation count.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "policy_eval",
            "description": "Evaluate a CEL policy expression for a subject and return its value as JSON. Useful for testing expressions before adding them to a policy or debugging a violation. Expressions can read `app`, `self` (the subject), and `domain`; write enum values by name (e.g. `Access.WRITE`, `Resource.Kind.POSTGRES_DATABASE`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "expression": { "type": "string", "description": "The CEL expression, e.g. \"self.access >= Access.WRITE\"." },
                    "subject": { "type": "string", "description": "The subject bound as `self`, as policy_check names it: \"service:billing\", \"resource:postgres_database:ledger\", \"resource_link:reports->postgres_database:ledger\". Left out: the expression reads only `app` and `domain`." },
                    "domain": { "type": "string", "description": "The domain bound as `domain`, by its id (\"billing/payments\"). Left out: the app's root, as for the app's own policies." }
                },
                "required": ["expression"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(policy: &str, blocking: bool) -> pb::RunPolicyFinding {
        pb::RunPolicyFinding {
            kind: pb::run_policy_finding::Kind::Violation as i32,
            blocking,
            policy: policy.into(),
            subject: "resource_link:reports->postgres_database:ledger".into(),
            message: "reports writes PCI data".into(),
            file: "reports/api.ts".into(),
            line: 6,
            label: "reports writes ledger here".into(),
            ..Default::default()
        }
    }

    #[test]
    fn warns_of_what_a_report_found() {
        assert_eq!(policy_warning(None), "");
        assert_eq!(policy_warning(Some(&pb::RunPolicyReport::default())), "");
        let report = pb::RunPolicyReport {
            findings: vec![finding("pci-writes", true), finding("kept-inside", false)],
            policies: 2,
        };
        let warning = policy_warning(Some(&report));
        assert!(
            warning.starts_with("\nwarning: the app breaks its policies: 2 findings, 1 blocking"),
            "{warning}"
        );
        assert!(warning.contains(
            "- pci-writes (deny) on resource_link:reports->postgres_database:ledger: reports \
             writes PCI data [reports/api.ts:6]"
        ));
        assert!(warning.contains("- kept-inside (warn) on"));

        let many = pb::RunPolicyReport {
            findings: (0..7).map(|i| finding(&format!("p{i}"), false)).collect(),
            policies: 7,
        };
        assert!(policy_warning(Some(&many)).contains("- … and 2 more"));
    }

    #[test]
    fn status_says_what_the_policies_found() {
        assert_eq!(policy_json(None), None);
        let report = pb::RunPolicyReport {
            findings: vec![finding("pci-writes", true)],
            policies: 3,
        };
        let json = policy_json(Some(&report)).unwrap();
        assert_eq!(json["policies"], 3);
        assert_eq!(json["blocking"], 1);
        assert_eq!(json["findings"][0]["policy"], "pci-writes");
        assert_eq!(json["findings"][0]["line"], 6);
        assert_eq!(json["findings"][0]["label"], "reports writes ledger here");
    }
}
