//! `encore secret set` — giving a secret a value.
//!
//! The default target is this machine's user secrets: the direction that can
//! affect other people is the one you have to name, since typing a production
//! value into your own working copy is recoverable and the reverse is an
//! incident.
//!
//! The order of operations is the whole design. Everything that can be checked
//! without the value is checked first — the flags, the app, the account, the
//! environment names, and whether a group already covers exactly what was asked
//! for. Only then is the value read: typing a password into a prompt and *then*
//! being told the environment was misspelled is a bad way to find out.
//!
//! Every form writes at most once. A value that would overlap an existing one
//! on Encore Cloud is refused rather than made to fit, because fitting it means
//! narrowing the other value first, and two writes can be interrupted between.

use std::path::Path;

use clap::Args;
use encore_lib::secrets_user::{self, Editor, Scope, UserSecrets};
use encore_platform::Secret;
use encore_platform::secrets::{Coverage, EnvType};

use super::target::{Envs, Flags, Target};
use super::{
    Key, Located, Out, Platform, SecretError, Streams, applies_to, read_value, refused, shown_path,
};
use crate::session::Session;

/// The arguments `encore secret set` takes.
#[derive(Debug, Default, Args)]
pub struct Set {
    /// Secret name as declared in the app
    ///
    /// A bare name refers to an app-wide secret; write `service.Name` or pass
    /// --service for a service-scoped secret. Omit in an interactive terminal
    /// to prompt for all missing local user secrets.
    #[arg(value_name = "NAME")]
    pub name: Option<String>,

    /// Set a local user secret in `secrets.user.toml` (default)
    ///
    /// Stored on this machine only and takes precedence over Encore Platform values.
    /// Unlike `--type local`, it is not uploaded to the Encore Platform.
    #[arg(long)]
    pub user: bool,

    /// Set a secret scoped to this service instead of app-wide
    ///
    /// Equivalent to writing `service.Name`. On the Encore Platform, only this service
    /// can read the value.
    #[arg(short, long, value_name = "SERVICE")]
    pub service: Option<String>,

    /// Skip checking whether the secret is declared in the app
    ///
    /// Useful when the app does not parse yet or the secret has not been
    /// declared yet.
    #[arg(long)]
    pub undeclared: bool,

    /// Environment types to set the value for (comma-separated)
    #[arg(
        short = 't',
        long = "type",
        value_name = "TYPES",
        value_delimiter = ','
    )]
    pub types: Vec<String>,

    /// Specific environments to set the value for (comma-separated)
    ///
    /// Overrides any value set for the environment's type.
    #[arg(short = 'e', long = "env", value_name = "NAMES", value_delimiter = ',')]
    pub envs: Vec<String>,

    /// The Go CLI's shorthand for `--type development,preview,local`.
    #[arg(short = 'd', long, hide = true)]
    pub dev: bool,

    /// The Go CLI's shorthand for `--type production`.
    #[arg(short = 'p', long, hide = true)]
    pub prod: bool,
}

impl Set {
    /// The environment types named, with the Go CLI's shorthands spelled out.
    ///
    /// Kept so a script written for that CLI still runs; hidden because
    /// `--type` says the same thing without a second vocabulary.
    fn types(&self) -> Vec<String> {
        let mut types = self.types.clone();
        if self.dev {
            types.extend(["development", "preview", "local"].map(str::to_owned));
        }
        if self.prod {
            types.push("production".to_owned());
        }
        types
    }

    /// The flag that only means something once a secret is named, if one was
    /// given.
    fn flag_needing_a_name(&self) -> Option<&'static str> {
        [
            (self.service.is_some(), "--service"),
            (!self.types().is_empty(), "--type"),
            (!self.envs.is_empty(), "--env"),
            (self.undeclared, "--undeclared"),
        ]
        .into_iter()
        .find_map(|(given, flag)| given.then_some(flag))
    }
}

/// Runs `encore secret set`.
pub fn run(args: Set) -> anyhow::Result<()> {
    let cwd = std::env::current_dir()?;
    match execute(&cwd, &args) {
        Ok(()) => Ok(()),
        Err(err) => crate::report::fail(&err),
    }
}

fn execute(cwd: &Path, args: &Set) -> Result<(), SecretError> {
    let Some(written) = &args.name else {
        return execute_missing(cwd, args);
    };
    let key = Key::of(written, args.service.as_deref())?;
    let types = args.types();
    let target = Target::of(Flags {
        name: &key.name,
        user: args.user,
        service: key.service.as_deref(),
        types: &types,
        envs: &args.envs,
    })?;
    let located = Located::find::<SecretError>(cwd)?;
    located.check_declared(&key, args.undeclared)?;
    let mut out = Streams::detect();

    match target {
        Target::User { scope } => {
            // Opened before the value is read so a malformed file is reported
            // before anything is typed.
            let mut editor = Editor::open(&located.root)?;
            let value = read_value()?;
            let ignored = set_user(
                &mut editor,
                &scope,
                &key.name,
                &value,
                &mut out,
                located.app_id.is_some(),
                cwd,
            );
            if ignored.is_ok() {
                note_ignored(&located, &mut out);
            }
            ignored
        }
        Target::Cloud(envs) => {
            let app = located.linked()?.to_owned();
            let cloud = Session::connect::<SecretError>()?;
            set_cloud(&app, &key, &envs, &cloud, &mut out, read_value)
        }
    }
}

/// Says so when writing the file meant adding it to `.gitignore`.
fn note_ignored(located: &Located, out: &mut dyn Out) {
    if located.ensure_ignored() {
        out.notice(&format!("added {} to .gitignore", secrets_user::FILE));
    }
}

/// `encore secret set` with no name: asks for what this machine is missing.
///
/// Only ever the user secrets. Which environments a value on Encore Cloud is
/// for is a decision per secret, and asking it of a list would be a form.
fn execute_missing(cwd: &Path, args: &Set) -> Result<(), SecretError> {
    if let Some(flag) = args.flag_needing_a_name() {
        return Err(SecretError::NameRequiredFor { flag });
    }
    if !crate::term::interactive() {
        return Err(SecretError::NameRequired);
    }
    let located = Located::find::<SecretError>(cwd)?;
    let declared = located.declared();
    let mut out = Streams::detect();
    if !declared.complete {
        out.notice("the app has errors, so some declared secrets may not be prompted");
    }

    let mut editor = Editor::open(&located.root)?;
    let wanted = without_a_value(declared.keys(), &secrets_user::load(&located.root)?);
    let written = fill(&wanted, &mut editor, &mut out, cwd, |key| {
        let prompt = if declared.is_optional(key) {
            format!("{key} (optional, leave empty to skip): ")
        } else {
            format!("{key} (leave empty to skip): ")
        };
        let raw =
            crate::term::read_secret(&prompt).map_err(|err| SecretError::Other(err.into()))?;
        Ok(Secret::new(raw.trim_end_matches(['\r', '\n'])))
    })?;
    if written > 0 {
        note_ignored(&located, &mut out);
    }
    Ok(())
}

/// The keys of `declared` that `secrets.user.toml` holds nothing for.
fn without_a_value(declared: Vec<Key>, user: &UserSecrets) -> Vec<Key> {
    declared
        .into_iter()
        .filter(|key| {
            let values = match &key.service {
                Some(service) => user.services.get(service),
                None => Some(&user.shared),
            };
            !values.is_some_and(|values| values.contains_key(&key.name))
        })
        .collect()
}

/// Asks for a value for each of `wanted` and writes the ones given, returning
/// how many that was.
///
/// An empty answer skips the secret rather than storing an empty value: the
/// way through a list of prompts is the return key, and a secret nobody meant
/// to set is better left unset than set to nothing. Saved once, at the end, so
/// an interrupted run leaves the file as it found it.
fn fill<A>(
    wanted: &[Key],
    editor: &mut Editor,
    out: &mut dyn Out,
    cwd: &Path,
    mut ask: A,
) -> Result<usize, SecretError>
where
    A: FnMut(&Key) -> Result<Secret, SecretError>,
{
    if wanted.is_empty() {
        out.line("every declared secret already has a value on this machine");
        return Ok(0);
    }

    let mut written = Vec::new();
    for key in wanted {
        let value = ask(key)?;
        if value.is_empty() {
            continue;
        }
        editor.set(&key.scope(), &key.name, value.expose());
        written.push(key);
    }
    if written.is_empty() {
        out.notice("nothing was set");
        return Ok(0);
    }
    editor.save()?;

    for key in &written {
        let done = format!(
            "{} set {} {} on this machine",
            out.tick(),
            key.name,
            applies_to(&key.scope())
        );
        out.line(&done);
    }
    let note = format!(
        "written to {} — {} will use it",
        shown_path(editor.path(), cwd),
        out.command("encore run")
    );
    out.notice(&note);
    Ok(written.len())
}

/// Writes a value into `secrets.user.toml`.
///
/// `linked` says whether the app is on Encore Cloud, which decides only whether
/// the sharing note is worth printing.
fn set_user(
    editor: &mut Editor,
    scope: &Scope,
    name: &str,
    value: &Secret,
    out: &mut dyn Out,
    linked: bool,
    cwd: &Path,
) -> Result<(), SecretError> {
    let replaced = editor.set(scope, name, value.expose());
    editor.save()?;

    let verb = if replaced.is_some() { "updated" } else { "set" };
    let done = format!(
        "{} {verb} {name} {} on this machine",
        out.tick(),
        applies_to(scope)
    );
    out.line(&done);
    let written = format!(
        "written to {} — {} will use it",
        shown_path(editor.path(), cwd),
        out.command("encore run")
    );
    out.notice(&written);
    offer_sharing(scope, name, replaced.is_none(), linked, out);
    warn_if_empty(value, out);
    Ok(())
}

/// Mentions the shared alternative, the first time a value is set.
///
/// Three conditions, because an unwanted note is worse than none. It goes only
/// to an app that *has* an Encore Cloud to share through; and only when the
/// value is new, since on a second `set` the choice was already made. A
/// service's own secret is shared as its own, so the command names the service.
///
/// Says where those values go rather than naming one consumer: Encore Cloud
/// hands them to every teammate's local run — `encore run`, `encore test` and
/// `encore exec` all fetch them — and to the tests it runs during a build.
fn offer_sharing(scope: &Scope, name: &str, fresh: bool, linked: bool, out: &mut dyn Out) {
    if !linked || !fresh {
        return;
    }
    let key = match scope {
        Scope::Shared => name.to_owned(),
        Scope::Service(service) => format!("{service}.{name}"),
    };
    let note = format!(
        "note: stored on this machine only — run {} to share it with your team for local runs",
        out.command(&format!("encore secret set --type local {key}"))
    );
    out.notice(&note);
}

/// Sets a value on Encore Cloud.
///
/// `value` is a function rather than a value so that it is called at the point
/// in this sequence where the value is needed — after the app, the account, the
/// environment names and the target group have all been settled. That ordering
/// is the reason this command exists in the shape it does, so it is enforced by
/// the signature rather than left to a comment.
fn set_cloud<V>(
    app: &str,
    key: &Key,
    target: &Envs,
    platform: &dyn Platform,
    out: &mut dyn Out,
    value: V,
) -> Result<(), SecretError>
where
    V: FnOnce() -> Result<Secret, SecretError>,
{
    // Stored under its cloud key, and named as the command line writes it.
    let (stored, name) = (key.cloud_key(), key.to_string());
    let name = name.as_str();

    // The environment list is only fetched when a name has to be resolved.
    let targets = platform
        .targets(app, &stored, !target.named.is_empty())
        .map_err(|err| refused(name, err))?;

    let mut coverage = Coverage {
        env_types: target.types.iter().map(|t| t.as_str().to_owned()).collect(),
        env_ids: Vec::new(),
    };
    for env in &target.named {
        let id = targets.env_id(env).ok_or_else(|| SecretError::NoSuchEnv {
            app: app.to_owned(),
            env: env.clone(),
            found: targets.env_names(),
        })?;
        coverage.env_ids.push(id.to_owned());
    }

    // The labels name the same things the platform's own conflict report does,
    // so a success line and a refusal speak one vocabulary.
    let wanted = target.labels();

    let existing = targets
        .matching_group(&wanted)
        .map(|group| (group.id.clone(), group.etag.clone()));

    let value = value()?;

    let verb = match existing {
        Some((group_id, etag)) => {
            platform
                .create_version(&group_id, &value, &etag)
                .map_err(|err| refused(name, err))?;
            "updated"
        }
        None => {
            platform
                .create_group(&targets.app_id, &stored, &value, &coverage)
                .map_err(|err| refused(name, err))?;
            "set"
        }
    };

    let done = format!(
        "{} {verb} {name} for {} on the Encore Platform",
        out.tick(),
        wanted.join(", ")
    );
    out.line(&done);

    // The one coverage surprise worth naming: a value for development does not
    // reach the tests the platform runs during a build, which read the `local`
    // pseudo-environment. The Go CLI's hidden `--dev` flag bundled the two,
    // which is why nobody hit this.
    if target.types.contains(&EnvType::Development) && !target.types.contains(&EnvType::Local) {
        let note = format!(
            "note: build-time tests read {}, which this value does not cover",
            out.command("--type local")
        );
        out.notice(&note);
    }
    warn_if_empty(&value, out);
    Ok(())
}

/// Says so when the value stored was empty.
///
/// The platform accepts one — an empty value is how a placeholder secret is
/// declared — so this is a remark rather than a refusal. It is worth making
/// because the commonest way to get one is pressing return at the prompt.
fn warn_if_empty(value: &Secret, out: &mut dyn Out) {
    if value.is_empty() {
        out.notice("note: the value is empty");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::Collected;
    use crate::report::Hint;
    use crate::secret::test_double::{ETAG, group, of_type};
    use encore_platform::secrets::{EnvRef, Group, SecretKey, Selector, Targets};
    use encore_platform::{ApiError, PlatformError};
    use std::cell::RefCell;

    /// Records what was asked of the platform and answers from a script.
    struct Scripted {
        targets: RefCell<Option<Targets>>,
        asked_with_envs: RefCell<Option<bool>>,
        created: RefCell<Vec<(String, String, Coverage)>>,
        versions: RefCell<Vec<(String, String)>>,
        refuse: RefCell<Option<PlatformError>>,
    }

    impl Scripted {
        fn with(groups: Vec<Group>, envs: Vec<EnvRef>) -> Self {
            Scripted {
                targets: RefCell::new(Some(Targets {
                    app_id: "app_1".into(),
                    envs,
                    groups,
                })),
                asked_with_envs: RefCell::new(None),
                created: RefCell::new(Vec::new()),
                versions: RefCell::new(Vec::new()),
                refuse: RefCell::new(None),
            }
        }

        fn refusing(err: PlatformError) -> Self {
            let scripted = Scripted::with(Vec::new(), Vec::new());
            *scripted.refuse.borrow_mut() = Some(err);
            scripted
        }
    }

    impl Platform for Scripted {
        fn list(&self, _: &str, _: &[String]) -> Result<Vec<SecretKey>, PlatformError> {
            unreachable!("set does not list")
        }

        fn targets(&self, _: &str, _: &str, with_envs: bool) -> Result<Targets, PlatformError> {
            *self.asked_with_envs.borrow_mut() = Some(with_envs);
            Ok(self.targets.borrow().clone().expect("a scripted reply"))
        }

        fn create_group(
            &self,
            app_id: &str,
            key: &str,
            _: &Secret,
            coverage: &Coverage,
        ) -> Result<(), PlatformError> {
            if let Some(err) = self.refuse.borrow_mut().take() {
                return Err(err);
            }
            self.created
                .borrow_mut()
                .push((app_id.to_owned(), key.to_owned(), coverage.clone()));
            Ok(())
        }

        fn create_version(
            &self,
            group_id: &str,
            _: &Secret,
            etag: &str,
        ) -> Result<(), PlatformError> {
            if let Some(err) = self.refuse.borrow_mut().take() {
                return Err(err);
            }
            self.versions
                .borrow_mut()
                .push((group_id.to_owned(), etag.to_owned()));
            Ok(())
        }

        fn destroy_group(&self, _: &str) -> Result<(), PlatformError> {
            unreachable!("set does not destroy")
        }
    }

    /// Collects output instead of printing it.
    fn of_env(id: &str, name: &str) -> Selector {
        Selector::SpecificEnv {
            env: EnvRef {
                id: id.to_owned(),
                name: name.to_owned(),
            },
        }
    }

    /// Runs the cloud half with a fixed value, so the tests do not touch stdin.
    fn set_into(
        platform: &Scripted,
        types: &[EnvType],
        named: &[String],
    ) -> (Collected, Result<(), SecretError>) {
        let mut out = Collected::default();
        let target = Envs {
            types: types.to_vec(),
            named: named.to_vec(),
        };
        let result = set_cloud(
            "shop-a4b2",
            &Key::of("SigningKey", None).unwrap(),
            &target,
            platform,
            &mut out,
            || Ok(Secret::new("v")),
        );
        (out, result)
    }

    #[test]
    fn a_new_secret_creates_a_group_covering_what_was_asked_for() {
        let platform = Scripted::with(Vec::new(), Vec::new());
        let (out, result) = set_into(&platform, &[EnvType::Production], &[]);
        result.unwrap();

        let created = platform.created.borrow();
        assert_eq!(created.len(), 1);
        assert_eq!(created[0].0, "app_1", "the platform id, not the slug");
        assert_eq!(created[0].1, "SigningKey");
        assert_eq!(created[0].2.env_types, vec!["production"]);
        assert!(created[0].2.env_ids.is_empty());
        assert!(platform.versions.borrow().is_empty());
        assert!(out.lines[0].contains("set SigningKey for type:production"));
    }

    /// A group already covering exactly this gets a new version, which is what
    /// keeps its id and its overrides intact.
    #[test]
    fn an_exact_match_gets_a_new_version_with_its_etag() {
        let platform = Scripted::with(
            vec![group("secgrp_1", vec![of_type("production")])],
            Vec::new(),
        );
        let (out, result) = set_into(&platform, &[EnvType::Production], &[]);
        result.unwrap();

        assert_eq!(
            *platform.versions.borrow(),
            vec![("secgrp_1".to_owned(), ETAG.to_owned())]
        );
        assert!(platform.created.borrow().is_empty());
        assert!(out.lines[0].contains("updated SigningKey"));
    }

    /// Selector order is not meaningful, so a group covering the same set in
    /// another order is still the same group.
    #[test]
    fn a_match_ignores_the_order_of_the_selectors() {
        let platform = Scripted::with(
            vec![group(
                "secgrp_1",
                vec![of_type("local"), of_type("development")],
            )],
            Vec::new(),
        );
        let (_, result) = set_into(&platform, &[EnvType::Development, EnvType::Local], &[]);
        result.unwrap();
        assert_eq!(platform.versions.borrow().len(), 1);
    }

    /// A group covering more than was asked for is left alone: adding a version
    /// would change environments nobody named. The platform then refuses the
    /// new group, which is where the conflict report comes from.
    #[test]
    fn an_overlapping_group_is_not_reused() {
        let platform = Scripted::with(
            vec![group(
                "secgrp_1",
                vec![of_type("development"), of_type("local")],
            )],
            Vec::new(),
        );
        let (_, result) = set_into(&platform, &[EnvType::Development], &[]);
        result.unwrap();
        assert!(platform.versions.borrow().is_empty());
        assert_eq!(platform.created.borrow().len(), 1);
    }

    /// The label a named environment gets — `env:<name>` — has to be the same
    /// one the platform's selectors render to, or an existing override would
    /// never be recognised and every `set` would try to create a second group.
    #[test]
    fn an_existing_override_for_a_named_environment_is_recognised() {
        let platform = Scripted::with(
            vec![group("secgrp_1", vec![of_env("env_9", "staging")])],
            vec![EnvRef {
                id: "env_9".into(),
                name: "staging".into(),
            }],
        );
        let (out, result) = set_into(&platform, &[], &["staging".to_owned()]);
        result.unwrap();
        assert_eq!(
            *platform.versions.borrow(),
            vec![("secgrp_1".to_owned(), ETAG.to_owned())]
        );
        assert!(platform.created.borrow().is_empty());
        assert!(out.lines[0].contains("updated"));
    }

    #[test]
    fn resolves_an_environment_name_to_its_id() {
        let platform = Scripted::with(
            Vec::new(),
            vec![EnvRef {
                id: "env_9".into(),
                name: "staging".into(),
            }],
        );
        let (out, result) = set_into(&platform, &[], &["staging".to_owned()]);
        result.unwrap();

        assert_eq!(platform.created.borrow()[0].2.env_ids, vec!["env_9"]);
        assert_eq!(*platform.asked_with_envs.borrow(), Some(true));
        assert!(out.lines[0].contains("env:staging"));
    }

    /// The environment list is the expensive half of the query, so it is only
    /// requested when there is a name to resolve.
    #[test]
    fn does_not_fetch_environments_when_only_types_were_named() {
        let platform = Scripted::with(Vec::new(), Vec::new());
        let (_, result) = set_into(&platform, &[EnvType::Production], &[]);
        result.unwrap();
        assert_eq!(*platform.asked_with_envs.borrow(), Some(false));
    }

    #[test]
    fn a_misspelled_environment_is_reported_before_anything_is_written() {
        let platform = Scripted::with(
            Vec::new(),
            vec![EnvRef {
                id: "env_9".into(),
                name: "staging".into(),
            }],
        );
        let (_, result) = set_into(&platform, &[], &["stging".to_owned()]);
        let err = result.unwrap_err();
        assert!(matches!(err, SecretError::NoSuchEnv { .. }));
        assert!(platform.created.borrow().is_empty());
        // A typo is why one gets here, so the message names the environment it
        // was probably meant to be — the same answer a mistyped --service gets.
        assert!(
            err.to_string().contains("did you mean \"staging\"?"),
            "{err}"
        );
    }

    /// An override for a named environment coexists with its type's value, so
    /// both selectors can be set at once.
    #[test]
    fn sets_a_type_and_a_named_environment_together() {
        let platform = Scripted::with(
            Vec::new(),
            vec![EnvRef {
                id: "env_9".into(),
                name: "staging".into(),
            }],
        );
        let (_, result) = set_into(&platform, &[EnvType::Production], &["staging".to_owned()]);
        result.unwrap();
        let created = platform.created.borrow();
        assert_eq!(created[0].2.env_types, vec!["production"]);
        assert_eq!(created[0].2.env_ids, vec!["env_9"]);
    }

    /// The conflict payload is how a person learns that one value covers each
    /// environment. Losing it would leave only the platform's own prose.
    #[test]
    fn a_conflict_names_the_selectors_already_covered() {
        let err = conflict_error("SigningKey", "secgrp_9", &["type:development"]);
        let platform = Scripted::refusing(err);
        let (_, result) = set_into(&platform, &[EnvType::Development], &[]);

        let err = result.unwrap_err();
        match &err {
            SecretError::Conflict {
                key,
                covering,
                groups,
            } => {
                assert_eq!(key, "SigningKey");
                assert_eq!(covering, &vec!["type:development".to_owned()]);
                assert_eq!(groups, &vec!["secgrp_9".to_owned()]);
            }
            other => panic!("expected a conflict, got {other}"),
        }
        assert!(err.hint().unwrap().contains("--group"));
    }

    #[test]
    fn a_stale_etag_asks_for_a_retry() {
        let platform = Scripted::with(
            vec![group("secgrp_1", vec![of_type("production")])],
            Vec::new(),
        );
        *platform.refuse.borrow_mut() = Some(graphql_failure(
            "validation error: field etag: conflict: concurrent modification detected (etag mismatch)",
            serde_json::json!({}),
        ));
        let (_, result) = set_into(&platform, &[EnvType::Production], &[]);

        let err = result.unwrap_err();
        assert!(matches!(err, SecretError::Stale { .. }));
        assert!(err.hint().unwrap().contains("again"));
    }

    /// A refusal that is not one of ours keeps the platform's own advice.
    #[test]
    fn an_unrecognised_refusal_is_passed_through() {
        let platform = Scripted::refusing(PlatformError::Api(ApiError {
            status: 403,
            code: "permission_denied".to_owned(),
            detailed_error: String::new(),
            detail: None,
        }));
        let (_, result) = set_into(&platform, &[EnvType::Production], &[]);
        assert!(matches!(result, Err(SecretError::Platform(_))));
    }

    /// Development values do not reach the tests the platform runs during a
    /// build; those read the `local` pseudo-environment. Worth a remark,
    /// because the Go CLI's `--dev` bundled the two and hid the distinction.
    #[test]
    fn remarks_that_development_does_not_cover_build_time_tests() {
        let platform = Scripted::with(Vec::new(), Vec::new());
        let (out, result) = set_into(&platform, &[EnvType::Development], &[]);
        result.unwrap();
        assert!(
            out.notices.iter().any(|n| n.contains("--type local")),
            "{:?}",
            out.notices
        );
    }

    #[test]
    fn stays_quiet_when_local_is_covered_too() {
        let platform = Scripted::with(Vec::new(), Vec::new());
        let (out, result) = set_into(&platform, &[EnvType::Development, EnvType::Local], &[]);
        result.unwrap();
        assert!(out.notices.is_empty(), "{:?}", out.notices);
    }

    /// A service's own value is stored under the service's key and reported
    /// under the name the command line uses.
    #[test]
    fn a_service_s_secret_is_stored_under_its_service() {
        let platform = Scripted::with(Vec::new(), Vec::new());
        let mut out = Collected::default();
        let target = Envs {
            types: vec![EnvType::Production],
            named: Vec::new(),
        };
        set_cloud(
            "shop-a4b2",
            &Key::of("users.SigningKey", None).unwrap(),
            &target,
            &platform,
            &mut out,
            || Ok(Secret::new("v")),
        )
        .unwrap();

        let created = platform.created.borrow();
        assert_eq!(created[0].1, "users.SigningKey");
        assert!(
            out.lines
                .iter()
                .any(|l| l.contains("set users.SigningKey for type:production")),
            "{:?}",
            out.lines
        );
    }

    #[test]
    fn says_so_when_the_value_is_empty() {
        let platform = Scripted::with(Vec::new(), Vec::new());
        let mut out = Collected::default();
        let target = Envs {
            types: vec![EnvType::Production],
            named: Vec::new(),
        };
        set_cloud(
            "shop-a4b2",
            &Key::of("K", None).unwrap(),
            &target,
            &platform,
            &mut out,
            || Ok(Secret::new("")),
        )
        .unwrap();
        assert!(out.notices.iter().any(|n| n.contains("empty")));
    }

    // -- the user half ----------------------------------------------------

    fn user_into(scope: &Scope, value: &str) -> (tempfile::TempDir, Collected) {
        user_into_linked(scope, value, false)
    }

    fn user_into_linked(
        scope: &Scope,
        value: &str,
        linked: bool,
    ) -> (tempfile::TempDir, Collected) {
        let dir = tempfile::tempdir().unwrap();
        let mut editor = Editor::open(dir.path()).unwrap();
        let mut out = Collected::default();
        set_user(
            &mut editor,
            scope,
            "SigningKey",
            &Secret::new(value),
            &mut out,
            linked,
            dir.path(),
        )
        .unwrap();
        (dir, out)
    }

    #[test]
    fn a_user_secret_lands_in_the_file_and_is_read_back() {
        let (dir, out) = user_into(&Scope::Shared, "hunter2");
        let secrets = encore_lib::secrets_user::load(dir.path()).unwrap();
        assert_eq!(secrets.shared["SigningKey"], "hunter2");
        assert!(out.lines[0].contains("for every service"));
        assert!(out.notices[0].contains("secrets.user.toml"));
    }

    #[test]
    fn a_service_scoped_user_secret_names_its_service() {
        let (dir, out) = user_into(&Scope::Service("users".into()), "users-key");
        let secrets = encore_lib::secrets_user::load(dir.path()).unwrap();
        assert_eq!(secrets.services["users"]["SigningKey"], "users-key");
        assert!(out.lines[0].contains("for the users service"));
    }

    #[test]
    fn replacing_a_user_secret_says_it_updated_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut out = Collected::default();
        for _ in 0..2 {
            let mut editor = Editor::open(dir.path()).unwrap();
            set_user(
                &mut editor,
                &Scope::Shared,
                "SigningKey",
                &Secret::new("v"),
                &mut out,
                false,
                dir.path(),
            )
            .unwrap();
        }
        assert!(out.lines[0].contains("set SigningKey"));
        assert!(out.lines[1].contains("updated SigningKey"));
    }

    /// The point of the note: someone setting their first user secret may not know
    /// the shared alternative exists. It has to name what they gain by it —
    /// their teammates' local runs read those values too — or it is just a
    /// second spelling with no reason to prefer it.
    #[test]
    fn a_first_shared_user_secret_mentions_the_shared_alternative() {
        let (_, out) = user_into_linked(&Scope::Shared, "v", true);
        let note = out
            .notices
            .iter()
            .find(|n| n.contains("--type local"))
            .expect("the sharing note");
        assert!(note.contains("SigningKey"), "{note}");
        assert!(note.contains("team"), "{note}");
    }

    /// An app with no Encore Cloud behind it has nowhere to share to, so the
    /// note would only be noise.
    #[test]
    fn an_unlinked_app_is_not_told_about_sharing() {
        let (_, out) = user_into_linked(&Scope::Shared, "v", false);
        assert!(
            !out.notices.iter().any(|n| n.contains("--type local")),
            "{:?}",
            out.notices
        );
    }

    /// On a second `set` the choice has already been made, and a note every
    /// time is worse than none.
    #[test]
    fn replacing_a_value_does_not_repeat_the_note() {
        let dir = tempfile::tempdir().unwrap();
        let mut first = Collected::default();
        let mut second = Collected::default();
        for out in [&mut first, &mut second] {
            let mut editor = Editor::open(dir.path()).unwrap();
            set_user(
                &mut editor,
                &Scope::Shared,
                "SigningKey",
                &Secret::new("v"),
                out,
                true,
                dir.path(),
            )
            .unwrap();
        }
        assert!(first.notices.iter().any(|n| n.contains("--type local")));
        assert!(
            !second.notices.iter().any(|n| n.contains("--type local")),
            "{:?}",
            second.notices
        );
    }

    /// A service's own value is pointed at the service's own on Encore Cloud,
    /// never at an app-wide one, which would widen it to every service.
    #[test]
    fn a_service_scoped_user_secret_is_pointed_at_the_service_s_own_value() {
        let (_, out) = user_into_linked(&Scope::Service("users".into()), "v", true);
        assert!(
            out.notices
                .iter()
                .any(|n| n.contains("--type local users.")),
            "{:?}",
            out.notices
        );
    }

    /// Nothing this command prints may contain the value, on either channel.
    #[test]
    fn never_prints_the_value() {
        let (_, out) = user_into(&Scope::Shared, "hunter2");
        for text in out.lines.iter().chain(out.notices.iter()) {
            assert!(!text.contains("hunter2"), "{text}");
        }
    }

    // -- filling in what is missing ---------------------------------------

    fn key(written: &str) -> Key {
        Key::of(written, None).unwrap()
    }

    #[test]
    fn offers_only_the_keys_with_no_value_here() {
        let mut user = UserSecrets::default();
        user.shared.insert("ApiKey".into(), "v".into());
        user.services
            .entry("users".into())
            .or_default()
            .insert("Other".into(), "v".into());
        let wanted = without_a_value(
            vec![key("ApiKey"), key("Limits"), key("users.SigningKey")],
            &user,
        );
        assert_eq!(wanted, vec![key("Limits"), key("users.SigningKey")]);
    }

    /// Each value lands in its own key's namespace, and an empty answer leaves
    /// that secret alone.
    #[test]
    fn writes_the_values_given_and_skips_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let mut editor = Editor::open(dir.path()).unwrap();
        let mut out = Collected::default();
        let wanted = [key("ApiKey"), key("Limits"), key("users.SigningKey")];
        let written = fill(&wanted, &mut editor, &mut out, dir.path(), |key| {
            Ok(Secret::new(match key.name.as_str() {
                "Limits" => "",
                _ => "hunter2",
            }))
        })
        .unwrap();

        assert_eq!(written, 2);
        let secrets = secrets_user::load(dir.path()).unwrap();
        assert_eq!(secrets.shared["ApiKey"], "hunter2");
        assert!(!secrets.shared.contains_key("Limits"));
        assert_eq!(secrets.services["users"]["SigningKey"], "hunter2");
        assert!(
            out.lines[1].contains("for the users service"),
            "{:?}",
            out.lines
        );
        for text in out.lines.iter().chain(out.notices.iter()) {
            assert!(!text.contains("hunter2"), "{text}");
        }
    }

    #[test]
    fn skipping_everything_writes_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut editor = Editor::open(dir.path()).unwrap();
        let mut out = Collected::default();
        let written = fill(&[key("ApiKey")], &mut editor, &mut out, dir.path(), |_| {
            Ok(Secret::new(""))
        })
        .unwrap();
        assert_eq!(written, 0);
        assert!(!dir.path().join(secrets_user::FILE).exists());
    }

    #[test]
    fn says_so_when_nothing_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let mut editor = Editor::open(dir.path()).unwrap();
        let mut out = Collected::default();
        fill(&[], &mut editor, &mut out, dir.path(), |_| {
            unreachable!("nothing to ask about")
        })
        .unwrap();
        assert!(out.lines[0].contains("has a value"), "{:?}", out.lines);
    }

    /// The Go CLI's `--dev` covered the three types a developer's value is
    /// read through, and `--prod` the one that is not.
    #[test]
    fn the_legacy_shorthands_spell_out_their_types() {
        let dev = Set {
            dev: true,
            ..Set::default()
        };
        assert_eq!(dev.types(), ["development", "preview", "local"]);
        let both = Set {
            types: vec!["local".to_owned()],
            prod: true,
            ..Set::default()
        };
        assert_eq!(both.types(), ["local", "production"]);
    }

    #[test]
    fn a_flag_with_no_secret_to_apply_to_is_refused() {
        let args = Set {
            dev: true,
            ..Set::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let err = execute(dir.path(), &args).unwrap_err();
        assert!(
            matches!(err, SecretError::NameRequiredFor { flag: "--type" }),
            "{err:?}"
        );
    }

    /// `--undeclared` skips checking the service, but not that no service
    /// can be named `shared`, whose table holds the app-wide values: nothing
    /// is written there as a service's.
    #[test]
    fn an_undeclared_value_is_not_written_for_a_reserved_service_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("encore.app.json"), "{}").unwrap();
        let args = Set {
            name: Some("SigningKey".to_owned()),
            service: Some("shared".to_owned()),
            undeclared: true,
            ..Set::default()
        };
        let err = execute(dir.path(), &args).unwrap_err();
        assert!(
            matches!(err, SecretError::ReservedService { .. }),
            "{err:?}"
        );
        assert!(!dir.path().join(secrets_user::FILE).exists());
    }

    fn graphql_failure(message: &str, extensions: serde_json::Value) -> PlatformError {
        use encore_platform::graphql::{GraphQlError, GraphQlErrors};
        let error: GraphQlError = serde_json::from_value(serde_json::json!({
            "message": message,
            "extensions": extensions,
        }))
        .unwrap();
        PlatformError::GraphQl {
            operation: "CreateSecretGroup".to_owned(),
            errors: GraphQlErrors(vec![error]),
        }
    }

    fn conflict_error(key: &str, group_id: &str, selectors: &[&str]) -> PlatformError {
        graphql_failure(
            "secret group conflicts",
            serde_json::json!({"conflict": {
                "AppID": "app_1",
                "Key": key,
                "Conflicts": [{"GroupID": group_id, "Conflicts": selectors}]
            }}),
        )
    }
}
