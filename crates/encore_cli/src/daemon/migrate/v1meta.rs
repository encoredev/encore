//! An Encore v1 app's services, read from the metadata the bundled Encore v1
//! gives (`encore debug meta -f json`): what the migration moves, one
//! service at a time.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::record::LEAD;
use encore_lib::manifest::AppManifest;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct V1App {
    /// The app's id, from its `encore.app` (empty when it has none); none
    /// when it wasn't read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub services: Vec<V1Service>,
    /// The secrets the app declares, by the service whose code declares
    /// them; those of code outside any service under `""`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secrets: BTreeMap<String, Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct V1Service {
    pub name: String,
    /// The service's directory, relative to the app root.
    pub root: String,
    pub endpoints: Vec<V1Endpoint>,
    /// The other services it calls, by name.
    pub calls: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct V1Endpoint {
    pub name: String,
    pub methods: Vec<String>,
    pub path: String,
    pub access: Access,
    pub raw: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Access {
    Public,
    Auth,
    Private,
}

/// What of the metadata is read.
#[derive(Deserialize)]
struct Meta {
    #[serde(default)]
    svcs: Vec<MetaService>,
    #[serde(default)]
    pkgs: Vec<MetaPackage>,
}

#[derive(Deserialize)]
struct MetaService {
    name: String,
    #[serde(default)]
    rel_path: String,
    #[serde(default)]
    rpcs: Vec<MetaRpc>,
}

#[derive(Deserialize)]
struct MetaRpc {
    name: String,
    access_type: MetaAccess,
    #[serde(default)]
    proto: String,
    #[serde(default)]
    http_methods: Vec<String>,
    path: MetaPath,
}

#[derive(Deserialize)]
#[serde(rename_all = "UPPERCASE")]
enum MetaAccess {
    Public,
    Auth,
    Private,
}

#[derive(Deserialize)]
struct MetaPath {
    #[serde(default)]
    segments: Vec<MetaSegment>,
}

#[derive(Deserialize)]
struct MetaSegment {
    #[serde(rename = "type")]
    kind: String,
    value: String,
}

#[derive(Deserialize)]
struct MetaPackage {
    rel_path: String,
    #[serde(default)]
    service_name: String,
    #[serde(default)]
    rpc_calls: Vec<MetaCall>,
    #[serde(default)]
    secrets: Vec<String>,
}

#[derive(Deserialize)]
struct MetaCall {
    pkg: String,
}

impl Meta {
    /// The secrets declared, by the service whose packages declare them,
    /// sorted: those of packages outside any service under `""`.
    fn secrets(&self) -> BTreeMap<String, Vec<String>> {
        let mut by_service: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for pkg in self.pkgs.iter().filter(|p| !p.secrets.is_empty()) {
            by_service
                .entry(pkg.service_name.clone())
                .or_default()
                .extend(pkg.secrets.iter().cloned());
        }
        by_service
            .into_iter()
            .map(|(service, names)| (service, names.into_iter().collect()))
            .collect()
    }
}

fn path_of(segments: &[MetaSegment]) -> String {
    let mut path = String::new();
    for segment in segments {
        path.push('/');
        match segment.kind.as_str() {
            "PARAM" => path.push(':'),
            "WILDCARD" => path.push('*'),
            "FALLBACK" => path.push('!'),
            _ => {}
        }
        path.push_str(&segment.value);
    }
    if path.is_empty() {
        path.push('/');
    }
    path
}

/// Reads the services from `encore debug meta -f json`'s output.
pub(crate) fn parse(json: &[u8]) -> Result<V1App, String> {
    let meta: Meta =
        serde_json::from_slice(json).map_err(|e| format!("parse the app's v1 metadata: {e}"))?;
    let service_of: BTreeMap<&str, &str> = meta
        .pkgs
        .iter()
        .filter(|p| !p.service_name.is_empty())
        .map(|p| (p.rel_path.as_str(), p.service_name.as_str()))
        .collect();
    let mut services: Vec<V1Service> = meta
        .svcs
        .iter()
        .map(|svc| {
            let calls: BTreeSet<String> = meta
                .pkgs
                .iter()
                .filter(|p| p.service_name == svc.name)
                .flat_map(|p| &p.rpc_calls)
                .filter_map(|call| service_of.get(call.pkg.as_str()))
                .filter(|callee| **callee != svc.name)
                .map(|callee| callee.to_string())
                .collect();
            let mut endpoints: Vec<V1Endpoint> = svc
                .rpcs
                .iter()
                .map(|rpc| V1Endpoint {
                    name: rpc.name.clone(),
                    methods: rpc.http_methods.clone(),
                    path: path_of(&rpc.path.segments),
                    access: match rpc.access_type {
                        MetaAccess::Public => Access::Public,
                        MetaAccess::Auth => Access::Auth,
                        MetaAccess::Private => Access::Private,
                    },
                    raw: rpc.proto == "RAW",
                })
                .collect();
            endpoints.sort_by(|a, b| a.name.cmp(&b.name));
            V1Service {
                name: svc.name.clone(),
                root: svc.rel_path.clone(),
                endpoints,
                calls: calls.into_iter().collect(),
            }
        })
        .collect();
    services.sort_by(|a, b| a.name.cmp(&b.name));
    if services.iter().any(|s| s.name == LEAD) {
        return Err(format!(
            "the app has a service named {LEAD:?}, a name the migration keeps for its lead: \
             rename the service to upgrade the app"
        ));
    }
    Ok(V1App {
        id: None,
        services,
        secrets: meta.secrets(),
    })
}

/// Runs the bundled Encore v1's `debug meta` for the app at `app_root`, in
/// `environ` (`KEY=value` entries), and parses what it gives.
pub(crate) async fn read(app_root: &Path, environ: &[String]) -> Result<V1App, String> {
    let bin = crate::v1::binary()
        .await
        .map_err(|e| format!("install Encore v1: {e:#}"))?;
    let mut app = run_meta(&bin, app_root, environ).await?;
    app.id = AppManifest::load_file(&app_root.join(AppManifest::LEGACY_RELATIVE_PATH))
        .map(|m| m.app_id)
        .ok();
    Ok(app)
}

/// Encore v1's `debug meta` for the app in `dir`, in `environ`.
fn meta_command(bin: &Path, dir: &Path, environ: &[String]) -> tokio::process::Command {
    let mut command = crate::v1::command_in(bin, &["debug", "meta", "-f", "json"], environ);
    command
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    command
}

async fn run_meta(bin: &Path, dir: &Path, environ: &[String]) -> Result<V1App, String> {
    let out = meta_command(bin, dir, environ)
        .output()
        .await
        .map_err(|e| format!("run Encore v1: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "encore v1 could not read the app: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    parse(&out.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(name: &str, methods: &[&str], path: &str, access: Access, raw: bool) -> V1Endpoint {
        V1Endpoint {
            name: name.into(),
            methods: methods.iter().map(|m| m.to_string()).collect(),
            path: path.into(),
            access,
            raw,
        }
    }

    fn expected(go: bool) -> V1App {
        let n = |go_name: &'static str, ts_name: &'static str| if go { go_name } else { ts_name };
        let both: &[&str] = if go { &["GET", "POST"] } else { &["GET"] };
        let world: &[&str] = if go { &["GET", "POST"] } else { &["POST"] };
        V1App {
            id: None,
            secrets: Default::default(),
            services: vec![
                V1Service {
                    name: "hello".into(),
                    root: "hello".into(),
                    endpoints: vec![
                        endpoint(
                            n("Create", "create"),
                            &["POST"],
                            "/hello",
                            Access::Auth,
                            false,
                        ),
                        endpoint(
                            n("Hello", "hello"),
                            both,
                            "/hello/:name",
                            Access::Public,
                            false,
                        ),
                    ],
                    calls: vec!["world".into()],
                },
                V1Service {
                    name: "world".into(),
                    root: "world".into(),
                    endpoints: vec![
                        endpoint(
                            n("Raw", "raw"),
                            &["GET", "POST"],
                            "/raw",
                            Access::Public,
                            true,
                        ),
                        endpoint(
                            n("World", "world"),
                            world,
                            if go { "/world.World" } else { "/world.world" },
                            Access::Private,
                            false,
                        ),
                    ],
                    calls: vec![],
                },
            ],
        }
    }

    #[test]
    fn parses_typescript_meta() {
        let app = parse(include_bytes!("testdata/v1meta/typescript.json")).unwrap();
        assert_eq!(app, expected(false));
    }

    #[test]
    fn parses_go_meta() {
        let app = parse(include_bytes!("testdata/v1meta/go.json")).unwrap();
        assert_eq!(app, expected(true));
    }

    #[test]
    fn metadata_is_read_in_the_migration_s_environment() {
        let environ = vec!["MIGRATE_ENV=from-the-client".to_string()];
        let command = meta_command(Path::new("encore-v1"), Path::new("/src/shop"), &environ);
        let set: Vec<_> = command.as_std().get_envs().collect();
        assert!(
            set.contains(&(
                std::ffi::OsStr::new("MIGRATE_ENV"),
                Some(std::ffi::OsStr::new("from-the-client"))
            )),
            "{set:?}"
        );
        assert_eq!(
            command.as_std().get_current_dir(),
            Some(Path::new("/src/shop"))
        );
    }

    #[test]
    fn reads_declared_secrets() {
        let json = br#"{
            "svcs": [{ "name": "slack", "rel_path": "slack" }],
            "pkgs": [
                { "rel_path": "slack", "service_name": "slack",
                  "secrets": ["SlackToken", "SigningSecret"] },
                { "rel_path": "slack/hook", "service_name": "slack",
                  "secrets": ["SlackToken"] },
                { "rel_path": "lib/mail", "secrets": ["MailKey"] },
                { "rel_path": "lib/none" }
            ]
        }"#;
        let meta: Meta = serde_json::from_slice(json).unwrap();
        let secrets = meta.secrets();
        assert_eq!(secrets["slack"], ["SigningSecret", "SlackToken"]);
        assert_eq!(secrets[""], ["MailKey"]);
        assert_eq!(secrets.len(), 2);
        assert_eq!(parse(json).unwrap().secrets, secrets);
        // The fixtures declare none.
        assert!(
            parse(include_bytes!("testdata/v1meta/go.json"))
                .unwrap()
                .secrets
                .is_empty()
        );
    }

    #[test]
    fn rejects_what_is_not_metadata() {
        assert!(parse(b"not json").is_err());
    }

    #[test]
    fn refuses_a_service_named_lead() {
        let lead = br#"{"svcs": [{ "name": "lead", "rel_path": "lead" }], "pkgs": []}"#;
        assert!(parse(lead).unwrap_err().contains("named \"lead\""));
    }

    /// Needs the network (installs Encore v1) and git: `cargo test -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn reads_an_app_with_the_bundled_v1() {
        let git = |dir: &Path, args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        let write = |dir: &Path, file: &str, text: &str| {
            let path = dir.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let dir = tempfile::Builder::new().prefix("v1app-").tempdir().unwrap();
        let root = dir.path();
        write(root, "encore.app", r#"{"id": "", "lang": "typescript"}"#);
        write(
            root,
            "package.json",
            r#"{"name": "app", "dependencies": {"encore.dev": "^1.46.0"}}"#,
        );
        write(
            root,
            "hello/encore.service.ts",
            "import { Service } from \"encore.dev/service\";\nexport default new Service(\"hello\");\n",
        );
        write(
            root,
            "hello/hello.ts",
            "import { api } from \"encore.dev/api\";\n\
             export const hi = api({ expose: true, method: \"GET\", path: \"/hi\" }, async () => {});\n",
        );
        git(root, &["init", "-q"]);
        let environ: Vec<String> = std::env::vars().map(|(k, v)| format!("{k}={v}")).collect();
        let app = read(root, &environ).await.unwrap();
        assert_eq!(app.services.len(), 1);
        assert_eq!(app.services[0].endpoints[0].path, "/hi");
    }
}
