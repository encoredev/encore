//! `Jobs`: the work the daemon runs for a client and keeps track of after the
//! client has stopped waiting.

use std::time::Duration;

use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};
use encore_daemon_api as v3;

use super::{Api, status, up};
use crate::daemon::jobs::TestSpec;

#[allow(refining_impl_trait)]
impl v3::Jobs for Api {
    async fn start_test(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::StartTestRequest>,
    ) -> ServiceResult<v3::Job> {
        let request = request.to_owned_message();
        let target = self.target(&request.workspace)?;
        let spec = TestSpec {
            services: request.services,
            args: request.args,
            environ: request.environ,
            env: Vec::new(),
        };
        let job = self
            .daemon
            .jobs
            .start_test(&target.app_root, spec)
            .await
            .map_err(status)?;
        Response::ok(up::<_, v3::Job>(&job))
    }

    async fn get(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::GetJobRequest>,
    ) -> ServiceResult<v3::Job> {
        let request = request.to_owned_message();
        let job = match request.wait_seconds {
            0 => self.daemon.jobs.get(&request.id),
            seconds => {
                let patience = Duration::from_secs(seconds.into());
                self.daemon.jobs.wait(&request.id, patience).await
            }
        };
        let job = job.ok_or_else(|| {
            ConnectError::not_found(format!(
                "job {:?} not found (only recent jobs are retained)",
                request.id
            ))
        })?;
        Response::ok(up::<_, v3::Job>(&job))
    }

    async fn list(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ListJobsRequest>,
    ) -> ServiceResult<v3::ListJobsResponse> {
        let request = request.to_owned_message();
        let target = self.target(&request.workspace)?;
        Response::ok(v3::ListJobsResponse {
            jobs: self
                .daemon
                .jobs
                .list(&target.app_root)
                .iter()
                .map(up)
                .collect(),
            ..Default::default()
        })
    }

    async fn cancel(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::CancelJobRequest>,
    ) -> ServiceResult<v3::CancelJobResponse> {
        Response::ok(v3::CancelJobResponse {
            cancelled: self.daemon.jobs.cancel(request.id),
            ..Default::default()
        })
    }
}
