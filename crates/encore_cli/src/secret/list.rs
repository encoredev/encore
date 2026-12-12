//! `encore secret list` — which secrets have values, and where.
//!
//! Two sections rather than one table, because the two homes are indexed
//! differently and cramming them together misleads. Encore Cloud's values are
//! organised by environment; this machine's are organised by service. A single
//! table would need a `user` column next to the environment-type columns, as if
//! this machine were one more environment, which is exactly the confusion the
//! two sections avoid.
//!
//! No value is ever printed. Encore Cloud does not hand them back — reading one
//! costs a KMS decrypt and is audited as a disclosure — and the user secrets are
//! deliberately left unprinted too, so that `encore secret list` is safe to run
//! while screen-sharing and safe to paste into an issue.
//!
//! The app's own declarations are the third input. They are what turns a list
//! of values into an answer to "is anything missing?" — `--missing` — and what
//! lets a value be marked as belonging to a secret the app no longer declares.

use std::path::Path;

use clap::Args;
use console::{Emoji, Style, measure_text_width};
use encore_lib::secrets_user::{self, UserSecrets};
use encore_platform::secrets::{EnvType, SecretKey};

use super::{Declared, Key, Located, Out, Platform, SecretError, Streams};
use crate::session::Session;
use crate::term::escape_controls;

/// The arguments `encore secret list` takes.
#[derive(Debug, Default, Args)]
pub struct List {
    /// Secrets to show (defaults to all)
    ///
    /// A bare name refers to an app-wide secret; write `service.Name` or pass
    /// --service for a service-scoped secret.
    #[arg(value_name = "NAME")]
    pub names: Vec<String>,

    /// Show only local user secrets without contacting the Encore Platform
    #[arg(long)]
    pub user: bool,

    /// Show only secrets declared by this service
    #[arg(short, long, value_name = "SERVICE", conflicts_with = "app")]
    pub service: Option<String>,

    /// Show only app-wide secrets
    #[arg(long)]
    pub app: bool,

    /// Show only declared secrets missing values and exit non-zero if any are found
    ///
    /// Checks every environment type on the Encore Platform (treating a local user secret
    /// as covering `local`). For unlinked apps, checks local user secrets only.
    #[arg(long, conflicts_with = "json")]
    pub missing: bool,

    /// Print output as JSON
    #[arg(long)]
    pub json: bool,
}

/// Which secrets a listing is about.
#[derive(Debug, Default)]
struct Wanted {
    /// The keys named. All of them when empty.
    keys: Vec<Key>,
    /// `--service`: only this service's own.
    service: Option<String>,
    /// `--app`: only the app-wide ones.
    app: bool,
}

impl Wanted {
    fn of(args: &List) -> Result<Self, SecretError> {
        let keys = args
            .names
            .iter()
            .map(|name| Key::of(name, args.service.as_deref()))
            .collect::<Result<_, _>>()?;
        Ok(Wanted {
            keys,
            service: args.service.clone(),
            app: args.app,
        })
    }

    fn includes(&self, key: &Key) -> bool {
        if self.app && key.service.is_some() {
            return false;
        }
        if self.service.is_some() && key.service != self.service {
            return false;
        }
        self.keys.is_empty() || self.keys.contains(key)
    }

    /// The keys to ask Encore Cloud about, as it stores them. Empty means every
    /// secret, which `--service` and `--app` then narrow.
    fn cloud_keys(&self) -> Vec<String> {
        self.keys.iter().map(Key::cloud_key).collect()
    }
}

/// The app-wide key called `name`.
fn app_wide(name: &str) -> Key {
    Key {
        service: None,
        name: name.to_owned(),
    }
}

/// A value exists here.
const SET: Emoji<'_, '_> = Emoji("✓", "yes");
/// It does not.
const UNSET: Emoji<'_, '_> = Emoji("·", "-");

/// Runs `encore secret list`.
pub fn run(args: List) -> anyhow::Result<()> {
    let cwd = std::env::current_dir()?;
    match execute(&cwd, &args) {
        Ok(()) => Ok(()),
        Err(err) => crate::report::fail(&err),
    }
}

fn execute(cwd: &Path, args: &List) -> Result<(), SecretError> {
    let wanted = Wanted::of(args)?;
    let located = Located::find::<SecretError>(cwd)?;
    let user = secrets_user::load(&located.root)?;

    let mut out = Streams::detect();
    let cloud = match (args.user, located.app_id.as_deref()) {
        (true, _) => None,
        (false, None) => {
            // Not a failure: this machine's values are still worth showing, and
            // an unlinked app has nothing on Encore Cloud by definition.
            out.notice(
                "this app is not linked to the Encore Platform; showing local user secrets only",
            );
            None
        }
        (false, Some(app)) => {
            let cloud = Session::connect::<SecretError>()?;
            let mut secrets = cloud.list(app, &wanted.cloud_keys())?;
            secrets.retain(|secret| wanted.includes(&Key::of_cloud(&secret.key)));
            Some(secrets)
        }
    };

    let declared = located.declared();
    if args.json {
        out.line(&json(&wanted, &declared, cloud.as_deref(), &user));
        return Ok(());
    }
    if args.missing {
        if !declared.complete {
            out.notice("the app has errors, so some declared secrets may not be checked");
        }
        return report_missing(&wanted, &declared, cloud.as_deref(), &user, &mut out);
    }

    // A value can only be called undeclared when every declaration was read.
    if !declared.complete {
        out.notice("the app has errors, so undeclared secrets cannot be marked");
    }
    let declared = declared.complete.then_some(&declared);
    render(&wanted, cloud.as_deref(), &user, declared, &mut out);
    Ok(())
}

/// What is said of a value whose secret the app does not declare: usually a
/// leftover, or a typo made when it was set.
const UNDECLARED: &str = "not declared by the app";

/// Whether `key` is known not to be declared. Never, when the declarations
/// could not all be read.
fn undeclared(declared: Option<&Declared>, key: &Key) -> bool {
    declared.is_some_and(|declared| !declared.keys().contains(key))
}

/// Writes both sections.
fn render(
    wanted: &Wanted,
    cloud: Option<&[SecretKey]>,
    user: &UserSecrets,
    declared: Option<&Declared>,
    out: &mut dyn Out,
) {
    let styled = out.styling().out;
    let heading = Style::new().bold().force_styling(styled);
    let dim = Style::new().dim().force_styling(styled);
    let names = &wanted.keys;

    if let Some(secrets) = cloud {
        out.line(&heading.apply_to("Encore Platform").to_string());
        if secrets.is_empty() {
            out.line(&format!("  {}", dim.apply_to(no_cloud_values(names))));
        } else if names.is_empty() {
            for row in table(overview(secrets, declared, styled)) {
                out.line(&format!("  {row}"));
            }
        } else {
            detail(secrets, declared, out, &dim);
        }
        out.line("");
    }

    out.line(
        &heading
            .apply_to(format!(
                "User secrets on this machine ({})",
                secrets_user::FILE
            ))
            .to_string(),
    );
    let rows = user_rows(user, wanted, declared);
    if rows.is_empty() {
        out.line(&format!("  {}", dim.apply_to(no_user_values(names))));
    } else {
        for row in table(rows) {
            out.line(&format!("  {row}"));
        }
    }
}

/// What to say when Encore Cloud holds nothing worth listing.
fn no_cloud_values(names: &[Key]) -> &'static str {
    if names.is_empty() {
        "no secrets have values here"
    } else {
        "none of these secrets have values here"
    }
}

/// What to say when this machine holds nothing worth listing.
fn no_user_values(names: &[Key]) -> &'static str {
    if names.is_empty() {
        "no values set here"
    } else {
        "none of these secrets have values here"
    }
}

/// One row per secret, one column per environment type.
fn overview(secrets: &[SecretKey], declared: Option<&Declared>, styled: bool) -> Vec<Vec<String>> {
    let set = Style::new().green().force_styling(styled);
    let unset = Style::new().dim().force_styling(styled);

    let mut rows = vec![{
        let mut header = vec!["SECRET".to_owned()];
        header.extend(EnvType::ALL.iter().map(|t| t.as_str().to_uppercase()));
        header.push("ENVIRONMENTS".to_owned());
        header
    }];

    for secret in secrets {
        // A secret whose only groups are archived resolves nowhere, so listing
        // it as present would be a lie.
        if !secret.has_any_value() {
            continue;
        }
        let key = Key::of_cloud(&secret.key);
        let mut row = vec![key.to_string()];
        for env_type in EnvType::ALL {
            row.push(if secret.covers(env_type) {
                set.apply_to(SET).to_string()
            } else {
                unset.apply_to(UNSET).to_string()
            });
        }
        row.push(secret.specific_envs().join(", "));
        if undeclared(declared, &key) {
            row.push(unset.apply_to(UNDECLARED).to_string());
        }
        rows.push(row);
    }
    rows
}

/// One block per secret, listing the groups that hold its values.
///
/// This is the form that prints group ids, which is what `encore secret unset
/// --group` takes — the reason to ask for a secret by name at all.
fn detail(secrets: &[SecretKey], declared: Option<&Declared>, out: &mut dyn Out, dim: &Style) {
    let mut sorted: Vec<(Key, &SecretKey)> = secrets
        .iter()
        .map(|secret| (Key::of_cloud(&secret.key), secret))
        .collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));

    for (key, secret) in sorted {
        out.line(&format!("  {key}"));
        if let Some(declared) = declared {
            let places = declared.places(&key);
            let origin = if places.is_empty() {
                UNDECLARED.to_owned()
            } else if declared.is_optional(&key) {
                match declared.required_in(&key) {
                    Some(req) => format!(
                        "declared at {} (optional; required in {req})",
                        places.join(", ")
                    ),
                    None => format!("declared at {} (optional)", places.join(", ")),
                }
            } else {
                format!("declared at {}", places.join(", "))
            };
            out.line(&format!("    {}", dim.apply_to(escape_controls(&origin))));
            // What the code says the secret is: the one place it is documented.
            // The app wrote it, so it is escaped rather than let drive the
            // terminal.
            for line in declared.doc(&key).into_iter().flat_map(str::lines) {
                out.line(&format!("    {}", escape_controls(line)));
            }
        }
        if secret.groups.is_empty() {
            out.line(&format!("    {}", dim.apply_to("no values")));
            continue;
        }

        let mut rows = Vec::new();
        for group in &secret.groups {
            let mut note = Vec::new();
            if !group.is_live() {
                // The platform resolves nothing through an archived group, so
                // saying so is the difference between "set" and "not set".
                note.push("archived, not in use".to_owned());
            }
            rows.push(vec![
                group.id.clone(),
                group.selector_set().join(", "),
                note.join("; "),
            ]);
        }
        for row in table(rows) {
            out.line(&format!("    {row}"));
        }
    }
}

/// The key of every value `secrets.user.toml` holds.
fn user_keys(user: &UserSecrets) -> Vec<Key> {
    let shared = user.shared.keys().map(|name| app_wide(name));
    let scoped = user.services.iter().flat_map(|(service, values)| {
        values.keys().map(move |name| Key {
            service: Some(service.clone()),
            name: name.clone(),
        })
    });
    shared.chain(scoped).collect()
}

/// Whether this machine holds a value for `key`.
fn has_user(user: &UserSecrets, key: &Key) -> bool {
    match &key.service {
        Some(service) => user.services.get(service),
        None => Some(&user.shared),
    }
    .is_some_and(|values| values.contains_key(&key.name))
}

/// One row per user secret: the secret, and which service it belongs to.
fn user_rows(user: &UserSecrets, wanted: &Wanted, declared: Option<&Declared>) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    for key in user_keys(user) {
        if !wanted.includes(&key) {
            continue;
        }
        let mut row = vec![
            key.name.clone(),
            key.service
                .clone()
                .unwrap_or_else(|| "every service".to_owned()),
        ];
        if undeclared(declared, &key) {
            row.push(UNDECLARED.to_owned());
        }
        rows.push(row);
    }
    if rows.is_empty() {
        return rows;
    }

    rows.sort();
    rows.insert(0, vec!["SECRET".to_owned(), "USED BY".to_owned()]);
    rows
}

/// Where each wanted, declared secret has no value.
///
/// A secret is checked against every environment type, since a value on Encore
/// Cloud is for a set of them and any may have been left out — a service's own
/// as much as an app-wide one, since a deploy of the service needs it. This
/// machine's user secret stands in for the `local` type, which is the one it
/// overrides. Without Encore Cloud to ask — an unlinked app, or `--user` — the
/// only place a value can be is this machine.
fn missing(
    wanted: &Wanted,
    declared: &Declared,
    cloud: Option<&[SecretKey]>,
    user: &UserSecrets,
) -> Vec<(Key, Vec<String>)> {
    const HERE: &str = "this machine";

    let mut found = Vec::new();
    for key in declared.keys() {
        if !wanted.includes(&key) {
            continue;
        }
        let here = has_user(user, &key);
        let gaps: Vec<String> = match cloud {
            Some(secrets) => {
                let stored = key.cloud_key();
                let held = secrets.iter().find(|secret| secret.key == stored);
                let covered_names = held.map(SecretKey::specific_envs).unwrap_or_default();
                EnvType::ALL
                    .into_iter()
                    .filter(|&env_type| {
                        declared.required_in_env_type(&key, env_type, &covered_names)
                    })
                    .filter(|&env_type| {
                        let covered = held.is_some_and(|secret| secret.covers(env_type));
                        !(covered || (env_type == EnvType::Local && here))
                    })
                    .map(|env_type| format!("type:{env_type}"))
                    .collect()
            }
            _ if here || !declared.required_in_env_type(&key, EnvType::Local, &[]) => Vec::new(),
            _ => vec![HERE.to_owned()],
        };
        if !gaps.is_empty() {
            found.push((key, gaps));
        }
    }
    found
}

/// Writes what [`missing`] found, and fails when that was anything — which is
/// what makes `--missing` usable as a check before a deploy.
fn report_missing(
    wanted: &Wanted,
    declared: &Declared,
    cloud: Option<&[SecretKey]>,
    user: &UserSecrets,
    out: &mut dyn Out,
) -> Result<(), SecretError> {
    let found = missing(wanted, declared, cloud, user);
    if found.is_empty() {
        let done = format!("{} every declared secret has a value", out.tick());
        out.line(&done);
        return Ok(());
    }

    let mut rows = vec![vec!["SECRET".to_owned(), "NO VALUE FOR".to_owned()]];
    for (key, gaps) in &found {
        rows.push(vec![key.to_string(), gaps.join(", ")]);
    }
    for row in table(rows) {
        out.line(&row);
    }
    Err(SecretError::Missing { count: found.len() })
}

/// The listing as JSON: every wanted key that is declared or has a value.
///
/// `cloud` is `null` where Encore Cloud was not asked, which is a different
/// answer from an empty list. Like the tables, it carries no values.
fn json(
    wanted: &Wanted,
    declared: &Declared,
    cloud: Option<&[SecretKey]>,
    user: &UserSecrets,
) -> String {
    let mut keys = declared.keys();
    keys.extend(user_keys(user));
    keys.extend(
        cloud
            .unwrap_or_default()
            .iter()
            .map(|s| Key::of_cloud(&s.key)),
    );
    keys.retain(|key| wanted.includes(key));
    keys.sort();
    keys.dedup();

    let secrets: Vec<serde_json::Value> = keys
        .iter()
        .map(|key| {
            let stored = key.cloud_key();
            let groups = cloud.map(|secrets| {
                secrets
                    .iter()
                    .filter(|secret| secret.key == stored)
                    .flat_map(|secret| &secret.groups)
                    .map(|group| {
                        serde_json::json!({
                            "id": group.id,
                            "selectors": group.selector_set(),
                            "archived": !group.is_live(),
                        })
                    })
                    .collect::<Vec<_>>()
            });
            serde_json::json!({
                "name": key.name,
                "service": key.service,
                "optional": declared.is_optional(key),
                "required_in": declared.required_in(key),
                "declared_at": declared.places(key),
                "doc": declared.doc(key),
                "user": has_user(user, key),
                "cloud": groups,
            })
        })
        .collect();

    let document = serde_json::json!({
        "secrets": secrets,
        // False when the app has errors, so `declared_at` may be short.
        "declarations_complete": declared.complete,
    });
    serde_json::to_string_pretty(&document).expect("a JSON value serializes")
}

/// Lays rows out in columns, padding all but the last.
///
/// Widths are measured on the rendered text, so a coloured cell and a cell whose
/// symbol fell back to a longer ASCII spelling both line up — `console` decides
/// which of those happens, and this cannot assume either.
fn table(rows: Vec<Vec<String>>) -> Vec<String> {
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut widths = vec![0usize; columns];
    for row in &rows {
        for (index, cell) in row.iter().enumerate() {
            widths[index] = widths[index].max(measure_text_width(cell));
        }
    }

    rows.iter()
        .map(|row| {
            let mut line = String::new();
            for (index, cell) in row.iter().enumerate() {
                let last = index + 1 == row.len();
                line.push_str(cell);
                if !last {
                    let padding = widths[index].saturating_sub(measure_text_width(cell));
                    line.push_str(&" ".repeat(padding + 2));
                }
            }
            line.trim_end().to_owned()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::Collected;
    use crate::secret::test_double::{group, of_env, of_type};
    use encore_parser::ir::SecretScope;
    use encore_parser::secrets::SecretDecl;
    use encore_platform::secrets::Group;
    use std::path::PathBuf;

    fn secret(key: &str, groups: Vec<Group>) -> SecretKey {
        SecretKey {
            key: key.to_owned(),
            groups,
        }
    }

    fn wanting(names: &[&str]) -> Wanted {
        Wanted::of(&List {
            names: names.iter().map(|n| (*n).to_owned()).collect(),
            ..List::default()
        })
        .unwrap()
    }

    fn shown(names: &[&str], cloud: Option<Vec<SecretKey>>, user: UserSecrets) -> Collected {
        let mut out = Collected::default();
        render(&wanting(names), cloud.as_deref(), &user, None, &mut out);
        out
    }

    /// An app declaring `ApiKey` and `Limits` app-wide, and `SigningKey` in
    /// the `users` service.
    fn shop() -> Declared {
        let decl = |name: &str, scope, service: Option<&str>, path: &str| SecretDecl {
            name: name.to_owned(),
            scope,
            service: service.map(str::to_owned),
            path: format!("/app/{path}"),
            line: 4,
            doc: None,
            optional: false,
            required_in: None,
        };
        Declared {
            root: PathBuf::from("/app"),
            declarations: vec![
                SecretDecl {
                    doc: Some("Issued by Acme Pay.\nRotate it in their portal.".to_owned()),
                    ..decl("ApiKey", SecretScope::Shared, None, "billing/pay.rs")
                },
                decl("Limits", SecretScope::Global, None, "web/lib.rs"),
                decl(
                    "SigningKey",
                    SecretScope::Service,
                    Some("users"),
                    "users/keys.rs",
                ),
            ],
            complete: true,
        }
    }

    fn everywhere(key: &str) -> SecretKey {
        secret(
            key,
            vec![group(
                "secgrp_1",
                EnvType::ALL.iter().map(|t| of_type(t.as_str())).collect(),
            )],
        )
    }

    fn user_with(shared: &[(&str, &str)], services: &[(&str, &str, &str)]) -> UserSecrets {
        let mut user = UserSecrets::default();
        for (name, value) in shared {
            user.shared.insert((*name).to_owned(), (*value).to_owned());
        }
        for (service, name, value) in services {
            user.services
                .entry((*service).to_owned())
                .or_default()
                .insert((*name).to_owned(), (*value).to_owned());
        }
        user
    }

    #[test]
    fn shows_which_environment_types_have_a_value() {
        let out = shown(
            &[],
            Some(vec![secret(
                "SigningKey",
                vec![group("secgrp_1", vec![of_type("production")])],
            )]),
            UserSecrets::default(),
        );
        let text = out.text();
        assert!(text.contains("SECRET"), "{text}");
        assert!(text.contains("PRODUCTION"), "{text}");
        assert!(text.contains("SigningKey"), "{text}");
    }

    #[test]
    fn names_the_individual_environments_that_override_a_type() {
        let out = shown(
            &[],
            Some(vec![secret(
                "SigningKey",
                vec![group(
                    "secgrp_1",
                    vec![of_type("production"), of_env("staging")],
                )],
            )]),
            UserSecrets::default(),
        );
        assert!(out.text().contains("staging"), "{}", out.text());
    }

    /// The platform resolves nothing through an archived group, so showing it as
    /// a value would be wrong.
    #[test]
    fn an_archived_group_is_not_counted_as_a_value() {
        let mut archived = group("secgrp_1", vec![of_type("production")]);
        archived.archived_at = Some("2024-01-01T00:00:00Z".to_owned());
        let out = shown(
            &[],
            Some(vec![secret("SigningKey", vec![archived])]),
            UserSecrets::default(),
        );
        assert!(
            out.text().contains("no secrets have values") || !out.text().contains("SigningKey"),
            "{}",
            out.text()
        );
    }

    /// Asking for a secret by name is how a person finds the group id that
    /// `encore secret unset --group` needs.
    #[test]
    fn naming_a_secret_shows_the_group_ids() {
        let out = shown(
            &["SigningKey"],
            Some(vec![secret(
                "SigningKey",
                vec![
                    group("secgrp_1", vec![of_type("production")]),
                    group("secgrp_2", vec![of_type("development"), of_type("local")]),
                ],
            )]),
            UserSecrets::default(),
        );
        let text = out.text();
        assert!(text.contains("secgrp_1"), "{text}");
        assert!(text.contains("secgrp_2"), "{text}");
        assert!(text.contains("type:development, type:local"), "{text}");
    }

    #[test]
    fn the_detail_view_says_when_a_group_is_archived() {
        let mut archived = group("secgrp_1", vec![of_type("production")]);
        archived.archived_at = Some("2024-01-01T00:00:00Z".to_owned());
        let out = shown(
            &["SigningKey"],
            Some(vec![secret("SigningKey", vec![archived])]),
            UserSecrets::default(),
        );
        assert!(out.text().contains("archived"), "{}", out.text());
    }

    /// A secret is documented where the code declares it, and the detail view
    /// shows that under where it is declared.
    #[test]
    fn the_detail_view_shows_what_the_declaration_documents() {
        let mut out = Collected::default();
        render(
            &wanting(&["ApiKey"]),
            Some(&[everywhere("ApiKey")]),
            &UserSecrets::default(),
            Some(&shop()),
            &mut out,
        );
        let text = out.text();
        assert!(text.contains("declared at billing/pay.rs:4"), "{text}");
        assert!(text.contains("Issued by Acme Pay."), "{text}");
        assert!(text.contains("Rotate it in their portal."), "{text}");
    }

    /// A doc comment is the app's text, so its control characters are shown
    /// escaped rather than let clear the screen or open a link.
    #[test]
    fn the_detail_view_escapes_what_the_declaration_documents() {
        let mut declared = shop();
        declared.declarations[0].doc = Some(
            "Rotate it\x1b[2J at \x1b]8;;http://e.vil\x07here\x1b]8;;\x07.\u{9b}31m\nµ✓".to_owned(),
        );
        let mut out = Collected::default();
        render(
            &wanting(&["ApiKey"]),
            Some(&[everywhere("ApiKey")]),
            &UserSecrets::default(),
            Some(&declared),
            &mut out,
        );
        let text = out.text();
        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "{text:?}"
        );
        assert!(text.contains(r"Rotate it\u{1b}[2J at"), "{text}");
        assert!(text.contains("µ✓"), "{text}");
    }

    #[test]
    fn lists_this_machines_values_and_what_uses_them() {
        let out = shown(
            &[],
            None,
            user_with(&[("SigningKey", "v")], &[("users", "APIKey", "w")]),
        );
        let text = out.text();
        assert!(text.contains(secrets_user::FILE), "{text}");
        assert!(text.contains("SigningKey"), "{text}");
        assert!(text.contains("every service"), "{text}");
        assert!(text.contains("APIKey"), "{text}");
        assert!(text.contains("users"), "{text}");
    }

    /// The point of the command is telling the two homes apart, so the user
    /// secrets section is shown even when there is no account to ask.
    #[test]
    fn shows_user_secrets_with_no_cloud_section_at_all() {
        let out = shown(&[], None, user_with(&[("SigningKey", "v")], &[]));
        assert!(!out.text().contains("Encore Platform"), "{}", out.text());
        assert!(out.text().contains("SigningKey"));
    }

    #[test]
    fn says_so_when_nothing_is_set_anywhere() {
        let out = shown(&[], Some(Vec::new()), UserSecrets::default());
        let text = out.text();
        assert!(text.contains("no secrets have values here"), "{text}");
        assert!(text.contains("no values set here"), "{text}");
    }

    #[test]
    fn filters_user_secrets_by_the_names_given() {
        let out = shown(
            &["APIKey"],
            None,
            user_with(&[("SigningKey", "v"), ("APIKey", "w")], &[]),
        );
        let text = out.text();
        assert!(text.contains("APIKey"), "{text}");
        assert!(!text.contains("SigningKey"), "{text}");
    }

    /// The one hard rule: a value must never reach the terminal.
    #[test]
    fn never_prints_a_value() {
        let out = shown(
            &[],
            Some(vec![secret(
                "SigningKey",
                vec![group("secgrp_1", vec![of_type("production")])],
            )]),
            user_with(
                &[("SigningKey", "hunter2")],
                &[("users", "APIKey", "s3cret")],
            ),
        );
        for text in out.lines.iter().chain(out.notices.iter()) {
            assert!(!text.contains("hunter2"), "{text}");
            assert!(!text.contains("s3cret"), "{text}");
        }
    }

    // -- against the app's declarations -----------------------------------

    /// A value nothing reads is usually a typo or a leftover, and the listing
    /// is where it gets noticed.
    #[test]
    fn marks_a_value_the_app_does_not_declare() {
        let mut out = Collected::default();
        render(
            &wanting(&[]),
            Some(&[everywhere("ApiKey"), everywhere("OldToken")]),
            &user_with(
                &[],
                &[("users", "SigningKey", "v"), ("users", "Stale", "v")],
            ),
            Some(&shop()),
            &mut out,
        );
        let marked: Vec<&String> = out
            .lines
            .iter()
            .filter(|line| line.contains(UNDECLARED))
            .collect();
        assert_eq!(marked.len(), 2, "{}", out.text());
        assert!(marked[0].contains("OldToken"), "{}", marked[0]);
        assert!(marked[1].contains("Stale"), "{}", marked[1]);
    }

    #[test]
    fn the_detail_view_says_where_a_secret_is_declared() {
        let mut out = Collected::default();
        render(
            &wanting(&["ApiKey"]),
            Some(&[everywhere("ApiKey")]),
            &UserSecrets::default(),
            Some(&shop()),
            &mut out,
        );
        assert!(
            out.text().contains("declared at billing/pay.rs:4"),
            "{}",
            out.text()
        );
    }

    /// A bare name is the app-wide key, so a service's value of the same name
    /// is a different secret and stays out of the listing.
    #[test]
    fn a_bare_name_does_not_match_a_services_own_secret() {
        let user = user_with(&[("SigningKey", "v")], &[("users", "SigningKey", "w")]);
        let bare = shown(&["SigningKey"], None, user.clone());
        assert!(bare.text().contains("every service"), "{}", bare.text());
        assert!(!bare.text().contains("users"), "{}", bare.text());

        let qualified = shown(&["users.SigningKey"], None, user);
        assert!(qualified.text().contains("users"), "{}", qualified.text());
        assert!(!qualified.text().contains("every service"));
    }

    /// Encore Cloud is asked for the keys it stores: a service's own secret
    /// under its service.
    #[test]
    fn encore_cloud_is_asked_for_the_keys_it_stores() {
        let by_flag = Wanted::of(&List {
            service: Some("users".to_owned()),
            ..List::default()
        })
        .unwrap();
        // Every secret, narrowed afterwards.
        assert_eq!(by_flag.cloud_keys(), Vec::<String>::new());
        assert_eq!(wanting(&[]).cloud_keys(), Vec::<String>::new());
        assert_eq!(
            wanting(&["ApiKey", "users.SigningKey"]).cloud_keys(),
            vec!["ApiKey".to_owned(), "users.SigningKey".to_owned()]
        );
    }

    /// A service's own value on Encore Cloud is listed as the command line names
    /// it, and matched to the service's declaration.
    #[test]
    fn a_service_s_cloud_value_is_listed_as_its_own() {
        let cloud = [everywhere("users.SigningKey")];
        let listed = shown(&[], Some(cloud.to_vec()), UserSecrets::default());
        assert!(
            listed.text().contains("users.SigningKey"),
            "{}",
            listed.text()
        );

        let mut out = Collected::default();
        render(
            &wanting(&[]),
            Some(&cloud),
            &UserSecrets::default(),
            Some(&shop()),
            &mut out,
        );
        assert!(!out.text().contains(UNDECLARED), "{}", out.text());
    }

    #[test]
    fn the_scope_flags_filter_the_listing() {
        let app = Wanted {
            app: true,
            ..Wanted::default()
        };
        assert!(app.includes(&app_wide("ApiKey")));
        assert!(!app.includes(&Key::of("users.SigningKey", None).unwrap()));

        let users = Wanted {
            service: Some("users".to_owned()),
            ..Wanted::default()
        };
        assert!(!users.includes(&app_wide("ApiKey")));
        assert!(users.includes(&Key::of("users.SigningKey", None).unwrap()));
        assert!(!users.includes(&Key::of("billing.SigningKey", None).unwrap()));
    }

    fn gaps(found: &[(Key, Vec<String>)]) -> Vec<String> {
        found
            .iter()
            .map(|(key, gaps)| format!("{key}: {}", gaps.join(", ")))
            .collect()
    }

    #[test]
    fn nothing_is_missing_when_every_declared_secret_has_a_value() {
        let cloud = [
            everywhere("ApiKey"),
            everywhere("Limits"),
            everywhere("users.SigningKey"),
        ];
        let user = user_with(&[], &[("users", "SigningKey", "v")]);
        let found = missing(&wanting(&[]), &shop(), Some(&cloud), &user);
        assert!(found.is_empty(), "{:?}", gaps(&found));

        let mut out = Collected::default();
        report_missing(&wanting(&[]), &shop(), Some(&cloud), &user, &mut out).unwrap();
        assert!(out.text().contains("every declared secret has a value"));
    }

    /// A secret is missing wherever no value covers the type, a service's own
    /// as much as an app-wide one.
    #[test]
    fn says_which_environments_a_secret_has_no_value_for() {
        let cloud = [
            everywhere("Limits"),
            secret(
                "ApiKey",
                vec![group("secgrp_1", vec![of_type("production")])],
            ),
        ];
        let found = missing(
            &wanting(&[]),
            &shop(),
            Some(&cloud),
            &UserSecrets::default(),
        );
        assert_eq!(
            gaps(&found),
            vec![
                "ApiKey: type:development, type:preview, type:local",
                "users.SigningKey: type:production, type:development, type:preview, type:local",
            ]
        );
    }

    /// A user secret is what a local run reads, so it stands in for the `local`
    /// type — and for nothing else.
    #[test]
    fn a_user_secret_covers_local_only() {
        let found = missing(
            &wanting(&["ApiKey"]),
            &shop(),
            Some(&[]),
            &user_with(&[("ApiKey", "v")], &[]),
        );
        assert_eq!(
            gaps(&found),
            vec!["ApiKey: type:production, type:development, type:preview"]
        );
    }

    /// With no Encore Cloud to ask, this machine is the only place to look.
    #[test]
    fn without_encore_cloud_only_this_machine_is_checked() {
        let found = missing(
            &wanting(&[]),
            &shop(),
            None,
            &user_with(&[("ApiKey", "v")], &[]),
        );
        assert_eq!(
            gaps(&found),
            vec!["Limits: this machine", "users.SigningKey: this machine"]
        );
    }

    /// The exit status is the point: it is what a CI step reads.
    #[test]
    fn missing_values_fail_the_command() {
        let mut out = Collected::default();
        let err = report_missing(
            &wanting(&[]),
            &shop(),
            None,
            &UserSecrets::default(),
            &mut out,
        )
        .unwrap_err();
        assert!(matches!(err, SecretError::Missing { count: 3 }), "{err:?}");
        assert!(out.text().contains("users.SigningKey"), "{}", out.text());
    }

    #[test]
    fn the_json_listing_covers_declared_and_stored_keys_without_values() {
        let text = json(
            &wanting(&[]),
            &shop(),
            Some(&[everywhere("ApiKey")]),
            &user_with(
                &[("Orphan", "hunter2")],
                &[("users", "SigningKey", "s3cret")],
            ),
        );
        assert!(
            !text.contains("hunter2") && !text.contains("s3cret"),
            "{text}"
        );

        let document: serde_json::Value = serde_json::from_str(&text).unwrap();
        let secrets = document["secrets"].as_array().unwrap();
        let by_name = |name: &str| {
            secrets
                .iter()
                .find(|secret| secret["name"] == name)
                .unwrap_or_else(|| panic!("{name} is not listed: {text}"))
        };

        let api_key = by_name("ApiKey");
        assert_eq!(api_key["service"], serde_json::Value::Null);
        assert_eq!(api_key["declared_at"][0], "billing/pay.rs:4");
        assert_eq!(api_key["cloud"][0]["id"], "secgrp_1");
        assert_eq!(
            api_key["doc"],
            "Issued by Acme Pay.\nRotate it in their portal."
        );
        assert_eq!(api_key["user"], false);

        // Declared, with no value anywhere: listed, with nothing held.
        assert_eq!(by_name("Limits")["cloud"].as_array().unwrap().len(), 0);

        // A service's own, with no value on Encore Cloud but one here.
        let signing_key = by_name("SigningKey");
        assert_eq!(signing_key["service"], "users");
        assert_eq!(signing_key["cloud"].as_array().unwrap().len(), 0);
        assert_eq!(signing_key["user"], true);

        // Stored but not declared.
        assert_eq!(
            by_name("Orphan")["declared_at"].as_array().unwrap().len(),
            0
        );
        assert_eq!(document["declarations_complete"], true);
    }

    #[test]
    fn lays_columns_out_in_line() {
        let rows = vec![
            vec!["SECRET".to_owned(), "USED BY".to_owned()],
            vec!["A".to_owned(), "every service".to_owned()],
            vec!["LongerName".to_owned(), "users".to_owned()],
        ];
        let laid_out = table(rows);
        let column = laid_out[0].find("USED BY").unwrap();
        assert_eq!(laid_out[1].find("every service"), Some(column));
        assert_eq!(laid_out[2].find("users"), Some(column));
    }

    /// A trailing empty cell must not leave trailing spaces, which would show up
    /// in a diff and in a `grep`.
    #[test]
    fn leaves_no_trailing_whitespace() {
        let rows = vec![
            vec!["A".to_owned(), String::new()],
            vec!["LongerName".to_owned(), "x".to_owned()],
        ];
        for line in table(rows) {
            assert_eq!(line.trim_end(), line, "{line:?}");
        }
    }

    #[test]
    fn missing_respects_optional_and_required_in() {
        let declared = Declared {
            root: PathBuf::from("/app"),
            declarations: vec![
                SecretDecl {
                    name: "AlwaysOptional".into(),
                    scope: SecretScope::Shared,
                    service: None,
                    path: "/app/secrets.rs".into(),
                    line: 1,
                    doc: None,
                    optional: true,
                    required_in: None,
                },
                SecretDecl {
                    name: "ProdOnly".into(),
                    scope: SecretScope::Shared,
                    service: None,
                    path: "/app/secrets.rs".into(),
                    line: 2,
                    doc: None,
                    optional: true,
                    required_in: Some("production".into()),
                },
            ],
            complete: true,
        };

        // Unlinked (user-only): neither requires local, so nothing is missing.
        let found = missing(&wanting(&[]), &declared, None, &UserSecrets::default());
        assert!(found.is_empty(), "{found:?}");

        // Cloud with nothing set: only ProdOnly is missing type:production.
        let found = missing(&wanting(&[]), &declared, Some(&[]), &UserSecrets::default());
        assert_eq!(
            found,
            vec![(app_wide("ProdOnly"), vec!["type:production".to_owned()])]
        );

        // Cloud with ProdOnly set for production: nothing is missing.
        let found = missing(
            &wanting(&[]),
            &declared,
            Some(&[secret(
                "ProdOnly",
                vec![group("secgrp_1", vec![of_type("production")])],
            )]),
            &UserSecrets::default(),
        );
        assert!(found.is_empty(), "{found:?}");

        // Optional secrets with name selectors are not silently skipped.
        let scoped_declared = Declared {
            root: PathBuf::from("/app"),
            declarations: vec![
                SecretDecl {
                    name: "ProdExceptCanary".into(),
                    scope: SecretScope::Shared,
                    service: None,
                    path: "/app/secrets.rs".into(),
                    line: 3,
                    doc: None,
                    optional: true,
                    required_in: Some("production ~ name(canary)".into()),
                },
                SecretDecl {
                    name: "StagingKey".into(),
                    scope: SecretScope::Shared,
                    service: None,
                    path: "/app/secrets.rs".into(),
                    line: 4,
                    doc: None,
                    optional: true,
                    required_in: Some("deployed & name(staging)".into()),
                },
            ],
            complete: true,
        };
        // Neither requires local, so unlinked user-only check has no gaps.
        let found = missing(
            &wanting(&[]),
            &scoped_declared,
            None,
            &UserSecrets::default(),
        );
        assert!(found.is_empty(), "{found:?}");

        // Cloud with nothing set: ProdExceptCanary needs type:production, StagingKey needs deployed types.
        let found = missing(
            &wanting(&[]),
            &scoped_declared,
            Some(&[]),
            &UserSecrets::default(),
        );
        assert_eq!(
            found,
            vec![
                (
                    app_wide("ProdExceptCanary"),
                    vec!["type:production".to_owned()]
                ),
                (
                    app_wide("StagingKey"),
                    vec![
                        "type:production".to_owned(),
                        "type:development".to_owned(),
                        "type:preview".to_owned(),
                    ]
                ),
            ]
        );

        // Specific-environment group covering `staging` satisfies `deployed & name(staging)`
        // without causing false missing gaps on environment types.
        let found = missing(
            &wanting(&[]),
            &scoped_declared,
            Some(&[
                secret(
                    "ProdExceptCanary",
                    vec![group("secgrp_1", vec![of_type("production")])],
                ),
                secret(
                    "StagingKey",
                    vec![group("secgrp_2", vec![of_env("staging")])],
                ),
            ]),
            &UserSecrets::default(),
        );
        assert!(found.is_empty(), "{found:?}");
    }
}
