//! Service-configuration frontend: turns the contents of an
//! `encore.service.json` file into the language-agnostic [`crate::ir::Service`].
//!
//! This is the config-file analogue of the [`crate::ts`] frontend — a pure
//! function with no salsa. The salsa query [`crate::queries::service`] wraps it
//! and lifts a parse failure into a [`crate::ir::Diagnostic`].
//!
//! A service's processes and phases (its target, `build`, `dev`, `test` and
//! `workers`) are [`crate::process`]'s to read: `lang` decides what each
//! takes. Unknown top-level keys are refused, suggesting the nearest.

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::ir::{
    ApiEntry, BuildHook, CustomCmd, EncoreEntry, GoTest, GraphQlEntry, GrpcEntry, HttpEntry,
    OpenApiEntry, PythonTest, RunConfig, RustTest, ScriptTest, Service, ServiceFrontend,
    ServiceGateway, ServiceLang, TestConfig, TsTest, Worker,
};

/// The on-disk shape of an `encore.service.json` file.
///
/// Everything not named here is in `rest`: the process keys, which
/// [`crate::process::take`] takes out, and what is left, which is refused.
/// `name`/`lang` are optional so a missing/empty value produces our own
/// targeted message rather than serde's generic "missing field".
#[derive(Deserialize)]
struct RawConfig {
    name: Option<String>,
    lang: Option<ServiceLang>,
    /// What kind of service it is: `"encore-api"` for one whose endpoints
    /// are written with Encore's API framework. Absent for any other.
    #[serde(default, rename = "type")]
    ty: Option<Value>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    api: Option<Value>,
    #[serde(default)]
    clients: Option<Value>,
    /// What `clients` was called, read only to say so.
    #[serde(default)]
    dependencies: Option<Value>,
    #[serde(default)]
    frontend: Option<Value>,
    #[serde(default)]
    gateway: Option<Value>,
    #[serde(default)]
    tags: Option<Value>,
    /// What `dev` was called, read only to say so.
    #[serde(default)]
    run: Option<Value>,
    /// What `build.docker` and `start` were, read only to say so.
    #[serde(default)]
    docker: Option<Value>,
    #[serde(flatten)]
    rest: Map<String, Value>,
}

/// A `type`-tagged strategy phase, used only for error messages: what the
/// `encore.systest.json` parser ([`crate::suite`]) reads such phases of.
#[derive(Clone, Copy)]
pub(crate) enum Phase {
    Test,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Phase::Test => "test",
        }
    }
}

/// Parse the contents of an `encore.service.json` file at `file_path` into a
/// [`Service`], returning a human-readable message describing the first problem
/// found.
///
/// `file_path` is the path to the config file itself; its parent directory
/// becomes the service's [`root_dir`](Service::root_dir). The contents alone
/// don't carry the location, so the caller passes it in.
pub fn parse_config(text: &str, file_path: &str) -> Result<Service, String> {
    parse_config_at(text, file_path).map_err(|e| e.message)
}

/// [`parse_config`], with the position of a problem that is about one value.
/// The salsa query reads this to put the diagnostic on the value.
pub(crate) fn parse_config_at(text: &str, file_path: &str) -> Result<Service, ConfigError> {
    let raw: RawConfig = serde_json::from_str(text).map_err(|e| {
        format!(
            "invalid encore.service.json: {e}{}",
            crate::gateway::cors_key_hint(&e.to_string())
        )
    })?;

    let name = check_component_name(text, "encore.service.json", "service", raw.name)?;
    let lang = raw.lang.ok_or_else(|| {
        "encore.service.json must set \"lang\" to \"typescript\", \"go\", \"rust\", or \"python\""
            .to_string()
    })?;

    // A TypeScript service that hosts a frontend (declares a `frontend`
    // section) builds, runs, and tests like a file-declared
    // `encore.frontend.json`: framework tooling driven through `package.json`
    // scripts, not the plain TypeScript-service defaults (rolldown bundle /
    // serve-stub / vitest). ADR 0002 makes a service-hosted frontend and a
    // file-declared one the same web surface, so their phase defaults must
    // match. A Go, Rust or Python service serves its frontend from its own
    // code, and keeps its language's defaults.
    let frontend = resolve_frontend_section(raw.frontend)?;
    let is_frontend = frontend.is_some() && lang == ServiceLang::TypeScript;

    if is_run_none(&raw.run) {
        return Err(
            "\"run\": \"none\" is now \"api\": false (for a service with no main process that only runs \"workers\")"
                .to_string()
                .into(),
        );
    }
    if raw.run.is_some() {
        return Err(
            "\"run\" is now \"dev\": how `encore run` starts the service, e.g. { \"cmd\": [\"node\", \"server.js\"] }; its target (\"package\", \"bin\", \"module\" or \"entry\") is a top-level key"
                .to_string()
                .into(),
        );
    }
    if raw.docker.is_some() {
        return Err(
            "\"docker\" is no longer supported: the image's base is \"build\".\"docker\".\"base_image\", and the command a release starts with is the service's \"start\""
                .to_string()
                .into(),
        );
    }
    let mut rest = raw.rest;
    let process = crate::process::take(&mut rest, lang)?;
    rest.remove("$schema");
    crate::process::no_other_keys(
        &rest,
        "encore.service.json",
        &[
            "name",
            "lang",
            "type",
            "description",
            crate::process::target_key(lang),
            "args",
            "start",
            "build",
            "dev",
            "test",
            "api",
            "clients",
            "frontend",
            "gateway",
            "workers",
            "tags",
        ],
    )?;
    let resolved_api = resolve_api(raw.api)?;
    let phases = crate::process::resolve(process, lang, is_frontend, resolved_api.no_main)?;
    let mut api = resolved_api.specs;
    let expose = resolved_api.expose;
    // The framework's endpoints are the service's API documentation, beside
    // any the `api` list declares. Last, so the listed entries keep the
    // positions their diagnostics name.
    if resolve_type(raw.ty, lang)? == Some(ServiceType::EncoreApi) {
        api.push(ApiEntry::Encore(EncoreEntry {}));
    }
    // Validated here, read by the usage analysis ([`clients`]).
    if raw.dependencies.is_some() {
        return Err(
            "\"dependencies\" is now \"clients\": rename it, keeping the services it lists"
                .to_string()
                .into(),
        );
    }
    let (_, client_graphql) = resolve_clients(raw.clients, &name)?;
    let gateway = resolve_gateway_section(raw.gateway)?;
    if phases.run == RunConfig::None {
        check_workers_only(
            &api,
            &expose,
            frontend.is_some(),
            gateway.is_some(),
            &phases.workers,
        )?;
    }
    let tags = crate::tags::from_config(text, raw.tags)?;

    Ok(Service {
        name,
        lang,
        doc: raw
            .description
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty()),
        build: phases.build,
        build_hooks: phases.build_hooks,
        run: phases.run,
        dev_hooks: phases.dev_hooks,
        test: phases.test,
        test_hooks: phases.test_hooks,
        args: phases.args,
        api,
        expose,
        frontend,
        gateway,
        workers: phases.workers,
        docker: phases.docker,
        tags,
        domain: None,
        client_graphql,
        root_dir: service_root_dir(file_path),
    })
}

/// Whether a `run` value is `"none"`: the service has no main process and
/// runs only its Workers (ADR 0014).
fn is_run_none(value: &Option<Value>) -> bool {
    matches!(value, Some(Value::String(s)) if s == "none")
}

/// That a service with no main process needs none: it serves nothing, and
/// has Workers to run. What else needs the main process (cron jobs,
/// subscriptions no Worker consumes) is checked against its resources, in
/// [`crate::validate`].
fn check_workers_only(
    api: &[ApiEntry],
    expose: &[crate::ir::ServiceExpose],
    frontend: bool,
    gateway: bool,
    workers: &[Worker],
) -> Result<(), String> {
    let needs = if !api.is_empty() || !expose.is_empty() {
        Some("an API")
    } else if frontend {
        Some("a \"frontend\" section")
    } else if gateway {
        Some("a \"gateway\" section")
    } else {
        None
    };
    if let Some(what) = needs {
        return Err(format!(
            "\"api\": false cannot be combined with {what} because it disables the service's main process"
        ));
    }
    if workers.is_empty() {
        return Err(
            "\"api\": false disables the main process, leaving nothing to run; declare at least one worker in \"workers\"".to_string(),
        );
    }
    Ok(())
}

/// A config file's problem, as a message and, when it is about one value, the
/// byte range of that value in the file's text.
pub(crate) struct ConfigError {
    pub message: String,
    pub at: Option<(u32, u32)>,
}

impl From<String> for ConfigError {
    fn from(message: String) -> Self {
        ConfigError { message, at: None }
    }
}

/// The longest a service, frontend, gateway or domain name may be, as a DNS
/// label's.
pub const MAX_NAME_LEN: usize = 63;

/// Whether `name` can name a service, a frontend, a gateway or a domain: a
/// DNS label (RFC 1035) in lowercase, which is lowercase ASCII letters, digits
/// and `-`, starting with a letter, not ending with `-`, without `--`, and at
/// most [`MAX_NAME_LEN`] characters (ADR 0017).
///
/// The name is a hostname: of the component's local URL, and what a
/// deployment derives its cloud names and default hostnames from. Where it has
/// to be an identifier it is spelled by [`identifier`].
pub fn is_valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    let (Some(first), Some(last)) = (bytes.first(), bytes.last()) else {
        return false;
    };
    bytes.len() <= MAX_NAME_LEN
        && first.is_ascii_lowercase()
        && *last != b'-'
        && !name.contains("--")
        && bytes
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// A [valid](is_valid_name) name spelled as an identifier, where it has to be
/// one: a generated client's field, a Go package, a Python module, a database
/// role. `-` becomes `_`; a valid name has no `_`, so two names never spell
/// one identifier.
pub fn identifier(name: &str) -> String {
    name.replace('-', "_")
}

/// `name` respelled the way [`is_valid_name`] spells names: a word boundary in
/// `camelCase` or `PascalCase` and every run of other characters (`_`, `.`,
/// spaces, non-ASCII) become one `-`, letters are lowercased, and leading and
/// trailing `-` are dropped. `UserEvents` and `user_events` both become
/// `user-events`.
///
/// The result is not checked: it may still start with a digit, be empty or be
/// too long.
pub fn normalize_name(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::with_capacity(name.len());
    // Whether a `-` is owed before the next letter or digit.
    let mut gap = false;
    for (i, &c) in chars.iter().enumerate() {
        if !c.is_ascii_alphanumeric() {
            gap = true;
            continue;
        }
        if c.is_ascii_uppercase() && i > 0 {
            // `userEvents`, `v2Api` and the `E` of `HTTPEvents` start a word.
            let prev = chars[i - 1];
            let next_lower = chars.get(i + 1).is_some_and(|n| n.is_ascii_lowercase());
            if prev.is_ascii_lowercase()
                || prev.is_ascii_digit()
                || (prev.is_ascii_uppercase() && next_lower)
            {
                gap = true;
            }
        }
        if gap && !out.is_empty() {
            out.push('-');
        }
        gap = false;
        out.push(c.to_ascii_lowercase());
    }
    out
}

/// The valid name nearest `name`, to suggest in place of it: its
/// [normalized](normalize_name) spelling, if that is valid and differs. `None`
/// when there is no such near name, as for `1users`, or when `name` has
/// non-ASCII characters, whose meaning a respelling would lose.
pub fn suggest_name(name: &str) -> Option<String> {
    if !name.is_ascii() {
        return None;
    }
    let suggestion = normalize_name(name);
    (suggestion != name && is_valid_name(&suggestion)).then_some(suggestion)
}

/// Why `name` can't name a `kind` (service, worker, …), with the
/// [nearest valid name](suggest_name) to try instead, if there is one.
pub(crate) fn invalid_name_message(kind: &str, name: &str) -> String {
    let mut message = format!(
        "invalid {kind} name {name:?}: must be lowercase letters, digits and hyphens, \
         start with a letter, not end with a hyphen nor have two in a row, and be at \
         most {MAX_NAME_LEN} characters"
    );
    if let Some(suggestion) = suggest_name(name) {
        message.push_str(&format!(" (try {suggestion:?})"));
    }
    message
}

/// The names no component — service, frontend or gateway, which share one
/// namespace — may have, though they are [valid](is_valid_name) (ADR 0017).
/// Files keyed by component name use them for what is no one component's:
/// `[all]` in a deployer's `encore build --build-env` file is every service
/// and static frontend, and `[shared]` in `secrets.user.toml` the app-wide
/// secrets, beside a table per service.
pub const RESERVED_COMPONENT_NAMES: &[&str] = &["all", "shared"];

/// Whether `name` is [reserved](RESERVED_COMPONENT_NAMES): no service,
/// frontend or gateway may have it.
pub fn is_reserved_component_name(name: &str) -> bool {
    RESERVED_COMPONENT_NAMES.contains(&name)
}

/// [`check_name`] for a component's `name`: a service's, a frontend's or a
/// gateway's, which may also not be [reserved](is_reserved_component_name).
pub(crate) fn check_component_name(
    text: &str,
    file: &str,
    kind: &str,
    name: Option<String>,
) -> Result<String, ConfigError> {
    let name = check_name(text, file, kind, name)?;
    if is_reserved_component_name(&name) {
        return Err(ConfigError {
            message: format!(
                "{kind} name {name:?} is reserved ({} are reserved for non-component entries); choose another name",
                RESERVED_COMPONENT_NAMES
                    .iter()
                    .map(|name| format!("{name:?}"))
                    .collect::<Vec<_>>()
                    .join(" and ")
            ),
            at: name_range(text),
        });
    }
    Ok(name)
}

/// Checks a config file's `name`, which names a `kind` (service, frontend,
/// gateway, domain, suite) in the config file `file`: set, non-empty, and
/// [valid](is_valid_name). A name that is written but wrong is reported at its
/// value in `text`.
pub(crate) fn check_name(
    text: &str,
    file: &str,
    kind: &str,
    name: Option<String>,
) -> Result<String, ConfigError> {
    let Some(name) = name else {
        return Err(format!("{file} must set a non-empty \"name\"").into());
    };
    let message = if name.is_empty() {
        format!("{file} must set a non-empty \"name\"")
    } else if !is_valid_name(&name) {
        invalid_name_message(kind, &name)
    } else {
        return Ok(name);
    };
    Err(ConfigError {
        message,
        at: name_range(text),
    })
}

/// The byte range of the top-level `name` value in a config's `text`, quotes
/// included. `None` when the text has no such string.
fn name_range(text: &str) -> Option<(u32, u32)> {
    value_range(text, "name")
}

/// The byte range of the value of the top-level key `key` in a config's
/// `text`. `None` when the text is no object, or has no such key.
pub(crate) fn value_range(text: &str, key: &str) -> Option<(u32, u32)> {
    let object: std::collections::BTreeMap<
        std::borrow::Cow<'_, str>,
        &serde_json::value::RawValue,
    > = serde_json::from_str(text).ok()?;
    let value = object.get(key)?.get();
    // The raw value borrows from `text`, so its offset is where it is written.
    let start = (value.as_ptr() as usize).checked_sub(text.as_ptr() as usize)?;
    Some((start as u32, (start + value.len()) as u32))
}

/// Parses the `frontend` section: the declaration that this service hosts a
/// frontend. Unknown fields are rejected so a typo'd future option fails
/// loudly.
fn resolve_frontend_section(value: Option<Value>) -> Result<Option<ServiceFrontend>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    let Value::Object(mut obj) = value else {
        return Err("\"frontend\" must be an object, e.g. {}".to_string());
    };
    let (mut gateways, gateway_graphql) = match obj.remove("gateways") {
        Some(v) => {
            crate::graphql_queries::parse_gateway_list(v, "\"frontend\".\"gateways\"", true)?
        }
        None => (Vec::new(), std::collections::BTreeMap::new()),
    };
    if let Some(extra) = obj.keys().next() {
        return Err(format!(
            "invalid \"frontend\" config: unknown field `{extra}`, expected `gateways`"
        ));
    }
    if !gateways.is_empty() {
        check_gateway_list(&gateways, "\"frontend\".\"gateways\"")?;
        gateways.sort();
    }
    Ok(Some(ServiceFrontend {
        gateways,
        gateway_graphql,
    }))
}

/// Parses the `gateway` section: the declaration that this service hosts a
/// gateway (ADR 0008), taking what `encore.gateway.json` takes but its name.
/// Unknown fields are rejected, as they are there: a misspelled `cors` would
/// otherwise leave an origin quietly unallowed.
fn resolve_gateway_section(value: Option<Value>) -> Result<Option<ServiceGateway>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    if !value.is_object() {
        return Err("\"gateway\" must be an object, e.g. {}".to_string());
    }
    if value.get("default").is_some() {
        return Err(DEFAULT_GATEWAY_REMOVED.to_string());
    }
    let section: ServiceGateway =
        serde_json::from_value(value).map_err(|e| format!("invalid \"gateway\" config: {e}"))?;
    Ok(Some(section))
}

/// Why a gateway's `default` is refused.
pub(crate) const DEFAULT_GATEWAY_REMOVED: &str = "\"default\" on a gateway is no longer supported; remove it and specify the gateway name in each expose rule";

/// Splits a strategy field into its resolved `type` string and the remaining
/// options object (with `type` removed), or returns `None` if the field is
/// absent (so the caller applies the language default).
///
/// A resolved strategy `type` plus its remaining options object (`type` removed).
pub(crate) type SplitConfig = (String, Map<String, Value>);

/// `default_type` is the `type` implied by the service's `lang` for this phase.
pub(crate) fn split_config(
    value: Option<Value>,
    phase: Phase,
    default_type: &str,
) -> Result<Option<SplitConfig>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    let Value::Object(mut obj) = value else {
        return Err(format!(
            "\"{}\" must be an object, e.g. {{ \"type\": \"custom\", \"cmd\": [...] }}",
            phase.name()
        ));
    };
    let ty = match obj.remove("type") {
        Some(Value::String(s)) => s,
        Some(_) => return Err(format!("\"{}\".type must be a string", phase.name())),
        None => default_type.to_string(),
    };
    Ok(Some((ty, obj)))
}

/// Deserialize the leftover options object into a strategy option struct,
/// wrapping serde errors with phase/type context.
pub(crate) fn options<T: serde::de::DeserializeOwned>(
    obj: Map<String, Value>,
    phase: Phase,
    ty: &str,
) -> Result<T, String> {
    serde_json::from_value(Value::Object(obj))
        .map_err(|e| format!("invalid \"{}\" config for type \"{ty}\": {e}", phase.name()))
}

/// The object form of a build hook.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBuildHook {
    command: String,
    #[serde(default)]
    env: std::collections::BTreeMap<String, String>,
}

/// One hook at `what`: a command line, or an object of one and the variables
/// it is given.
pub(crate) fn hook(what: &str, value: Value) -> Result<BuildHook, String> {
    let RawBuildHook { command, env } = match value {
        Value::String(command) => RawBuildHook {
            command,
            env: Default::default(),
        },
        value @ Value::Object(_) => {
            serde_json::from_value(value).map_err(|e| format!("invalid {what}: {e}"))?
        }
        _ => {
            return Err(format!(
                "{what} must be a shell command, e.g. \"npm run build\", or an object, \
                 e.g. {{ \"command\": \"make assets\", \"env\": {{ \"NODE_ENV\": \"production\" }} }}"
            ));
        }
    };
    if command.trim().is_empty() {
        return Err(format!(
            "{what} must not be empty; provide a command or omit the field"
        ));
    }
    if command.contains('\0') {
        return Err(format!("{what} must not contain a NUL byte"));
    }
    for (name, value) in &env {
        if !encore_runtimecfg::env_vars::is_valid_name(name) {
            return Err(format!(
                "{what}.env has invalid environment variable name {name:?}: use ASCII letters, digits, '_', and '.', starting with a letter or '_'"
            ));
        }
        if encore_runtimecfg::env_vars::is_reserved(name) {
            return Err(format!(
                "{what}.env can't set {name}: Encore sets its own variables \
                 (ENCORE_*, PORT) itself"
            ));
        }
        if value.contains('\0') {
            return Err(format!(
                "{what}.env value for {name} must not contain a NUL byte"
            ));
        }
    }
    Ok(BuildHook { command, env })
}

/// Constructs the [`TestConfig`] variant selected by a resolved `type` string.
/// Shared with the `encore.systest.json` parser ([`crate::suite`]).
pub(crate) fn test_from_type(ty: &str, obj: Map<String, Value>) -> Result<TestConfig, String> {
    Ok(match ty {
        "go" => TestConfig::Go(options::<GoTest>(obj, Phase::Test, ty)?),
        "rust" => TestConfig::Rust(options::<RustTest>(obj, Phase::Test, ty)?),
        "python" => TestConfig::Python(options::<PythonTest>(obj, Phase::Test, ty)?),
        "typescript" => TestConfig::TypeScript(options::<TsTest>(obj, Phase::Test, ty)?),
        "script" => TestConfig::Script(options::<ScriptTest>(obj, Phase::Test, ty)?),
        "custom" => TestConfig::Custom(options::<CustomCmd>(obj, Phase::Test, ty)?),
        other => {
            return Err(format!(
                "unknown \"test\" type \"{other}\" (expected one of: go, rust, python, typescript, script, custom)"
            ));
        }
    })
}

/// Parses the `api` array: each element is a tagged object like the strategy
/// configs, but `type` is required — no variant is implied by `lang`. Entries
/// are identified by position (diagnostics, meta output, and endpoint
/// provenance all key off the index).
/// What a service's `api` declares.
struct ResolvedApi {
    /// Its `api.specs`.
    specs: Vec<ApiEntry>,
    /// Its `api.expose`.
    expose: Vec<crate::ir::ServiceExpose>,
    /// `"api": false`: the service has no main process, and runs only its
    /// Workers (ADR 0014).
    no_main: bool,
}

/// Parses `api`: an object of the APIs the service serves (`specs`) and its
/// routes on gateways (`expose`), or `false` for a service with no main
/// process. Omitted, the service's main process declares no API.
fn resolve_api(value: Option<Value>) -> Result<ResolvedApi, String> {
    let mut out = ResolvedApi {
        specs: Vec::new(),
        expose: Vec::new(),
        no_main: false,
    };
    let mut obj = match value {
        None => return Ok(out),
        Some(Value::Bool(false)) => {
            out.no_main = true;
            return Ok(out);
        }
        Some(Value::Bool(true)) => {
            return Err(
                "\"api\": true is not valid: omit \"api\" if the main process declares no API, or provide an object with \"specs\" and \"expose\""
                    .to_string(),
            )
        }
        Some(Value::Array(_)) => {
            return Err(
                "\"api\" is now an object: move its entries into \"api\".\"specs\", e.g. { \"specs\": [{ \"type\": \"openapi\", \"spec\": \"./openapi.yaml\" }] }"
                    .to_string(),
            )
        }
        Some(Value::Object(obj)) => obj,
        Some(_) => {
            return Err(
                "\"api\" must be an object, e.g. { \"specs\": [{ \"type\": \"openapi\", \"spec\": \"./openapi.yaml\" }], \"expose\": [{ \"gateway\": \"api\", \"path\": \"/users/{id}\" }] }, or false"
                    .to_string(),
            )
        }
    };
    if let Some(specs) = obj.remove("specs") {
        let Value::Array(items) = specs else {
            return Err(
                "\"api\".\"specs\" must be an array of objects, e.g. [{ \"type\": \"openapi\", \"spec\": \"./openapi.yaml\" }]"
                    .to_string(),
            );
        };
        out.specs = items
            .into_iter()
            .enumerate()
            .map(|(i, item)| resolve_api_entry(i, item))
            .collect::<Result<_, _>>()?;
    }
    if let Some(expose) = obj.remove("expose") {
        out.expose = crate::expose::parse_rules(expose, "\"api\".\"expose\"", "gateway")?
            .into_iter()
            .map(|(gateway, route)| crate::ir::ServiceExpose { gateway, route })
            .collect();
    }
    if let Some(key) = obj.keys().next() {
        return Err(format!(
            "unknown \"api\" key \"{key}\" (expected \"specs\" or \"expose\")"
        ));
    }
    Ok(out)
}

fn resolve_api_entry(index: usize, value: Value) -> Result<ApiEntry, String> {
    let Value::Object(mut obj) = value else {
        return Err(format!(
            "\"api\".\"specs\"[{index}] must be an object, e.g. {{ \"type\": \"openapi\", \"spec\": \"./openapi.yaml\" }}"
        ));
    };
    let ty = match obj.remove("type") {
        Some(Value::String(s)) => s,
        Some(_) => return Err(format!("\"api\".\"specs\"[{index}].type must be a string")),
        None => {
            return Err(format!(
                "\"api\".\"specs\"[{index}] must set \"type\" to \"openapi\", \"graphql\", \"grpc\", or \"http\""
            ));
        }
    };
    if obj.contains_key("expose") {
        return Err(format!(
            "\"api\".\"specs\"[{index}]: \"expose\" is no longer supported on spec entries; remove it and add a routing rule in \"api\".\"expose\" naming the gateway, e.g. {{ \"gateway\": \"api\", \"path\": \"/graphql\" }}"
        ));
    }
    let entry = match ty.as_str() {
        "encore" => {
            return Err(format!(
                "\"api\".\"specs\"[{index}]: Encore's API framework is not an \"api\" entry: set \"type\": \"encore-api\" at the top of encore.service.json, and its endpoints are documented with the service's API"
            ));
        }
        "openapi" => ApiEntry::OpenApi(api_options::<OpenApiEntry>(obj, index, &ty)?),
        "graphql" => ApiEntry::GraphQl(api_options::<GraphQlEntry>(obj, index, &ty)?),
        "grpc" => ApiEntry::Grpc(api_options::<GrpcEntry>(obj, index, &ty)?),
        "http" => {
            let mut e = api_options::<HttpEntry>(obj, index, &ty)?;
            // Both defaults need the deserialized entry, so they are resolved
            // here rather than by serde: the name comes from the prefix, and an
            // unnarrowed passthrough forwards every method.
            if e.name.is_empty() {
                e.name = default_http_name(&e.prefix);
            }
            if e.methods.is_empty() {
                e.methods = ALL_HTTP_METHODS.iter().map(|m| m.to_string()).collect();
            } else {
                for m in &mut e.methods {
                    *m = m.to_ascii_uppercase();
                }
                e.methods.sort();
                e.methods.dedup();
            }
            ApiEntry::Http(e)
        }
        other => {
            return Err(format!(
                "unknown \"api\".\"specs\"[{index}] type \"{other}\" (expected one of: openapi, graphql, grpc, http)"
            ));
        }
    };
    validate_api_entry(index, &entry)?;
    Ok(entry)
}

/// What kind of service a top-level `"type"` makes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServiceType {
    /// `"encore-api"`: the code in the service's subtree declares its
    /// endpoints with Encore's API framework, for Go (ADR 0023) and
    /// TypeScript (ADR 0010).
    EncoreApi,
}

fn resolve_type(value: Option<Value>, lang: ServiceLang) -> Result<Option<ServiceType>, String> {
    let ty = match value {
        None => return Ok(None),
        Some(Value::String(s)) if s == "encore-api" => ServiceType::EncoreApi,
        Some(Value::String(other)) => {
            return Err(format!(
                "unknown \"type\" \"{other}\": set \"type\": \"encore-api\" for services using Encore's API framework, or omit \"type\""
            ));
        }
        Some(_) => return Err("\"type\" must be a string, as \"encore-api\"".to_string()),
    };
    if !matches!(lang, ServiceLang::Go | ServiceLang::TypeScript) {
        return Err(format!(
            "\"type\": \"encore-api\": Encore's API framework is available for Go and \
             TypeScript services, not for \"{}\"",
            lang.as_str()
        ));
    }
    Ok(Some(ty))
}

/// Deserialize the leftover entry object into an api entry struct, wrapping
/// serde errors with index/type context.
fn api_options<T: serde::de::DeserializeOwned>(
    obj: Map<String, Value>,
    index: usize,
    ty: &str,
) -> Result<T, String> {
    serde_json::from_value(Value::Object(obj))
        .map_err(|e| format!("invalid \"api\".\"specs\"[{index}] config for type \"{ty}\": {e}"))
}

/// The value-level checks a deserialized api entry must pass: spec paths stay
/// inside the service root, entry names are identifiers, the GraphQL mount
/// path is well-formed, and gRPC service names are fully-qualified protobuf
/// names.
/// Content checks (does the file parse, do the names exist) live in the spec
/// queries; filesystem checks (does the file exist) live in [`crate::validate`].
fn validate_api_entry(index: usize, entry: &ApiEntry) -> Result<(), String> {
    match entry {
        ApiEntry::Encore(_) => Ok(()),
        ApiEntry::OpenApi(e) => {
            check_spec_path(index, "spec", &e.spec)?;
            check_entry_name(index, &e.name, "")
        }
        ApiEntry::GraphQl(e) => {
            check_spec_path(index, "schema", &e.schema)?;
            if !e.path.starts_with('/') {
                return Err(format!(
                    "\"api\".\"specs\"[{index}].path must start with \"/\" (got {:?})",
                    e.path
                ));
            }
            check_entry_name(index, &e.name, "")?;
            Ok(())
        }
        ApiEntry::Http(e) => {
            if !e.prefix.starts_with('/') {
                return Err(format!(
                    "\"api\".\"specs\"[{index}].prefix must start with \"/\" (got {:?})",
                    e.prefix
                ));
            }
            // The prefix is a URL path, not a filesystem path, but a ".."
            // segment in it is meaningless at best and a normalization hazard
            // at worst — reject it as the spec paths do.
            if e.prefix.split('/').any(|seg| seg == "..") {
                return Err(format!(
                    "\"api\".\"specs\"[{index}].prefix must not contain \"..\" (got {:?})",
                    e.prefix
                ));
            }
            check_entry_name(
                index,
                &e.name,
                "; set it explicitly when the prefix does not yield one",
            )?;
            for m in &e.methods {
                if !ALL_HTTP_METHODS.contains(&m.as_str()) {
                    return Err(format!(
                        "\"api\".\"specs\"[{index}].methods contains unknown HTTP method {m:?}"
                    ));
                }
            }
            Ok(())
        }
        ApiEntry::Grpc(e) => {
            check_spec_path(index, "protos", &e.protos)?;
            check_entry_name(index, &e.name, "")?;
            if let Some(services) = &e.services {
                if services.is_empty() {
                    return Err(format!(
                        "\"api\".\"specs\"[{index}].services must not be empty (omit it to expose all gRPC services defined under \"protos\")"
                    ));
                }
                for s in services {
                    if !is_proto_fqn(s) {
                        return Err(format!(
                            "\"api\".\"specs\"[{index}].services entries must be fully-qualified gRPC service names (e.g. \"users.v1.UserService\"), got {s:?}"
                        ));
                    }
                }
            }
            Ok(())
        }
    }
}

/// A spec path must stay within the service root: relative, and no `..`
/// components. Sharing across services goes through the app-level include
/// roots (`encore.app.json`'s `api.protos`), never relative-path escapes.
///
/// Relative means neither rooted nor on a drive: on Windows `/abs` and `C:x`
/// are not absolute, yet joined onto the service root they replace it all the
/// same (`/abs` names `C:\abs`).
fn check_spec_path(index: usize, field: &str, path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err(format!(
            "\"api\".\"specs\"[{index}].{field} must not be empty"
        ));
    }
    let p = std::path::Path::new(path);
    let on_a_drive = matches!(p.components().next(), Some(std::path::Component::Prefix(_)));
    if p.has_root() || on_a_drive {
        return Err(format!(
            "\"api\".\"specs\"[{index}].{field} must be a relative path within the service root (got {path:?})"
        ));
    }
    if p.components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(format!(
            "\"api\".\"specs\"[{index}].{field} must not escape the service root (no \"..\"); share files via \"api\".\"protos\" in encore.app.json instead"
        ));
    }
    Ok(())
}

/// An entry's `name` must be an identifier: it names the entry's client
/// module, and a GraphQL or passthrough entry's endpoint. `hint` follows the
/// message.
fn check_entry_name(index: usize, name: &str, hint: &str) -> Result<(), String> {
    if is_identifier(name) {
        return Ok(());
    }
    Err(format!(
        "\"api\".\"specs\"[{index}].name must be a valid identifier ([A-Za-z_][A-Za-z0-9_]*), got {name:?}{hint}"
    ))
}

fn is_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A protobuf fully-qualified name: dot-separated identifiers (a package-less
/// service is a single identifier).
fn is_proto_fqn(s: &str) -> bool {
    !s.is_empty() && s.split('.').all(is_identifier)
}

/// A gateway-name list in config must be non-empty with unique, non-empty
/// names. (Whether the names exist is the validate step's app-level check.)
pub(crate) fn check_gateway_list(names: &[String], what: &str) -> Result<(), String> {
    if names.is_empty() {
        return Err(format!("{what} must name at least one gateway"));
    }
    let mut seen = std::collections::HashSet::new();
    for name in names {
        if name.is_empty() {
            return Err(format!("{what} contains an empty gateway name"));
        }
        if !seen.insert(name.as_str()) {
            return Err(format!("{what} names gateway {name:?} more than once"));
        }
    }
    Ok(())
}

/// The services an `encore.service.json` lists in `clients`: the other
/// services of the app it calls, through clients Encore generates for it.
/// Empty for a config [`parse_config`] rejects: that is reported as the
/// config's error.
pub fn clients(text: &str) -> Vec<String> {
    let Ok(raw) = serde_json::from_str::<RawConfig>(text) else {
        return Vec::new();
    };
    let name = raw.name.unwrap_or_default();
    resolve_clients(raw.clients, &name)
        .map(|(names, _)| names)
        .unwrap_or_default()
}

/// Parses the `clients` array: service name strings or `{ "service", "graphql" }`
/// objects. Naming the service itself, or one service twice, is a config error
/// here; unknown names are diagnosed by the usage analysis, where the service
/// set is known.
fn resolve_clients(
    value: Option<Value>,
    service_name: &str,
) -> Result<
    (
        Vec<String>,
        std::collections::BTreeMap<String, crate::ir::ClientGraphQl>,
    ),
    String,
> {
    let Some(value) = value else {
        return Ok((Vec::new(), std::collections::BTreeMap::new()));
    };
    crate::graphql_queries::parse_client_list(value, "\"clients\"", Some(service_name))
}

/// The directory containing a service's `encore.service.json`, given the file's
/// path. Empty when the path has no parent (a bare filename).
fn service_root_dir(file_path: &str) -> String {
    std::path::Path::new(file_path)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Every HTTP method a passthrough may forward. A passthrough that does not
/// narrow the set gets all of them: it proxies a subtree, and Encore has no
/// view of what the service does or does not answer there.
const ALL_HTTP_METHODS: &[&str] = &[
    "DELETE", "GET", "HEAD", "OPTIONS", "PATCH", "POST", "PUT", "TRACE",
];

/// The endpoint name a passthrough prefix implies: its last non-empty segment,
/// so `/llm` yields `llm` and `/api/v1/llm` yields `llm`. Yields an empty
/// string when there is no usable segment, which
/// [`validate_api_entry`] then rejects with a message telling the author to set
/// `name` explicitly.
fn default_http_name(prefix: &str) -> String {
    prefix
        .split('/')
        .rfind(|s| !s.is_empty())
        .unwrap_or_default()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{
        BuildConfig, BuildHooks, DockerConfig, GoBuild, GoRun, Hooks, JsRuntime, PythonBuild,
        PythonRun, RustBuild, RustRun, ScriptBuild, ScriptRun, TsBuild, WorkerInstances,
    };

    #[test]
    fn parses_a_valid_config() {
        let svc = parse_config(
            r#"{ "name": "users", "lang": "typescript" }"#,
            "users/encore.service.json",
        )
        .unwrap();
        assert_eq!(svc.name, "users");
        assert_eq!(svc.lang, ServiceLang::TypeScript);
        // Omitted phases default from the language.
        assert_eq!(svc.build, BuildConfig::TypeScript(TsBuild::default()));
        assert_eq!(svc.run, RunConfig::Custom(CustomCmd::default()));
        assert_eq!(svc.test, TestConfig::TypeScript(TsTest::default()));
        // No hooks, arguments or start command.
        assert!(svc.build_hooks.is_empty());
        assert!(svc.dev_hooks.is_empty());
        assert!(svc.test_hooks.is_empty());
        assert!(svc.args.is_empty());
        assert_eq!(svc.docker, None);
        // The root dir is the config file's parent directory.
        assert_eq!(svc.root_dir, "users");

        let svc = parse_config(
            r#"{ "name": "billing", "lang": "go" }"#,
            "/abs/app/billing/encore.service.json",
        )
        .unwrap();
        assert_eq!(svc.lang, ServiceLang::Go);
        assert_eq!(svc.root_dir, "/abs/app/billing");
        // Go defaults: build/dev at ".", test at "./...".
        assert_eq!(
            svc.build,
            BuildConfig::Go(GoBuild {
                package: ".".to_string()
            })
        );
        assert_eq!(
            svc.run,
            RunConfig::Go(GoRun {
                package: ".".to_string()
            })
        );
        assert_eq!(
            svc.test,
            TestConfig::Go(GoTest {
                packages: vec!["./...".to_string()]
            })
        );

        // Rust and Python are recognized too.
        let svc = parse_config(
            r#"{ "name": "catalog", "lang": "rust" }"#,
            "catalog/encore.service.json",
        )
        .unwrap();
        assert_eq!(svc.lang, ServiceLang::Rust);
        assert_eq!(svc.build, BuildConfig::Rust(RustBuild::default()));

        let svc = parse_config(
            r#"{ "name": "analytics", "lang": "python" }"#,
            "analytics/encore.service.json",
        )
        .unwrap();
        assert_eq!(svc.lang, ServiceLang::Python);
        // Python defaults: package-manager-driven build/dev/test.
        assert_eq!(svc.build, BuildConfig::Python(PythonBuild::default()));
        assert_eq!(svc.run, RunConfig::Python(PythonRun::default()));
        assert_eq!(svc.test, TestConfig::Python(PythonTest::default()));
    }

    #[test]
    fn a_go_package_is_what_builds_and_runs() {
        let svc = parse_config(
            r#"{ "name": "users", "lang": "go", "package": "./cmd/main" }"#,
            "users/encore.service.json",
        )
        .unwrap();
        assert_eq!(
            svc.build,
            BuildConfig::Go(GoBuild {
                package: "./cmd/main".to_string()
            })
        );
        assert_eq!(
            svc.run,
            RunConfig::Go(GoRun {
                package: "./cmd/main".to_string()
            })
        );

        // The build's own `package` is gone, naming the top-level one.
        let err = parse_config(
            r#"{ "name": "users", "lang": "go", "build": { "package": "./cmd/main" } }"#,
            "users/encore.service.json",
        )
        .unwrap_err();
        assert!(err.contains("top-level \"package\""), "{err}");
    }

    #[test]
    fn custom_build_command() {
        // A `cmd` replaces the language's build; the release starts with
        // `start`, which took the place of the build's `output`.
        let svc = parse_config(
            r#"{ "name": "users", "lang": "go", "start": ["./app"],
                "build": { "cmd": ["go", "build", "-o", "$ENCORE_OUTPUT_DIR/app"] } }"#,
            "users/encore.service.json",
        )
        .unwrap();
        assert_eq!(
            svc.build,
            BuildConfig::Custom(CustomCmd {
                cmd: ["go", "build", "-o", "$ENCORE_OUTPUT_DIR/app"]
                    .map(str::to_string)
                    .to_vec(),
                output: None,
                build: Vec::new(),
            })
        );
        assert_eq!(
            svc.docker,
            Some(DockerConfig {
                base_image: None,
                entrypoint: Some(vec!["./app".to_string()]),
            })
        );
        // Its `dev` is still the language's.
        assert_eq!(svc.run, RunConfig::default_for(ServiceLang::Go));

        let err = parse_config(
            r#"{ "name": "users", "lang": "go",
                "build": { "type": "custom", "cmd": ["go", "build"], "output": "app" } }"#,
            "users/encore.service.json",
        )
        .unwrap_err();
        assert!(
            err.contains("\"build\".\"type\" is no longer supported"),
            "{err}"
        );
        let err = parse_config(
            r#"{ "name": "users", "lang": "go",
                "build": { "cmd": ["go", "build"], "output": "app" } }"#,
            "users/encore.service.json",
        )
        .unwrap_err();
        assert!(err.contains("service's \"start\""), "{err}");
    }

    fn hook(command: &str, env: &[(&str, &str)]) -> BuildHook {
        BuildHook {
            command: command.to_string(),
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    #[test]
    fn build_hooks_sit_beside_the_build() {
        // A string is a command line; the build keeps its own options.
        let svc = parse_config(
            r#"{ "name": "web", "lang": "go", "package": "./cmd/web",
                "build": { "before": "bun install --frozen-lockfile && bun run build" } }"#,
            "web/encore.service.json",
        )
        .unwrap();
        assert_eq!(
            svc.build,
            BuildConfig::Go(GoBuild {
                package: "./cmd/web".to_string()
            })
        );
        assert_eq!(
            svc.build_hooks,
            BuildHooks {
                prebuild: Some(hook("bun install --frozen-lockfile && bun run build", &[])),
                postbuild: None,
            }
        );

        // The object form gives it variables; the build is the language's
        // default, as with no `build` at all.
        let svc = parse_config(
            r#"{ "name": "web", "lang": "go",
                "build": { "before": { "command": "make assets",
                                       "env": { "NODE_ENV": "production" } },
                           "after": "ls $ENCORE_OUTPUT_DIR" } }"#,
            "web/encore.service.json",
        )
        .unwrap();
        assert_eq!(svc.build, BuildConfig::default_for(ServiceLang::Go));
        assert_eq!(
            svc.build_hooks,
            BuildHooks {
                prebuild: Some(hook("make assets", &[("NODE_ENV", "production")])),
                postbuild: Some(hook("ls $ENCORE_OUTPUT_DIR", &[])),
            }
        );
        let svc = parse_config(
            r#"{ "name": "web", "lang": "go",
                 "build": { "after": { "command": "true" } } }"#,
            "web/encore.service.json",
        )
        .unwrap();
        assert_eq!(svc.build_hooks.postbuild, Some(hook("true", &[])));

        // No hooks is the default.
        let svc = parse_config(
            r#"{ "name": "web", "lang": "go" }"#,
            "web/encore.service.json",
        )
        .unwrap();
        assert!(svc.build_hooks.is_empty());

        // `prebuild` and `postbuild` are refused, naming their replacements.
        for (old, new) in [("prebuild", "before"), ("postbuild", "after")] {
            let err = parse_config(
                &format!(r#"{{ "name": "web", "lang": "go", "build": {{ "{old}": "make" }} }}"#),
                "web/encore.service.json",
            )
            .unwrap_err();
            assert!(
                err.contains(&format!("\"{old}\" is now \"{new}\"")),
                "{err}"
            );
        }
    }

    #[test]
    fn every_build_takes_build_hooks() {
        for (lang, build) in [
            ("go", ""),
            ("typescript", r#""bundle": { "external": ["pg"] },"#),
            ("rust", ""),
            ("python", ""),
            ("typescript", r#""script": "build","#),
            ("go", r#""cmd": ["make"],"#),
        ] {
            let text = format!(
                r#"{{ "name": "svc", "lang": "{lang}",
                     "build": {{ {build} "before": "echo pre", "after": "echo post" }} }}"#
            );
            let svc = parse_config(&text, "svc/encore.service.json")
                .unwrap_or_else(|e| panic!("{lang} {build}: {e}"));
            assert_eq!(
                svc.build_hooks.prebuild,
                Some(hook("echo pre", &[])),
                "{build}"
            );
            assert_eq!(
                svc.build_hooks.postbuild,
                Some(hook("echo post", &[])),
                "{build}"
            );
        }
        // A service hosting a frontend, whose build is a package script.
        let svc = parse_config(
            r#"{ "name": "web", "lang": "typescript", "frontend": {},
                 "build": { "before": "echo pre" } }"#,
            "web/encore.service.json",
        )
        .unwrap();
        assert_eq!(svc.build, BuildConfig::Script(ScriptBuild::default()));
        assert_eq!(svc.build_hooks.prebuild, Some(hook("echo pre", &[])));
    }

    #[test]
    fn rejects_bad_build_hooks() {
        for (hooks, want) in [
            (
                r#""before": 1"#,
                "\"build\".\"before\" must be a shell command",
            ),
            (
                r#""after": ["make"]"#,
                "\"build\".\"after\" must be a shell command",
            ),
            (
                r#""before": "  ""#,
                "\"build\".\"before\" must not be empty",
            ),
            (
                r#""before": { "command": "" }"#,
                "\"build\".\"before\" must not be empty",
            ),
            // Unknown keys, as elsewhere.
            (
                r#""before": { "command": "make", "cwd": "web" }"#,
                "invalid \"build\".\"before\": unknown field `cwd`",
            ),
            (
                r#""before": { "cmd": "make" }"#,
                "invalid \"build\".\"before\": unknown field `cmd`",
            ),
            (
                r#""before": { "env": {} }"#,
                "invalid \"build\".\"before\": missing field `command`",
            ),
            (
                r#""after": { "command": "make", "env": { "N": 1 } }"#,
                "invalid \"build\".\"after\"",
            ),
            (
                r#""before": { "command": "make", "env": { "1N": "x" } }"#,
                "invalid environment variable name",
            ),
            (
                r#""before": { "command": "make", "env": { "ENCORE_OUTPUT_DIR": "x" } }"#,
                "can't set ENCORE_OUTPUT_DIR",
            ),
            // The hook keys are the build's, with its own.
            (
                r#""prehook": "make""#,
                "unknown key \"prehook\" in \"build\"",
            ),
        ] {
            let text = format!(r#"{{ "name": "svc", "lang": "go", "build": {{ {hooks} }} }}"#);
            let err = parse_config(&text, "svc/encore.service.json").unwrap_err();
            assert!(err.contains(want), "{hooks}: {err}");
        }
    }

    #[test]
    fn ts_build_options() {
        let svc = parse_config(
            r#"{ "name": "web", "lang": "typescript", "entry": "src/main.ts",
                "build": { "hoist": ["sharp"],
                           "bundle": { "external": ["pg"], "inline": ["argon2"] } } }"#,
            "web/encore.service.json",
        )
        .unwrap();
        assert_eq!(
            svc.build,
            BuildConfig::TypeScript(TsBuild {
                entrypoints: vec!["src/main.ts".to_string()],
                hoist: vec!["sharp".to_string()],
                external: vec!["pg".to_string()],
                inline: vec!["argon2".to_string()],
                runtime: JsRuntime::Node,
                install: None,
            })
        );

        let svc = parse_config(
            r#"{ "name": "web", "lang": "typescript",
                "build": { "install": ["pnpm", "install", "--filter", "web..."] } }"#,
            "web/encore.service.json",
        )
        .unwrap();
        let BuildConfig::TypeScript(ts) = svc.build else {
            panic!("a TypeScript build");
        };
        assert_eq!(
            ts.install,
            Some(vec![
                "pnpm".to_string(),
                "install".to_string(),
                "--filter".to_string(),
                "web...".to_string()
            ])
        );

        // The runtime is the service's, not its build's.
        let svc = parse_config(
            r#"{ "name": "web", "lang": "typescript", "runtime": "bun" }"#,
            "web/encore.service.json",
        )
        .unwrap();
        let BuildConfig::TypeScript(ts) = svc.build else {
            panic!("a TypeScript build");
        };
        assert_eq!(ts.runtime, JsRuntime::Bun);
        let err = parse_config(
            r#"{ "name": "web", "lang": "typescript", "runtime": "deno" }"#,
            "web/encore.service.json",
        )
        .unwrap_err();
        assert!(err.contains("\"node\" or \"bun\""), "{err}");
        let err = parse_config(
            r#"{ "name": "web", "lang": "typescript", "build": { "runtime": "bun" } }"#,
            "web/encore.service.json",
        )
        .unwrap_err();
        assert!(err.contains("top-level \"runtime\""), "{err}");
    }

    #[test]
    fn ts_inline_names_only_what_can_be_bundled() {
        let path = "web/encore.service.json";
        let err = parse_config(
            r#"{ "name": "web", "lang": "typescript",
                "build": { "bundle": { "external": ["pg"], "inline": ["pg"] } } }"#,
            path,
        )
        .unwrap_err();
        assert!(err.contains("both inline and external"), "{err}");

        let err = parse_config(
            r#"{ "name": "web", "lang": "typescript",
                "build": { "bundle": { "inline": ["@encore.dev/sdk"] } } }"#,
            path,
        )
        .unwrap_err();
        assert!(err.contains("must remain external"), "{err}");
    }

    #[test]
    fn the_description_is_the_services_doc() {
        let svc = parse_config(
            r#"{ "name": "orders", "lang": "typescript",
                "description": "  Takes orders from checkout to delivery.\n" }"#,
            "orders/encore.service.json",
        )
        .unwrap();
        assert_eq!(
            svc.doc.as_deref(),
            Some("Takes orders from checkout to delivery.")
        );

        let svc = parse_config(
            r#"{ "name": "orders", "lang": "typescript" }"#,
            "orders/encore.service.json",
        )
        .unwrap();
        assert_eq!(svc.doc, None);
    }

    #[test]
    fn the_image_is_the_builds_and_its_command_the_start() {
        // Omitted means no docker config (disk-only service).
        let svc = parse_config(
            r#"{ "name": "users", "lang": "go" }"#,
            "users/encore.service.json",
        )
        .unwrap();
        assert_eq!(svc.docker, None);

        // The image's base is the build's; the command it starts, `start`.
        let svc = parse_config(
            r#"{ "name": "users", "lang": "go", "start": ["/app/users"],
                "build": { "docker": { "base_image": "gcr.io/distroless/static:nonroot" } } }"#,
            "users/encore.service.json",
        )
        .unwrap();
        assert_eq!(
            svc.docker,
            Some(DockerConfig {
                base_image: Some("gcr.io/distroless/static:nonroot".to_string()),
                entrypoint: Some(vec!["/app/users".to_string()]),
            })
        );
        // Either alone is a docker config too.
        let svc = parse_config(
            r#"{ "name": "users", "lang": "go",
                "build": { "docker": { "base_image": "alpine" } } }"#,
            "users/encore.service.json",
        )
        .unwrap();
        assert_eq!(
            svc.docker,
            Some(DockerConfig {
                base_image: Some("alpine".to_string()),
                entrypoint: None,
            })
        );

        // A top-level `docker` is refused, naming both replacements.
        let err = parse_config(
            r#"{ "name": "users", "lang": "go", "docker": { "base_image": "x" } }"#,
            "users/encore.service.json",
        )
        .unwrap_err();
        assert!(
            err.contains("\"build\".\"docker\".\"base_image\"") && err.contains("\"start\""),
            "{err}"
        );
        // Unknown keys and non-objects are refused.
        let err = parse_config(
            r#"{ "name": "users", "lang": "go", "build": { "docker": { "img": "x" } } }"#,
            "users/encore.service.json",
        )
        .unwrap_err();
        assert!(err.contains("unknown key \"img\""), "{err}");
        let err = parse_config(
            r#"{ "name": "users", "lang": "go", "build": { "docker": "x" } }"#,
            "users/encore.service.json",
        )
        .unwrap_err();
        assert!(err.contains("must be an object"), "{err}");
        let err = parse_config(
            r#"{ "name": "users", "lang": "go",
                "build": { "docker": { "entrypoint": ["/app/users"] } } }"#,
            "users/encore.service.json",
        )
        .unwrap_err();
        assert!(err.contains("replaced by top-level \"start\""), "{err}");
    }

    #[test]
    fn a_dev_command_for_typescript() {
        let svc = parse_config(
            r#"{ "name": "web", "lang": "typescript",
                "dev": { "cmd": ["bun", "run", "start"] } }"#,
            "web/encore.service.json",
        )
        .unwrap();
        assert_eq!(
            svc.run,
            RunConfig::Custom(CustomCmd {
                cmd: vec!["bun".to_string(), "run".to_string(), "start".to_string()],
                output: None,
                build: Vec::new(),
            })
        );

        // `run` is refused, naming `dev`.
        let err = parse_config(
            r#"{ "name": "web", "lang": "typescript",
                "run": { "type": "custom", "cmd": ["bun", "run", "start"] } }"#,
            "web/encore.service.json",
        )
        .unwrap_err();
        assert!(err.contains("\"run\" is now \"dev\""), "{err}");
    }

    #[test]
    fn a_dev_process_has_before_and_after_hooks() {
        // A step run before the process starts is its `before`, a shell
        // line; the command itself has no build step of its own.
        let svc = parse_config(
            r#"{ "name": "web", "lang": "typescript",
                "dev": { "before": "tsc -p .",
                         "after": { "command": "echo $ENCORE_EXIT_CODE", "env": { "V": "1" } },
                         "cmd": ["node", "dist/main.js"] } }"#,
            "web/encore.service.json",
        )
        .unwrap();
        assert_eq!(
            svc.run,
            RunConfig::Custom(CustomCmd {
                cmd: vec!["node".to_string(), "dist/main.js".to_string()],
                output: None,
                build: Vec::new(),
            })
        );
        assert_eq!(
            svc.dev_hooks,
            Hooks {
                before: Some(hook("tsc -p .", &[])),
                after: Some(hook("echo $ENCORE_EXIT_CODE", &[("V", "1")])),
            }
        );

        // A package script, with a hook before it.
        let svc = parse_config(
            r#"{ "name": "web", "lang": "typescript",
                "dev": { "script": "start", "before": "npm run compile" } }"#,
            "web/encore.service.json",
        )
        .unwrap();
        assert_eq!(
            svc.run,
            RunConfig::Script(ScriptRun {
                script: "start".to_string(),
                build: None,
            })
        );
        assert_eq!(svc.dev_hooks.before, Some(hook("npm run compile", &[])));

        // The old build step is refused, naming `before`.
        let err = parse_config(
            r#"{ "name": "web", "lang": "typescript",
                "dev": { "build": ["tsc", "-p", "."], "cmd": ["node", "dist/main.js"] } }"#,
            "web/encore.service.json",
        )
        .unwrap_err();
        assert!(
            err.contains("\"dev\".\"build\" is no longer supported") && err.contains("\"before\""),
            "{err}"
        );
    }

    #[test]
    fn frontend_section_defaults_phases_to_script() {
        // A service that hosts a frontend builds/runs/tests through package
        // scripts (like a file-declared frontend), not the plain TypeScript
        // defaults (rolldown bundle / serve-stub / vitest) — a Next.js app has
        // no bundleable Encore entrypoint. Regression: this used to default to
        // TsBuild and fail with "no entrypoint found".
        let svc = parse_config(
            r#"{ "name": "nextjs", "lang": "typescript",
                "frontend": { "gateways": ["api"] } }"#,
            "nextjs/encore.service.json",
        )
        .unwrap();
        assert!(svc.frontend.is_some());
        assert_eq!(svc.build, BuildConfig::Script(ScriptBuild::default()));
        assert_eq!(svc.run, RunConfig::Script(ScriptRun::default()));
        assert_eq!(svc.test, TestConfig::Script(ScriptTest::default()));
    }

    #[test]
    fn frontend_section_honors_explicit_phase_overrides() {
        // Explicit commands still win over the frontend defaults (the
        // real-world Next.js config runs `bun run dev`), and an omitted phase
        // falls back to the frontend script default rather than the plain-TS one.
        let svc = parse_config(
            r#"{ "name": "nextjs", "lang": "typescript",
                "frontend": {},
                "dev": { "cmd": ["bun", "run", "dev"] } }"#,
            "nextjs/encore.service.json",
        )
        .unwrap();
        assert_eq!(
            svc.run,
            RunConfig::Custom(CustomCmd {
                cmd: vec!["bun".to_string(), "run".to_string(), "dev".to_string()],
                output: None,
                build: Vec::new(),
            })
        );
        assert_eq!(svc.build, BuildConfig::Script(ScriptBuild::default()));
        assert_eq!(svc.test, TestConfig::Script(ScriptTest::default()));
    }

    #[test]
    fn parses_a_gateway_section() {
        let svc = parse_config(
            r#"{ "name": "edge", "lang": "go",
                "gateway": {
                    "cors": { "allow_origins_with_credentials": ["https://app.example.com"] },
                    "expose": [{ "service": "users", "path": "/users/{id}" }]
                } }"#,
            "edge/encore.service.json",
        )
        .unwrap();
        let section = svc.gateway.as_ref().expect("gateway section");
        assert_eq!(section.expose.len(), 1);
        assert_eq!(section.expose[0].service, "users");
        assert_eq!(
            section
                .cors
                .as_ref()
                .and_then(crate::ir::Cors::policy)
                .unwrap()
                .allow_origins_with_credentials,
            ["https://app.example.com"]
        );
        // A gateway service builds and runs as the service it is, unlike a
        // frontend-hosting one.
        assert_eq!(svc.run, RunConfig::default_for(ServiceLang::Go));

        // As the app's gateways list it: named after the service, at its root.
        let gw = svc.hosted_gateway().unwrap();
        assert_eq!(gw.name, "edge");
        assert_eq!(gw.root_dir, "edge");
        assert_eq!(gw.expose, section.expose);
        assert_eq!(gw.host, crate::ir::GatewayHost::Service("edge".to_string()));

        let svc = parse_config(
            r#"{ "name": "edge", "lang": "go", "gateway": {} }"#,
            "edge/encore.service.json",
        )
        .unwrap();
        assert_eq!(svc.gateway, Some(ServiceGateway::default()));

        // There is no default gateway.
        let err = parse_config(
            r#"{ "name": "edge", "lang": "go", "gateway": { "default": true } }"#,
            "edge/encore.service.json",
        )
        .unwrap_err();
        assert!(err.contains("no longer supported"), "{err}");

        // Its CORS may be turned off; the frontends it allows are those
        // listing it, so it names none.
        let svc = parse_config(
            r#"{ "name": "edge", "lang": "go", "gateway": { "cors": false } }"#,
            "edge/encore.service.json",
        )
        .unwrap();
        assert!(svc.hosted_gateway().unwrap().cors_off());

        // Its CSRF check, as an encore.gateway.json gives it.
        let svc = parse_config(
            r#"{ "name": "edge", "lang": "go", "gateway": { "csrf": false } }"#,
            "edge/encore.service.json",
        )
        .unwrap();
        assert_eq!(
            svc.hosted_gateway().unwrap().csrf,
            Some(crate::ir::Csrf::Off)
        );
        let err = parse_config(
            r#"{ "name": "edge", "lang": "go",
                "gateway": { "cors": { "allow_frontends": ["web"] } } }"#,
            "edge/encore.service.json",
        )
        .unwrap_err();
        assert!(
            err.contains("`allow_frontends` is no longer supported"),
            "{err}"
        );

        let svc = parse_config(
            r#"{ "name": "users", "lang": "go" }"#,
            "users/encore.service.json",
        )
        .unwrap();
        assert_eq!(svc.hosted_gateway(), None);
    }

    #[test]
    fn rejects_bad_gateway_sections() {
        let path = "edge/encore.service.json";
        // The gateway is named after the service: a name of its own is
        // rejected, like any unknown key.
        let err = parse_config(
            r#"{ "name": "edge", "lang": "go", "gateway": { "name": "public" } }"#,
            path,
        )
        .unwrap_err();
        assert!(err.contains("invalid \"gateway\" config"), "{err}");
        let err = parse_config(
            r#"{ "name": "edge", "lang": "go", "gateway": { "cros": {} } }"#,
            path,
        )
        .unwrap_err();
        assert!(err.contains("cros"), "{err}");
        let err =
            parse_config(r#"{ "name": "edge", "lang": "go", "gateway": true }"#, path).unwrap_err();
        assert!(err.contains("must be an object"), "{err}");
    }

    #[test]
    fn python_dev_command_override() {
        // An explicit command overrides the package-manager default.
        let svc = parse_config(
            r#"{ "name": "api", "lang": "python",
                "dev": { "cmd": ["uv", "run", "serve.py"] } }"#,
            "api/encore.service.json",
        )
        .unwrap();
        assert_eq!(
            svc.run,
            RunConfig::Custom(CustomCmd {
                cmd: vec!["uv".to_string(), "run".to_string(), "serve.py".to_string()],
                output: None,
                build: Vec::new(),
            })
        );
    }

    #[test]
    fn parses_api_entries() {
        let svc = parse_config(
            r#"{ "name": "users", "lang": "go", "api": { "specs": [
                { "type": "openapi", "spec": "./openapi.yaml" },
                { "type": "graphql", "schema": "schema.graphql" },
                { "type": "graphql", "schema": "admin.graphql", "path": "/admin/graphql", "name": "admin", "sensitive": true },
                { "type": "grpc", "protos": "proto" },
                { "type": "grpc", "protos": "proto", "services": ["users.v1.UserService"], "name": "users" }
            ] } }"#,
            "users/encore.service.json",
        )
        .unwrap();
        assert_eq!(svc.api.len(), 5);
        assert_eq!(
            svc.api[0],
            ApiEntry::OpenApi(OpenApiEntry {
                spec: "./openapi.yaml".to_string(),
                name: "openapi".to_string(),
            })
        );
        // GraphQL path, name, and sensitivity default.
        assert_eq!(
            svc.api[1],
            ApiEntry::GraphQl(GraphQlEntry {
                schema: "schema.graphql".to_string(),
                path: "/graphql".to_string(),
                name: "graphql".to_string(),
                sensitive: false,
            })
        );
        assert_eq!(
            svc.api[2],
            ApiEntry::GraphQl(GraphQlEntry {
                schema: "admin.graphql".to_string(),
                path: "/admin/graphql".to_string(),
                name: "admin".to_string(),
                sensitive: true,
            })
        );
        // gRPC services defaults to None (= all defined under protos), and
        // the name to "grpc".
        assert_eq!(
            svc.api[3],
            ApiEntry::Grpc(GrpcEntry {
                protos: "proto".to_string(),
                services: None,
                name: "grpc".to_string(),
            })
        );
        assert_eq!(
            svc.api[4],
            ApiEntry::Grpc(GrpcEntry {
                protos: "proto".to_string(),
                services: Some(vec!["users.v1.UserService".to_string()]),
                name: "users".to_string(),
            })
        );

        // No api key means no declared APIs.
        let svc = parse_config(
            r#"{ "name": "users", "lang": "go" }"#,
            "users/encore.service.json",
        )
        .unwrap();
        assert!(svc.api.is_empty());
        assert!(svc.expose.is_empty());
    }

    #[test]
    fn parses_expose_rules() {
        let svc = parse_config(
            r#"{ "name": "blog", "lang": "go", "api": {
                "specs": [{ "type": "openapi", "spec": "openapi.yaml" }],
                "expose": [
                    { "gateway": "api", "path": "/blogpost/{id}" },
                    { "gateway": "api", "src": "/api/{*rest}", "dst": "/{*rest}" },
                    { "gateway": "admin", "grpc": ["blog.v1.Admin"] }
                ]
            } }"#,
            "blog/encore.service.json",
        )
        .unwrap();
        use crate::ir::{ExposeRoute, ServiceExpose};
        assert_eq!(
            svc.expose,
            [
                ServiceExpose {
                    gateway: "api".into(),
                    route: ExposeRoute::Path("/blogpost/{id}".into()),
                },
                ServiceExpose {
                    gateway: "api".into(),
                    route: ExposeRoute::Rewrite {
                        src: "/api/{*rest}".into(),
                        dst: "/{*rest}".into(),
                    },
                },
                ServiceExpose {
                    gateway: "admin".into(),
                    route: ExposeRoute::Grpc(vec!["blog.v1.Admin".into()]),
                },
            ]
        );
        // A rule's errors name where it is.
        let err = parse_config(
            r#"{ "name": "blog", "lang": "go", "api": { "expose": [{ "path": "/x" }] } }"#,
            "blog/encore.service.json",
        )
        .unwrap_err();
        assert!(err.contains("\"api\".\"expose\"[0]"), "{err}");
        assert!(err.contains("must name its \"gateway\""), "{err}");
    }

    #[test]
    fn refuses_the_old_api_shapes() {
        for (config, want) in [
            (
                r#""api": [{ "type": "openapi", "spec": "x.yaml" }]"#,
                "\"api\" is now an object",
            ),
            (r#""api": true"#, "is not valid"),
            (r#""api": { "spec": [] }"#, "unknown \"api\" key \"spec\""),
            (
                r#""api": { "specs": [{ "type": "http", "prefix": "/x", "expose": true }] }"#,
                "\"expose\" is no longer supported on spec entries",
            ),
            (r#""run": "none""#, "is now \"api\": false"),
        ] {
            let err = parse_config(
                &format!(r#"{{ "name": "s", "lang": "go", {config} }}"#),
                "s/encore.service.json",
            )
            .unwrap_err();
            assert!(err.contains(want), "{config}: {err}");
        }
    }

    #[test]
    fn parses_http_passthrough_entries() {
        let svc = parse_config(
            r#"{
                "name": "sandboxgateway",
                "lang": "go",
                "api": { "specs": [
                    { "type": "http", "prefix": "/llm", "name": "llm" },
                    { "type": "http", "prefix": "/health", "sensitive": true }
                ] }
            }"#,
            "sandboxgateway/encore.service.json",
        )
        .unwrap();

        let ApiEntry::Http(llm) = &svc.api[0] else {
            panic!("api[0] should be http, got {:?}", svc.api[0]);
        };
        assert_eq!(llm.prefix, "/llm");
        assert_eq!(llm.name, "llm");
        // Unnarrowed: every method is forwarded.
        assert_eq!(llm.methods, ALL_HTTP_METHODS);

        // The name defaults to the prefix's last segment.
        let ApiEntry::Http(health) = &svc.api[1] else {
            panic!("api[1] should be http");
        };
        assert_eq!(health.name, "health");
        // Sensitivity defaults off.
        assert!(!llm.sensitive);
        assert!(health.sensitive);
    }

    #[test]
    fn http_methods_are_normalized_when_narrowed() {
        let svc = parse_config(
            r#"{ "name": "s", "lang": "go", "api": { "specs": [
                { "type": "http", "prefix": "/x", "methods": ["post", "GET", "get"] }
            ] } }"#,
            "s/encore.service.json",
        )
        .unwrap();
        let ApiEntry::Http(e) = &svc.api[0] else {
            panic!("http entry");
        };
        assert_eq!(
            e.methods,
            vec!["GET", "POST"],
            "uppercased, sorted, deduped"
        );
    }

    #[test]
    fn http_name_defaults_to_the_prefixs_last_segment() {
        let svc = parse_config(
            r#"{ "name": "s", "lang": "go", "api": { "specs": [
                { "type": "http", "prefix": "/api/v1/llm" }
            ] } }"#,
            "s/encore.service.json",
        )
        .unwrap();
        let ApiEntry::Http(e) = &svc.api[0] else {
            panic!("http entry");
        };
        assert_eq!(e.name, "llm");
    }

    #[test]
    fn rejects_bad_api_entries() {
        let cases: &[(&str, &str)] = &[
            // Not an array / not objects.
            (r#"{ "spec": "x.yaml" }"#, "must be an array"),
            (r#"[ "x.yaml" ]"#, "must be an object"),
            // type required and known.
            (r#"[ { "spec": "x.yaml" } ]"#, "must set \"type\""),
            (
                r#"[ { "type": "rest" } ]"#,
                "unknown \"api\".\"specs\"[0] type",
            ),
            (r#"[ { "type": 3 } ]"#, ".type must be a string"),
            // Unknown fields rejected.
            (
                r#"[ { "type": "openapi", "spec": "x.yaml", "extra": 1 } ]"#,
                "invalid \"api\".\"specs\"[0] config",
            ),
            // Missing required fields.
            (
                r#"[ { "type": "openapi" } ]"#,
                "invalid \"api\".\"specs\"[0] config",
            ),
            (
                r#"[ { "type": "graphql" } ]"#,
                "invalid \"api\".\"specs\"[0] config",
            ),
            (
                r#"[ { "type": "grpc" } ]"#,
                "invalid \"api\".\"specs\"[0] config",
            ),
            (
                r#"[ { "type": "http" } ]"#,
                "invalid \"api\".\"specs\"[0] config",
            ),
            // Passthrough prefix/name/method rules.
            (
                r#"[ { "type": "http", "prefix": "llm" } ]"#,
                "prefix must start with \"/\"",
            ),
            (
                r#"[ { "type": "http", "prefix": "/a/../b" } ]"#,
                "must not contain \"..\"",
            ),
            // A prefix yielding no identifier must be named explicitly.
            (
                r#"[ { "type": "http", "prefix": "/" } ]"#,
                "must be a valid identifier",
            ),
            (
                r#"[ { "type": "http", "prefix": "/my-svc" } ]"#,
                "must be a valid identifier",
            ),
            (
                r#"[ { "type": "http", "prefix": "/x", "methods": ["FETCH"] } ]"#,
                "unknown HTTP method",
            ),
            (
                r#"[ { "type": "http", "prefix": "/x", "expose": [] } ]"#,
                "\"expose\" is no longer supported on spec entries",
            ),
            (
                r#"[ { "type": "http", "prefix": "/x", "schema": "s.graphql" } ]"#,
                "invalid \"api\".\"specs\"[0] config",
            ),
            // Paths must stay in the service root.
            (
                r#"[ { "type": "openapi", "spec": "/abs/openapi.yaml" } ]"#,
                "must be a relative path",
            ),
            (
                r#"[ { "type": "openapi", "spec": "../shared/openapi.yaml" } ]"#,
                "must not escape the service root",
            ),
            (
                r#"[ { "type": "openapi", "spec": "" } ]"#,
                "must not be empty",
            ),
            // GraphQL path/name rules.
            (
                r#"[ { "type": "graphql", "schema": "s.graphql", "path": "graphql" } ]"#,
                "path must start with \"/\"",
            ),
            (
                r#"[ { "type": "graphql", "schema": "s.graphql", "name": "admin/graphql" } ]"#,
                "must be a valid identifier",
            ),
            (
                r#"[ { "type": "graphql", "schema": "s.graphql", "name": "" } ]"#,
                "must be a valid identifier",
            ),
            // gRPC services rules.
            (
                r#"[ { "type": "grpc", "protos": "proto", "services": [] } ]"#,
                "must not be empty",
            ),
            (
                r#"[ { "type": "grpc", "protos": "proto", "services": ["users/v1"] } ]"#,
                "fully-qualified",
            ),
            (
                r#"[ { "type": "grpc", "protos": "proto", "services": ["users..Svc"] } ]"#,
                "fully-qualified",
            ),
        ];
        for (api, want) in cases {
            let cfg =
                format!(r#"{{ "name": "users", "lang": "go", "api": {{ "specs": {api} }} }}"#);
            let err = parse_config(&cfg, "users/encore.service.json").unwrap_err();
            assert!(
                err.contains(want),
                "api config {api} produced error {err:?}, want substring {want:?}"
            );
        }

        // Windows' own spellings of a path outside the service root.
        #[cfg(windows)]
        for spec in [
            r"C:\\abs\\openapi.yaml",
            r"\\abs\\openapi.yaml",
            "C:openapi.yaml",
        ] {
            let cfg = format!(
                r#"{{ "name": "users", "lang": "go", "api": {{ "specs": [ {{ "type": "openapi", "spec": "{spec}" }} ] }} }}"#
            );
            let err = parse_config(&cfg, "users/encore.service.json").unwrap_err();
            assert!(
                err.contains("must be a relative path"),
                "spec {spec:?} produced error {err:?}"
            );
        }

        // The error names the offending index.
        let err = parse_config(
            r#"{ "name": "users", "lang": "go", "api": { "specs": [
                { "type": "openapi", "spec": "ok.yaml" },
                { "type": "openapi" }
            ] } }"#,
            "users/encore.service.json",
        )
        .unwrap_err();
        assert!(err.contains("\"api\".\"specs\"[1]"), "got {err:?}");
    }

    #[test]
    fn parses_clients() {
        let config = r#"{ "name": "billing", "lang": "go", "clients": ["users", "ledger"] }"#;
        parse_config(config, "billing/encore.service.json").unwrap();
        assert_eq!(clients(config), vec!["users", "ledger"]);

        // Omitted means none.
        assert!(clients(r#"{ "name": "billing", "lang": "go" }"#).is_empty());

        // The service itself, duplicates, and non-strings are config errors.
        for (deps, want) in [
            (r#"["billing"]"#, "must not contain the service itself"),
            (r#"["users", "users"]"#, "more than once"),
            (r#"[""]"#, "must not be empty"),
            (r#"[1]"#, "must be a service name string or an object"),
            (r#""users""#, "must be an array"),
        ] {
            let cfg = format!(r#"{{ "name": "billing", "lang": "go", "clients": {deps} }}"#);
            let err = parse_config(&cfg, "billing/encore.service.json").unwrap_err();
            assert!(
                err.contains(want),
                "clients {deps} produced error {err:?}, want substring {want:?}"
            );
        }
    }

    #[test]
    fn dependencies_is_now_clients() {
        let err = parse_config(
            r#"{ "name": "billing", "lang": "go", "dependencies": ["users"] }"#,
            "billing/encore.service.json",
        )
        .unwrap_err();
        assert!(
            err.contains("\"dependencies\" is now \"clients\""),
            "got {err:?}"
        );
    }

    /// The config naming a Go service `name`, which is written as given: a JSON
    /// string literal, quotes and escapes included.
    fn named(name: &str) -> String {
        format!(r#"{{ "name": {name}, "lang": "go" }}"#)
    }

    #[test]
    fn accepts_dns_label_names() {
        let longest = format!("a{}", "b".repeat(MAX_NAME_LEN - 1));
        for name in [
            "users",
            "user-events",
            "a1",
            "billing-v2",
            "a",
            "a-b-c",
            &longest,
        ] {
            let svc = parse_config(&named(&format!("{name:?}")), "svc/encore.service.json")
                .unwrap_or_else(|err| panic!("{name:?} was refused: {err}"));
            assert_eq!(svc.name, name);
        }
    }

    #[test]
    fn rejects_names_that_are_not_dns_labels() {
        let too_long = "a".repeat(MAX_NAME_LEN + 1);
        for name in [
            "Users",
            "user_events",
            "1users",
            "users-",
            "-users",
            "user--events",
            "ünicode",
            "a.b",
            "users/v2",
            "has space",
            &too_long,
        ] {
            let err = parse_config(&named(&format!("{name:?}")), "svc/encore.service.json")
                .expect_err(name);
            assert!(
                err.starts_with(&format!(
                    "invalid service name {name:?}: must be lowercase letters, digits and \
                     hyphens"
                )),
                "{name:?}: {err}"
            );
        }
        // Empty is its own message.
        let err = parse_config(&named(r#""""#), "svc/encore.service.json").unwrap_err();
        assert!(err.contains("non-empty"), "{err}");
        assert!(!is_valid_name(""));
    }

    #[test]
    fn a_bad_name_suggests_the_nearest_valid_one() {
        for (name, suggestion) in [
            ("user_events", "user-events"),
            ("UserEvents", "user-events"),
            ("userEvents", "user-events"),
            ("Users", "users"),
            ("-users", "users"),
            ("users-", "users"),
            ("_users", "users"),
            ("a.b", "a-b"),
            ("users/v2", "users-v2"),
            ("user--events", "user-events"),
            ("user__events", "user-events"),
            ("HTTPEvents", "http-events"),
            ("billing_V2", "billing-v2"),
        ] {
            assert_eq!(suggest_name(name).as_deref(), Some(suggestion), "{name:?}");
            let err =
                parse_config(&named(&format!("{name:?}")), "svc/encore.service.json").unwrap_err();
            assert!(err.ends_with(&format!("(try {suggestion:?})")), "{err}");
        }
        // Nothing to suggest when respelling would not make it valid, or would
        // drop characters it cannot respell.
        for name in [
            "1users",
            "2-fast",
            "ünicode",
            "_",
            &"a".repeat(MAX_NAME_LEN + 1),
        ] {
            assert_eq!(suggest_name(name), None, "{name:?}");
            let err =
                parse_config(&named(&format!("{name:?}")), "svc/encore.service.json").unwrap_err();
            assert!(!err.contains("try"), "{err}");
        }
    }

    /// `all` and `shared` are valid names, but no service's: files keyed by
    /// component name use them for what is no one component's.
    #[test]
    fn all_and_shared_are_reserved() {
        for name in ["all", "shared"] {
            assert!(is_valid_name(name));
            let text = named(&format!("{name:?}"));
            let err = parse_config_at(&text, "svc/encore.service.json")
                .err()
                .unwrap();
            assert!(
                err.message.starts_with(&format!(
                    "service name {name:?} is reserved (\"all\" and \"shared\" are reserved for"
                )),
                "{}",
                err.message
            );
            let (lo, hi) = err.at.expect("a position");
            assert_eq!(&text[lo as usize..hi as usize], format!("{name:?}"));
        }
        // Only the names themselves.
        for name in ["all-users", "ball", "alls", "shared-db", "unshared"] {
            parse_config(&named(&format!("{name:?}")), "svc/encore.service.json")
                .unwrap_or_else(|err| panic!("{name:?} was refused: {err}"));
        }
    }

    #[test]
    fn a_name_is_an_identifier_with_underscores() {
        assert_eq!(identifier("users"), "users");
        assert_eq!(identifier("user-events"), "user_events");
        assert_eq!(identifier("a-b-c2"), "a_b_c2");
    }

    #[test]
    fn a_bad_name_is_reported_at_the_name() {
        let text = named(r#""user_events""#);
        let err = parse_config_at(&text, "svc/encore.service.json")
            .err()
            .unwrap();
        let (lo, hi) = err.at.expect("a position");
        assert_eq!(&text[lo as usize..hi as usize], r#""user_events""#);

        // An escape does not shift the range: it is where the value is written.
        let text = named(r#""a\u005fb""#);
        let err = parse_config_at(&text, "svc/encore.service.json")
            .err()
            .unwrap();
        assert!(err.message.contains(r#""a_b""#), "{}", err.message);
        let (lo, hi) = err.at.expect("a position");
        assert_eq!(&text[lo as usize..hi as usize], r#""a\u005fb""#);

        // An empty name is at the name too; a missing one has nowhere to be.
        let text = named(r#""""#);
        let err = parse_config_at(&text, "svc/encore.service.json")
            .err()
            .unwrap();
        assert!(err.message.contains("non-empty"), "{}", err.message);
        assert_eq!(
            err.at.map(|(lo, hi)| &text[lo as usize..hi as usize]),
            Some(r#""""#)
        );
        let err = parse_config_at(r#"{ "lang": "go" }"#, "svc/encore.service.json")
            .err()
            .unwrap();
        assert_eq!(err.at, None);

        // Problems with other fields stay on the file.
        let err = parse_config_at(r#"{ "name": "users" }"#, "svc/encore.service.json")
            .err()
            .unwrap();
        assert_eq!(err.at, None);
    }

    #[test]
    fn rejects_bad_configs() {
        let path = "svc/encore.service.json";
        // Malformed JSON.
        assert!(parse_config("{ not json }", path).is_err());
        // Missing / empty name.
        assert!(parse_config(r#"{ "lang": "go" }"#, path).is_err());
        assert!(parse_config(r#"{ "name": "", "lang": "go" }"#, path).is_err());
        // Missing lang.
        assert!(parse_config(r#"{ "name": "users" }"#, path).is_err());
        // Unknown lang.
        assert!(parse_config(r#"{ "name": "users", "lang": "ruby" }"#, path).is_err());
        // `run`, in any form, is now `dev`.
        let err = parse_config(
            r#"{ "name": "users", "lang": "go", "run": ["go", "run", "."] }"#,
            path,
        )
        .unwrap_err();
        assert!(err.contains("\"run\" is now \"dev\""), "{err}");
        // A phase has no strategy type.
        let err = parse_config(
            r#"{ "name": "users", "lang": "go", "build": { "type": "make" } }"#,
            path,
        )
        .unwrap_err();
        assert!(
            err.contains("\"build\".\"type\" is no longer supported"),
            "{err}"
        );
        // An unknown key, with the nearest known one.
        let err = parse_config(
            r#"{ "name": "users", "lang": "go", "build": { "cmdd": ["make"] } }"#,
            path,
        )
        .unwrap_err();
        assert!(
            err.contains("unknown key \"cmdd\" in \"build\" (did you mean \"cmd\"?)"),
            "{err}"
        );
        let err =
            parse_config(r#"{ "name": "users", "lang": "go", "tests": {} }"#, path).unwrap_err();
        assert!(err.contains("(did you mean \"test\"?)"), "{err}");
        // A Python process's target is its `module`, beside `dev`.
        let err = parse_config(
            r#"{ "name": "api", "lang": "python", "dev": { "entry": "main.py" } }"#,
            path,
        )
        .unwrap_err();
        assert!(
            err.contains("\"dev\".\"entry\" is no longer supported"),
            "{err}"
        );
    }

    /// The Workers of a service in `lang`, declared by `workers` (a JSON
    /// object), with `extra` (JSON members, each followed by a comma) beside
    /// them.
    fn with_workers(lang: &str, extra: &str, workers: &str) -> Result<Service, String> {
        parse_config(
            &format!(r#"{{ "name": "orders", "lang": "{lang}", {extra} "workers": {workers} }}"#),
            "orders/encore.service.json",
        )
    }

    /// The one Worker of a service in `lang` declared by `worker`.
    fn one_worker(lang: &str, extra: &str, worker: &str) -> Result<Worker, String> {
        let svc = with_workers(lang, extra, &format!(r#"{{ "indexer": {worker} }}"#))?;
        assert_eq!(svc.workers.len(), 1);
        Ok(svc.workers.into_iter().next().unwrap())
    }

    #[test]
    fn a_service_without_workers_has_none() {
        let svc = parse_config(
            r#"{ "name": "orders", "lang": "go" }"#,
            "orders/encore.service.json",
        )
        .unwrap();
        assert!(svc.workers.is_empty());
        assert!(svc.has_main_process());
    }

    #[test]
    fn a_workers_target_is_its_languages() {
        let w = one_worker("go", "", r#"{ "package": "./cmd/indexer" }"#).unwrap();
        assert_eq!(w.entry.as_deref(), Some("./cmd/indexer"));
        assert_eq!(
            w.run,
            RunConfig::Go(GoRun {
                package: "./cmd/indexer".to_string()
            })
        );

        let w = one_worker("rust", "", r#"{ "bin": "indexer" }"#).unwrap();
        assert_eq!(w.entry.as_deref(), Some("indexer"));
        assert_eq!(
            w.run,
            RunConfig::Rust(RustRun {
                bin: Some("indexer".to_string())
            })
        );

        // A Python module is run as `python -m`.
        let w = one_worker("python", "", r#"{ "module": "orders.indexer" }"#).unwrap();
        assert_eq!(w.entry.as_deref(), Some("-m orders.indexer"));
        assert_eq!(
            w.run,
            RunConfig::Python(PythonRun {
                entry: Some("-m orders.indexer".to_string())
            })
        );

        // TypeScript runs the file with the service's runtime.
        let ts = |cmd: [&str; 2]| {
            RunConfig::Custom(CustomCmd {
                cmd: cmd.map(str::to_string).to_vec(),
                ..Default::default()
            })
        };
        let w = one_worker("typescript", "", r#"{ "entry": "indexer.ts" }"#).unwrap();
        assert_eq!(w.entry.as_deref(), Some("indexer.ts"));
        assert_eq!(w.run, ts(["node", "indexer.ts"]));
        let w = one_worker(
            "typescript",
            r#""runtime": "bun","#,
            r#"{ "entry": "indexer.ts" }"#,
        )
        .unwrap();
        assert_eq!(w.run, ts(["bun", "indexer.ts"]));

        // Its other fields default.
        assert_eq!(w.doc, None);
        assert_eq!(w.docker_entrypoint, None);
        assert!(w.args.is_empty());
        assert!(w.dev_hooks.is_empty());
        assert_eq!(w.instances, WorkerInstances::Any);
        assert_eq!(w.shutdown_timeout_ms, None);
    }

    #[test]
    fn a_worker_can_give_its_dev_command_and_start() {
        let w = one_worker(
            "typescript",
            r#""build": { "script": "build" }, "dev": { "script": "dev" },"#,
            r#"{ "dev": { "cmd": ["npm", "run", "worker"] },
                 "start": ["node", "dist/worker.js"] }"#,
        )
        .unwrap();
        assert_eq!(w.entry, None);
        assert_eq!(
            w.run,
            RunConfig::Custom(CustomCmd {
                cmd: vec!["npm".to_string(), "run".to_string(), "worker".to_string()],
                ..Default::default()
            })
        );
        assert_eq!(
            w.docker_entrypoint,
            Some(vec!["node".to_string(), "dist/worker.js".to_string()])
        );

        // A `dev` without a command keeps the language's, with its hooks
        // and the Worker's arguments.
        let w = one_worker(
            "go",
            "",
            r#"{ "package": "./cmd/indexer", "args": ["--queue", "orders"],
                 "dev": { "before": "make gen", "after": "echo done" } }"#,
        )
        .unwrap();
        assert_eq!(w.entry.as_deref(), Some("./cmd/indexer"));
        assert_eq!(
            w.run,
            RunConfig::Go(GoRun {
                package: "./cmd/indexer".to_string()
            })
        );
        assert_eq!(w.args, ["--queue", "orders"]);
        assert_eq!(
            w.dev_hooks,
            Hooks {
                before: Some(hook("make gen", &[])),
                after: Some(hook("echo done", &[])),
            }
        );
    }

    #[test]
    fn a_worker_has_a_description_instances_and_shutdown_timeout() {
        let w = one_worker(
            "python",
            "",
            r#"{ "module": "indexer", "description": "  Indexes orders. ",
                 "instances": "one", "shutdown_timeout": "10m" }"#,
        )
        .unwrap();
        assert_eq!(w.doc.as_deref(), Some("Indexes orders."));
        assert_eq!(w.instances, WorkerInstances::One);
        assert_eq!(w.shutdown_timeout_ms, Some(10 * 60 * 1000));

        let w = one_worker("python", "", r#"{ "module": "a", "instances": "any" }"#).unwrap();
        assert_eq!(w.instances, WorkerInstances::Any);

        for bad in ["\"soon\"", "\"0s\"", "\"\"", "30"] {
            let err = one_worker(
                "python",
                "",
                &format!(r#"{{ "module": "a", "shutdown_timeout": {bad} }}"#),
            )
            .unwrap_err();
            assert!(
                err.contains("\"workers\".indexer.\"shutdown_timeout\"")
                    && err.contains("duration"),
                "{bad}: {err}"
            );
        }
        let err = one_worker("python", "", r#"{ "module": "a", "instances": "two" }"#).unwrap_err();
        assert!(err.contains("\"workers\".indexer"), "{err}");
    }

    #[test]
    fn workers_are_in_name_order() {
        let svc = with_workers(
            "python",
            "",
            r#"{ "temporal": { "module": "t" }, "fulfillment": { "module": "f" },
                 "reconciler": { "module": "r" } }"#,
        )
        .unwrap();
        let names: Vec<_> = svc.workers.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, ["fulfillment", "reconciler", "temporal"]);
        assert!(svc.worker("reconciler").is_some());
        assert!(svc.worker("indexer").is_none());
        assert_eq!(Worker::id("orders", "reconciler"), "orders.reconciler");
    }

    #[test]
    fn rejects_bad_workers() {
        let err = with_workers("python", "", r#"[{ "module": "a" }]"#).unwrap_err();
        assert!(
            err.contains("must be an object of workers by name"),
            "{err}"
        );

        let err = with_workers("python", "", r#"{ "Indexer-V2": { "module": "a" } }"#).unwrap_err();
        assert!(
            err.starts_with("invalid worker name \"Indexer-V2\"")
                && err.ends_with("(try \"indexer-v2\")"),
            "{err}"
        );
        let err = with_workers("python", "", r#"{ "a.b": { "module": "a" } }"#).unwrap_err();
        assert!(err.starts_with("invalid worker name \"a.b\""), "{err}");

        let err = one_worker("python", "", "{}").unwrap_err();
        assert!(err.contains("must set \"module\""), "{err}");
        let err = one_worker("python", "", r#"{ "module": "  " }"#).unwrap_err();
        assert!(err.contains("must not be empty"), "{err}");
        let err = one_worker("python", "", r#"{ "module": "a", "port": 8080 }"#).unwrap_err();
        assert!(
            err.contains("unknown key \"port\" in \"workers\".indexer"),
            "{err}"
        );
        // A Worker's `docker` and `run` are refused, naming what replaced them.
        let err = one_worker(
            "python",
            "",
            r#"{ "module": "a", "docker": { "entrypoint": ["x"] } }"#,
        )
        .unwrap_err();
        assert!(err.contains("now its \"start\""), "{err}");
        let err = one_worker("go", "", r#"{ "run": { "type": "make" } }"#).unwrap_err();
        assert!(err.contains("now its \"dev\""), "{err}");
        let err = one_worker("python", "", r#"{ "module": "a", "run": "none" }"#).unwrap_err();
        assert!(err.contains("now its \"dev\""), "{err}");
    }

    #[test]
    fn api_false_is_a_service_of_only_workers() {
        let svc = with_workers(
            "python",
            r#""api": false,"#,
            r#"{ "fulfillment": { "module": "f" } }"#,
        )
        .unwrap();
        assert_eq!(svc.run, RunConfig::None);
        assert!(svc.dev_hooks.is_empty());
        assert!(!svc.has_main_process());
        assert_eq!(svc.workers.len(), 1);

        // It may still build and test: only its main process is gone.
        let svc = with_workers(
            "go",
            r#""api": false, "build": { "before": "make gen" }, "test": { "packages": ["./internal/..."] },"#,
            r#"{ "indexer": { "package": "./cmd/indexer" } }"#,
        )
        .unwrap();
        assert_eq!(svc.run, RunConfig::None);
        assert_eq!(svc.build, BuildConfig::default_for(ServiceLang::Go));
        assert_eq!(svc.build_hooks.prebuild, Some(hook("make gen", &[])));
        assert_eq!(
            svc.test,
            TestConfig::Go(GoTest {
                packages: vec!["./internal/...".to_string()]
            })
        );

        // There is no main process for a `dev`, a target, `args` or `start`
        // to be of.
        for (extra, key) in [
            (r#""dev": { "cmd": ["python", "main.py"] },"#, "dev"),
            (r#""module": "main","#, "module"),
            (r#""args": ["serve"],"#, "args"),
            (r#""start": ["python", "-m", "main"],"#, "start"),
        ] {
            let err = with_workers(
                "python",
                &format!(r#""api": false, {extra}"#),
                r#"{ "fulfillment": { "module": "f" } }"#,
            )
            .unwrap_err();
            assert!(
                err.contains(&format!("so \"{key}\" cannot be set at the top level")),
                "{extra}: {err}"
            );
        }
    }

    #[test]
    fn api_false_needs_nothing_to_serve_and_workers_to_run() {
        let worker = r#"{ "fulfillment": { "module": "f" } }"#;
        for (extra, what) in [
            (r#""frontend": {},"#, "a \"frontend\" section"),
            (r#""gateway": {},"#, "a \"gateway\" section"),
        ] {
            let err =
                with_workers("python", &format!(r#""api": false, {extra}"#), worker).unwrap_err();
            assert_eq!(
                err,
                format!(
                    "\"api\": false cannot be combined with {what} because it disables the service's main process"
                ),
            );
        }

        let err = parse_config(
            r#"{ "name": "orders", "lang": "python", "api": false }"#,
            "orders/encore.service.json",
        )
        .unwrap_err();
        assert!(err.contains("nothing to run"), "{err}");
        let err = with_workers("python", r#""api": false,"#, "{}").unwrap_err();
        assert!(err.contains("nothing to run"), "{err}");

        // `"run": "none"` is refused, naming its replacement.
        let err = with_workers("python", r#""run": "none","#, worker).unwrap_err();
        assert!(err.contains("is now \"api\": false"), "{err}");
        // Any other `run` is refused too, naming `dev`.
        let err = with_workers("python", r#""run": "nothing","#, worker).unwrap_err();
        assert!(err.contains("\"run\" is now \"dev\""), "{err}");
    }
}
