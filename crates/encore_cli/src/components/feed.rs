//! Downloads said as lines, for output that can't be redrawn in place: a
//! run's feed, a build's log. A line when a download starts, one every
//! [`PROGRESS_EVERY`] while it goes on, and one when it ends.

use std::collections::HashMap;
use std::future::Future;
use std::time::{Duration, Instant};

use tokio::sync::broadcast::error::RecvError;

use super::view::{progress_text, short_version};
use super::{Download, Event, Installer, human_size};

/// How often a download that goes on says how far it got.
pub const PROGRESS_EVERY: Duration = Duration::from_secs(5);

/// A line to say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Line {
    /// How a download stands.
    Note(String),
    /// A download that failed.
    Error(String),
}

/// Follows the installer's downloads for as long as it lives.
pub struct Following(tokio::task::JoinHandle<()>);

impl Drop for Following {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Says every download `installer` makes from now on with `say`, until the
/// returned guard is dropped.
pub fn follow<F, Fut>(installer: &Installer, say: F) -> Following
where
    F: Fn(Line) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send,
{
    let mut events = installer.subscribe();
    Following(tokio::spawn(async move {
        let mut lines = Lines::default();
        loop {
            match events.recv().await {
                Ok(event) => {
                    if let Some(line) = lines.of(&event, Instant::now()) {
                        say(line).await;
                    }
                }
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => break,
            }
        }
    }))
}

/// What to say of each event: everything but progress, which is said at most
/// every [`PROGRESS_EVERY`] for each download.
#[derive(Default)]
struct Lines {
    last: HashMap<(String, String, String), Instant>,
}

impl Lines {
    fn of(&mut self, event: &Event, now: Instant) -> Option<Line> {
        let key = |d: &Download| (d.name.clone(), d.version.clone(), d.platform.to_string());
        match event {
            Event::Started(d) => {
                self.last.insert(key(d), now);
                Some(Line::Note(format!(
                    "downloading {} {} ({})",
                    d.name,
                    short_version(&d.version),
                    human_size(d.total)
                )))
            }
            Event::Progress(d) => {
                let last = self.last.entry(key(d)).or_insert(now);
                if now.duration_since(*last) < PROGRESS_EVERY {
                    return None;
                }
                *last = now;
                Some(Line::Note(format!(
                    "downloading {}",
                    progress_text(&d.name, &d.version, d.done, d.total)
                )))
            }
            Event::Installed { download, took, .. } => {
                self.last.remove(&key(download));
                Some(Line::Note(format!(
                    "installed {} {} in {:.1}s",
                    download.name,
                    short_version(&download.version),
                    took.as_secs_f64()
                )))
            }
            Event::Failed { download, error } => {
                self.last.remove(&key(download));
                Some(Line::Error(format!(
                    "could not install {}: {error}",
                    download.name
                )))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_lib::components::Platform;

    fn download(done: u64) -> Download {
        Download {
            name: "runtime/go".into(),
            version: "v2.0.0-beta.9".into(),
            platform: Platform::host(),
            done,
            total: 120 * 1024 * 1024,
        }
    }

    #[test]
    fn progress_is_said_at_most_every_few_seconds() {
        let mut lines = Lines::default();
        let t0 = Instant::now();
        let mb = 1024 * 1024;
        assert_eq!(
            lines.of(&Event::Started(download(0)), t0),
            Some(Line::Note(
                "downloading runtime/go v2.0.0-beta.9 (120 MB)".into()
            ))
        );
        assert_eq!(
            lines.of(
                &Event::Progress(download(10 * mb)),
                t0 + Duration::from_secs(1)
            ),
            None
        );
        assert_eq!(
            lines.of(
                &Event::Progress(download(60 * mb)),
                t0 + Duration::from_secs(5)
            ),
            Some(Line::Note(
                "downloading runtime/go v2.0.0-beta.9: 60 MB of 120 MB".into()
            ))
        );
        assert_eq!(
            lines.of(
                &Event::Progress(download(70 * mb)),
                t0 + Duration::from_secs(7)
            ),
            None
        );
        let installed = Event::Installed {
            download: download(120 * mb),
            dir: "/x".into(),
            took: Duration::from_millis(12_300),
        };
        assert_eq!(
            lines.of(&installed, t0 + Duration::from_secs(12)),
            Some(Line::Note(
                "installed runtime/go v2.0.0-beta.9 in 12.3s".into()
            ))
        );
        let failed = Event::Failed {
            download: download(0),
            error: "offline".into(),
        };
        assert_eq!(
            lines.of(&failed, t0),
            Some(Line::Error("could not install runtime/go: offline".into()))
        );
    }
}
