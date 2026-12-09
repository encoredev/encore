//! `Policies`: the app's policies, and what they make of it (see
//! [`encore_policy`] and [`encore_parser::policy`]).
//!
//! The CLI's `encore policy` and the MCP server's `policy_*` tools are both
//! clients of these handlers: the MCP tools call the `policies_*` methods
//! below in-process. Each reads the app's parse without serving it.

use std::path::{Path, PathBuf};

use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};
use encore_daemon_api as v3;
use encore_parser::ir::PolicyEffect;
use encore_parser::render::DiagnosticRenderer;
use v3::__buffa::oneof::eval_policy_response::Result as EvalResult;

use super::workspaces::unstyle_policy;
use super::{Api, status, up};
use crate::daemon::parser;

#[allow(refining_impl_trait)]
impl v3::Policies for Api {
    async fn check(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::CheckPoliciesRequest>,
    ) -> ServiceResult<v3::CheckPoliciesResponse> {
        Response::ok(self.policies_check(request.to_owned_message()).await?)
    }

    async fn list(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ListPoliciesRequest>,
    ) -> ServiceResult<v3::ListPoliciesResponse> {
        Response::ok(self.policies_list(request.to_owned_message()).await?)
    }

    async fn eval(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::EvalPolicyRequest>,
    ) -> ServiceResult<v3::EvalPolicyResponse> {
        Response::ok(self.policies_eval(request.to_owned_message()).await?)
    }
}

impl Api {
    /// The app's policy report, as `encore run` reports it: each finding
    /// rendered with its source, styled and plain.
    pub(crate) async fn policies_check(
        &self,
        request: v3::CheckPoliciesRequest,
    ) -> Result<v3::CheckPoliciesResponse, ConnectError> {
        let target = self.target(&request.workspace)?;
        let root = target.app_root.clone();
        let report = self
            .daemon
            .workspaces
            .read(&target.app_root, move |session| {
                let files = parser::relative_files(session.files_by_id(), &root);
                parser::policy_report(
                    &session.policy_report(),
                    &files,
                    &DiagnosticRenderer::styled(),
                )
            })
            .await
            .map_err(status)?;
        let mut report: v3::PolicyReport = up(&report);
        unstyle_policy(&mut report);
        Ok(v3::CheckPoliciesResponse {
            report: buffa::MessageField::some(report),
            ..Default::default()
        })
    }

    /// The app's policies that can be read, each with where it is declared
    /// and how many subjects break it.
    pub(crate) async fn policies_list(
        &self,
        request: v3::ListPoliciesRequest,
    ) -> Result<v3::ListPoliciesResponse, ConnectError> {
        let target = self.target(&request.workspace)?;
        let root = target.app_root.clone();
        let policies = self
            .daemon
            .workspaces
            .read(&target.app_root, move |session| {
                session
                    .policy_list()
                    .into_iter()
                    .map(|(p, at, violations)| v3::PolicyInfo {
                        name: p.name,
                        domain: p.domain.unwrap_or_default(),
                        subjects: p.subjects,
                        effect: match p.effect {
                            PolicyEffect::Deny => "deny".into(),
                            PolicyEffect::Warn => "warn".into(),
                        },
                        r#match: p.matches,
                        require: p.require,
                        message: p.message,
                        file: at
                            .as_ref()
                            .map(|l| relative(&l.path, &root))
                            .unwrap_or_default(),
                        line: at.map(|l| l.line_start).unwrap_or_default(),
                        violations,
                        ..Default::default()
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .map_err(status)?;
        Ok(v3::ListPoliciesResponse {
            policies,
            ..Default::default()
        })
    }

    /// One expression, checked and evaluated as a policy's would be, for
    /// one subject.
    pub(crate) async fn policies_eval(
        &self,
        request: v3::EvalPolicyRequest,
    ) -> Result<v3::EvalPolicyResponse, ConnectError> {
        let target = self.target(&request.workspace)?;
        if request.expression.trim().is_empty() {
            return Err(ConnectError::invalid_argument("expression cannot be empty"));
        }
        let (expression, subject, domain) = (request.expression, request.subject, request.domain);
        let evaluated = self
            .daemon
            .workspaces
            .read(&target.app_root, move |session| {
                session.policy_eval(&expression, subject.as_deref(), &domain)
            })
            .await
            .map_err(status)?;
        Ok(match evaluated {
            Ok(evaluated) => v3::EvalPolicyResponse {
                result: Some(EvalResult::Value(evaluated.value.to_string())),
                r#type: evaluated.ty,
                ..Default::default()
            },
            Err(error) => v3::EvalPolicyResponse {
                result: Some(EvalResult::Error(error)),
                ..Default::default()
            },
        })
    }
}

/// `path`, relative to the app root `root` when it is under it.
fn relative(path: &str, root: &PathBuf) -> String {
    Path::new(path)
        .strip_prefix(root)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string())
}
