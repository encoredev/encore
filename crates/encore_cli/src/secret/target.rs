//! Which of a secret's two homes a command is aimed at.
//!
//! Shared by `set` and `unset` so the two answer the question identically. They
//! are the pair a person reasons about together — whatever `set --type dev`
//! wrote, `unset --type dev` takes away — and a target model that differed
//! between them by even a default would make that expectation wrong.

use encore_lib::secrets_user::Scope;
use encore_platform::secrets::EnvType;

use super::{SecretError, scope_of};

/// The flags that choose a target, as either command spells them.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Flags<'a> {
    /// The secret being acted on, for the error that says nothing chose.
    pub name: &'a str,
    pub user: bool,
    /// The service whose secret it is, however that was written.
    pub service: Option<&'a str>,
    pub types: &'a [String],
    pub envs: &'a [String],
}

/// Where a command is aimed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Target {
    /// The user secrets, in `secrets.user.toml` in the app root.
    User { scope: Scope },
    /// Encore Cloud, covering exactly these environments.
    Cloud(Envs),
}

/// The environments a value on Encore Cloud is for.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Envs {
    /// Whole environment types.
    pub types: Vec<EnvType>,
    /// Individual environments, by name, which override their type's value.
    pub named: Vec<String>,
}

impl Envs {
    /// The selectors this names, sorted, in the platform's own notation.
    pub(crate) fn labels(&self) -> Vec<String> {
        let mut labels: Vec<String> = self
            .types
            .iter()
            .map(|kind| format!("type:{kind}"))
            .chain(self.named.iter().map(|env| format!("env:{env}")))
            .collect();
        labels.sort();
        labels
    }
}

impl Target {
    /// Reads the target out of the flags, refusing combinations that do not
    /// mean anything.
    ///
    /// Naming nothing means the user secrets. That is a default rather than a
    /// second spelling of `--user`: the flag exists so `--help` can name
    /// the target, and so a script can be explicit about it. The direction that
    /// can affect other people is the one you have to name.
    pub(crate) fn of(flags: Flags<'_>) -> Result<Self, SecretError> {
        let mut cloud_flags = Vec::new();
        if !flags.types.is_empty() {
            cloud_flags.push("--type");
        }
        if !flags.envs.is_empty() {
            cloud_flags.push("--env");
        }

        if flags.user && !cloud_flags.is_empty() {
            return Err(SecretError::UserWithCloud {
                other: cloud_flags.join(" and "),
            });
        }

        if cloud_flags.is_empty() {
            return Ok(Target::User {
                scope: scope_of(flags.service),
            });
        }

        let mut types = Vec::new();
        for value in flags.types {
            let parsed = EnvType::parse(value).ok_or_else(|| SecretError::NoSuchType {
                value: value.clone(),
            })?;
            // `--type dev,development` names one type twice; the platform would
            // refuse the duplicate selector.
            if !types.contains(&parsed) {
                types.push(parsed);
            }
        }

        let mut named: Vec<String> = Vec::new();
        for value in flags.envs {
            let name = value.trim();
            if name.is_empty() {
                continue;
            }
            if !named.iter().any(|seen| seen == name) {
                named.push(name.to_owned());
            }
        }

        if types.is_empty() && named.is_empty() {
            // Only reachable through `--env` naming nothing but blanks.
            return Err(SecretError::NoDestination {
                name: flags.name.to_owned(),
            });
        }

        Ok(Target::Cloud(Envs { types, named }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::Hint;

    fn flags<'a>(name: &'a str) -> Flags<'a> {
        Flags {
            name,
            ..Flags::default()
        }
    }

    fn owned(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| (*v).to_owned()).collect()
    }

    /// The everyday case: no flag at all writes a user secret, because the
    /// direction that can affect other people is the one you have to name.
    #[test]
    fn naming_nothing_targets_this_machine() {
        assert_eq!(
            Target::of(flags("K")).unwrap(),
            Target::User {
                scope: Scope::Shared
            }
        );
    }

    /// `--user` is a spelling of the default, not a second behaviour.
    #[test]
    fn the_user_flag_is_the_same_as_naming_nothing() {
        let mut explicit = flags("K");
        explicit.user = true;
        assert_eq!(
            Target::of(explicit).unwrap(),
            Target::of(flags("K")).unwrap()
        );
    }

    #[test]
    fn a_service_scopes_a_user_secret() {
        let mut f = flags("K");
        f.service = Some("users");
        assert_eq!(
            Target::of(f).unwrap(),
            Target::User {
                scope: Scope::Service("users".into())
            }
        );
    }

    /// A service's own secret has values on Encore Cloud as an app-wide one
    /// does: the service is part of the key, not of the target.
    #[test]
    fn a_service_s_secret_can_have_a_cloud_target() {
        let types = owned(&["dev"]);
        let mut f = flags("K");
        f.service = Some("users");
        f.types = &types;
        assert_eq!(
            Target::of(f).unwrap(),
            Target::Cloud(Envs {
                types: vec![EnvType::Development],
                named: Vec::new(),
            })
        );
    }

    /// The two homes are separate places, and one command acting on both would
    /// make it impossible to tell which one failed.
    #[test]
    fn a_user_and_a_cloud_target_together_are_refused() {
        let types = owned(&["dev"]);
        let envs = owned(&["staging"]);
        for (t, e) in [(&types[..], &[][..]), (&[][..], &envs[..])] {
            let mut f = flags("K");
            f.user = true;
            f.types = t;
            f.envs = e;
            let err = Target::of(f).unwrap_err();
            assert!(matches!(err, SecretError::UserWithCloud { .. }), "{err}");
        }
    }

    /// `--env` naming only blanks names Encore Cloud without saying which part
    /// of it.
    #[test]
    fn a_blank_env_does_not_say_where() {
        let blank = owned(&[" "]);
        let mut f = flags("K");
        f.envs = &blank;
        let err = Target::of(f).unwrap_err();
        assert!(matches!(err, SecretError::NoDestination { .. }));
        assert!(err.hint().unwrap().contains("--env"));
    }

    #[test]
    fn parses_and_deduplicates_environment_types() {
        let types = owned(&["dev", "development", "prod"]);
        let mut f = flags("K");
        f.types = &types;
        let Target::Cloud(envs) = Target::of(f).unwrap() else {
            panic!("expected a cloud target");
        };
        assert_eq!(envs.types, vec![EnvType::Development, EnvType::Production]);
    }

    #[test]
    fn refuses_an_environment_type_that_does_not_exist() {
        let types = owned(&["staging"]);
        let mut f = flags("K");
        f.types = &types;
        let err = Target::of(f).unwrap_err();
        assert!(matches!(err, SecretError::NoSuchType { .. }));
        assert!(err.hint().unwrap().contains("preview"));
    }

    #[test]
    fn deduplicates_environment_names() {
        let envs = owned(&["staging", " staging ", "eu"]);
        let mut f = flags("K");
        f.envs = &envs;
        let Target::Cloud(target) = Target::of(f).unwrap() else {
            panic!("expected a cloud target");
        };
        assert_eq!(target.named, vec!["staging", "eu"]);
    }

    /// The labels have to match what a group's own selectors render to, or a
    /// group would never be recognised as covering what was asked for.
    #[test]
    fn renders_selectors_the_way_a_group_does() {
        let target = Envs {
            types: vec![EnvType::Production, EnvType::Development],
            named: owned(&["staging"]),
        };
        assert_eq!(
            target.labels(),
            vec!["env:staging", "type:development", "type:production"]
        );
    }
}
