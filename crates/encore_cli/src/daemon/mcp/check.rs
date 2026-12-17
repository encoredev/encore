//! `build_check` and `deploy_check` MCP tools — fast preflight validation
//! without compiling services or running tests.

use std::path::PathBuf;

use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::Tools;
use crate::daemon::build::GatewayUrls;
use crate::daemon::build::check as build_check;
use crate::deploy::DeployError;
use crate::deploy::check as deploy_check;

#[derive(Default, Deserialize)]
struct BuildCheckInput {
    #[serde(default)]
    env_types: Vec<String>,
    #[serde(default)]
    envs: Vec<String>,
    services: Option<String>,
    platform: Option<String>,
    #[serde(default)]
    group_by_base_image: bool,
}

#[derive(Default, Deserialize)]
struct DeployCheckInput {
    #[serde(default)]
    envs: Vec<String>,
    #[serde(default)]
    env_types: Vec<String>,
    #[serde(default)]
    skip_tests: bool,
    cloud_app: Option<String>,
}

impl Tools {
    pub(super) async fn build_check(&self, args: &Map<String, Value>) -> Result<String, String> {
        let root = PathBuf::from(self.app_root()?);
        let input: BuildCheckInput =
            serde_json::from_value(Value::Object(args.clone())).map_err(|e| e.to_string())?;
        let params = build_check::CheckParams {
            app_root: root,
            env_types: input.env_types,
            env_names: input.envs,
            config_targets: None,
            services: input.services,
            platform: input.platform,
            build_config: None,
            infra_config: None,
            group_by_base_image: input.group_by_base_image,
            build_env: None,
            gateway_urls: GatewayUrls::default(),
            color: false,
        };
        tokio::task::spawn_blocking(move || {
            let outcome = build_check::evaluate(&params);
            build_check::render_report(&outcome.report, "build check", false)
        })
        .await
        .map_err(|err| err.to_string())
    }

    pub(super) async fn deploy_check(&self, args: &Map<String, Value>) -> Result<String, String> {
        let root = PathBuf::from(self.app_root()?);
        let input: DeployCheckInput =
            serde_json::from_value(Value::Object(args.clone())).map_err(|e| e.to_string())?;
        let check_args = deploy_check::Check {
            app: input.cloud_app.filter(|s| !s.is_empty()),
            envs: input.envs,
            env_types: input.env_types,
            skip_tests: input.skip_tests,
            json: false,
            format: None,
        };
        tokio::task::spawn_blocking(move || deploy_check::run_for_mcp(&root, &check_args))
            .await
            .map_err(|err| err.to_string())?
            .map_err(|err| match err {
                DeployError::NotLinked => {
                    "this app is not linked to the Encore Platform; run `build_check` for offline checks or link it with `cloud_app_link`".to_string()
                }
                other => other.to_string(),
            })
    }
}

pub(super) fn tools() -> Vec<Value> {
    let local_read_only = json!({
        "readOnlyHint": true,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": false
    });
    let cloud_read_only = json!({
        "readOnlyHint": true,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": true
    });
    vec![
        json!({
            "name": "build_check",
            "description": "Run fast, offline preflight validation of the app without compiling \
                services or running tests (same as `encore build check`). Checks app parsing, \
                need-graph invariants, CEL policies, app configs, container packaging and \
                entrypoints, dependency install plans and lockfiles, `.env` hygiene, static \
                frontend exclude globs, SQL/ClickHouse migrations, and git hygiene.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "env_types": {
                        "type": "array",
                        "items": {
                            "type": "string",
                            "enum": ["local", "test", "development", "preview", "production"]
                        },
                        "description": "Environment type(s) to check config files for. Omit to check all deployable types (development, preview, production) plus any `@<name>` overlays on disk."
                    },
                    "envs": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Environment name(s) whose `@<name>` config overlays apply."
                    },
                    "services": {
                        "type": "string",
                        "description": "Optional service-set expression selecting which services to check; defaults to all."
                    },
                    "platform": {
                        "type": "string",
                        "description": "Target container platform (e.g. \"linux/amd64\"). Defaults to linux/<host-arch>."
                    },
                    "group_by_base_image": {
                        "type": "boolean",
                        "description": "Ignore encore.build.toml and group selected services sharing a base image into one image."
                    }
                },
                "additionalProperties": false
            },
            "annotations": local_read_only
        }),
        json!({
            "name": "deploy_check",
            "description": "Run preflight validation for deploying the app to Encore Platform \
                without compiling or running tests (same as `encore deploy check`). Runs \
                `build_check` parameterized for the target environment(s) and verifies Encore \
                Platform prerequisites: environment state, `app_root_relpath` parity, cloud \
                secrets coverage (and `local` secrets for platform tests unless `skip_tests` is \
                true), and uncommitted git changes. Pass `envs` to check specific existing \
                environments, `env_types` to check readiness for hypothetical environments of \
                those types, or omit both to check all non-deleted persistent environments plus \
                a hypothetical preview environment.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "envs": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Existing environment name(s) or ID(s) to check."
                    },
                    "env_types": {
                        "type": "array",
                        "items": {
                            "type": "string",
                            "enum": ["development", "preview", "production"]
                        },
                        "description": "Hypothetical environment type(s) to check readiness for (development, preview, production), without inspecting existing environments."
                    },
                    "skip_tests": {
                        "type": "boolean",
                        "description": "Skip checking `local` secrets required by platform tests during a deploy."
                    },
                    "cloud_app": {
                        "type": "string",
                        "description": "Encore Platform app slug to check against (defaults to the app ID in encore.app.json)."
                    }
                },
                "additionalProperties": false
            },
            "annotations": cloud_read_only
        }),
    ]
}
