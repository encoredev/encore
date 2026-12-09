//! The bug report tools: an agent telling the Encore team about a bug in
//! Encore, or friction using it, and following its reports to their fixes.
//!
//! A report goes to the platform (see [`encore_platform::bug_reports`]) with
//! this CLI's version, OS and architecture, the MCP client's name, and the
//! app's id when it is linked to Encore Cloud. It is filed as the logged-in
//! user, or anonymously: nobody has to log in to report a bug. The platform
//! answers with the report's id, which the daemon keeps (see
//! [`bug_reports`](crate::daemon::bug_reports)) to follow the report by.
//! What the agent writes leaves the machine, which is why the tool's
//! description says at length what must not be in it.

use serde_json::{Map, Value, json};

use encore_platform::bug_reports::{self, Kind, Report};

use super::{Tools, text};
use crate::daemon::bug_reports::{self as reports_store, FRESH_FOR, Filing};

/// What the tools say when bug reports are turned off.
const TURNED_OFF: &str = "bug reports are turned off (`bug-reports.enabled = false` in Encore's \
    settings, the user's or this app's): don't report the problem to Encore; tell the user \
    about it instead";

/// The names of the bug report tools, which aren't served while bug reports
/// are turned off for this machine's user.
pub(super) const TOOL_NAMES: &[&str] = &["bug_report", "bug_reports"];

/// The longest each field may be, in characters, as the platform takes them.
const MAX_TITLE: usize = 200;
const MAX_DESCRIPTION: usize = 20_000;
const MAX_REPRODUCER: usize = 50_000;

impl Tools {
    /// Files a report with the Encore team, and keeps it to follow.
    pub(super) async fn bug_report(&self, args: &Map<String, Value>) -> Result<String, String> {
        let app_root = self
            .checkout
            .as_ref()
            .map(|c| std::path::Path::new(&c.root));
        let enabled = match app_root {
            Some(root) => reports_store::enabled_for_app(root),
            None => reports_store::enabled(None),
        };
        if !enabled {
            return Err(TURNED_OFF.to_string());
        }
        let report = self.report_of(args)?;
        let client = crate::session::client::<encore_platform::PlatformError>()
            .map_err(|err| format!("{err:#}"))?;
        let token = crate::session::optional_token(&client).await;
        let filed = bug_reports::file(&client, token.as_ref(), &report)
            .await
            .map_err(|err| format!("the report was not filed: {err}"))?;

        let version = crate::version::VERSION.as_str();
        let app_root = self
            .checkout
            .as_ref()
            .map(|c| c.root.as_str())
            .unwrap_or("");
        let kept = match self.api.bug_reports() {
            Some(reports) => reports
                .record(&filed, &report, app_root, version)
                .map_err(|err| err.to_string()),
            None => Err("daemon management database is unavailable".to_string()),
        };

        let who = if filed.authenticated {
            "as the Encore user this machine is logged in as"
        } else {
            "anonymously, since this machine is not logged in to Encore"
        };
        let mut out = format!(
            "Filed {} report {} with the Encore team, {who}, with Encore {version} on {}/{}{}.\n",
            filed.kind.as_str(),
            filed.id,
            std::env::consts::OS,
            std::env::consts::ARCH,
            match report.app_id.as_str() {
                "" => String::new(),
                app_id => format!(" and the app's id ({app_id})"),
            },
        );
        match kept {
            Ok(()) => out.push_str(
                "Encore follows it: `bug_reports` says where it stands, and `status` will \
                 say when it is fixed, and in which release. Carry on with your task, and \
                 mention the report's id to the user when you next report on your work.\n",
            ),
            Err(err) => out.push_str(&format!(
                "It could not be kept on this machine to follow ({err}). Carry on with your \
                 task, and mention the report's id to the user when you next report on your \
                 work.\n"
            )),
        }
        Ok(out)
    }

    /// The reports filed from this machine and where each stands, asking
    /// Encore Cloud first about those last asked about a while ago.
    pub(super) async fn bug_reports_list(&self) -> Result<String, String> {
        if !reports_store::enabled(None) {
            return Err(TURNED_OFF.to_string());
        }
        let reports = self
            .api
            .bug_reports()
            .ok_or("the daemon keeps no bug reports: its management database is unavailable")?;
        reports.refresh_quietly(FRESH_FOR).await;
        let listed = reports.list().map_err(|err| err.to_string())?;
        if listed.is_empty() {
            return Ok("no bug reports have been filed from this machine\n".to_string());
        }
        let mut out = String::from("The bug reports filed from this machine, newest first:\n");
        for report in &listed {
            out.push_str(&format!("- {}\n", report.summary()));
            for pr in &report.pull_requests {
                out.push_str(&format!("  {} ({})\n", pr.url, pr.title));
            }
        }
        out.push_str(&upgrade_hint(&listed));
        // Told as listed: a change since is still news for `status`.
        let told: Vec<Filing> = listed
            .iter()
            .filter(|r| r.newsworthy() && r.untold())
            .cloned()
            .collect();
        if let Err(err) = reports.mark_told(&told) {
            tracing::warn!("note the bug reports told of: {err}");
        }
        Ok(out)
    }

    /// The reports about the checkout (or about no app) that were fixed or
    /// closed since an agent was last told, for `status` to say: noted as
    /// told.
    pub(super) fn bug_report_news(&self) -> Option<Value> {
        let reports = self.api.bug_reports()?;
        let root = self.checkout.as_ref().map(|c| c.root.as_str())?;
        // Off for the user, nothing is told; off for this app, its own
        // reports aren't, but those about no app still are.
        if !reports_store::enabled(None) {
            return None;
        }
        let app_enabled = reports_store::enabled_for_app(std::path::Path::new(root));
        let news = match reports
            .take_news(|r| r.app_root.is_empty() || (app_enabled && r.app_root == root))
        {
            Ok(news) => news,
            Err(err) => {
                tracing::warn!("read the bug reports to tell of: {err}");
                return None;
            }
        };
        if news.is_empty() {
            return None;
        }
        let mut note = String::from("Tell the user. ");
        note.push_str(upgrade_hint(&news).trim());
        Some(json!({
            "changed": news.iter().map(Filing::summary).collect::<Vec<_>>(),
            "note": note.trim(),
        }))
    }

    /// The report `args` describe, checked as the platform would check it.
    fn report_of(&self, args: &Map<String, Value>) -> Result<Report, String> {
        let kind = match text(args, "kind").as_deref() {
            None | Some("bug") => Kind::Bug,
            Some("friction") => Kind::Friction,
            Some(other) => {
                return Err(format!(
                    "`kind` is {other:?}; use \"bug\" (Encore does something wrong) or \
                     \"friction\" (Encore makes something hard)"
                ));
            }
        };
        let title = text(args, "title")
            .map(|t| t.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|t| !t.is_empty())
            .ok_or("`title` is required: one line saying what is wrong")?;
        let description = text(args, "description")
            .filter(|d| !d.trim().is_empty())
            .ok_or(
                "`description` is required: what you did, what you expected, and what \
                 happened instead",
            )?;
        // Optional: some problems (a misleading doc, a missing feature)
        // have nothing to run.
        let reproducer = text(args, "reproducer")
            .filter(|r| !r.trim().is_empty())
            .unwrap_or_default();
        for (field, value, max) in [
            ("title", &title, MAX_TITLE),
            ("description", &description, MAX_DESCRIPTION),
            ("reproducer", &reproducer, MAX_REPRODUCER),
        ] {
            let len = value.chars().count();
            if len > max {
                return Err(format!(
                    "`{field}` is {len} characters long; at most {max} are taken. Shorten it."
                ));
            }
        }
        // The description asks for nothing private, but that is the agent's
        // word: what is plainly a credential is refused here, whatever it
        // was told. Not every secret looks like one; these always do.
        for (field, value) in [
            ("title", &title),
            ("description", &description),
            ("reproducer", &reproducer),
        ] {
            if let Some(kind) = credential_in(value) {
                return Err(format!(
                    "`{field}` contains what looks like {kind}. Nothing private may go in a \
                     bug report: remove it, or replace it with a placeholder such as \
                     `<redacted>`, and file it again."
                ));
            }
        }
        let client = self
            .client_info
            .as_ref()
            .map(|c| match c.version.as_str() {
                "" => c.name.clone(),
                version => format!("{} {version}", c.name),
            })
            .unwrap_or_default();
        // The app's id, when it is linked: which app it was is useful to
        // know, and the id is no secret to Encore.
        let app_id = self
            .checkout
            .as_ref()
            .and_then(|c| {
                encore_lib::manifest::AppManifest::load(std::path::Path::new(&c.root)).ok()
            })
            .map(|manifest| manifest.app_id)
            .unwrap_or_default();
        Ok(Report {
            kind,
            title,
            description,
            reproducer,
            app_id,
            client,
        })
    }
}

/// What kind of credential `text` plainly contains, if any: formats that are
/// only ever real secrets, not every secret there is. Placeholders and
/// variables (`<password>`, `$PASSWORD`, `user:password@`) are not refused.
fn credential_in(text: &str) -> Option<&'static str> {
    if text.contains("PRIVATE KEY-----") {
        return Some("a private key");
    }
    // A prefix, and how many token characters at least follow it.
    const TOKENS: &[(&str, usize, &str)] = &[
        ("AKIA", 16, "an AWS access key"),
        ("ASIA", 16, "an AWS access key"),
        ("ghp_", 36, "a GitHub token"),
        ("gho_", 36, "a GitHub token"),
        ("ghu_", 36, "a GitHub token"),
        ("ghs_", 36, "a GitHub token"),
        ("ghr_", 36, "a GitHub token"),
        ("github_pat_", 22, "a GitHub token"),
        ("xoxb-", 10, "a Slack token"),
        ("xoxp-", 10, "a Slack token"),
        ("xoxa-", 10, "a Slack token"),
        ("sk_live_", 16, "a Stripe key"),
        ("rk_live_", 16, "a Stripe key"),
        ("AIza", 35, "a Google API key"),
        ("lin_api_", 20, "a Linear API key"),
    ];
    for &(prefix, min, kind) in TOKENS {
        let mut rest = text;
        while let Some(at) = rest.find(prefix) {
            let after = &rest[at + prefix.len()..];
            let token = after
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .count();
            // A token is on its own: not the tail of a longer word.
            let starts_word = rest[..at]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric());
            if token >= min && starts_word {
                return Some(kind);
            }
            rest = after;
        }
    }
    if url_with_password(text) {
        return Some("a URL with a password in it");
    }
    None
}

/// Whether `text` has a URL whose user info carries a password that isn't a
/// placeholder: `postgres://app:hunter2hunter2@db`, not
/// `postgres://user:password@localhost` or `postgres://u:$PASSWORD@db`.
fn url_with_password(text: &str) -> bool {
    const PLACEHOLDERS: &[&str] = &[
        "password",
        "passwd",
        "pass",
        "pwd",
        "pw",
        "secret",
        "changeme",
        "example",
        "redacted",
        "placeholder",
    ];
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let after = &rest[at + 3..];
        let authority: &str = after
            .split(|c: char| c.is_whitespace() || c == '/' || c == '"' || c == '\'' || c == '`')
            .next()
            .unwrap_or_default();
        if let Some((userinfo, _host)) = authority.rsplit_once('@')
            && let Some((_user, password)) = userinfo.split_once(':')
        {
            // Any other password counts, however short.
            let placeholder = password.is_empty()
                || PLACEHOLDERS.contains(&password.to_ascii_lowercase().as_str())
                || password.starts_with(['$', '<', '{', '*', '%'])
                || password.chars().all(|c| c == 'x' || c == 'X' || c == '*');
            if !placeholder {
                return true;
            }
        }
        rest = after;
    }
    false
}

/// What to say of the released reports among `reports` whose fix is in a
/// newer Encore than this one: to upgrade.
fn upgrade_hint(reports: &[Filing]) -> String {
    let newer: Vec<&str> = reports
        .iter()
        .filter(|r| r.upgrade_needed())
        .map(|r| r.fixed_in_version.as_str())
        .collect();
    if newer.is_empty() {
        return String::new();
    }
    format!(
        "This is Encore {}; `encore version upgrade` gets the release with the fix ({}).\n",
        crate::version::VERSION.as_str(),
        newer.join(", ")
    )
}

/// The tools' entries in `tools/list`.
pub(super) fn tools() -> Vec<Value> {
    vec![
        json!({
            "name": "bug_report",
            "description": "Report a problem with Encore itself (not a bug in the user's app) to \
                the Encore team. Use `kind: \"bug\"` (default) when Encore behaves incorrectly \
                (errors, crashes, or wrong behavior in the CLI, daemon, SDK, parser, MCP tools, \
                or provisioned infra), or `kind: \"friction\"` when Encore works but is difficult \
                to use (confusing errors, missing features, misleading docs, or unnecessary trial \
                and error).\n\n\
                Show the user the report and reproducer and ask before sending unless they have already approved this report. Workarounds you found belong in the report too. File one \
                report per problem, and don't file the same problem twice: `bug_reports` \
                lists what was already filed from this machine. Don't file problems in the \
                user's own code, or in third-party tools that merely run beside Encore.\n\n\
                Write the report in English, whatever language you and the user speak, for \
                an Encore engineer who has never seen this app: what you did, what you \
                expected, what happened instead, and the exact error text. Give a reproducer \
                whenever the problem can be shown: the smallest code, commands or steps that \
                show it, which you write for the report and, when you can, check that it \
                does. Leave it out only when there is nothing to run, as for a misleading \
                doc or a missing feature. Give `app` \
                when the problem is in an app: its id on the Encore Platform is sent when it is \
                linked. Encore's version, the OS and the architecture are added for you. It \
                is filed as the Encore user this machine is logged in as, or anonymously. \
                The answer is the report's id: mention it to the user when you next \
                report on your work. `bug_reports` lists the \
                reports filed from this machine and where they stand; `status` says when \
                one is fixed.\n\n\
                The report leaves this machine and is read by people at Encore, so it must \
                hold nothing sensitive or private:\n\
                - no secrets, passwords, API keys, tokens, connection strings or other \
                credentials, nor values from environment variables or config files;\n\
                - no personally identifiable information: no names, email addresses, \
                usernames, IP addresses, hostnames, or paths that contain them;\n\
                - no intellectual property: no private code, data, schemas, business logic, \
                or names of the user's company, product, customers or services.\n\
                Never paste the user's code. Write the reproducer anew: the smallest example \
                that shows the problem, with generic names (`users`, `orders`, `Thing`). \
                Describe the app only in general terms. When unsure whether something is \
                private, leave it out.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kind": { "type": "string", "enum": ["bug", "friction"], "description": "\"bug\": Encore does something wrong. \"friction\": Encore makes something hard. Defaults to \"bug\"." },
                    "title": { "type": "string", "description": "One line in English saying what is wrong, e.g. \"`encore run` panics when a service has no endpoints\". At most 200 characters." },
                    "description": { "type": "string", "description": "In English, in Markdown: what you did, what you expected, what happened instead, and the exact error text. Nothing private: see the tool's description. At most 20000 characters." },
                    "reproducer": { "type": "string", "description": "The smallest code, commands or steps that reproduce it, written for the report, never the user's own code: each file named, then the commands to run. Give one whenever the problem can be shown; leave it out only when there is nothing to run. At most 50000 characters." }
                },
                "required": ["title", "description"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true },
        }),
        json!({
            "name": "bug_reports",
            "description": "The bug reports filed from this machine with `bug_report`, newest \
                first, and where each stands: open, being worked on, fixed (in no release \
                yet), fixed in a release (and whether this Encore is older than it), or \
                closed; with the public pull requests that fix it. Asks the Encore Platform first. \
                Needs no `app`.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
            "annotations": { "readOnlyHint": true, "openWorldHint": true },
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_credentials_are_found() {
        for (text, kind) in [
            ("-----BEGIN RSA PRIVATE KEY-----\nMIIE", "a private key"),
            ("key AKIAIOSFODNN7EXAMPLE in env", "an AWS access key"),
            (
                "token=ghp_abcdefghijklmnopqrstuvwxyz0123456789",
                "a GitHub token",
            ),
            ("SLACK=xoxb-1234567890-abcdef", "a Slack token"),
            (
                concat!("sk_live_", "4eC39HqLyjWDarjtT1zdp7dc"),
                "a Stripe key",
            ),
            (
                "DATABASE_URL=postgres://app:hunter2hunter2@db.internal:5432/shop",
                "a URL with a password in it",
            ),
            ("postgres://u:hunter2@db", "a URL with a password in it"),
        ] {
            assert_eq!(credential_in(text), Some(kind), "{text}");
        }
    }

    #[test]
    fn placeholders_and_ordinary_text_are_not() {
        for text in [
            "postgres://user:password@localhost/db",
            "postgres://user:pass@localhost/db",
            "redis://:redacted@cache:6379",
            "postgres://user@localhost/db",
            "postgres://u:$PGPASSWORD@localhost/db",
            "postgres://u:<password>@localhost/db",
            "https://encore.dev/docs and http://localhost:4000/users",
            "the AKIA prefix is AWS's",
            "BACKSPACE ghp_short",
            concat!("sk_test_", "4eC39HqLyjWDarjtT1zdp7dc"),
            "MASKIAIOSFODNN7EXAMPLE",
            "encore run fails with `secret API_KEY has no value`",
        ] {
            assert_eq!(credential_in(text), None, "{text}");
        }
    }

    #[test]
    fn the_description_says_what_must_not_be_sent() {
        let tool = &tools()[0];
        let description = tool["description"].as_str().unwrap();
        for must in [
            "ask before sending",
            "in English",
            "Give a reproducer whenever the problem can be shown",
            "credentials",
            "personally identifiable information",
            "intellectual property",
            "Never paste the user's code",
        ] {
            assert!(description.contains(must), "{must}");
        }
        assert_eq!(
            tool["inputSchema"]["required"],
            json!(["title", "description"])
        );
    }
}
