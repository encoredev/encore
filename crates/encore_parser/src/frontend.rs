//! Frontend-configuration frontend: turns the contents of an
//! `encore.frontend.json` file into the language-agnostic
//! [`crate::ir::Frontend`].
//!
//! The config-file analogue of [`crate::service`], with which it shares the
//! phase machinery of [`crate::process`]:
//!
//! - `lang` is required. It decides what `build`, `dev` and `test` take, as a
//!   service's does, and there is no `type` to pick a strategy. A TypeScript
//!   frontend's phases default to its `package.json` scripts (`build`, `dev`,
//!   `test`); a frontend in another language, such as a Go static-site
//!   generator, must give its `build` a `cmd`, and its `dev` and `test`
//!   default to its language's (`go run .`, `cargo run`, `pytest`, …).
//! - `build.output` is the directory its build writes the files `encore build`
//!   delivers, and `build.exclude` the files of it not delivered.
//! - The serving keys (`not_found`, `trailing_slash`, `redirects`,
//!   `rewrites`, `headers`, `content_security_policy`, `files`) say how its
//!   built files are served. They are checked here; whatever serves the files
//!   applies them.
//! - A file-declared frontend has no server-side component: one that has is
//!   hosted by a service (a `frontend` section in its `encore.service.json`;
//!   see ADR 0002). A `server` section, which once declared one, is refused
//!   with that advice.
//!
//! Unknown keys are refused everywhere, suggesting the nearest, and what the
//! file used to take and no longer does is refused saying what replaced it.
//!
//! What a frontend is given of its `gateways` — their URLs, as environment
//! variables — is named here too ([`gateway_url_env`], ADR 0018), so that a
//! dev server and a build set the same ones.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::expose::{Param, normalize, template_params};
use crate::ir::{
    BuildConfig, BuildHooks, Condition, ConditionOn, ConditionTest, ContentSecurityPolicy,
    CustomCmd, FileRule, Frontend, JsRuntime, NotFound, Redirect, Rewrite, RewriteDst, ScriptBuild,
    ServiceLang, Serving, TrailingSlash,
};
use crate::process::{
    command, nearest, no_other_keys, object, refuse_legacy, string, strings, take_hook,
    take_install,
};
use crate::service::{
    ConfigError, check_component_name, check_gateway_list, identifier, value_range,
};

const FILE: &str = "encore.frontend.json";

/// The on-disk shape of an `encore.frontend.json` file. Everything not named
/// here is in `rest`, taken out key by key; what is left is refused.
#[derive(Deserialize)]
struct RawConfig {
    name: Option<String>,
    lang: Option<ServiceLang>,
    #[serde(default)]
    tags: Option<Value>,
    #[serde(flatten)]
    rest: Map<String, Value>,
}

/// The top-level keys of an `encore.frontend.json`.
const KEYS: &[&str] = &[
    "name",
    "lang",
    "gateways",
    "build",
    "dev",
    "test",
    "not_found",
    "trailing_slash",
    "redirects",
    "rewrites",
    "headers",
    "content_security_policy",
    "files",
    "tags",
];

/// What a frontend's `dev` used to take, and what replaced it.
const DEV_LEGACY: &[(&str, &str)] = &[
    (
        "type",
        "\"dev\" has no \"type\": a typescript frontend runs a package.json \"script\" (\"dev\" by default), another its language's command, unless \"cmd\" replaces it",
    ),
    (
        "build",
        "a step run before the dev server starts is \"dev\".\"before\", a shell command",
    ),
];

/// What a frontend's `test` used to take, and what replaced it.
const TEST_LEGACY: &[(&str, &str)] = &[
    (
        "type",
        "\"test\" has no \"type\": a typescript frontend runs a package.json \"script\" (\"test\" by default), another its language's runner, unless \"cmd\" replaces it",
    ),
    (
        "package",
        "a Go frontend's test packages are \"packages\", a list of patterns",
    ),
];

/// What a frontend's `build` used to take, and what replaced it.
const BUILD_LEGACY: &[(&str, &str)] = &[
    (
        "type",
        "\"build\" has no \"type\": a typescript frontend runs a package.json \"script\" (\"build\" by default) unless \"cmd\" replaces it; another runs its \"cmd\"",
    ),
    ("prebuild", "\"prebuild\" is now \"before\""),
    ("postbuild", "\"postbuild\" is now \"after\""),
];

/// Parse the contents of an `encore.frontend.json` file at `file_path` into a
/// [`Frontend`], returning a human-readable message describing the first
/// problem found. `file_path`'s parent directory becomes the frontend's
/// [`root_dir`](Frontend::root_dir).
pub fn parse_config(text: &str, file_path: &str) -> Result<Frontend, String> {
    parse_config_at(text, file_path).map_err(|e| e.message)
}

/// [`parse_config`], with the position of a problem that is about one value:
/// a problem in a top-level key's value is put on that value.
///
/// A frontend's name follows the service-name rule: it shares a namespace with
/// the services that host a frontend, and names the frontend's process and log
/// file.
pub(crate) fn parse_config_at(text: &str, file_path: &str) -> Result<Frontend, ConfigError> {
    let raw: RawConfig = serde_json::from_str(text).map_err(|e| format!("invalid {FILE}: {e}"))?;

    let name = check_component_name(text, FILE, "frontend", raw.name)?;
    let Some(lang) = raw.lang else {
        return Err(format!(
            "{FILE} must set \"lang\", the language of the frontend's tooling: \"typescript\", \
             \"go\", \"rust\" or \"python\"; e.g. \"lang\": \"typescript\" for one built and \
             served with its package.json scripts"
        )
        .into());
    };

    let mut rest = raw.rest;
    rest.remove("$schema");
    refuse_removed_keys(text, &rest)?;
    no_other_keys(&rest, FILE, KEYS)?;

    // The gateways this frontend calls. Declared, not automatic: a frontend
    // with no `gateways` gets no Gateway Client and no gateway URLs. (Whether
    // the names exist is the validate step's app-level check.)
    let (gateways, gateway_graphql) =
        gateways(rest.remove("gateways")).map_err(located(text, "gateways"))?;
    let build = build(rest.remove("build"), lang).map_err(located(text, "build"))?;
    // A frontend's dev server is a process with no target: its language's
    // defaults derive the command from the frontend's root.
    let (run, dev_hooks) = crate::process::dev(
        rest.remove("dev"),
        "\"dev\"",
        lang,
        true,
        None,
        JsRuntime::default(),
        &[],
        DEV_LEGACY,
    )
    .map_err(located(text, "dev"))?;
    let (test, test_hooks) = crate::process::test(rest.remove("test"), lang, true, TEST_LEGACY)
        .map_err(located(text, "test"))?;
    let serving = serving(text, &mut rest, &gateways)?;

    Ok(Frontend {
        name,
        lang,
        build: build.build,
        build_hooks: build.hooks,
        output: build.output,
        exclude: build.exclude,
        run,
        dev_hooks,
        test,
        test_hooks,
        serving,
        root_dir: root_dir(file_path),
        gateways,
        gateway_graphql,
        tags: crate::tags::from_config(text, raw.tags)?,
        domain: None,
    })
}

/// Puts a message about the value of the top-level key `key` on that value.
fn located<'a>(text: &'a str, key: &'a str) -> impl Fn(String) -> ConfigError + 'a {
    move |message| ConfigError {
        message,
        at: value_range(text, key),
    }
}

/// Refuses the top-level keys an `encore.frontend.json` no longer takes,
/// saying what replaced each.
fn refuse_removed_keys(text: &str, rest: &Map<String, Value>) -> Result<(), ConfigError> {
    if let Some(run) = rest.get("run") {
        let mut message = "\"run\" is now \"dev\": how `encore run` starts the frontend's dev \
                           server, e.g. \"dev\": { \"script\": \"dev\" } or \"dev\": { \"cmd\": \
                           [\"vite\"] }, with no \"type\""
            .to_string();
        if run.get("build").is_some() {
            message.push_str(
                "; its \"build\" step is now \"dev\".\"before\", a shell command run to \
                 completion before the dev server starts",
            );
        }
        return Err(located(text, "run")(message));
    }
    // A frontend with server-side code is a service's: the `server` section
    // that declared one on a frontend of its own is refused, not ignored, so
    // that a config still carrying it says where the code now belongs.
    if rest.contains_key("server") {
        return Err(located(text, "server")(
            "a frontend declared by encore.frontend.json has no server-side component; one \
             with server-side code is hosted by a service: declare it in an \
             encore.service.json with a \"frontend\" section instead"
                .to_string(),
        ));
    }
    if rest.contains_key("env_prefixes") {
        return Err(located(text, "env_prefixes")(format!(
            "\"env_prefixes\" is no longer supported: a frontend is given each of its gateways' \
             URLs as ENCORE_GATEWAY_URL_<NAME>, bare and under the built-in prefixes {} only; \
             remove it, and read one of those",
            PUBLIC_ENV_PREFIXES.join(", ")
        )));
    }
    Ok(())
}

/// The prefixes under which a frontend is always given its gateways' URLs,
/// beside the bare name: those under which the common bundlers expose a
/// variable to browser code. Vite's (`VITE_`), Next.js's (`NEXT_PUBLIC_`),
/// Astro's, SvelteKit's and Rsbuild's (`PUBLIC_`), Nuxt's runtime config's
/// (`NUXT_PUBLIC_`) and Vue CLI's (`VUE_APP_`). Every one is set, whichever
/// tool the frontend uses (ADR 0018); there are no others.
pub const PUBLIC_ENV_PREFIXES: &[&str] = &[
    "VITE_",
    "NEXT_PUBLIC_",
    "PUBLIC_",
    "NUXT_PUBLIC_",
    "VUE_APP_",
];

/// The environment variable a frontend reads gateway `gateway`'s URL from,
/// before any prefix: `ENCORE_GATEWAY_URL_<NAME>`, the name uppercased with
/// `-` as `_`. Gateway names are DNS labels, which have no `_`, so no two
/// gateways share one, nor, as every prefix ends in `_` and none is another's
/// end, under any of the [`PUBLIC_ENV_PREFIXES`].
pub fn gateway_url_var(gateway: &str) -> String {
    format!(
        "ENCORE_GATEWAY_URL_{}",
        identifier(gateway).to_ascii_uppercase()
    )
}

/// The environment variables giving `frontend` the URL of each gateway it
/// lists in `gateways`, from `urls` (by gateway name): for each,
/// [`gateway_url_var`] bare and under every [`PUBLIC_ENV_PREFIXES`] prefix. A
/// frontend with no `gateways` gets none, and a gateway `urls` has no URL for
/// is left out.
///
/// The one naming of them: `encore run` sets them in a frontend's dev server's
/// environment with the session's URLs, and a build for an environment sets
/// them in its build's with the environment's.
pub fn gateway_url_env(
    frontend: &Frontend,
    urls: &BTreeMap<String, String>,
) -> Vec<(String, String)> {
    gateway_url_vars(&frontend.gateways, urls)
}

/// The environment variables giving a frontend whose `gateways` are
/// `gateways` their URLs from `urls`: [`gateway_url_env`] for what has only
/// a frontend's gateways at hand, such as a build.
pub fn gateway_url_vars(
    gateways: &[String],
    urls: &BTreeMap<String, String>,
) -> Vec<(String, String)> {
    let mut env = Vec::new();
    for gateway in gateways {
        let Some(url) = urls.get(gateway) else {
            continue;
        };
        let var = gateway_url_var(gateway);
        env.push((var.clone(), url.clone()));
        for prefix in PUBLIC_ENV_PREFIXES {
            env.push((format!("{prefix}{var}"), url.clone()));
        }
    }
    env
}

/// A frontend's `gateways`: distinct names (and optional per-gateway GraphQL
/// query configs), sorted for deterministic downstream output.
fn gateways(
    value: Option<Value>,
) -> Result<
    (
        Vec<String>,
        std::collections::BTreeMap<String, crate::ir::GatewayGraphQl>,
    ),
    String,
> {
    let Some(value) = value else {
        return Ok((Vec::new(), std::collections::BTreeMap::new()));
    };
    let (mut gateways, graphql) =
        crate::graphql_queries::parse_gateway_list(value, "\"gateways\"", true)?;
    if !gateways.is_empty() {
        check_gateway_list(&gateways, "\"gateways\"")?;
        gateways.sort();
    }
    Ok((gateways, graphql))
}

/// Where a frontend's build writes its files when `build.output` doesn't
/// say: the convention of Vite and most bundlers.
const DEFAULT_OUTPUT: &str = "dist";

/// What a frontend's `build` says.
struct Build {
    build: BuildConfig,
    hooks: BuildHooks,
    output: String,
    exclude: Vec<String>,
}

/// A frontend's `build`: how it is built, its hooks, the directory its build
/// writes the files `encore build` delivers (build ADR 0009), and the files
/// of it not delivered. A TypeScript frontend's defaults to its `build`
/// package script; one in another language must give a `cmd`.
fn build(value: Option<Value>, lang: ServiceLang) -> Result<Build, String> {
    let what = "\"build\"";
    let ts = lang == ServiceLang::TypeScript;
    let missing_cmd = || {
        format!(
            "a {} frontend's \"build\" must set \"cmd\": the command that writes its files to \
             its \"output\"; only a typescript one defaults to its package.json \"build\" \
             script; e.g. \"build\": {{ \"cmd\": [\"make\", \"site\"], \"output\": \"public\" }}",
            lang.as_str()
        )
    };
    if value.is_none() && !ts {
        return Err(missing_cmd());
    }
    let mut obj = object(value, what, "{ \"output\": \"dist\" }")?;
    refuse_legacy(&obj, what, BUILD_LEGACY)?;
    if matches!(obj.get("install"), Some(Value::Array(items)) if items.is_empty()) {
        return Err(
            "\"build\".\"install\": [] is no longer supported: give false to install nothing"
                .to_string(),
        );
    }
    if !ts {
        for key in ["script", "install"] {
            if obj.contains_key(key) {
                return Err(format!(
                    "\"build\".\"{key}\" is only supported for TypeScript frontends; {} frontends use \"cmd\"",
                    lang.as_str()
                ));
            }
        }
    }
    let known: &[&str] = match ts {
        true => &[
            "before", "after", "output", "exclude", "cmd", "script", "install",
        ],
        false => &["before", "after", "output", "exclude", "cmd"],
    };
    no_other_keys(&obj, what, known)?;

    let hooks = BuildHooks {
        prebuild: take_hook(&mut obj, what, "before")?,
        postbuild: take_hook(&mut obj, what, "after")?,
    };
    let output = match obj.remove("output") {
        None => DEFAULT_OUTPUT.to_string(),
        Some(Value::String(dir)) => check_output(&dir)?,
        Some(_) => return Err("\"build\".\"output\" must be a string, e.g. \"dist\"".to_string()),
    };
    let exclude = obj
        .remove("exclude")
        .map(excludes)
        .transpose()?
        .unwrap_or_default();
    let cmd = obj
        .remove("cmd")
        .map(|v| command(v, "\"build\".\"cmd\""))
        .transpose()?;
    let build = match ts {
        true => {
            let script = obj
                .remove("script")
                .map(|v| string(v, "\"build\".\"script\""))
                .transpose()?;
            let install = take_install(&mut obj)?;
            match (cmd, script) {
                (Some(_), Some(_)) => {
                    return Err("\"build\" takes \"script\" or \"cmd\", not both".to_string());
                }
                (Some(cmd), None) => {
                    // A command build has no install step to replace.
                    if install.is_some() {
                        return Err(
                            "\"build\".\"install\" is only supported for script builds; a \"cmd\" build handles its own installation"
                                .to_string(),
                        );
                    }
                    BuildConfig::Custom(CustomCmd {
                        cmd,
                        ..Default::default()
                    })
                }
                (None, script) => BuildConfig::Script(ScriptBuild {
                    script: script.unwrap_or_else(|| ScriptBuild::default().script),
                    install,
                }),
            }
        }
        false => BuildConfig::Custom(CustomCmd {
            cmd: cmd.ok_or_else(missing_cmd)?,
            ..Default::default()
        }),
    };
    Ok(Build {
        build,
        hooks,
        output,
        exclude,
    })
}

/// That a frontend's `build.output` is a directory under its root.
fn check_output(dir: &str) -> Result<String, String> {
    use std::path::Component;
    let path = std::path::Path::new(dir);
    let inside = !dir.is_empty()
        && path
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
        && path.components().any(|c| matches!(c, Component::Normal(_)));
    if !inside {
        return Err(format!(
            "\"build\".\"output\" {dir:?} must be a directory under the frontend's root, \
             such as \"dist\""
        ));
    }
    Ok(dir.to_string())
}

/// A frontend's `build.exclude`: globs over the output's files, each
/// optionally `!`-prefixed to include again what an earlier one excluded.
fn excludes(value: Value) -> Result<Vec<String>, String> {
    let what = "\"build\".\"exclude\"";
    let items = strings(value, what)?;
    for (i, item) in items.iter().enumerate() {
        let glob = item.strip_prefix('!').unwrap_or(item);
        if let Err(why) = check_glob(glob) {
            return Err(format!("{what}[{i}] {item:?} {why}"));
        }
    }
    Ok(items)
}

/// Why `glob` is no glob over a file's path in a frontend's output, if it
/// isn't: `/`-rooted, `*` within one segment, `**` only as a whole segment.
/// Every other character stands for itself (`[slug].js` is a file name).
fn check_glob(glob: &str) -> Result<(), String> {
    const EXAMPLE: &str = "such as \"/assets/**\" or \"/**/*.map\"";
    let Some(path) = glob.strip_prefix('/') else {
        return Err(format!(
            "must start with \"/\": a glob matches a file's whole path in the output, {EXAMPLE}"
        ));
    };
    if path.is_empty() {
        return Err(format!("matches no file: {EXAMPLE}"));
    }
    for seg in path.split('/') {
        if seg.is_empty() {
            return Err("has an empty segment (\"//\", or a trailing \"/\")".to_string());
        }
        if seg == "." || seg == ".." {
            return Err(format!(
                "has a {seg:?} segment, which no file's path in the output has"
            ));
        }
        if seg.contains("**") && seg != "**" {
            return Err(format!(
                "puts \"**\" in the segment {seg:?}: \"**\" is a segment of its own, any number \
                 of directories; \"*\" matches within one"
            ));
        }
    }
    Ok(())
}

/// The directory containing a frontend's `encore.frontend.json`, given the
/// file's path. Empty when the path has no parent (a bare filename).
fn root_dir(file_path: &str) -> String {
    std::path::Path::new(file_path)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The serving keys of a frontend's config, taken out of `rest`.
fn serving(
    text: &str,
    rest: &mut Map<String, Value>,
    gateways: &[String],
) -> Result<Serving, ConfigError> {
    let mut serving = Serving::default();
    // First: whether it is set decides what `headers` may set.
    if let Some(value) = rest.remove("content_security_policy") {
        serving.content_security_policy = Some(
            content_security_policy(value, gateways)
                .map_err(located(text, "content_security_policy"))?,
        );
    }
    let has_csp = serving.content_security_policy.is_some();
    if let Some(value) = rest.remove("not_found") {
        serving.not_found = Some(not_found(value).map_err(located(text, "not_found"))?);
    }
    if let Some(value) = rest.remove("trailing_slash") {
        serving.trailing_slash = trailing_slash(value).map_err(located(text, "trailing_slash"))?;
    }
    if let Some(value) = rest.remove("redirects") {
        serving.redirects = list(value, "\"redirects\"", REDIRECT_EXAMPLE)
            .and_then(|items| each(items, "\"redirects\"", redirect))
            .map_err(located(text, "redirects"))?;
    }
    if let Some(value) = rest.remove("rewrites") {
        serving.rewrites = list(value, "\"rewrites\"", REWRITE_EXAMPLE)
            .and_then(|items| each(items, "\"rewrites\"", |v, at| rewrite(v, at, gateways)))
            .map_err(located(text, "rewrites"))?;
    }
    if let Some(value) = rest.remove("headers") {
        serving.headers =
            headers(value, "\"headers\"", has_csp).map_err(located(text, "headers"))?;
    }
    if let Some(value) = rest.remove("files") {
        serving.files = list(value, "\"files\"", FILE_RULE_EXAMPLE)
            .and_then(|items| each(items, "\"files\"", |v, at| file_rule(v, at, has_csp)))
            .map_err(located(text, "files"))?;
    }
    Ok(serving)
}

const REDIRECT_EXAMPLE: &str = "[{ \"src\": \"/blog/{slug}\", \"dst\": \"/posts/{slug}\" }]";
const REWRITE_EXAMPLE: &str = "[{ \"src\": \"/api/{*rest}\", \"dst\": { \"gateway\": \"api\" } }]";
const FILE_RULE_EXAMPLE: &str = "[{ \"match\": \"/assets/**\", \"headers\": { \"Cache-Control\": \"public, max-age=31536000\" } }]";

/// `parent`'s key `key`, for a message: `"redirects"[0]."dst"`.
fn key(parent: &str, key: &str) -> String {
    format!("{parent}.\"{key}\"")
}

/// `value` at `what` as a list.
fn list(value: Value, what: &str, example: &str) -> Result<Vec<Value>, String> {
    match value {
        Value::Array(items) => Ok(items),
        _ => Err(format!("{what} must be a list, e.g. {example}")),
    }
}

/// Each of `items`, the list at `what`, read by `read` at its index.
fn each<T>(
    items: Vec<Value>,
    what: &str,
    read: impl Fn(Value, &str) -> Result<T, String>,
) -> Result<Vec<T>, String> {
    items
        .into_iter()
        .enumerate()
        .map(|(i, item)| read(item, &format!("{what}[{i}]")))
        .collect()
}

/// `obj`'s required string `key`, at `what`.
fn required(obj: &mut Map<String, Value>, what: &str, name: &str) -> Result<String, String> {
    match obj.remove(name) {
        Some(value) => string(value, &key(what, name)),
        None => Err(format!("{what} must set \"{name}\"")),
    }
}

/// `value` at `what` as a boolean.
fn boolean(value: Value, what: &str) -> Result<bool, String> {
    match value {
        Value::Bool(b) => Ok(b),
        _ => Err(format!("{what} must be true or false")),
    }
}

/// `value` at `what` as one of the status codes `allowed`.
fn status(value: Value, what: &str, allowed: &[u16]) -> Result<u16, String> {
    if let Some(code) = value
        .as_u64()
        .and_then(|c| u16::try_from(c).ok())
        .filter(|c| allowed.contains(c))
    {
        return Ok(code);
    }
    let codes: Vec<String> = allowed.iter().map(u16::to_string).collect();
    let (last, rest) = codes.split_last().expect("some status is allowed");
    Err(format!(
        "{what} must be {} or {last}; found {value}",
        rest.join(", ")
    ))
}

/// A frontend's `not_found`: a file of the output with status 404, or an
/// object of its `file`, `status` and `exclude`.
fn not_found(value: Value) -> Result<NotFound, String> {
    let what = "\"not_found\"";
    const INDEX: &str = "index.html";
    let mut obj = match value {
        Value::String(file) => {
            return Ok(NotFound {
                file: check_file(file, what)?,
                status: 404,
                exclude: None,
            });
        }
        Value::Object(obj) => obj,
        _ => {
            return Err(format!(
                "{what} must be a file of the output, e.g. \"404.html\", or an object, e.g. \
                 {{ \"file\": \"index.html\", \"status\": 200 }}"
            ));
        }
    };
    no_other_keys(&obj, what, &["file", "status", "exclude"])?;
    let file = match obj.remove("file") {
        None => INDEX.to_string(),
        Some(Value::String(file)) => check_file(file, &key(what, "file"))?,
        Some(_) => return Err(format!("{} must be a string", key(what, "file"))),
    };
    let status = match obj.remove("status") {
        Some(value) => status(value, &key(what, "status"), &[200, 404, 410])?,
        // A single-page app's routes, else a not-found page.
        None if file == INDEX => 200,
        None => 404,
    };
    let exclude = obj
        .remove("exclude")
        .map(|value| {
            let what = key(what, "exclude");
            let paths = strings(value, &what)?;
            for (i, path) in paths.iter().enumerate() {
                if !is_path_or_prefix(path) {
                    return Err(format!(
                        "{what}[{i}] {path:?} must be a path, such as \"/robots.txt\", or a \
                         prefix ending in \"/**\", such as \"/api/**\""
                    ));
                }
            }
            Ok(paths)
        })
        .transpose()?;
    Ok(NotFound {
        file,
        status,
        exclude,
    })
}

/// Whether `path` is a `not_found.exclude` entry: a literal `/`-rooted path,
/// or a prefix ending in `/**` (`^/[^*]*(?:/\*\*)?$`).
fn is_path_or_prefix(path: &str) -> bool {
    let Some(rest) = path.strip_prefix('/') else {
        return false;
    };
    !rest.strip_suffix("/**").unwrap_or(rest).contains('*')
}

/// That `file`, at `what`, is a file of the output: a path within it, with
/// no leading `/` and no `.` or `..` segment.
fn check_file(file: String, what: &str) -> Result<String, String> {
    let inside = !file.is_empty()
        && !file.starts_with('/')
        && file
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..");
    if !inside {
        return Err(format!(
            "{what} {file:?} must be a file of the output, as a path within it with no leading \
             \"/\" and no \"..\", such as \"404.html\""
        ));
    }
    Ok(file)
}

/// A frontend's `trailing_slash`.
fn trailing_slash(value: Value) -> Result<TrailingSlash, String> {
    match value.as_str() {
        Some("auto") => Ok(TrailingSlash::Auto),
        Some("always") => Ok(TrailingSlash::Always),
        Some("never") => Ok(TrailingSlash::Never),
        _ => Err(format!(
            "\"trailing_slash\" must be \"auto\", \"always\" or \"never\"; found {value}"
        )),
    }
}

/// A redirect or rewrite's `src` at `what`: a `matchit` template, returning
/// its parameters.
fn src_template(src: &str, what: &str) -> Result<Vec<Param>, String> {
    if !src.starts_with('/') {
        return Err(format!(
            "{what} {src:?} must be a path template starting with \"/\", such as \"/blog/{{slug}}\""
        ));
    }
    let params = template_params(src).map_err(|why| format!("{what} {src:?} {why}"))?;
    if let Err(e) = matchit::Router::<()>::new().insert(normalize(src), ()) {
        return Err(format!("{what} {src:?} is not a path template: {e}"));
    }
    Ok(params)
}

/// The parameters `text`, a `dst` at `what`, uses: its `{name}`s.
fn placeholders(text: &str, what: &str) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    let mut open: Option<usize> = None;
    for (i, c) in text.char_indices() {
        match (c, open) {
            ('{', None) => open = Some(i + 1),
            ('{', Some(_)) => {
                return Err(format!("{what} {text:?} has a \"{{\" inside a \"{{...}}\""));
            }
            ('}', None) => {
                return Err(format!(
                    "{what} {text:?} has a \"}}\" with no \"{{\" before it"
                ));
            }
            ('}', Some(start)) => {
                let name = &text[start..i];
                if let Some(bare) = name.strip_prefix('*') {
                    return Err(format!(
                        "{what} {text:?} writes {{{name}}}: a parameter is used as {{{bare}}}, \
                         whichever kind it is in \"src\""
                    ));
                }
                if name.is_empty() || name.contains('/') {
                    return Err(format!(
                        "{what} {text:?} has a parameter with an invalid name ({{{name}}})"
                    ));
                }
                names.push(name.to_string());
                open = None;
            }
            _ => {}
        }
    }
    if open.is_some() {
        return Err(format!(
            "{what} {text:?} has a \"{{\" with no \"}}\" after it"
        ));
    }
    Ok(names)
}

/// That `path`, a rewrite's file or gateway path at `what`, is a `/`-rooted
/// path: no `//` start, no query or fragment, no `.` or `..` segment.
fn check_rewrite_path(path: &str, what: &str) -> Result<(), String> {
    let why = if !path.starts_with('/') || path.starts_with("//") {
        "must be a path starting with \"/\""
    } else if path.contains(['?', '#']) {
        "must be a path, without a query or fragment"
    } else if path.chars().any(|c| c.is_whitespace() || c.is_control()) {
        "must not contain whitespace"
    } else if path[1..].split('/').any(|seg| seg == "." || seg == "..") {
        "must not have a \".\" or \"..\" segment"
    } else {
        return Ok(());
    };
    Err(format!("{what} {path:?} {why}"))
}

/// A redirect's or rewrite's `when` or `unless` at `what`: its conditions,
/// and the named groups of their `matches`, each bound once.
fn conditions(value: Option<Value>, what: &str) -> Result<(Vec<Condition>, Vec<String>), String> {
    let Some(value) = value else {
        return Ok(Default::default());
    };
    let items = list(
        value,
        what,
        "[{ \"header\": \"accept-language\", \"matches\": \"(?<lang>[a-z]{2}).*\" }]",
    )?;
    let mut conditions = Vec::with_capacity(items.len());
    let mut groups: Vec<String> = Vec::new();
    for (i, item) in items.into_iter().enumerate() {
        let (condition, names) = condition(item, &format!("{what}[{i}]"))?;
        for name in names {
            if groups.contains(&name) {
                return Err(format!(
                    "{what} binds the group {name:?} twice: name each group once"
                ));
            }
            groups.push(name);
        }
        conditions.push(condition);
    }
    Ok((conditions, groups))
}

/// One condition at `what`, and the named groups of its `matches`.
fn condition(value: Value, what: &str) -> Result<(Condition, Vec<String>), String> {
    let mut obj = object(
        Some(value),
        what,
        "{ \"header\": \"accept-language\", \"matches\": \"(?<lang>[a-z]{2}).*\" }",
    )?;
    no_other_keys(
        &obj,
        what,
        &["header", "cookie", "query", "value", "matches"],
    )?;
    let reads: Vec<(ConditionOn, &str)> = [
        (ConditionOn::Header, "header"),
        (ConditionOn::Cookie, "cookie"),
        (ConditionOn::Query, "query"),
    ]
    .into_iter()
    .filter(|(_, k)| obj.contains_key(*k))
    .collect();
    let (on, on_key) = match reads.as_slice() {
        [one] => *one,
        [] => {
            return Err(format!(
                "{what} must specify a \"header\", \"cookie\", or \"query\" parameter to match"
            ));
        }
        _ => {
            return Err(format!(
                "{what} must specify only one of \"header\", \"cookie\", or \"query\""
            ));
        }
    };
    let name = required(&mut obj, what, on_key)?;
    if on != ConditionOn::Query && !is_token(&name) {
        return Err(format!(
            "{} {name:?} is not a valid {on_key} name: use ASCII letters, digits, and !#$%&'*+-.^_`|~",
            key(what, on_key)
        ));
    }
    let mut groups = Vec::new();
    let test = match (obj.remove("value"), obj.remove("matches")) {
        (Some(_), Some(_)) => {
            return Err(format!("{what} takes \"value\" or \"matches\", not both"));
        }
        (Some(Value::String(value)), None) => ConditionTest::Value(value),
        (Some(_), None) => return Err(format!("{} must be a string", key(what, "value"))),
        (None, Some(pattern)) => {
            let at = key(what, "matches");
            let pattern = string(pattern, &at)?;
            let re = regex::Regex::new(&pattern)
                .map_err(|e| format!("{at} {pattern:?} is not a regular expression: {e}"))?;
            groups = re.capture_names().flatten().map(str::to_string).collect();
            ConditionTest::Matches(pattern)
        }
        (None, None) => ConditionTest::Present,
    };
    Ok((Condition { on, name, test }, groups))
}

/// One of a frontend's `redirects`, at `what`.
fn redirect(value: Value, what: &str) -> Result<Redirect, String> {
    let mut obj = object(
        Some(value),
        what,
        "{ \"src\": \"/blog/{slug}\", \"dst\": \"/posts/{slug}\" }",
    )?;
    no_other_keys(&obj, what, &["src", "dst", "status", "when", "unless"])?;
    let src = required(&mut obj, what, "src")?;
    let params = src_template(&src, &key(what, "src"))?;
    let (when, groups) = conditions(obj.remove("when"), &key(what, "when"))?;
    let (unless, _) = conditions(obj.remove("unless"), &key(what, "unless"))?;
    if let Some(group) = groups.iter().find(|g| params.iter().any(|p| &p.name == *g)) {
        return Err(format!(
            "{what} binds {group:?} in both its \"src\" and a \"when\" pattern: rename one"
        ));
    }
    let dst = required(&mut obj, what, "dst")?;
    let at = key(what, "dst");
    check_redirect_dst(&dst, &at)?;
    for name in placeholders(&dst, &at)? {
        if !params.iter().any(|p| p.name == name) && !groups.contains(&name) {
            return Err(format!(
                "{at} {dst:?} uses {{{name}}}, which neither its \"src\" nor a named group of \
                 its \"when\" binds"
            ));
        }
    }
    if dst == src && when.is_empty() && unless.is_empty() {
        return Err(format!("{what} redirects {src:?} to itself"));
    }
    let status = obj
        .remove("status")
        .map(|v| status(v, &key(what, "status"), &[301, 302, 307, 308]))
        .transpose()?
        .unwrap_or(308);
    Ok(Redirect {
        src,
        dst,
        status,
        when,
        unless,
    })
}

/// That a redirect's `dst`, at `what`, is a path or an absolute http(s) URL.
fn check_redirect_dst(dst: &str, what: &str) -> Result<(), String> {
    let valid = match dst
        .strip_prefix("https://")
        .or_else(|| dst.strip_prefix("http://"))
    {
        Some(rest) => !rest.split(['/', '?', '#']).next().unwrap_or("").is_empty(),
        None => dst.starts_with('/') && !dst.starts_with("//"),
    };
    if !valid {
        return Err(format!(
            "{what} {dst:?} must be a path starting with \"/\", such as \"/posts/{{slug}}\", or \
             an absolute http(s) URL, such as \"https://example.com/{{slug}}\""
        ));
    }
    if dst.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!("{what} {dst:?} must not contain whitespace"));
    }
    Ok(())
}

/// One of a frontend's `rewrites`, at `what`. A gateway it sends to must be
/// one of the frontend's `gateways`.
fn rewrite(value: Value, what: &str, gateways: &[String]) -> Result<Rewrite, String> {
    let mut obj = object(
        Some(value),
        what,
        "{ \"src\": \"/api/{*rest}\", \"dst\": { \"gateway\": \"api\" } }",
    )?;
    no_other_keys(&obj, what, &["src", "dst", "when", "unless"])?;
    let src = required(&mut obj, what, "src")?;
    let params = src_template(&src, &key(what, "src"))?;
    let (when, _) = conditions(obj.remove("when"), &key(what, "when"))?;
    let (unless, _) = conditions(obj.remove("unless"), &key(what, "unless"))?;
    let at = key(what, "dst");
    let uses_only_src = |text: &str, at: &str| -> Result<(), String> {
        for name in placeholders(text, at)? {
            if !params.iter().any(|p| p.name == name) {
                return Err(format!(
                    "{at} {text:?} uses {{{name}}}, which its \"src\" doesn't bind"
                ));
            }
        }
        Ok(())
    };
    let dst = match obj.remove("dst") {
        None => return Err(format!("{what} must set \"dst\"")),
        Some(Value::String(file)) => {
            check_rewrite_path(&file, &at)?;
            uses_only_src(&file, &at)?;
            RewriteDst::File(file)
        }
        Some(Value::Object(mut dst)) => {
            no_other_keys(&dst, &at, &["gateway", "path"])?;
            let gateway = required(&mut dst, &at, "gateway")?;
            if !gateways.contains(&gateway) {
                let listed = match gateways {
                    [] => "it lists none".to_string(),
                    _ => format!(
                        "it lists {}",
                        gateways
                            .iter()
                            .map(|g| format!("{g:?}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                };
                return Err(format!(
                    "{} {gateway:?} is not one of the frontend's \"gateways\" ({listed}): list it there",
                    key(&at, "gateway")
                ));
            }
            let path = match dst.remove("path") {
                None => None,
                Some(path) => {
                    let path_at = key(&at, "path");
                    let path = string(path, &path_at)?;
                    check_rewrite_path(&path, &path_at)?;
                    uses_only_src(&path, &path_at)?;
                    Some(path)
                }
            };
            RewriteDst::Gateway { gateway, path }
        }
        Some(_) => {
            return Err(format!(
                "{at} must be a file of the output, such as \"/index.html\", or a gateway, such \
                 as {{ \"gateway\": \"api\", \"path\": \"/{{rest}}\" }}"
            ));
        }
    };
    Ok(Rewrite {
        src,
        dst,
        when,
        unless,
    })
}

/// Whether `name` is an HTTP token (RFC 9110), as header and cookie names
/// are.
fn is_token(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// The headers a frontend can't set, lowercase, and why.
const RESERVED_HEADERS: &[(&str, &str)] = &[
    (
        "connection",
        "it is about the connection, which the server manages",
    ),
    ("content-length", "the server sets it from what it sends"),
    (
        "keep-alive",
        "it is about the connection, which the server manages",
    ),
    ("location", "it is a redirect's: use \"redirects\""),
    ("set-cookie", "a static frontend's responses set no cookies"),
    ("te", "it is about the connection, which the server manages"),
    ("trailer", "the server frames its responses"),
    ("transfer-encoding", "the server frames its responses"),
    (
        "upgrade",
        "it is about the connection, which the server manages",
    ),
];

/// Headers at `what`: values by name, names unique case-insensitively, none
/// [reserved](RESERVED_HEADERS), nor a Content-Security-Policy when `has_csp`
/// says the structured `content_security_policy` is set.
fn headers(value: Value, what: &str, has_csp: bool) -> Result<BTreeMap<String, String>, String> {
    let Value::Object(obj) = value else {
        return Err(format!(
            "{what} must be an object of header values by name, e.g. {{ \"X-Frame-Options\": \"DENY\" }}"
        ));
    };
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    let mut headers = BTreeMap::new();
    for (name, value) in obj {
        if !is_token(&name) {
            return Err(format!(
                "{what} has invalid header name {name:?}: use ASCII letters, digits, and \
                 !#$%&'*+-.^_`|~"
            ));
        }
        let lower = name.to_ascii_lowercase();
        if let Some((_, why)) = RESERVED_HEADERS.iter().find(|(h, _)| *h == lower) {
            return Err(format!("{what} can't set {name}: {why}"));
        }
        if has_csp
            && (lower == "content-security-policy"
                || lower == "content-security-policy-report-only")
        {
            return Err(format!(
                "{what} cannot set {name} when \"content_security_policy\" is configured; add its \
                 directives to \"content_security_policy\" instead"
            ));
        }
        if let Some(other) = seen.insert(lower, name.clone()) {
            let (a, b) = match other < name {
                true => (other, name),
                false => (name, other),
            };
            return Err(format!(
                "{what} sets duplicate headers {a:?} and {b:?} (header names are case-insensitive)"
            ));
        }
        let at = key(what, &name);
        let Value::String(value) = value else {
            return Err(format!("{at} must be a string"));
        };
        if value.chars().any(|c| c.is_control() && c != '\t') {
            return Err(format!("{at} must not contain control characters"));
        }
        headers.insert(name, value);
    }
    Ok(headers)
}

/// The Content-Security-Policy directives a frontend's policy may set: CSP
/// Level 3's.
const CSP_DIRECTIVES: &[&str] = &[
    "default-src",
    "script-src",
    "script-src-elem",
    "script-src-attr",
    "style-src",
    "style-src-elem",
    "style-src-attr",
    "img-src",
    "font-src",
    "connect-src",
    "media-src",
    "object-src",
    "frame-src",
    "child-src",
    "worker-src",
    "manifest-src",
    "prefetch-src",
    "base-uri",
    "form-action",
    "frame-ancestors",
    "sandbox",
    "report-uri",
    "report-to",
    "upgrade-insecure-requests",
    "block-all-mixed-content",
    "require-trusted-types-for",
    "trusted-types",
    "navigate-to",
    "fenced-frame-src",
];

/// The directives that take no sources.
const CSP_VALUELESS: &[&str] = &["upgrade-insecure-requests", "block-all-mixed-content"];

/// The source keywords, which a policy writes quoted: unquoted, each is a
/// host of that name.
const CSP_KEYWORDS: &[&str] = &[
    "self",
    "none",
    "unsafe-inline",
    "unsafe-eval",
    "strict-dynamic",
    "unsafe-hashes",
    "report-sample",
    "wasm-unsafe-eval",
];

/// What stands for the origins of the frontend's gateways in a policy.
const ENCORE_GATEWAYS: &str = "encore://gateways";

/// A frontend's `content_security_policy`.
fn content_security_policy(
    value: Value,
    gateways: &[String],
) -> Result<ContentSecurityPolicy, String> {
    let what = "\"content_security_policy\"";
    const EXAMPLE: &str = "{ \"directives\": { \"default-src\": [\"'self'\"], \"connect-src\": [\"'self'\", \"encore://gateways\"] } }";
    let mut obj = object(Some(value), what, EXAMPLE)?;
    no_other_keys(&obj, what, &["directives", "report_only"])?;
    let report_only = obj
        .remove("report_only")
        .map(|v| boolean(v, &key(what, "report_only")))
        .transpose()?
        .unwrap_or(false);
    let at = key(what, "directives");
    let directives = match obj.remove("directives") {
        Some(Value::Object(directives)) if !directives.is_empty() => directives,
        Some(Value::Object(_)) => {
            return Err(format!(
                "{at} must specify at least one directive, e.g. {EXAMPLE}"
            ));
        }
        Some(_) => {
            return Err(format!(
                "{at} must be an object of sources by directive, e.g. {EXAMPLE}"
            ));
        }
        None => return Err(format!("{what} must set \"directives\", e.g. {EXAMPLE}")),
    };
    let mut out = BTreeMap::new();
    for (name, sources) in directives {
        if !CSP_DIRECTIVES.contains(&name.as_str()) {
            let hint = nearest(&name.to_ascii_lowercase(), CSP_DIRECTIVES)
                .map(|n| format!(" (did you mean \"{n}\"?)"))
                .unwrap_or_default();
            return Err(format!(
                "{at} has unknown Content-Security-Policy directive {name:?}{hint}"
            ));
        }
        let directive_at = key(&at, &name);
        let sources = strings(sources, &directive_at)?;
        if CSP_VALUELESS.contains(&name.as_str()) && !sources.is_empty() {
            return Err(format!("{directive_at} does not accept sources; use []"));
        }
        for source in &sources {
            check_csp_source(source, &name, &directive_at, gateways)?;
        }
        if sources.len() > 1 && sources.iter().any(|s| s.eq_ignore_ascii_case("'none'")) {
            return Err(format!(
                "{directive_at} lists 'none' beside other sources, which browsers then ignore: \
                 give 'none' alone, or leave it out"
            ));
        }
        out.insert(name, sources);
    }
    Ok(ContentSecurityPolicy {
        directives: out,
        report_only,
    })
}

/// That `source`, one of directive `directive`'s at `what`, is one source:
/// a keyword quoted, and Encore's `encore://gateways` tokens naming the
/// frontend's `gateways`.
fn check_csp_source(
    source: &str,
    directive: &str,
    what: &str,
    gateways: &[String],
) -> Result<(), String> {
    if source.is_empty()
        || source
            .chars()
            .any(|c| c.is_whitespace() || c == ';' || c == ',')
    {
        return Err(format!(
            "{what} lists invalid source {source:?}: each entry must be a single non-empty \
             source string"
        ));
    }
    let lower = source.to_ascii_lowercase();
    if !matches!(directive, "report-uri" | "report-to") && CSP_KEYWORDS.contains(&lower.as_str()) {
        return Err(format!(
            "{what} lists {source:?} unquoted, which is a host of that name: write the keyword \
             quoted, \"'{lower}'\""
        ));
    }
    if !lower.starts_with("encore://") {
        return Ok(());
    }
    match source.strip_prefix(ENCORE_GATEWAYS) {
        Some("") if gateways.is_empty() => Err(format!(
            "{what} lists {source:?}, the origins of the frontend's gateways, but it lists no \
             \"gateways\""
        )),
        Some("") => Ok(()),
        Some(rest) if rest.starts_with('/') => {
            let name = &rest[1..];
            match gateways.iter().any(|g| g == name) {
                true => Ok(()),
                false => Err(format!(
                    "{what} lists {source:?}, but {name:?} is not one of the frontend's \
                     \"gateways\": list it there"
                )),
            }
        }
        _ => Err(format!(
            "{what} lists unknown source {source:?}: supported Encore sources are \
             \"{ENCORE_GATEWAYS}\" (all listed gateways) and \"{ENCORE_GATEWAYS}/<name>\" (a specific \
             gateway)"
        )),
    }
}

/// One of a frontend's `files` rules, at `what`.
fn file_rule(value: Value, what: &str, has_csp: bool) -> Result<FileRule, String> {
    let mut obj = object(
        Some(value),
        what,
        "{ \"match\": \"/assets/**\", \"headers\": { \"Cache-Control\": \"public, max-age=31536000\" } }",
    )?;
    no_other_keys(&obj, what, &["match", "headers", "hashed"])?;
    let glob = required(&mut obj, what, "match")?;
    if let Err(why) = check_glob(&glob) {
        return Err(format!("{} {glob:?} {why}", key(what, "match")));
    }
    let headers = obj
        .remove("headers")
        .map(|v| headers(v, &key(what, "headers"), has_csp))
        .transpose()?
        .unwrap_or_default();
    let hashed = obj
        .remove("hashed")
        .map(|v| boolean(v, &key(what, "hashed")))
        .transpose()?;
    if headers.is_empty() && hashed.is_none() {
        return Err(format!(
            "{what} has no effect: set \"headers\" or \"hashed\""
        ));
    }
    Ok(FileRule {
        r#match: glob,
        headers,
        hashed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{RunConfig, ScriptRun, ScriptTest, TestConfig};

    const PATH: &str = "web/encore.frontend.json";

    #[test]
    fn parses_a_minimal_config() {
        let fe = parse_config(r#"{ "name": "web", "lang": "typescript" }"#, PATH).unwrap();
        assert_eq!(fe.name, "web");
        assert_eq!(fe.lang, ServiceLang::TypeScript);
        // Every phase defaults to its conventional package script.
        assert_eq!(fe.build, BuildConfig::Script(ScriptBuild::default()));
        assert_eq!(fe.run, RunConfig::Script(ScriptRun::default()));
        assert_eq!(fe.test, TestConfig::Script(ScriptTest::default()));
        assert_eq!(fe.output, "dist");
        assert!(fe.serving.is_default());
        assert_eq!(fe.root_dir, "web");
    }

    #[test]
    fn a_problem_is_put_on_its_top_level_value() {
        let text = r#"{ "name": "web", "lang": "typescript", "trailing_slash": "sometimes" }"#;
        let err = parse_config_at(text, PATH).unwrap_err();
        let (start, end) = err.at.expect("a range");
        assert_eq!(&text[start as usize..end as usize], r#""sometimes""#);

        let text = r#"{ "name": "web", "lang": "typescript", "env_prefixes": ["APP_"] }"#;
        let err = parse_config_at(text, PATH).unwrap_err();
        let (start, end) = err.at.expect("a range");
        assert_eq!(&text[start as usize..end as usize], r#"["APP_"]"#);
    }

    #[test]
    fn gateway_urls_are_named_for_every_built_in_prefix() {
        let urls: BTreeMap<String, String> = [
            ("api", "http://api.localhost:4000"),
            ("edge-api", "http://edge-api.localhost:4000"),
        ]
        .into_iter()
        .map(|(name, url)| (name.to_string(), url.to_string()))
        .collect();

        // No `gateways`, none.
        let fe = parse_config(r#"{ "name": "web", "lang": "typescript" }"#, PATH).unwrap();
        assert!(gateway_url_env(&fe, &urls).is_empty());

        // Each listed gateway's, kebab names as `_`, bare and under every
        // built-in prefix.
        let fe = parse_config(
            r#"{ "name": "web", "lang": "typescript", "gateways": ["edge-api", "api", "gone"] }"#,
            PATH,
        )
        .unwrap();
        let env = gateway_url_env(&fe, &urls);
        let names: Vec<&str> = env.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "ENCORE_GATEWAY_URL_API",
                "VITE_ENCORE_GATEWAY_URL_API",
                "NEXT_PUBLIC_ENCORE_GATEWAY_URL_API",
                "PUBLIC_ENCORE_GATEWAY_URL_API",
                "NUXT_PUBLIC_ENCORE_GATEWAY_URL_API",
                "VUE_APP_ENCORE_GATEWAY_URL_API",
                "ENCORE_GATEWAY_URL_EDGE_API",
                "VITE_ENCORE_GATEWAY_URL_EDGE_API",
                "NEXT_PUBLIC_ENCORE_GATEWAY_URL_EDGE_API",
                "PUBLIC_ENCORE_GATEWAY_URL_EDGE_API",
                "NUXT_PUBLIC_ENCORE_GATEWAY_URL_EDGE_API",
                "VUE_APP_ENCORE_GATEWAY_URL_EDGE_API",
            ]
        );
        for (name, url) in &env {
            let want = match name.ends_with("EDGE_API") {
                true => "http://edge-api.localhost:4000",
                false => "http://api.localhost:4000",
            };
            assert_eq!(url, want, "{name}");
        }
    }

    #[test]
    fn exclude_entries_of_not_found_are_paths_or_prefixes() {
        for ok in ["/api", "/api/**", "/a/b.txt", "/", "//**"] {
            assert!(is_path_or_prefix(ok), "{ok}");
        }
        for bad in ["api", "/**", "/api/*", "/a/**/b", "/api**", ""] {
            assert!(!is_path_or_prefix(bad), "{bad}");
        }
    }

    #[test]
    fn placeholders_are_whole_names_in_braces() {
        assert_eq!(
            placeholders("https://{host}.example.com/{rest}?x=1", "d").unwrap(),
            ["host", "rest"]
        );
        assert!(placeholders("/a/b", "d").unwrap().is_empty());
        for bad in ["/{", "/}", "/{a{b}}", "/{}", "/{*rest}", "/{a/b}"] {
            assert!(placeholders(bad, "d").is_err(), "{bad}");
        }
    }
}
