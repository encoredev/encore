//! The bug reports filed from this machine, and where each stands.
//!
//! An agent files a report with the MCP server's `bug_report` tool (see
//! [`mcp`](super::mcp)). The platform answers with the report's id, which is
//! all it takes to ask where the report stands later: no account is needed,
//! so a report filed logged out is followed the same way. Each report is kept
//! here with what was sent, so the developer can see it, and with its status
//! as the platform last said.
//!
//! While the daemon runs it asks the platform about the reports that aren't
//! settled (released or closed) every [`POLL_INTERVAL`]; the dashboard and the
//! MCP tools ask too when what they show is older than [`FRESH_FOR`]. A
//! change is noted with when this daemon saw it, which is what the dashboard
//! (`seen_at`) and the agents (`told_at`) are told of once each.
//!
//! `bug-reports.enabled = false` in the user's settings turns all of it off:
//! the MCP server has no bug report tools and Encore Cloud isn't asked about
//! earlier reports, which the dashboard still lists as they were. In an app's
//! settings it turns off filing about that app, and telling of its reports.
//!
//! A report the developer discards is forgotten here: no longer listed or
//! followed, and no one told of its fix. It stays filed with the Encore team.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use encore_migrate::rusqlite;
use encore_platform::PlatformClient;
use encore_platform::bug_reports::{self, Filed, Kind, PullRequest, Report, ReportStatus, Status};
use tokio_util::sync::CancellationToken;

use crate::daemon::store::{DaemonStore, StoreError};

/// How often the daemon asks the platform about the reports that aren't
/// settled, while it runs.
pub(crate) const POLL_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// How old a report's status may be before a listing asks again.
pub(crate) const FRESH_FOR: Duration = Duration::from_secs(5 * 60);

/// How long a report is followed. One unsettled after that is left as it
/// last was: the platform stops following it too.
const FOLLOW_FOR: Duration = Duration::from_secs(180 * 24 * 60 * 60);

/// Whether bug reports are on (`bug-reports.enabled`): for the app at
/// `app_root` when given, which its own settings can turn off, and otherwise
/// for this machine's user. Settings that can't be read turn them off: this
/// is what keeps text from leaving the machine, so it fails closed.
pub(crate) fn enabled(app_root: Option<&std::path::Path>) -> bool {
    let settings = match app_root {
        Some(root) => encore_lib::settings::ResolvedSettings::for_app(root),
        None => encore_lib::settings::ResolvedSettings::for_user(),
    };
    match settings
        .map_err(|err| err.to_string())
        .and_then(|s| s.bug_reports_enabled().map_err(|err| err.to_string()))
    {
        Ok(enabled) => enabled,
        Err(err) => {
            tracing::warn!("bug-reports.enabled can't be read, so bug reports are off: {err}");
            false
        }
    }
}

/// Whether bug reports are on for the app at `app_root`: on for this
/// machine's user, and not turned off by the app. An app can only turn them
/// off; one saying `true` doesn't undo the user's `false`.
pub(crate) fn enabled_for_app(app_root: &std::path::Path) -> bool {
    enabled(None) && enabled(Some(app_root))
}

/// A report filed from this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Filing {
    pub id: String,
    pub kind: Kind,
    pub title: String,
    pub description: String,
    pub reproducer: String,
    /// The app it was filed about; empty for none.
    pub app_root: String,
    /// Its id on Encore Cloud, when it is linked; empty when not.
    pub app_id: String,
    pub client: String,
    /// The CLI that filed it.
    pub encore_version: String,
    pub filed_ms: u64,
    pub status: Status,
    pub status_detail: String,
    pub fixed_in_version: String,
    /// The pull requests working on it, in public repositories.
    pub pull_requests: Vec<PullRequest>,
    /// When this daemon saw the status change (or the report filed).
    pub status_changed_ms: u64,
    /// When the platform was last asked.
    pub checked_ms: Option<u64>,
    /// When the developer last saw it in the dashboard.
    pub seen_ms: Option<u64>,
    /// When an agent was last told of it.
    pub told_ms: Option<u64>,
}

impl Filing {
    /// Whether it changed since the developer last saw it in the dashboard.
    pub fn unseen(&self) -> bool {
        self.seen_ms
            .is_none_or(|seen| seen < self.status_changed_ms)
    }

    /// Whether it changed since an agent was last told of it.
    pub fn untold(&self) -> bool {
        self.told_ms
            .is_none_or(|told| told < self.status_changed_ms)
    }

    /// Whether the change is news worth telling: the fix is out, or it
    /// won't be fixed.
    pub fn newsworthy(&self) -> bool {
        self.status.is_settled()
    }

    /// Whether it is fixed in a release newer than this Encore: upgrading
    /// gets the fix. A version that can't be compared counts as newer.
    pub fn upgrade_needed(&self) -> bool {
        if self.status != Status::Released || self.fixed_in_version.is_empty() {
            return false;
        }
        let current = semver::Version::parse(crate::version::VERSION.as_str());
        let fixed = semver::Version::parse(self.fixed_in_version.trim_start_matches('v'));
        match (current, fixed) {
            (Ok(current), Ok(fixed)) => fixed > current,
            _ => true,
        }
    }

    /// One line saying where it stands, for an agent or a terminal.
    pub fn summary(&self) -> String {
        let status = match (self.status, self.fixed_in_version.as_str()) {
            (Status::Released, "") => "fixed; no upgrade needed".to_string(),
            (Status::Released, version) => format!("fixed in Encore {version}"),
            (Status::Fixed, _) => "fixed, in no release yet".to_string(),
            (Status::InProgress, _) => "being worked on".to_string(),
            (Status::Open, _) => "open".to_string(),
            (Status::Closed, _) => match self.status_detail.as_str() {
                "" => "closed".to_string(),
                detail => format!("closed ({detail})"),
            },
            (Status::Unknown, _) => "unknown".to_string(),
        };
        format!(
            "{} {} {:?}: {status}",
            self.kind.as_str(),
            self.id,
            self.title
        )
    }
}

/// The record of the reports filed from this machine.
pub(crate) struct BugReports {
    store: Arc<DaemonStore>,
    /// Held while asking the platform, so that two refreshes — the hourly
    /// poll, a listing — don't ask at once, and an older answer can't land
    /// after a newer one. The second finds the reports checked, and asks
    /// about none of them again.
    refreshing: tokio::sync::Mutex<()>,
}

impl BugReports {
    pub(crate) fn new(store: Arc<DaemonStore>) -> Self {
        Self {
            store,
            refreshing: tokio::sync::Mutex::new(()),
        }
    }

    /// Notes that `report` was filed about the app at `app_root` (empty for
    /// none) by the CLI of `encore_version`, and the platform took it as
    /// `filed`.
    pub(crate) fn record(
        &self,
        filed: &Filed,
        report: &Report,
        app_root: &str,
        encore_version: &str,
    ) -> Result<(), StoreError> {
        let now = now_ms() as i64;
        self.store.query(|conn| {
            conn.execute(
                "INSERT INTO bug_report \
                 (id, kind, title, description, reproducer, app_root, app_id, client, \
                  encore_version, filed_at, status, status_changed_at, checked_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?10, ?10) \
                 ON CONFLICT (id) DO NOTHING",
                rusqlite::params![
                    filed.id,
                    filed.kind.as_str(),
                    report.title,
                    report.description,
                    report.reproducer,
                    app_root,
                    report.app_id,
                    report.client,
                    encore_version,
                    now,
                    filed.status.as_str(),
                ],
            )?;
            Ok(())
        })
    }

    /// Every report, the newest first.
    pub(crate) fn list(&self) -> Result<Vec<Filing>, StoreError> {
        self.store.query(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM bug_report ORDER BY filed_at DESC, id"
            ))?;
            let rows = stmt
                .query_map([], filing_of)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// The ids of the reports still followed (not settled, not too old) that
    /// the platform was last asked about before `checked_before`.
    fn due(&self, checked_before: u64) -> Result<Vec<String>, StoreError> {
        let followed_after = now_ms().saturating_sub(FOLLOW_FOR.as_millis() as u64);
        self.store.query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id FROM bug_report \
                 WHERE status NOT IN ('released', 'closed') \
                   AND filed_at > ?1 AND (checked_at IS NULL OR checked_at < ?2) \
                 ORDER BY checked_at",
            )?;
            let ids = stmt
                .query_map(
                    rusqlite::params![followed_after as i64, checked_before as i64],
                    |row| row.get(0),
                )?
                .collect::<rusqlite::Result<Vec<String>>>()?;
            Ok(ids)
        })
    }

    /// Notes what the platform said of the reports `asked` about: the ones
    /// in `statuses` as they are now, and all of them as checked. Returns how
    /// many changed.
    pub(crate) fn apply(
        &self,
        asked: &[String],
        statuses: &[ReportStatus],
    ) -> Result<usize, StoreError> {
        let now = now_ms() as i64;
        self.store.transaction(|tx| {
            let mut changed = 0;
            for status in statuses {
                let pull_requests =
                    serde_json::to_string(&status.pull_requests).unwrap_or_else(|_| "[]".into());
                changed += tx.execute(
                    "UPDATE bug_report \
                     SET status = ?2, status_detail = ?3, fixed_in_version = ?4, \
                         pull_requests = ?5, \
                         status_changed_at = MAX(?6, status_changed_at + 1) \
                     WHERE id = ?1 AND (status != ?2 OR fixed_in_version != ?4)",
                    rusqlite::params![
                        status.id,
                        status.status.as_str(),
                        status.status_detail,
                        status.fixed_in_version,
                        pull_requests,
                        now
                    ],
                )?;
                // What changes nothing worth telling — the tracker's name for
                // the state, a pull request linked — is kept too, quietly.
                tx.execute(
                    "UPDATE bug_report SET status_detail = ?2, pull_requests = ?3 WHERE id = ?1",
                    rusqlite::params![status.id, status.status_detail, pull_requests],
                )?;
            }
            for id in asked {
                tx.execute(
                    "UPDATE bug_report SET checked_at = ?2 WHERE id = ?1",
                    rusqlite::params![id, now],
                )?;
            }
            Ok(changed)
        })
    }

    /// Asks the platform about the reports followed that it was last asked
    /// about more than `max_age` ago. Returns how many changed.
    pub(crate) async fn refresh(
        &self,
        client: &PlatformClient,
        max_age: Duration,
    ) -> Result<usize, String> {
        let _refreshing = self.refreshing.lock().await;
        let checked_before = now_ms().saturating_sub(max_age.as_millis() as u64);
        let due = self.due(checked_before).map_err(|err| err.to_string())?;
        let mut changed = 0;
        for ids in due.chunks(bug_reports::MAX_STATUSES) {
            let statuses = bug_reports::statuses(client, ids)
                .await
                .map_err(|err| format!("ask the Encore Platform about the bug reports: {err}"))?;
            changed += self.apply(ids, &statuses).map_err(|err| err.to_string())?;
        }
        Ok(changed)
    }

    /// [`refresh`](Self::refresh) through the CLI's platform client, logging
    /// rather than returning a failure: for a listing, which shows what is
    /// known either way.
    pub(crate) async fn refresh_quietly(&self, max_age: Duration) {
        // Turned off, Encore Cloud isn't asked about earlier reports either.
        if !enabled(None) {
            return;
        }
        let client = match crate::session::client::<encore_platform::PlatformError>() {
            Ok(client) => client,
            Err(err) => {
                tracing::debug!(error = %err, "no platform client; bug reports not refreshed");
                return;
            }
        };
        if let Err(err) = self.refresh(&client, max_age).await {
            tracing::debug!(error = %err, "bug reports not refreshed");
        }
    }

    /// Notes that the developer saw the reports `ids` (every report when
    /// empty) in the dashboard as they were at `as_of` (Unix ms): what
    /// changed after it is still unseen.
    pub(crate) fn mark_seen(&self, ids: &[String], as_of: u64) -> Result<(), StoreError> {
        self.store.transaction(|tx| {
            if ids.is_empty() {
                tx.execute(
                    "UPDATE bug_report SET seen_at = MAX(COALESCE(seen_at, 0), ?1)",
                    rusqlite::params![as_of as i64],
                )?;
            }
            for id in ids {
                tx.execute(
                    "UPDATE bug_report SET seen_at = MAX(COALESCE(seen_at, 0), ?2) WHERE id = ?1",
                    rusqlite::params![id, as_of as i64],
                )?;
            }
            Ok(())
        })
    }

    /// Forgets the reports `ids`: they are no longer listed or followed, and
    /// no one is told of them. Returns how many there were.
    pub(crate) fn discard(&self, ids: &[String]) -> Result<usize, StoreError> {
        self.store.transaction(|tx| {
            let mut discarded = 0;
            for id in ids {
                discarded += tx.execute(
                    "DELETE FROM bug_report WHERE id = ?1",
                    rusqlite::params![id],
                )?;
            }
            Ok(discarded)
        })
    }

    /// Notes that an agent was told of `reports` as they are here: a change
    /// since is still untold.
    pub(crate) fn mark_told(&self, reports: &[Filing]) -> Result<(), StoreError> {
        self.store.transaction(|tx| {
            for r in reports {
                mark_told(tx, r)?;
            }
            Ok(())
        })
    }

    /// The reports `about` accepts that were fixed or closed since an agent
    /// was last told, noted as told in the same transaction: two callers
    /// can't both take one, nor can a change in between be noted without
    /// being taken.
    pub(crate) fn take_news(
        &self,
        about: impl Fn(&Filing) -> bool,
    ) -> Result<Vec<Filing>, StoreError> {
        self.store.transaction(|tx| {
            let mut stmt = tx.prepare(&format!(
                "SELECT {COLUMNS} FROM bug_report \
                 WHERE status IN ('released', 'closed') \
                   AND (told_at IS NULL OR told_at < status_changed_at) \
                 ORDER BY filed_at DESC, id"
            ))?;
            let news: Vec<Filing> = stmt
                .query_map([], filing_of)?
                .collect::<rusqlite::Result<Vec<_>>>()?
                .into_iter()
                .filter(|r| about(r))
                .collect();
            for r in &news {
                mark_told(tx, r)?;
            }
            Ok(news)
        })
    }
}

/// Notes `r` told as of its last change.
fn mark_told(tx: &rusqlite::Transaction<'_>, r: &Filing) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE bug_report SET told_at = MAX(COALESCE(told_at, 0), ?2) WHERE id = ?1",
        rusqlite::params![r.id, r.status_changed_ms as i64],
    )?;
    Ok(())
}

/// Asks the platform about the reports that aren't settled every
/// [`POLL_INTERVAL`], until `shutdown`.
pub(crate) async fn poll(reports: Arc<BugReports>, shutdown: CancellationToken) {
    // Not at once: the daemon has better things to do as it starts.
    let mut next = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(next) => {}
            _ = shutdown.cancelled() => return,
        }
        reports.refresh_quietly(POLL_INTERVAL / 2).await;
        next = tokio::time::Instant::now() + POLL_INTERVAL;
    }
}

const COLUMNS: &str = "id, kind, title, description, reproducer, app_root, app_id, client, \
    encore_version, filed_at, status, status_detail, fixed_in_version, pull_requests, \
    status_changed_at, checked_at, seen_at, told_at";

fn filing_of(row: &rusqlite::Row<'_>) -> rusqlite::Result<Filing> {
    let ms = |i: usize| -> rusqlite::Result<Option<u64>> {
        Ok(row.get::<_, Option<i64>>(i)?.map(|v| v as u64))
    };
    Ok(Filing {
        id: row.get(0)?,
        kind: match row.get::<_, String>(1)?.as_str() {
            "friction" => Kind::Friction,
            _ => Kind::Bug,
        },
        title: row.get(2)?,
        description: row.get(3)?,
        reproducer: row.get(4)?,
        app_root: row.get(5)?,
        app_id: row.get(6)?,
        client: row.get(7)?,
        encore_version: row.get(8)?,
        filed_ms: row.get::<_, i64>(9)? as u64,
        status: Status::parse(&row.get::<_, String>(10)?),
        status_detail: row.get(11)?,
        fixed_in_version: row.get(12)?,
        pull_requests: serde_json::from_str(&row.get::<_, String>(13)?).unwrap_or_default(),
        status_changed_ms: row.get::<_, i64>(14)? as u64,
        checked_ms: ms(15)?,
        seen_ms: ms(16)?,
        told_ms: ms(17)?,
    })
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn reports() -> BugReports {
        BugReports::new(Arc::new(DaemonStore::in_memory().await.unwrap()))
    }

    fn filed(id: &str) -> Filed {
        serde_json::from_value(serde_json::json!({
            "id": id, "kind": "bug", "status": "open", "authenticated": false
        }))
        .unwrap()
    }

    fn report() -> Report {
        Report {
            title: "t".into(),
            description: "d".into(),
            reproducer: "r".into(),
            app_id: "my-app".into(),
            client: "claude-code 2.1".into(),
            ..Report::default()
        }
    }

    fn status(id: &str, status: &str, version: &str) -> ReportStatus {
        serde_json::from_value(serde_json::json!({
            "id": id, "kind": "bug", "title": "t", "status": status,
            "status_detail": "Done", "fixed_in_version": version,
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn each_change_is_later_than_the_last() {
        let reports = reports().await;
        reports
            .record(&filed("bug_1"), &report(), "", "2.0.0")
            .unwrap();
        let ids = ["bug_1".to_string()];
        // Applied back to back, likely within one millisecond: each change
        // still gets a later time, so one told of before isn't the next.
        let mut last = reports.list().unwrap()[0].status_changed_ms;
        for (status, version) in [("fixed", ""), ("released", "v2.0.1"), ("closed", "")] {
            reports
                .apply(&ids, &[self::status("bug_1", status, version)])
                .unwrap();
            let now = reports.list().unwrap()[0].status_changed_ms;
            assert!(now > last, "{status}: {now} after {last}");
            last = now;
        }
    }

    #[tokio::test]
    async fn records_and_follows_a_report() {
        let reports = reports().await;
        reports
            .record(&filed("bug_1"), &report(), "/apps/shop", "2.0.0")
            .unwrap();
        reports
            .record(&filed("bug_2"), &report(), "", "2.0.0")
            .unwrap();

        let listed = reports.list().unwrap();
        assert_eq!(listed.len(), 2);
        let one = listed.iter().find(|r| r.id == "bug_1").unwrap();
        assert_eq!(one.app_root, "/apps/shop");
        assert_eq!(one.reproducer, "r");
        assert_eq!(one.status, Status::Open);
        assert!(one.unseen() && one.untold());
        assert!(!one.newsworthy());

        // Just filed, it counts as checked.
        assert!(reports.due(now_ms() - 1000).unwrap().is_empty());
        let mut due = reports.due(now_ms() + 1).unwrap();
        due.sort();
        assert_eq!(due, ["bug_1", "bug_2"]);

        reports.mark_seen(&[], now_ms()).unwrap();
        let before = reports.list().unwrap();
        reports.mark_told(&before).unwrap();
        // The platform knows only one of them, which is now released.
        std::thread::sleep(Duration::from_millis(2));
        let changed = reports
            .apply(&due, &[status("bug_1", "released", "v2.0.1")])
            .unwrap();
        assert_eq!(changed, 1);
        let listed = reports.list().unwrap();
        let one = listed.iter().find(|r| r.id == "bug_1").unwrap();
        assert_eq!(one.status, Status::Released);
        assert_eq!(one.fixed_in_version, "v2.0.1");
        assert!(one.unseen() && one.untold() && one.newsworthy());
        assert_eq!(one.summary(), "bug bug_1 \"t\": fixed in Encore v2.0.1");
        let two = listed.iter().find(|r| r.id == "bug_2").unwrap();
        assert!(!two.unseen());

        // Released, it is no longer followed; the other one is, once due.
        assert_eq!(reports.due(now_ms() + 1).unwrap(), ["bug_2"]);

        // The same status again is no change.
        assert_eq!(
            reports
                .apply(&due, &[status("bug_1", "released", "v2.0.1")])
                .unwrap(),
            0
        );
        // Told as it was before the change: the change is still news.
        let listed = reports.list().unwrap();
        assert!(listed.iter().find(|r| r.id == "bug_1").unwrap().untold());
        let taken = reports.take_news(|_| true).unwrap();
        assert_eq!(taken.len(), 1);
        // Taken once.
        assert!(reports.take_news(|_| true).unwrap().is_empty());
        let listed = reports.list().unwrap();
        assert!(!listed.iter().find(|r| r.id == "bug_1").unwrap().untold());

        // Seen as of a listing before the change: still unseen.
        let as_of = listed[0].status_changed_ms.min(listed[1].status_changed_ms) - 1;
        reports.mark_seen(&["bug_1".to_string()], as_of).unwrap();
        assert!(
            reports
                .list()
                .unwrap()
                .iter()
                .find(|r| r.id == "bug_1")
                .unwrap()
                .unseen()
        );
        reports.mark_seen(&["bug_1".to_string()], now_ms()).unwrap();
        assert!(
            !reports
                .list()
                .unwrap()
                .iter()
                .find(|r| r.id == "bug_1")
                .unwrap()
                .unseen()
        );
    }
}
