//! Policies, as the app declares them: read and checked by `encore_policy`,
//! from the `policies` lists of its `encore.app.json` and its domains'
//! `encore.domain.json`.

use serde::Serialize;

/// A policy that was read and checked: one whose expressions can work.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, salsa::Update)]
pub struct Policy {
    pub name: String,
    /// The kinds of subject it applies to, as written: "resource_link".
    pub subjects: Vec<String>,
    /// Which of its subjects it applies to: all, without one.
    #[serde(rename = "match", skip_serializing_if = "Option::is_none")]
    pub matches: Option<String>,
    /// What each subject it applies to must make true.
    pub require: String,
    pub effect: PolicyEffect,
    /// What a subject that breaks it is told, placeholders and all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// The id of the domain whose encore.domain.json declares it, which it
    /// sees as `self`. `None` for the app's own, in encore.app.json.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
}

/// What happens when a subject breaks a policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, salsa::Update)]
#[serde(rename_all = "snake_case")]
pub enum PolicyEffect {
    Deny,
    Warn,
}

impl Policy {
    pub(crate) fn from_checked(policy: encore_policy::Policy, domain: Option<String>) -> Self {
        Policy {
            name: policy.name,
            subjects: policy
                .subjects
                .iter()
                .map(|s| s.name().to_string())
                .collect(),
            matches: policy.matches,
            require: policy.require,
            effect: match policy.effect {
                encore_policy::Effect::Deny => PolicyEffect::Deny,
                encore_policy::Effect::Warn => PolicyEffect::Warn,
            },
            message: policy.message,
            domain,
        }
    }
}

/// What the app's policies make of it: each policy that can't be read, and
/// each one something in the app breaks. Kept beside the parse, never in its
/// diagnostics: policies don't fail the parse.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, salsa::Update)]
pub struct PolicyReport {
    pub findings: Vec<PolicyFinding>,
    /// How many policies the app declares that can be read.
    pub policies: u32,
}

impl PolicyReport {
    /// The findings that stop a deploy: a policy that can't be read, or a
    /// `deny` policy broken.
    pub fn blocking(&self) -> impl Iterator<Item = &PolicyFinding> {
        self.findings.iter().filter(|f| f.blocking())
    }
}

/// One thing the app's policies found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct PolicyFinding {
    pub kind: PolicyFindingKind,
    /// The policy's name. `None` for a problem that is no one policy's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy: Option<String>,
    /// The id of the domain the policy belongs to: `None` for the app's own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    /// For a violation, the policy's effect.
    pub effect: PolicyEffect,
    /// What breaks the policy, as `encore policy eval --subject` takes it:
    /// `service:billing`. `None` for a policy that can't be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    pub message: String,
    /// Where it is: the use in code that decided it, else the subject's
    /// declaration; or what is wrong with the policy.
    #[serde(skip)]
    pub range: Option<super::SourceRange>,
    /// What to say at `range`: "reports writes ledger here".
    #[serde(skip)]
    pub label: Option<String>,
    /// Where the broken policy is declared.
    #[serde(skip)]
    pub policy_range: Option<super::SourceRange>,
    /// Why a subject breaks it: each field that decided it, with its value,
    /// and where in the code that comes from.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub related: Vec<PolicyRelated>,
}

/// One reason a subject breaks a policy, or where one comes from: a part of
/// the policy's expression and what it was, or the code or config that made
/// it so.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct PolicyRelated {
    /// What it says on its own: "`self.access` is WRITE", "reports writes
    /// ledger here".
    pub message: String,
    /// What it says under the code it underlines, if shorter: "WRITE".
    #[serde(skip)]
    pub label: Option<String>,
    #[serde(skip)]
    pub range: Option<super::SourceRange>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, salsa::Update)]
#[serde(rename_all = "snake_case")]
pub enum PolicyFindingKind {
    /// The policy can't be read: a bad field, or an expression that can't
    /// work.
    Invalid,
    /// A subject breaks the policy.
    Violation,
}

impl PolicyFinding {
    /// Whether it stops a deploy: a policy that can't be read, or a `deny`
    /// policy broken.
    pub fn blocking(&self) -> bool {
        self.kind == PolicyFindingKind::Invalid || self.effect == PolicyEffect::Deny
    }

    /// The finding as a diagnostic, to render with its source: an error if
    /// it is [`blocking`](Self::blocking), else a warning.
    pub fn diagnostic(&self) -> super::Diagnostic {
        let code = match self.kind {
            PolicyFindingKind::Invalid => super::ErrorCode::InvalidPolicy,
            PolicyFindingKind::Violation => super::ErrorCode::PolicyViolation,
        };
        let message = match (&self.kind, &self.policy) {
            (PolicyFindingKind::Violation, Some(policy)) => {
                format!("policy violation in `{policy}`: {}", self.message)
            }
            _ => self.message.clone(),
        };
        let mut diagnostic = if self.blocking() {
            super::Diagnostic::error(code, message, self.range)
        } else {
            super::Diagnostic::warning(code, message, self.range)
        };
        if let Some(label) = &self.label {
            diagnostic = diagnostic.with_label(label.clone());
        }
        let diagnostic = self.related.iter().fold(diagnostic, |d, related| {
            let text = related.label.as_ref().unwrap_or(&related.message);
            d.with_note(text.clone(), related.range, None)
        });
        // The policy, unless a note already shows a part of it.
        let shown = |at: super::SourceRange| {
            self.related.iter().any(|r| {
                r.range
                    .is_some_and(|r| r.file_id == at.file_id && r.lo >= at.lo && r.hi <= at.hi)
            })
        };
        match self.policy_range {
            Some(at) if self.kind == PolicyFindingKind::Violation && !shown(at) => {
                diagnostic.with_note("the policy is declared here", Some(at), None)
            }
            _ => diagnostic,
        }
    }
}
