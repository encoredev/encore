//! Suite-configuration frontend: turns the contents of an
//! `encore.systest.json` file into the language-agnostic [`crate::ir::Suite`].
//!
//! The file marks its directory as a system test suite, and every key of it
//! is optional: `{}` is a suite named after its directory, in the language of
//! the nearest project file, run the way a service's tests in that language
//! are, with a client for every service. Unknown keys are rejected, as
//! `encore.domain.json`'s are: where leaving a key out means "all of them", a
//! misspelled one must not be read as left out.

use serde::Deserialize;
use serde_json::Value;

use crate::ir::{ServiceLang, Suite, SuiteData, TestConfig};
use crate::service::{
    ConfigError, Phase, check_name, is_valid_name, normalize_name, split_config, test_from_type,
};

/// The file's name, for messages.
const FILE: &str = "encore.systest.json";

/// The on-disk shape of an `encore.systest.json` file.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    name: Option<String>,
    /// The JSON schema an editor checks the file against, named by URL.
    /// Encore ignores it.
    #[serde(default, rename = "$schema")]
    #[allow(dead_code)]
    schema: Option<serde::de::IgnoredAny>,
    lang: Option<ServiceLang>,
    #[serde(default)]
    test: Option<Value>,
    #[serde(default)]
    clients: Option<Value>,
    #[serde(default)]
    gateways: Option<Value>,
    #[serde(default)]
    start: Option<Vec<String>>,
    #[serde(default)]
    data: SuiteData,
}

/// Parse the contents of an `encore.systest.json` file at `file_path` into a
/// [`Suite`], returning a human-readable message describing the first problem
/// found. `file_path`'s parent directory becomes the suite's
/// [`root_dir`](Suite::root_dir). `project_langs` are the languages of the
/// project files in that directory, or in the nearest one above it that has
/// any, which say the suite's when the file does not.
pub fn parse_config(
    text: &str,
    file_path: &str,
    project_langs: &[ServiceLang],
) -> Result<Suite, String> {
    parse_config_at(text, file_path, project_langs).map_err(|e| e.message)
}

/// [`parse_config`], with the position of a problem that is about one value.
pub(crate) fn parse_config_at(
    text: &str,
    file_path: &str,
    project_langs: &[ServiceLang],
) -> Result<Suite, ConfigError> {
    let raw: RawConfig = serde_json::from_str(text).map_err(|e| format!("invalid {FILE}: {e}"))?;
    let root_dir = std::path::Path::new(file_path)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();

    let name = match raw.name {
        Some(name) => check_name(text, FILE, "suite", Some(name))?,
        None => name_of_dir(&root_dir)?,
    };
    let lang = match raw.lang {
        Some(lang) => lang,
        None => lang_of_project(project_langs)?,
    };
    let test = resolve_test(raw.test, lang)?;

    let (clients, client_graphql) = match raw.clients {
        Some(v) => {
            let (mut names, gql) =
                crate::graphql_queries::parse_client_list(v, "\"clients\"", None)?;
            names.sort();
            (Some(names), gql)
        }
        None => (None, std::collections::BTreeMap::new()),
    };
    let (gateways, gateway_graphql) = match raw.gateways {
        Some(v) => {
            let (mut names, gql) =
                crate::graphql_queries::parse_gateway_list(v, "\"gateways\"", true)?;
            names.sort();
            (Some(names), gql)
        }
        None => (None, std::collections::BTreeMap::new()),
    };

    Ok(Suite {
        name,
        lang,
        test,
        root_dir,
        clients,
        gateways,
        client_graphql,
        gateway_graphql,
        start: raw
            .start
            .map(|names| name_list(names, "start", "service"))
            .transpose()?
            .unwrap_or_default(),
        data: raw.data,
        hidden: false,
    })
}

/// A suite's name when its file sets none: its directory's, respelled the
/// way names are (`system_tests` is `system-tests`).
fn name_of_dir(root_dir: &str) -> Result<String, ConfigError> {
    let dir = std::path::Path::new(root_dir)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let name = normalize_name(dir);
    if is_valid_name(&name) {
        return Ok(name);
    }
    Err(format!(
        "{FILE} must set a \"name\": its directory's name, {dir:?}, can't name the suite \
         (a name is lowercase letters, digits and hyphens, and starts with a letter)"
    )
    .into())
}

/// A suite's language when its file sets none: that of the one project file
/// nearest it.
fn lang_of_project(project_langs: &[ServiceLang]) -> Result<ServiceLang, ConfigError> {
    match project_langs {
        [lang] => Ok(*lang),
        [] => Err(format!(
            "{FILE} must set \"lang\": could not infer the language because no package.json, \
                     go.mod, pyproject.toml, or Cargo.toml was found in this or any parent directory \
                     (e.g. \"lang\": \"typescript\")"
        )
        .into()),
        several => {
            let names: Vec<&str> = several.iter().map(|l| l.as_str()).collect();
            Err(format!(
                "{FILE} must set \"lang\": found project files for multiple languages ({}) in the \
                     nearest project directory",
                names.join(", ")
            )
            .into())
        }
    }
}

/// Resolves a suite's `test` strategy: a service's, defaulting to its
/// language's.
fn resolve_test(value: Option<Value>, lang: ServiceLang) -> Result<TestConfig, String> {
    let default_type = match lang {
        ServiceLang::Go => "go",
        ServiceLang::Rust => "rust",
        ServiceLang::Python => "python",
        ServiceLang::TypeScript => "typescript",
    };
    let Some((ty, obj)) = split_config(value, Phase::Test, default_type)? else {
        return Ok(TestConfig::default_for(lang));
    };
    let test = test_from_type(&ty, obj)?;
    if matches!(&test, TestConfig::Go(go) if go.packages.is_empty()) {
        return Err(
            "\"test\".\"packages\" must not be empty; omit it to default to \"./...\"".to_string(),
        );
    }
    Ok(test)
}

/// A list of names in the config (`clients`, `gateways`, `start`), sorted:
/// none empty, none twice. Whether each names a `kind` of the app is the
/// validate step's app-level check. An empty list is one, and names nothing:
/// `"clients": []` generates no client.
fn name_list(mut names: Vec<String>, key: &str, kind: &str) -> Result<Vec<String>, String> {
    let mut seen = std::collections::HashSet::new();
    for name in &names {
        if name.is_empty() {
            return Err(format!("\"{key}\" contains an empty {kind} name"));
        }
        if !seen.insert(name.as_str()) {
            return Err(format!("\"{key}\" names {kind} {name:?} more than once"));
        }
    }
    names.sort();
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{CustomCmd, GoTest, TsTest};

    const PATH: &str = "/app/systemtests/encore.systest.json";

    #[test]
    fn an_empty_file_is_a_suite_of_its_directory() {
        let suite = parse_config(
            "{}",
            "/app/system_tests/encore.systest.json",
            &[ServiceLang::TypeScript],
        )
        .unwrap();
        assert_eq!(suite.name, "system-tests");
        assert_eq!(suite.lang, ServiceLang::TypeScript);
        assert_eq!(suite.test, TestConfig::TypeScript(TsTest::default()));
        assert_eq!(suite.root_dir, "/app/system_tests");
        // Every service, every gateway, nothing started ahead, and each
        // test on data of its own.
        assert_eq!(suite.data, SuiteData::PerTest);
        assert_eq!(suite.clients, None);
        assert_eq!(suite.gateways, None);
        assert!(suite.start.is_empty());
    }

    #[test]
    fn takes_a_json_schema_reference() {
        let suite = parse_config(
            r#"{"$schema": "./systest.schema.json", "lang": "go"}"#,
            PATH,
            &[],
        )
        .unwrap();
        assert_eq!(suite.lang, ServiceLang::Go);
    }

    #[test]
    fn reads_every_key() {
        let suite = parse_config(
            r#"{
                "name": "checkout",
                "lang": "go",
                "test": { "packages": ["./e2e/...", "./smoke/..."] },
                "clients": ["orders", "billing"],
                "gateways": ["api"],
                "start": ["orders"],
                "data": "shared"
            }"#,
            PATH,
            &[],
        )
        .unwrap();
        assert_eq!(suite.data, SuiteData::Shared);
        assert_eq!(suite.name, "checkout");
        assert_eq!(suite.lang, ServiceLang::Go);
        assert_eq!(
            suite.test,
            TestConfig::Go(GoTest {
                packages: vec!["./e2e/...".to_string(), "./smoke/...".to_string()]
            })
        );
        assert_eq!(
            suite.clients,
            Some(vec!["billing".to_string(), "orders".to_string()])
        );
        assert_eq!(suite.gateways, Some(vec!["api".to_string()]));
        assert_eq!(suite.start, vec!["orders".to_string()]);
    }

    #[test]
    fn the_file_s_lang_wins_over_the_project_file_s() {
        let suite =
            parse_config(r#"{"lang": "python"}"#, PATH, &[ServiceLang::TypeScript]).unwrap();
        assert_eq!(suite.lang, ServiceLang::Python);
    }

    #[test]
    fn a_language_no_project_file_says_must_be_set() {
        let err = parse_config("{}", PATH, &[]).unwrap_err();
        assert!(err.contains("must set \"lang\""), "{err}");
        assert!(err.contains("package.json"), "{err}");

        let err =
            parse_config("{}", PATH, &[ServiceLang::TypeScript, ServiceLang::Python]).unwrap_err();
        assert!(
            err.contains("multiple languages (typescript, python)"),
            "{err}"
        );
    }

    #[test]
    fn a_directory_that_can_t_name_the_suite_needs_a_name() {
        let err =
            parse_config("{}", "/app/2e2/encore.systest.json", &[ServiceLang::Go]).unwrap_err();
        assert!(err.contains("must set a \"name\""), "{err}");
        // A name that is written is held to the rule, where it is written.
        let err =
            parse_config_at(r#"{"name": "Check-Out"}"#, PATH, &[ServiceLang::Go]).unwrap_err();
        assert!(
            err.message.contains("invalid suite name"),
            "{}",
            err.message
        );
        assert!(err.at.is_some());
    }

    #[test]
    fn an_empty_list_names_nothing() {
        let suite = parse_config(
            r#"{"clients": [], "gateways": []}"#,
            PATH,
            &[ServiceLang::Go],
        )
        .unwrap();
        assert_eq!(suite.clients, Some(Vec::new()));
        assert_eq!(suite.gateways, Some(Vec::new()));
    }

    #[test]
    fn rejects_unknown_keys_and_bad_lists() {
        let langs = [ServiceLang::TypeScript];
        let err = parse_config(r#"{"client": ["orders"]}"#, PATH, &langs).unwrap_err();
        assert!(err.contains("unknown field `client`"), "{err}");
        let err = parse_config(r#"{"clients": ["orders", "orders"]}"#, PATH, &langs).unwrap_err();
        assert!(err.contains("more than once"), "{err}");
        let err = parse_config(r#"{"start": [""]}"#, PATH, &langs).unwrap_err();
        assert!(err.contains("empty service name"), "{err}");
        let err = parse_config(r#"{"data": "mine"}"#, PATH, &langs).unwrap_err();
        assert!(
            err.contains("`per-test`") && err.contains("`shared`"),
            "{err}"
        );
    }

    #[test]
    fn a_custom_test_command() {
        let suite = parse_config(
            r#"{"test": {"type": "custom", "cmd": ["npx", "playwright", "test"]}}"#,
            PATH,
            &[ServiceLang::TypeScript],
        )
        .unwrap();
        assert!(
            matches!(suite.test, TestConfig::Custom(CustomCmd { ref cmd, .. }) if cmd.len() == 3)
        );
    }
}
