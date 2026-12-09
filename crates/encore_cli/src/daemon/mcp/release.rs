//! Release builds use the same flags and artifact layout as the installed CLI.
//! Long builds are jobs so a client can poll their output or cancel them.

use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::Tools;

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Format {
    Dist,
    Oci,
    Docker,
}

#[derive(Deserialize)]
struct Build {
    format: Format,
    services: Option<String>,
    frontends: Option<Vec<String>>,
    platform: Option<String>,
    tag: Option<String>,
    #[serde(default)]
    push: bool,
    gateway_url_template: Option<String>,
    metadata_out: Option<String>,
    output: Option<String>,
}

impl Build {
    fn args(self) -> Result<Vec<String>, String> {
        let mut args = vec!["build".into()];
        match self.format {
            Format::Docker => {
                let tag = self
                    .tag
                    .filter(|tag| !tag.is_empty())
                    .ok_or("Docker requires a tag")?;
                args.extend(["docker".into(), format!("--tag={tag}")]);
                if self.output.is_some() {
                    return Err("Docker writes to its image store or registry. Omit output.".into());
                }
                if self.frontends.is_some() {
                    return Err("build static frontends with dist or oci".into());
                }
                if self.push {
                    args.push("--push".into());
                }
            }
            Format::Dist | Format::Oci => {
                if self.push {
                    return Err("registry push requires a Docker build".into());
                }
                if matches!(self.format, Format::Dist) {
                    if self.tag.is_some() {
                        return Err("tags apply to OCI and Docker images".into());
                    }
                    args.push("dist".into());
                } else {
                    args.push("oci".into());
                    if let Some(tag) = self.tag {
                        args.push(format!("--tag={tag}"));
                    }
                }
                if let Some(output) = self.output {
                    args.push(format!("--output={output}"));
                }
                if let Some(frontends) = self.frontends {
                    if frontends.is_empty() {
                        if matches!(self.format, Format::Dist) {
                            args.push("--no-frontends".into());
                        }
                    } else {
                        args.push("--frontends-out=dist/frontends".into());
                        for name in frontends {
                            args.push(format!("--frontends={name}"));
                        }
                    }
                }
            }
        }
        args.push("--ui=plain".into());
        let metadata = self.metadata_out.as_deref().unwrap_or("dist/metadata");
        args.push(format!("--metadata-out={metadata}"));
        if let Some(services) = self.services {
            args.push(format!("--services={services}"));
        }
        if let Some(platform) = self.platform {
            args.push(format!("--platform={platform}"));
        }
        if let Some(template) = self.gateway_url_template {
            args.push(format!("--gateway-url-template={template}"));
        }
        Ok(args)
    }
}

#[derive(Deserialize)]
struct InfraConfig {
    metadata: Option<Vec<String>>,
    output: Option<String>,
    env: Option<String>,
    env_type: Option<String>,
    service_url: Option<String>,
    auth_key_env: Option<String>,
}

impl InfraConfig {
    fn args(self) -> Result<Vec<String>, String> {
        let output = self.output.as_deref().unwrap_or("dist/infra/{image}.json");
        let mut args = vec![
            "build".into(),
            "infracfg".into(),
            format!("--output={output}"),
        ];
        for (flag, value) in [
            ("env", self.env),
            ("env-type", self.env_type),
            ("service-url", self.service_url),
            ("auth-key-env", self.auth_key_env),
        ] {
            if let Some(value) = value {
                args.push(format!("--{flag}={value}"));
            }
        }
        let metadata = self
            .metadata
            .unwrap_or_else(|| vec!["dist/metadata".into()]);
        if metadata.is_empty() || metadata.iter().any(String::is_empty) {
            return Err("provide a metadata directory from an OCI or Docker build".into());
        }
        args.push("--".into());
        args.extend(metadata);
        Ok(args)
    }
}

impl Tools {
    pub(super) async fn release(
        &self,
        name: &str,
        args: &Map<String, Value>,
    ) -> Result<String, String> {
        let value = Value::Object(args.clone());
        let argv = if name == "build_infra_config" {
            serde_json::from_value::<InfraConfig>(value)
                .map_err(|e| e.to_string())?
                .args()?
        } else {
            serde_json::from_value::<Build>(value)
                .map_err(|e| e.to_string())?
                .args()?
        };
        self.cli_job("build", argv, args).await
    }
}

pub(super) fn tools() -> Vec<Value> {
    let annotations = json!({"readOnlyHint":false,"destructiveHint":true,"openWorldHint":true});
    let string = json!({"type":"string"});
    let wait = json!({"type":"integer","minimum":0,"maximum":300,"description":"Seconds to wait before returning a job ID. Use job to poll or cancel."});
    vec![
        json!({
            "name":"build_release",
            "description":"Build release artifacts for this checkout. dist writes dist/release and dist/frontends, oci writes dist/images, and docker loads tagged images locally unless push is explicitly true. Build metadata goes in dist/metadata. Returns job status, diagnostics, and output.",
            "inputSchema":{"type":"object","required":["format"],"properties":{
                "format":{"enum":["dist","oci","docker"],"type":"string"},
                "services":string,"platform":string,"tag":string,"output":string,"metadata_out":string,"push":{"type":"boolean","default":false},
                "frontends":{"type":"array","items":string,"description":"Static frontend names for dist or oci. Empty skips frontends. By default dist builds all and oci builds none."},
                "gateway_url_template":string,"wait_seconds":wait
            }},"annotations":annotations
        }),
        json!({
            "name":"build_infra_config",
            "description":"Generate self-host infrastructure configs from OCI or Docker build metadata directories (default dist/metadata). The default output is dist/infra/{image}.json. Returns the job output with the generated paths.",
            "inputSchema":{"type":"object","properties":{"metadata":{"type":"array","minItems":1,"items":string},"output":string,"env":string,"env_type":{"enum":["development","preview","production"],"type":"string"},"service_url":string,"auth_key_env":string,"wait_seconds":wait}},
            "annotations":{"readOnlyHint":false,"destructiveHint":true,"openWorldHint":false}
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn release_arguments_parse_as_cli_build_commands() {
        for input in [
            json!({"format":"dist","services":"users | billing","frontends":[]}),
            json!({"format":"oci","frontends":["web"],"platform":"linux/arm64","gateway_url_template":"https://{gateway}.example.com"}),
            json!({"format":"docker","tag":"localhost/test:{name}","push":true}),
        ] {
            let args = serde_json::from_value::<Build>(input)
                .unwrap()
                .args()
                .unwrap();
            crate::Cli::try_parse_from(std::iter::once("encore".into()).chain(args)).unwrap();
        }
        let args = serde_json::from_value::<InfraConfig>(json!({}))
            .unwrap()
            .args()
            .unwrap();
        crate::Cli::try_parse_from(std::iter::once("encore".into()).chain(args)).unwrap();
    }

    #[test]
    fn publication_requires_a_tagged_docker_build_and_explicit_push() {
        for input in [
            json!({"format":"dist","push":true}),
            json!({"format":"docker","push":true}),
        ] {
            assert!(
                serde_json::from_value::<Build>(input)
                    .unwrap()
                    .args()
                    .is_err()
            );
        }
        let args = serde_json::from_value::<Build>(json!({"format":"docker","tag":"app"}))
            .unwrap()
            .args()
            .unwrap();
        assert!(!args.iter().any(|arg| arg == "--push"));
    }
}
