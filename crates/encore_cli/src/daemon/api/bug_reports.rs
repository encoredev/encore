//! `BugReports`: the reports filed from this machine with the MCP server's
//! `bug_report` tool, and where each stands (see
//! [`bug_reports`](crate::daemon::bug_reports)).

use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};
use encore_daemon_api as v3;
use encore_platform::bug_reports::{Kind, Status};

use super::Api;
use crate::daemon::bug_reports::{BugReports, FRESH_FOR, Filing, now_ms};

#[allow(refining_impl_trait)]
impl v3::BugReports for Api {
    async fn list(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ListBugReportsRequest>,
    ) -> ServiceResult<v3::ListBugReportsResponse> {
        let request = request.to_owned_message();
        let reports = self.reports()?;
        if !request.cached {
            reports.refresh_quietly(FRESH_FOR).await;
        }
        // Before the read, and a millisecond before that: a change applied
        // in the same millisecond gets the same time, and must stay unseen
        // rather than be seen unshown. One shown twice is the safe mistake.
        let as_of = now_ms().saturating_sub(1);
        let listed = reports
            .list()
            .map_err(|err| ConnectError::internal(format!("failed to list bug reports: {err}")))?;
        let reports: Vec<v3::BugReport> = listed.iter().map(report_of).collect();
        let unseen = reports.iter().filter(|r| r.unseen).count() as u32;
        Response::ok(v3::ListBugReportsResponse {
            reports,
            unseen,
            as_of_unix_ms: as_of,
            ..Default::default()
        })
    }

    async fn mark_seen(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::MarkBugReportsSeenRequest>,
    ) -> ServiceResult<v3::MarkBugReportsSeenResponse> {
        let request = request.to_owned_message();
        // Never as late as now: a change that hasn't happened can't have
        // been seen, and a time ahead (or a change in this very millisecond)
        // would be hidden when it does.
        let now = now_ms().saturating_sub(1);
        let as_of = match request.as_of_unix_ms {
            0 => now,
            as_of => as_of.min(now),
        };
        self.reports()?
            .mark_seen(&request.ids, as_of)
            .map_err(|err| {
                ConnectError::internal(format!("failed to mark bug reports as seen: {err}"))
            })?;
        Response::ok(v3::MarkBugReportsSeenResponse::default())
    }

    async fn discard(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::DiscardBugReportsRequest>,
    ) -> ServiceResult<v3::DiscardBugReportsResponse> {
        let request = request.to_owned_message();
        if request.ids.is_empty() {
            return Err(ConnectError::invalid_argument(
                "specify at least one report ID to discard (`ids` is empty)",
            ));
        }
        let discarded = self.reports()?.discard(&request.ids).map_err(|err| {
            ConnectError::internal(format!("failed to discard bug reports: {err}"))
        })?;
        Response::ok(v3::DiscardBugReportsResponse {
            discarded: discarded as u32,
            ..Default::default()
        })
    }
}

impl Api {
    fn reports(&self) -> Result<&BugReports, ConnectError> {
        self.bug_reports.as_deref().ok_or_else(|| {
            ConnectError::failed_precondition(
                "bug reports are unavailable because the daemon's management database is not available",
            )
        })
    }
}

fn report_of(filing: &Filing) -> v3::BugReport {
    v3::BugReport {
        id: filing.id.clone(),
        kind: match filing.kind {
            Kind::Bug => v3::BugReportKind::BUG_REPORT_KIND_BUG,
            Kind::Friction => v3::BugReportKind::BUG_REPORT_KIND_FRICTION,
        }
        .into(),
        title: filing.title.clone(),
        description: filing.description.clone(),
        reproducer: filing.reproducer.clone(),
        app_root: filing.app_root.clone(),
        app_id: filing.app_id.clone(),
        client: filing.client.clone(),
        encore_version: filing.encore_version.clone(),
        filed_unix_ms: filing.filed_ms,
        status: match filing.status {
            Status::Open => v3::BugReportStatus::BUG_REPORT_STATUS_OPEN,
            Status::InProgress => v3::BugReportStatus::BUG_REPORT_STATUS_IN_PROGRESS,
            Status::Fixed => v3::BugReportStatus::BUG_REPORT_STATUS_FIXED,
            Status::Released => v3::BugReportStatus::BUG_REPORT_STATUS_RELEASED,
            Status::Closed => v3::BugReportStatus::BUG_REPORT_STATUS_CLOSED,
            Status::Unknown => v3::BugReportStatus::BUG_REPORT_STATUS_UNSPECIFIED,
        }
        .into(),
        status_detail: filing.status_detail.clone(),
        fixed_in_version: filing.fixed_in_version.clone(),
        pull_requests: filing
            .pull_requests
            .iter()
            .map(|pr| v3::BugReportPullRequest {
                repo: pr.repo.clone(),
                number: pr.number,
                title: pr.title.clone(),
                url: pr.url.clone(),
                merged: pr.merged,
                release: pr.release.clone(),
                ..Default::default()
            })
            .collect(),
        status_changed_unix_ms: filing.status_changed_ms,
        checked_unix_ms: filing.checked_ms.unwrap_or_default(),
        unseen: filing.newsworthy() && filing.unseen(),
        upgrade_needed: filing.upgrade_needed(),
        ..Default::default()
    }
}
