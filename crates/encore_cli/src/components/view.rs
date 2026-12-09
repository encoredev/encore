//! Showing component downloads in a terminal: one line per download in
//! progress, redrawn in place as it goes, and a line for each that finishes.
//! Without a terminal, a line when each starts and finishes, and none in
//! between.

use std::collections::BTreeMap;
use std::io::Write;

use console::style;
use encore_daemon_api as v3;
use v3::__buffa::oneof::component_event::Event as Ev;

use super::{Download, Event, human_size};

/// What a download is known by: its name, version and platform.
type Key = (String, String, String);

/// The downloads being shown, and how many lines of them are on screen.
pub struct DownloadsView<W: Write> {
    out: W,
    terminal: bool,
    active: BTreeMap<Key, v3::ComponentDownload>,
    /// The lines the downloads in progress take, last drawn.
    drawn: usize,
}

/// What became of the components a view was shown.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    pub installed: usize,
    pub failed: usize,
}

impl DownloadsView<std::io::Stderr> {
    /// A view on stderr, redrawn in place when stderr is a terminal.
    pub fn stderr() -> Self {
        use std::io::IsTerminal;
        let terminal = std::io::stderr().is_terminal();
        Self::new(std::io::stderr(), terminal)
    }
}

impl<W: Write> DownloadsView<W> {
    pub fn new(out: W, terminal: bool) -> Self {
        Self {
            out,
            terminal,
            active: BTreeMap::new(),
            drawn: 0,
        }
    }

    /// Shows `event`, and returns what it finished, if it finished anything.
    pub fn show(&mut self, event: &v3::ComponentEvent) -> Outcome {
        match &event.event {
            Some(Ev::Started(d)) => {
                if !self.terminal {
                    self.line(&format!(
                        "  ↓ downloading {} {} ({})",
                        d.name,
                        short_version(&d.version),
                        human_size(d.total)
                    ));
                }
                self.active.insert(key(d), (**d).clone());
                self.redraw();
                Outcome::default()
            }
            Some(Ev::Progress(d)) => {
                self.active.insert(key(d), (**d).clone());
                self.redraw();
                Outcome::default()
            }
            Some(Ev::Installed(i)) => {
                self.active
                    .remove(&(i.name.clone(), i.version.clone(), i.platform.clone()));
                let how = if i.already {
                    "already installed".to_string()
                } else {
                    format!("installed in {:.1}s", i.took_ms as f64 / 1000.0)
                };
                self.line(&format!(
                    "  {} {} {}  {}",
                    style("✓").green(),
                    i.name,
                    short_version(&i.version),
                    style(how).dim()
                ));
                Outcome {
                    installed: 1,
                    failed: 0,
                }
            }
            Some(Ev::Failed(f)) => {
                self.active
                    .remove(&(f.name.clone(), f.version.clone(), f.platform.clone()));
                self.line(&format!("  {} {}: {}", style("✗").red(), f.name, f.error));
                Outcome {
                    installed: 0,
                    failed: 1,
                }
            }
            None => Outcome::default(),
        }
    }

    /// Takes the downloads in progress off the screen, for output of the
    /// caller's own to follow.
    pub fn clear(&mut self) {
        self.erase();
        let _ = self.out.flush();
    }

    /// Prints `text` above the downloads in progress, which stay below it.
    fn line(&mut self, text: &str) {
        self.erase();
        let _ = writeln!(self.out, "{text}");
        self.draw();
    }

    fn redraw(&mut self) {
        if self.terminal {
            self.erase();
            self.draw();
        }
    }

    /// Moves up over the lines last drawn, clearing them.
    fn erase(&mut self) {
        if self.terminal {
            for _ in 0..self.drawn {
                let _ = write!(self.out, "\x1b[1A\r\x1b[2K");
            }
        }
        self.drawn = 0;
    }

    fn draw(&mut self) {
        if !self.terminal {
            return;
        }
        for d in self.active.values() {
            let pct = (d.done * 100).checked_div(d.total).unwrap_or(0);
            let _ = writeln!(
                self.out,
                "  ↓ {} {}  {} / {} ({pct}%)",
                d.name,
                short_version(&d.version),
                human_size(d.done),
                human_size(d.total)
            );
        }
        self.drawn = self.active.len();
        let _ = self.out.flush();
    }
}

/// A download as the API streams it.
pub fn download_of(d: &Download) -> v3::ComponentDownload {
    v3::ComponentDownload {
        name: d.name.clone(),
        version: d.version.clone(),
        platform: d.platform.to_string(),
        done: d.done,
        total: d.total,
        ..Default::default()
    }
}

/// An installer event as the API streams it.
pub fn event_of(event: &Event) -> v3::ComponentEvent {
    let event = match event {
        Event::Started(d) => Ev::Started(Box::new(download_of(d))),
        Event::Progress(d) => Ev::Progress(Box::new(download_of(d))),
        Event::Installed {
            download: d,
            dir,
            took,
        } => Ev::Installed(Box::new(v3::ComponentInstalled {
            name: d.name.clone(),
            version: d.version.clone(),
            platform: d.platform.to_string(),
            dir: dir.display().to_string(),
            already: false,
            took_ms: took.as_millis() as u64,
            ..Default::default()
        })),
        Event::Failed { download: d, error } => Ev::Failed(Box::new(v3::ComponentFailed {
            name: d.name.clone(),
            version: d.version.clone(),
            platform: d.platform.to_string(),
            error: error.clone(),
            ..Default::default()
        })),
    };
    v3::ComponentEvent {
        event: Some(event),
        ..Default::default()
    }
}

fn key(d: &v3::ComponentDownload) -> Key {
    (d.name.clone(), d.version.clone(), d.platform.clone())
}

/// A Postgres build's version with its commit shortened, as "19.1
/// (700e94a3)"; anything else as it is.
pub fn short_version(version: &str) -> String {
    match version.rsplit_once('-') {
        Some((pg, commit))
            if commit.len() == 12 && commit.chars().all(|c| c.is_ascii_hexdigit()) =>
        {
            format!("{pg} ({})", &commit[..8])
        }
        _ => version.to_string(),
    }
}

/// A line saying how a download stands, for output that can't be redrawn
/// (a run's feed, a build's log): "postgres 19beta4 (700e94a3): 12 MB of 26 MB".
pub fn progress_text(name: &str, version: &str, done: u64, total: u64) -> String {
    format!(
        "{name} {}: {} of {}",
        short_version(version),
        human_size(done),
        human_size(total)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn download(name: &str, done: u64) -> Box<v3::ComponentDownload> {
        Box::new(v3::ComponentDownload {
            name: name.into(),
            version: "1".into(),
            platform: "darwin-arm64".into(),
            done,
            total: 100 * 1024 * 1024,
            ..Default::default()
        })
    }

    fn event(e: Ev) -> v3::ComponentEvent {
        v3::ComponentEvent {
            event: Some(e),
            ..Default::default()
        }
    }

    fn installed(name: &str) -> Ev {
        Ev::Installed(Box::new(v3::ComponentInstalled {
            name: name.into(),
            version: "1".into(),
            platform: "darwin-arm64".into(),
            took_ms: 1500,
            ..Default::default()
        }))
    }

    #[test]
    fn a_terminal_gets_a_line_per_download_redrawn_in_place() {
        let mut out = Vec::new();
        {
            let mut view = DownloadsView::new(&mut out, true);
            view.show(&event(Ev::Started(download("runtime/go", 0))));
            view.show(&event(Ev::Started(download("runtime/ts", 0))));
            view.show(&event(Ev::Progress(download(
                "runtime/go",
                50 * 1024 * 1024,
            ))));
            let outcome = view.show(&event(installed("runtime/ts")));
            assert_eq!(outcome.installed, 1);
            view.clear();
        }
        let text = String::from_utf8(out).unwrap();
        // Two downloads drawn at once, each then redrawn over.
        assert!(
            text.contains("runtime/go 1  0 KB / 100 MB (0%)\n  ↓ runtime/ts"),
            "{text:?}"
        );
        assert!(
            text.contains("runtime/go 1  50 MB / 100 MB (50%)"),
            "{text:?}"
        );
        assert!(
            text.contains("\x1b[1A\r\x1b[2K\x1b[1A\r\x1b[2K"),
            "{text:?}"
        );
        assert!(text.contains("runtime/ts 1"), "{text:?}");
        assert!(text.contains("installed in 1.5s"), "{text:?}");
        // Cleared: what was left drawn is erased at the end.
        assert!(text.ends_with("\x1b[1A\r\x1b[2K"), "{text:?}");
    }

    #[test]
    fn without_a_terminal_only_starts_and_ends_are_printed() {
        let mut out = Vec::new();
        {
            let mut view = DownloadsView::new(&mut out, false);
            view.show(&event(Ev::Started(download("postgres", 0))));
            view.show(&event(Ev::Progress(download("postgres", 10))));
            view.show(&event(installed("postgres")));
        }
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains('\x1b'), "{text:?}");
        assert_eq!(text.lines().count(), 2, "{text:?}");
        assert!(
            text.starts_with("  ↓ downloading postgres 1 (100 MB)"),
            "{text:?}"
        );
    }

    #[test]
    fn a_postgres_build_shows_its_commit_short() {
        assert_eq!(short_version("19beta4-700e94a36600"), "19beta4 (700e94a3)");
        assert_eq!(short_version("v2.0.0-beta.8"), "v2.0.0-beta.8");
        assert_eq!(
            progress_text(
                "postgres",
                "19beta4-700e94a36600",
                12 * 1024 * 1024,
                26 * 1024 * 1024
            ),
            "postgres 19beta4 (700e94a3): 12 MB of 26 MB"
        );
    }
}
