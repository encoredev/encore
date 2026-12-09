//! `encore secret unset` — taking a value away, from either home.
//!
//! The mirror of `set`, deliberately: it takes the same target flags and reads
//! them with the same code, so whatever `set --type dev` wrote, `unset --type
//! dev` removes. Without a flag it drops this machine's user secret, which is also
//! how you *stop* overriding — with the entry gone, the secret falls back to
//! whatever Encore Cloud supplies.
//!
//! # Why naming a partial set is refused
//!
//! On Encore Cloud a value covers a *set* of environments, and removing it
//! removes it from all of them. So the match has to be exact — the same rule
//! `set` uses to decide whether to add a version to an existing group. Naming
//! `--type dev` when the value also covers `local` reports the near miss rather
//! than removing more than was asked for, and `--group` takes the id straight
//! for the cases where naming the whole set is awkward.
//!
//! # Why the name is not checked against the app first
//!
//! `set` refuses a name the app does not declare, because a value nothing reads
//! is a mistake. Here it is the usual case: the secret was removed from the
//! code and its value is the leftover being cleared out. So whatever is stored
//! under the key is removed, declared or not, and the declarations are only
//! consulted when nothing was — to say that a bare name is a service's secret,
//! which is a better answer than "no value".

use std::path::Path;

use clap::Args;
use encore_lib::secrets_user::{Editor, Scope};
use encore_platform::secrets::GROUP_ID_PREFIX;

use super::target::{Envs, Flags, Target};
use super::{
    Answer, Confirm, Key, Located, Out, Platform, SecretError, Streams, Terminal, refused, scoped,
    shown_path,
};
use crate::session::Session;

/// The arguments `encore secret unset` takes.
#[derive(Debug, Default, Args)]
pub struct Unset {
    /// Secret name
    ///
    /// A bare name refers to an app-wide secret; write `service.Name` or pass
    /// --service for a service-scoped secret.
    #[arg(value_name = "NAME")]
    pub name: String,

    /// Remove the local user secret from `secrets.user.toml` (default)
    ///
    /// Once removed, the secret falls back to the Encore Platform. Distinct from `--type local`.
    #[arg(long)]
    pub user: bool,

    /// Remove a secret scoped to this service instead of app-wide (same as `service.Name`)
    #[arg(short, long, value_name = "SERVICE")]
    pub service: Option<String>,

    /// Environment types covered by the value to remove (comma-separated)
    ///
    /// Must match the exact set of environments the value covers.
    #[arg(
        short = 't',
        long = "type",
        value_name = "TYPES",
        value_delimiter = ','
    )]
    pub types: Vec<String>,

    /// Specific environments covered by the value to remove (comma-separated)
    #[arg(short = 'e', long = "env", value_name = "NAMES", value_delimiter = ',')]
    pub envs: Vec<String>,

    /// Remove a secret value by group ID (from `encore secret list <name>`)
    ///
    /// Removes the value from every environment in that group.
    #[arg(
        long,
        value_name = "GROUP-ID",
        conflicts_with_all = ["user", "service", "types", "envs"]
    )]
    pub group: Option<String>,

    /// Skip confirmation prompt when removing a value from the Encore Platform
    #[arg(short, long)]
    pub yes: bool,
}

/// The arguments `encore secret delete` takes.
#[derive(Debug, Default, Args)]
pub struct Delete {
    /// Group ID of the secret value to remove (from `encore secret list <name>`)
    #[arg(value_name = "GROUP-ID")]
    pub id: String,

    /// Skip confirmation prompt
    #[arg(short, long)]
    pub yes: bool,
}

/// Runs `encore secret unset`.
pub fn run(args: Unset) -> anyhow::Result<()> {
    let cwd = std::env::current_dir()?;
    match execute(&cwd, &args) {
        Ok(()) => Ok(()),
        Err(err) => crate::report::fail(&err),
    }
}

/// Runs `encore secret delete`.
pub fn run_delete(args: Delete) -> anyhow::Result<()> {
    let cwd = std::env::current_dir()?;
    match execute_delete(&cwd, &args) {
        Ok(()) => Ok(()),
        Err(err) => crate::report::fail(&err),
    }
}

fn execute_delete(cwd: &Path, args: &Delete) -> Result<(), SecretError> {
    check_group_id(&args.id)?;
    let located = Located::find::<SecretError>(cwd)?;
    let app = located.linked()?.to_owned();
    let cloud = Session::connect::<SecretError>()?;
    let key = owner_of(&app, &args.id, &cloud)?;
    let mut out = Streams::detect();
    unset_group(&app, &key, &args.id, args.yes, &cloud, &Terminal, &mut out)
}

/// The secret that `group_id` is a value of.
///
/// `delete` is given an id and nothing else, where `unset --group` is given the
/// name to check it against. Looking the name up puts both through the same
/// confirmation, which is the one that says what the value covers.
fn owner_of(app: &str, group_id: &str, platform: &dyn Platform) -> Result<Key, SecretError> {
    platform
        .list(app, &[])?
        .into_iter()
        .find(|secret| secret.groups.iter().any(|group| group.id == group_id))
        .map(|secret| Key::of_cloud(&secret.key))
        .ok_or_else(|| SecretError::NoSuchGroup {
            id: group_id.to_owned(),
        })
}

fn execute(cwd: &Path, args: &Unset) -> Result<(), SecretError> {
    let key = Key::of(&args.name, args.service.as_deref())?;
    let located = Located::find::<SecretError>(cwd)?;
    let mut out = Streams::detect();

    // Read before the target flags rather than as one of them: an id names a
    // value outright, so there is no set of environments to resolve and nothing
    // for `Target` to decide. clap has already refused it alongside the flags
    // that would have decided something.
    //
    // Nor is the name checked against the app: the id is checked against the
    // secret's own values below, which is the stricter test.
    if let Some(group_id) = &args.group {
        check_group_id(group_id)?;
        let app = located.linked()?.to_owned();
        let cloud = Session::connect::<SecretError>()?;
        return unset_group(&app, &key, group_id, args.yes, &cloud, &Terminal, &mut out);
    }

    let target = Target::of(Flags {
        name: &key.name,
        user: args.user,
        service: key.service.as_deref(),
        types: &args.types,
        envs: &args.envs,
    })?;

    let removed = match target {
        Target::User { scope } => {
            let mut editor = Editor::open(&located.root)?;
            unset_user(&mut editor, &scope, &key.name, &mut out, cwd)
        }
        Target::Cloud(envs) => {
            let app = located.linked()?.to_owned();
            let cloud = Session::connect::<SecretError>()?;
            unset_cloud(&app, &key, &envs, args.yes, &cloud, &Terminal, &mut out)
        }
    };
    match removed {
        Err(err @ (SecretError::NoUserValue { .. } | SecretError::NoCloudValue { .. })) => {
            Err(likelier_mistake(&located, &key).unwrap_or(err))
        }
        other => other,
    }
}

/// What probably went wrong when `key` had no value to remove: the key itself.
///
/// A bare name that only a service declares, or a service that does not exist,
/// explains the missing value better than its absence does. Anything else the
/// check could say — the app has errors, the name is simply not declared — does
/// not, so the absence is what gets reported.
fn likelier_mistake(located: &Located, key: &Key) -> Option<SecretError> {
    match located.check_declared(key, false) {
        Err(
            err @ (SecretError::Undefined {
                elsewhere: true, ..
            }
            | SecretError::NoSuchService { .. }),
        ) => Some(err),
        _ => None,
    }
}

/// Checks the argument is a group id and not, say, a secret name.
fn check_group_id(id: &str) -> Result<(), SecretError> {
    if id.starts_with(GROUP_ID_PREFIX) {
        return Ok(());
    }
    Err(SecretError::NotAGroupId { id: id.to_owned() })
}

/// Removes the value with `group_id` from Encore Cloud, erasing what it held.
///
/// The id is checked against the secret's own groups first. An id is opaque and
/// usually pasted, so one belonging to another secret looks exactly as right as
/// the intended one — and the platform would take it, erasing a value nobody
/// asked about. The name is required for precisely that: it is what the id gets
/// checked against, and `encore secret list <name>` is where the id came from.
fn unset_group(
    app: &str,
    key: &Key,
    group_id: &str,
    assume_yes: bool,
    platform: &dyn Platform,
    ask: &dyn Confirm,
    out: &mut dyn Out,
) -> Result<(), SecretError> {
    let name = key.to_string();
    let name = name.as_str();
    let targets = platform
        .targets(app, &key.cloud_key(), false)
        .map_err(|err| refused(name, err))?;

    let held = targets
        .groups
        .iter()
        .filter(|group| group.is_live())
        .find(|group| group.id == group_id);
    let Some(group) = held else {
        return Err(SecretError::NotThisSecrets {
            id: group_id.to_owned(),
            name: name.to_owned(),
        });
    };

    // Named in the question even though it was not how the value was chosen:
    // the id says nothing about reach, and the reach is what there is to be sure
    // about.
    let covering = super::listed(&group.selector_set());
    if !assume_yes {
        match ask.confirm(&format!(
            "Remove {name} for {covering} from the Encore Platform? The value cannot be recovered."
        )) {
            Answer::Yes => {}
            Answer::No => {
                out.notice("nothing was removed");
                return Ok(());
            }
            Answer::NobodyToAsk => {
                return Err(SecretError::NeedsYes {
                    id: group_id.to_owned(),
                });
            }
        }
    }

    platform
        .destroy_group(group_id)
        .map_err(|err| refused(name, err))?;

    let done = format!(
        "{} removed {name} for {covering} from the Encore Platform",
        out.tick()
    );
    out.line(&done);
    Ok(())
}

/// Removes a value from Encore Cloud, erasing what it held.
fn unset_cloud(
    app: &str,
    key: &Key,
    target: &Envs,
    assume_yes: bool,
    platform: &dyn Platform,
    ask: &dyn Confirm,
    out: &mut dyn Out,
) -> Result<(), SecretError> {
    let name = key.to_string();
    let name = name.as_str();
    let targets = platform
        .targets(app, &key.cloud_key(), !target.named.is_empty())
        .map_err(|err| refused(name, err))?;

    // Checked before the match so a misspelled environment is reported as a
    // typo rather than as a value that does not exist.
    for env in &target.named {
        if targets.env_id(env).is_none() {
            return Err(SecretError::NoSuchEnv {
                app: app.to_owned(),
                env: env.clone(),
                found: targets.env_names(),
            });
        }
    }

    let wanted = target.labels();
    let Some(group) = targets.matching_group(&wanted) else {
        return Err(SecretError::NoCloudValue {
            name: name.to_owned(),
            covering: wanted.clone(),
            holders: near_misses(&targets, &wanted),
        });
    };
    let group_id = group.id.clone();

    if !assume_yes {
        match ask.confirm(&format!(
            "Remove {name} for {} from the Encore Platform? The value cannot be recovered.",
            wanted.join(", ")
        )) {
            Answer::Yes => {}
            Answer::No => {
                out.notice("nothing was removed");
                return Ok(());
            }
            Answer::NobodyToAsk => return Err(SecretError::NeedsYes { id: group_id }),
        }
    }

    platform
        .destroy_group(&group_id)
        .map_err(|err| refused(name, err))?;

    let done = format!(
        "{} removed {name} for {} from the Encore Platform",
        out.tick(),
        wanted.join(", ")
    );
    out.line(&done);
    Ok(())
}

/// Live groups covering some of `wanted` but not exactly it, rendered for the
/// error that reports the near miss.
fn near_misses(targets: &encore_platform::secrets::Targets, wanted: &[String]) -> Vec<String> {
    targets
        .groups
        .iter()
        .filter(|group| group.is_live())
        .filter_map(|group| {
            let selectors = group.selector_set();
            let overlaps = selectors.iter().any(|s| wanted.contains(s));
            (overlaps && selectors != wanted)
                .then(|| format!("{} ({})", group.id, super::listed(&selectors)))
        })
        .collect()
}

/// Removes a user secret from `secrets.user.toml`.
fn unset_user(
    editor: &mut Editor,
    scope: &Scope,
    name: &str,
    out: &mut dyn Out,
    cwd: &Path,
) -> Result<(), SecretError> {
    // Reported rather than treated as success: "there was nothing to remove" and
    // "it is gone now" look the same afterwards, and only one of them means the
    // right service was named.
    if editor.unset(scope, name).is_none() {
        return Err(SecretError::NoUserValue {
            name: name.to_owned(),
            scope: scoped(scope),
        });
    }
    editor.save()?;

    let done = format!(
        "{} removed {name}{} from this machine",
        out.tick(),
        scoped(scope)
    );
    out.line(&done);
    let written = format!("written to {}", shown_path(editor.path(), cwd));
    out.notice(&written);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::Collected;
    use crate::report::Hint;
    use crate::secret::test_double::{group, of_env, of_type};
    use encore_lib::secrets_user::{self, FILE};
    use encore_platform::secrets::EnvType;

    fn with_file(contents: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        // `execute` locates the app before it edits anything, so the marker has
        // to be there for the tests that go through it.
        std::fs::write(dir.path().join("encore.app.json"), "{}").unwrap();
        std::fs::write(dir.path().join(FILE), contents).unwrap();
        dir
    }

    fn unset_in(dir: &Path, scope: &Scope, name: &str) -> (Collected, Result<(), SecretError>) {
        let mut editor = Editor::open(dir).unwrap();
        let mut out = Collected::default();
        let result = unset_user(&mut editor, scope, name, &mut out, dir);
        (out, result)
    }

    #[test]
    fn removes_a_shared_value() {
        let dir = with_file("[shared]\nGone = \"v\"\nKept = \"w\"\n");
        let (out, result) = unset_in(dir.path(), &Scope::Shared, "Gone");
        result.unwrap();

        let secrets = secrets_user::load(dir.path()).unwrap();
        assert!(!secrets.shared.contains_key("Gone"));
        assert_eq!(secrets.shared["Kept"], "w");
        assert!(out.lines[0].contains("removed Gone"));
    }

    #[test]
    fn removes_a_service_scoped_value_and_names_the_service() {
        let dir = with_file("[users]\nAPIKey = \"v\"\n");
        let (out, result) = unset_in(dir.path(), &Scope::Service("users".into()), "APIKey");
        result.unwrap();

        assert!(secrets_user::load(dir.path()).unwrap().is_empty());
        assert!(out.lines[0].contains("for the users service"));
    }

    /// The shared and per-service namespaces are separate, so unsetting one must
    /// not reach into the other.
    #[test]
    fn a_shared_value_is_not_removed_by_naming_a_service() {
        let dir = with_file("[shared]\nAPIKey = \"shared\"\n[users]\nAPIKey = \"svc\"\n");
        let (_, result) = unset_in(dir.path(), &Scope::Service("users".into()), "APIKey");
        result.unwrap();

        let secrets = secrets_user::load(dir.path()).unwrap();
        assert_eq!(secrets.shared["APIKey"], "shared");
        assert!(secrets.services.get("users").is_none_or(|s| s.is_empty()));
    }

    /// Otherwise a typo'd service name reports success while the value stays.
    #[test]
    fn nothing_to_remove_is_reported_not_ignored() {
        let dir = with_file("[shared]\nA = \"v\"\n");
        let (out, result) = unset_in(dir.path(), &Scope::Service("users".into()), "A");
        let err = result.unwrap_err();
        assert!(matches!(err, SecretError::NoUserValue { .. }));
        assert!(err.to_string().contains("users"));
        assert!(err.hint().unwrap().contains("--user"));
        assert!(out.lines.is_empty());
    }

    #[test]
    fn an_absent_file_has_nothing_to_remove() {
        let dir = tempfile::tempdir().unwrap();
        let (_, result) = unset_in(dir.path(), &Scope::Shared, "A");
        assert!(matches!(result, Err(SecretError::NoUserValue { .. })));
    }

    /// The user secrets are the default target, so a bare `unset` removes one —
    /// `--user` only makes that explicit.
    #[test]
    fn the_flag_is_optional_and_changes_nothing() {
        let dir = with_file("[shared]\nA = \"v\"\n");
        for explicit in [false, true] {
            std::fs::write(dir.path().join(FILE), "[shared]\nA = \"v\"\n").unwrap();
            let args = Unset {
                name: "A".to_owned(),
                user: explicit,
                ..Unset::default()
            };
            execute(dir.path(), &args).unwrap();
            assert!(secrets_user::load(dir.path()).unwrap().is_empty());
        }
    }

    /// `[shared]` holds the app-wide values, and no service is named
    /// `shared`: `--service shared` is refused rather than taken to mean that
    /// table, so it removes nothing.
    #[test]
    fn a_reserved_service_name_removes_no_app_wide_value() {
        let dir = with_file("[shared]\nA = \"v\"\n");
        let args = Unset {
            name: "A".to_owned(),
            service: Some("shared".to_owned()),
            ..Unset::default()
        };
        let err = execute(dir.path(), &args).unwrap_err();
        assert!(
            matches!(err, SecretError::ReservedService { .. }),
            "{err:?}"
        );
        assert_eq!(secrets_user::load(dir.path()).unwrap().shared["A"], "v");
    }

    // -- the cloud half ---------------------------------------------------

    use encore_platform::secrets::{Coverage, EnvRef, Group, SecretKey, Targets};
    use encore_platform::{PlatformError, Secret};
    use std::cell::{Cell, RefCell};

    struct Scripted {
        targets: Targets,
        destroyed: RefCell<Vec<String>>,
        asked_with_envs: Cell<Option<bool>>,
    }

    impl Scripted {
        fn holding(groups: Vec<Group>, envs: Vec<EnvRef>) -> Self {
            Scripted {
                targets: Targets {
                    app_id: "app_1".into(),
                    envs,
                    groups,
                },
                destroyed: RefCell::new(Vec::new()),
                asked_with_envs: Cell::new(None),
            }
        }
    }

    impl Platform for Scripted {
        /// Only `delete` lists, to find the secret an id belongs to.
        fn list(&self, _: &str, _: &[String]) -> Result<Vec<SecretKey>, PlatformError> {
            Ok(vec![SecretKey {
                key: "SigningKey".to_owned(),
                groups: self.targets.groups.clone(),
            }])
        }

        fn targets(&self, _: &str, _: &str, with_envs: bool) -> Result<Targets, PlatformError> {
            self.asked_with_envs.set(Some(with_envs));
            Ok(self.targets.clone())
        }

        fn create_group(
            &self,
            _: &str,
            _: &str,
            _: &Secret,
            _: &Coverage,
        ) -> Result<(), PlatformError> {
            unreachable!("unset does not create")
        }

        fn create_version(&self, _: &str, _: &Secret, _: &str) -> Result<(), PlatformError> {
            unreachable!("unset does not create")
        }

        fn destroy_group(&self, group_id: &str) -> Result<(), PlatformError> {
            self.destroyed.borrow_mut().push(group_id.to_owned());
            Ok(())
        }
    }

    /// `delete` is given only an id, so the secret it belongs to is looked up.
    #[test]
    fn delete_finds_the_secret_an_id_belongs_to() {
        let platform = Scripted::holding(
            vec![group("secgrp_1", vec![of_type("production")])],
            Vec::new(),
        );
        assert_eq!(
            owner_of("shop-a4b2", "secgrp_1", &platform).unwrap(),
            Key::of("SigningKey", None).unwrap()
        );
        let err = owner_of("shop-a4b2", "secgrp_9", &platform).unwrap_err();
        assert!(matches!(err, SecretError::NoSuchGroup { .. }), "{err:?}");
        assert!(err.hint().unwrap().contains("encore secret list"));
    }

    /// The usual reason to unset: the secret is gone from the code and its
    /// value is what is left. Nothing has to be said to allow that.
    #[test]
    fn removes_a_value_whose_secret_the_app_no_longer_declares() {
        let dir = with_file("[shared]\nA = \"v\"\n");
        let args = Unset {
            name: "A".to_owned(),
            ..Unset::default()
        };
        execute(dir.path(), &args).unwrap();
        assert!(secrets_user::load(dir.path()).unwrap().is_empty());
    }

    /// An app whose `users` service declares `SigningKey` as its own, with a
    /// value stored for it.
    fn app_with_a_service_secret() -> tempfile::TempDir {
        let dir = with_file("[users]\nSigningKey = \"v\"\n");
        let users = dir.path().join("users");
        std::fs::create_dir_all(users.join("src")).unwrap();
        std::fs::write(
            users.join("encore.service.json"),
            r#"{"name": "users", "lang": "rust"}"#,
        )
        .unwrap();
        std::fs::write(
            users.join("src/main.rs"),
            "use encore::secrets::Secret;\n\
             static SIGNING_KEY: Secret = Secret::new(\"SigningKey\");\n",
        )
        .unwrap();
        dir
    }

    /// With nothing under the bare key, the declarations say why: it is the
    /// service's secret. That is reported instead of the absence.
    #[test]
    fn a_bare_name_with_no_value_is_pointed_at_the_service_that_declares_it() {
        let dir = app_with_a_service_secret();
        let args = Unset {
            name: "SigningKey".to_owned(),
            ..Unset::default()
        };
        let err = execute(dir.path(), &args).unwrap_err();
        assert!(matches!(err, SecretError::Undefined { .. }), "{err:?}");
        assert!(err.hint().unwrap().contains("--service users"));
        assert!(!secrets_user::load(dir.path()).unwrap().is_empty());
    }

    /// A name nothing declares and nothing holds is just a value that is not
    /// there; "undefined" would be answering a question nobody asked.
    #[test]
    fn a_name_with_no_value_and_no_declaration_is_reported_as_no_value() {
        let dir = app_with_a_service_secret();
        let args = Unset {
            name: "Elsewhere".to_owned(),
            ..Unset::default()
        };
        let err = execute(dir.path(), &args).unwrap_err();
        assert!(matches!(err, SecretError::NoUserValue { .. }), "{err:?}");
    }

    struct Answering {
        answer: Answer,
        asked: RefCell<Vec<String>>,
    }

    impl Answering {
        fn saying(answer: Answer) -> Self {
            Answering {
                answer,
                asked: RefCell::new(Vec::new()),
            }
        }
    }

    impl Confirm for Answering {
        fn confirm(&self, prompt: &str) -> Answer {
            self.asked.borrow_mut().push(prompt.to_owned());
            self.answer
        }
    }

    fn unset_cloud_into(
        platform: &Scripted,
        types: &[EnvType],
        named: &[String],
        answer: Answer,
        assume_yes: bool,
    ) -> (Collected, Answering, Result<(), SecretError>) {
        let ask = Answering::saying(answer);
        let mut out = Collected::default();
        let target = Envs {
            types: types.to_vec(),
            named: named.to_vec(),
        };
        let result = unset_cloud(
            "shop-a4b2",
            &Key::of("SigningKey", None).unwrap(),
            &target,
            assume_yes,
            platform,
            &ask,
            &mut out,
        );
        (out, ask, result)
    }

    /// The mirror of `set --type prod`: the group covering exactly that is the
    /// one removed.
    #[test]
    fn removes_the_group_covering_exactly_what_was_named() {
        let platform = Scripted::holding(
            vec![
                group("secgrp_1", vec![of_type("production")]),
                group("secgrp_2", vec![of_type("development")]),
            ],
            Vec::new(),
        );
        let (out, ask, result) =
            unset_cloud_into(&platform, &[EnvType::Production], &[], Answer::Yes, false);
        result.unwrap();

        assert_eq!(*platform.destroyed.borrow(), vec!["secgrp_1".to_owned()]);
        assert!(ask.asked.borrow()[0].contains("type:production"));
        assert!(out.lines[0].contains("removed SigningKey for type:production"));
    }

    /// Selector order is not meaningful, so naming the same set another way is
    /// still the same value.
    #[test]
    fn the_match_ignores_the_order_the_set_was_named_in() {
        let platform = Scripted::holding(
            vec![group(
                "secgrp_1",
                vec![of_type("local"), of_type("development")],
            )],
            Vec::new(),
        );
        let (_, _, result) = unset_cloud_into(
            &platform,
            &[EnvType::Development, EnvType::Local],
            &[],
            Answer::Yes,
            true,
        );
        result.unwrap();
        assert_eq!(platform.destroyed.borrow().len(), 1);
    }

    /// The safety property of the whole design: removing a value removes it from
    /// every environment it covers, so naming part of the set must not remove it.
    #[test]
    fn naming_part_of_a_set_removes_nothing_and_reports_the_near_miss() {
        let platform = Scripted::holding(
            vec![group(
                "secgrp_1",
                vec![of_type("development"), of_type("local")],
            )],
            Vec::new(),
        );
        let (_, ask, result) =
            unset_cloud_into(&platform, &[EnvType::Development], &[], Answer::Yes, true);

        let err = result.unwrap_err();
        assert!(platform.destroyed.borrow().is_empty());
        assert!(ask.asked.borrow().is_empty(), "must not even ask");
        match &err {
            SecretError::NoCloudValue { holders, .. } => {
                assert_eq!(holders.len(), 1);
                assert!(holders[0].contains("secgrp_1"));
                assert!(holders[0].contains("type:local"), "{:?}", holders);
            }
            other => panic!("expected a near miss, got {other}"),
        }
        assert!(err.hint().unwrap().contains("--group"));
    }

    #[test]
    fn a_secret_with_no_cloud_value_says_so_plainly() {
        let platform = Scripted::holding(Vec::new(), Vec::new());
        let (_, _, result) =
            unset_cloud_into(&platform, &[EnvType::Production], &[], Answer::Yes, true);
        let err = result.unwrap_err();
        match &err {
            SecretError::NoCloudValue { holders, .. } => assert!(holders.is_empty()),
            other => panic!("expected no value, got {other}"),
        }
        assert!(err.hint().unwrap().contains("list"));
    }

    /// An override for one environment is its own group, and removing it leaves
    /// the type-level value alone.
    #[test]
    fn removes_a_named_environments_override_only() {
        let platform = Scripted::holding(
            vec![
                group("secgrp_1", vec![of_type("production")]),
                group("secgrp_2", vec![of_env("staging")]),
            ],
            vec![EnvRef {
                id: "env_staging".into(),
                name: "staging".into(),
            }],
        );
        let (_, _, result) =
            unset_cloud_into(&platform, &[], &["staging".to_owned()], Answer::Yes, true);
        result.unwrap();
        assert_eq!(*platform.destroyed.borrow(), vec!["secgrp_2".to_owned()]);
        assert_eq!(platform.asked_with_envs.get(), Some(true));
    }

    #[test]
    fn a_misspelled_environment_is_reported_as_a_typo() {
        let platform = Scripted::holding(
            Vec::new(),
            vec![EnvRef {
                id: "env_staging".into(),
                name: "staging".into(),
            }],
        );
        let (_, _, result) =
            unset_cloud_into(&platform, &[], &["stging".to_owned()], Answer::Yes, true);
        let err = result.unwrap_err();
        assert!(matches!(err, SecretError::NoSuchEnv { .. }));
        assert!(platform.destroyed.borrow().is_empty());
        assert!(
            err.to_string().contains("did you mean \"staging\"?"),
            "{err}"
        );
    }

    /// The environment list is the expensive half of the query, so it is only
    /// requested when there is a name to resolve.
    #[test]
    fn does_not_fetch_environments_when_only_types_were_named() {
        let platform = Scripted::holding(
            vec![group("secgrp_1", vec![of_type("production")])],
            Vec::new(),
        );
        let (_, _, result) =
            unset_cloud_into(&platform, &[EnvType::Production], &[], Answer::Yes, true);
        result.unwrap();
        assert_eq!(platform.asked_with_envs.get(), Some(false));
    }

    #[test]
    fn declining_removes_nothing() {
        let platform = Scripted::holding(
            vec![group("secgrp_1", vec![of_type("production")])],
            Vec::new(),
        );
        let (out, _, result) =
            unset_cloud_into(&platform, &[EnvType::Production], &[], Answer::No, false);
        result.unwrap();
        assert!(platform.destroyed.borrow().is_empty());
        assert!(out.lines.is_empty());
        assert!(out.notices[0].contains("nothing was removed"));
    }

    #[test]
    fn yes_skips_the_question() {
        let platform = Scripted::holding(
            vec![group("secgrp_1", vec![of_type("production")])],
            Vec::new(),
        );
        let (_, ask, result) =
            unset_cloud_into(&platform, &[EnvType::Production], &[], Answer::No, true);
        result.unwrap();
        assert!(ask.asked.borrow().is_empty());
        assert_eq!(platform.destroyed.borrow().len(), 1);
    }

    /// A pipe cannot answer a prompt, and exiting successfully having removed
    /// nothing would read as success in a script.
    #[test]
    fn a_script_that_cannot_be_asked_is_told_about_yes() {
        let platform = Scripted::holding(
            vec![group("secgrp_1", vec![of_type("production")])],
            Vec::new(),
        );
        let (_, _, result) = unset_cloud_into(
            &platform,
            &[EnvType::Production],
            &[],
            Answer::NobodyToAsk,
            false,
        );
        let err = result.unwrap_err();
        assert!(matches!(err, SecretError::NeedsYes { .. }));
        assert!(err.hint().unwrap().contains("--yes"));
        assert!(platform.destroyed.borrow().is_empty());
    }

    /// An archived group resolves nowhere, so it is not what `unset` should
    /// find — nor should it be reported as a near miss.
    #[test]
    fn an_archived_group_is_neither_matched_nor_blamed() {
        let mut archived = group("secgrp_1", vec![of_type("production")]);
        archived.archived_at = Some("2024-01-01T00:00:00Z".to_owned());
        let platform = Scripted::holding(vec![archived], Vec::new());
        let (_, _, result) =
            unset_cloud_into(&platform, &[EnvType::Production], &[], Answer::Yes, true);
        match result.unwrap_err() {
            SecretError::NoCloudValue { holders, .. } => assert!(holders.is_empty()),
            other => panic!("expected no value, got {other}"),
        }
    }

    // -- naming a value by its id -----------------------------------------

    fn unset_group_into(
        platform: &Scripted,
        group_id: &str,
        answer: Answer,
        assume_yes: bool,
    ) -> (Collected, Answering, Result<(), SecretError>) {
        let ask = Answering::saying(answer);
        let mut out = Collected::default();
        let result = unset_group(
            "shop-a4b2",
            &Key::of("SigningKey", None).unwrap(),
            group_id,
            assume_yes,
            platform,
            &ask,
            &mut out,
        );
        (out, ask, result)
    }

    /// The point of the flag: a set awkward to spell is named by its id
    /// instead, and the same value comes out.
    #[test]
    fn removes_the_group_named_by_id() {
        let platform = Scripted::holding(
            vec![
                group("secgrp_1", vec![of_type("production")]),
                group("secgrp_2", vec![of_type("development"), of_type("local")]),
            ],
            Vec::new(),
        );
        let (out, _, result) = unset_group_into(&platform, "secgrp_2", Answer::Yes, false);
        result.unwrap();
        assert_eq!(*platform.destroyed.borrow(), vec!["secgrp_2".to_owned()]);
        assert!(out.lines[0].contains("removed SigningKey"));
    }

    /// What the old `destroy` could not do: an id is opaque and usually pasted,
    /// so one belonging to another secret looks exactly as right as the
    /// intended one. Sending it would erase a value nobody asked about.
    #[test]
    fn refuses_an_id_belonging_to_another_secret() {
        let platform = Scripted::holding(
            vec![group("secgrp_1", vec![of_type("production")])],
            Vec::new(),
        );
        let (_, ask, result) = unset_group_into(&platform, "secgrp_9", Answer::Yes, true);
        let err = result.unwrap_err();
        assert!(matches!(err, SecretError::NotThisSecrets { .. }));
        assert!(platform.destroyed.borrow().is_empty());
        assert!(ask.asked.borrow().is_empty(), "must not even ask");
        assert!(err.hint().unwrap().contains("list"));
    }

    /// An archived group resolves nowhere, so its id is not a value to remove.
    #[test]
    fn refuses_the_id_of_an_archived_group() {
        let mut archived = group("secgrp_1", vec![of_type("production")]);
        archived.archived_at = Some("2024-01-01T00:00:00Z".to_owned());
        let platform = Scripted::holding(vec![archived], Vec::new());
        let (_, _, result) = unset_group_into(&platform, "secgrp_1", Answer::Yes, true);
        assert!(matches!(result, Err(SecretError::NotThisSecrets { .. })));
        assert!(platform.destroyed.borrow().is_empty());
    }

    /// A secret name is the likely mistake, and it must not be sent as an id
    /// the platform cannot find.
    #[test]
    fn refuses_anything_that_is_not_a_group_id() {
        for id in ["SigningKey", "secgrp", "", "sec_grp_1"] {
            let err = check_group_id(id).unwrap_err();
            assert!(matches!(err, SecretError::NotAGroupId { .. }), "{id:?}");
            assert!(err.hint().unwrap().contains("secgrp_"));
        }
        check_group_id("secgrp_00tt2knr").unwrap();
    }

    /// The id says nothing about reach, and the reach is what there is to be
    /// sure about — so the question names it even though it was not how the
    /// value was chosen.
    #[test]
    fn the_question_names_what_the_value_covers() {
        let platform = Scripted::holding(
            vec![group(
                "secgrp_1",
                vec![of_type("development"), of_type("local")],
            )],
            Vec::new(),
        );
        let (_, ask, result) = unset_group_into(&platform, "secgrp_1", Answer::Yes, false);
        result.unwrap();
        let asked = &ask.asked.borrow()[0];
        assert!(asked.contains("type:development"), "{asked}");
        assert!(asked.contains("type:local"), "{asked}");
    }

    #[test]
    fn declining_an_id_removes_nothing() {
        let platform = Scripted::holding(
            vec![group("secgrp_1", vec![of_type("production")])],
            Vec::new(),
        );
        let (out, _, result) = unset_group_into(&platform, "secgrp_1", Answer::No, false);
        result.unwrap();
        assert!(platform.destroyed.borrow().is_empty());
        assert!(out.notices[0].contains("nothing was removed"));
    }

    #[test]
    fn yes_skips_the_question_for_an_id_too() {
        let platform = Scripted::holding(
            vec![group("secgrp_1", vec![of_type("production")])],
            Vec::new(),
        );
        let (_, ask, result) = unset_group_into(&platform, "secgrp_1", Answer::No, true);
        result.unwrap();
        assert!(ask.asked.borrow().is_empty(), "--yes must not ask");
        assert_eq!(platform.destroyed.borrow().len(), 1);
    }

    /// A pipe cannot answer a prompt, and exiting successfully having removed
    /// nothing would read as success in a script.
    #[test]
    fn an_id_in_a_script_that_cannot_be_asked_is_told_about_yes() {
        let platform = Scripted::holding(
            vec![group("secgrp_1", vec![of_type("production")])],
            Vec::new(),
        );
        let (_, _, result) = unset_group_into(&platform, "secgrp_1", Answer::NobodyToAsk, false);
        let err = result.unwrap_err();
        assert!(matches!(err, SecretError::NeedsYes { .. }));
        assert!(err.hint().unwrap().contains("--yes"));
        assert!(platform.destroyed.borrow().is_empty());
    }

    /// Naming the environments is the expensive query's only reason, and an id
    /// needs none of them.
    #[test]
    fn naming_an_id_does_not_fetch_environments() {
        let platform = Scripted::holding(
            vec![group("secgrp_1", vec![of_type("production")])],
            Vec::new(),
        );
        let (_, _, result) = unset_group_into(&platform, "secgrp_1", Answer::Yes, true);
        result.unwrap();
        assert_eq!(platform.asked_with_envs.get(), Some(false));
    }

    #[test]
    fn never_prints_the_value_it_removed() {
        let dir = with_file("[shared]\nA = \"hunter2\"\n");
        let (out, _) = unset_in(dir.path(), &Scope::Shared, "A");
        for text in out.lines.iter().chain(out.notices.iter()) {
            assert!(!text.contains("hunter2"), "{text}");
        }
    }
}
