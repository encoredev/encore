//! Pictures of a running frontend's page, for `Workspaces.Screenshot`.
//!
//! They are taken with a browser run headless with a throwaway profile: the
//! `browser/chromium` component when it is installed, else one already on the
//! machine, a Chromium-based one (Chrome, Chromium, Edge, Brave) or Firefox,
//! whichever is found first in that order. Nothing is downloaded for a
//! picture: a machine with none of them gets none, and is told to install the
//! component ([`NO_BROWSER`]). `ENCORE_SCREENSHOT_BROWSER` names a browser
//! executable to use instead.
//!
//! The browser is given only URLs the daemon made itself, from a frontend's
//! own address: never one a client sent.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use tokio::io::AsyncReadExt as _;
use tokio::sync::{OnceCell, Semaphore};

/// Names a browser executable to use rather than looking for one. A name
/// containing "firefox" is run as Firefox, anything else as Chromium.
pub const BROWSER_ENV: &str = "ENCORE_SCREENSHOT_BROWSER";

/// How long a browser has to load the page and write its picture. A dev
/// server compiles a page on its first request, which can take a while.
const TIMEOUT: Duration = Duration::from_secs(30);

/// How much of the page's own time (timers, fetches) a Chromium browser lets
/// pass after the load event before taking the picture, so that a page that
/// renders from data it fetches is shown with it. Virtual time: an idle page
/// is taken at once.
const SETTLE_MS: u32 = 2000;

/// How many pictures are taken at once. Each is a browser process tree.
const CONCURRENT: usize = 2;

/// How long a picture is kept for a later request that would accept it.
const KEEP: Duration = Duration::from_secs(10 * 60);

/// A browser window's size, in CSS pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

impl Size {
    const DEFAULT: Size = Size {
        width: 1280,
        height: 800,
    };
    const MAX: Size = Size {
        width: 3840,
        height: 2160,
    };

    /// The size asked for: either side 0 takes the default, and each is
    /// held to the largest allowed.
    pub fn asked(width: u32, height: u32) -> Size {
        if width == 0 || height == 0 {
            return Size::DEFAULT;
        }
        Size {
            width: width.min(Size::MAX.width),
            height: height.min(Size::MAX.height),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Chromium,
    Firefox,
}

/// A browser found on the machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Browser {
    /// What it is called ("Google Chrome").
    pub name: String,
    pub path: PathBuf,
    kind: Kind,
}

/// A browser this looks for: what it is called, and where it is installed on
/// each system.
struct Known {
    name: &'static str,
    kind: Kind,
    /// Its executable inside the app bundle, under `/Applications` or
    /// `~/Applications`.
    mac_app: &'static str,
    /// Its executable under `Program Files` or the user's local app data.
    windows: &'static str,
    /// The commands it is installed as on `PATH`.
    commands: &'static [&'static str],
}

/// The browsers looked for, in the order they are preferred: the Chromium
/// ones first, since they start faster and let the page's timers settle.
const KNOWN: &[Known] = &[
    Known {
        name: "Google Chrome",
        kind: Kind::Chromium,
        mac_app: "Google Chrome.app/Contents/MacOS/Google Chrome",
        windows: r"Google\Chrome\Application\chrome.exe",
        commands: &["google-chrome", "google-chrome-stable", "chrome"],
    },
    Known {
        name: "Chromium",
        kind: Kind::Chromium,
        mac_app: "Chromium.app/Contents/MacOS/Chromium",
        windows: r"Chromium\Application\chrome.exe",
        commands: &["chromium", "chromium-browser"],
    },
    Known {
        name: "Microsoft Edge",
        kind: Kind::Chromium,
        mac_app: "Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        windows: r"Microsoft\Edge\Application\msedge.exe",
        commands: &["microsoft-edge", "microsoft-edge-stable", "msedge"],
    },
    Known {
        name: "Brave",
        kind: Kind::Chromium,
        mac_app: "Brave Browser.app/Contents/MacOS/Brave Browser",
        windows: r"BraveSoftware\Brave-Browser\Application\brave.exe",
        commands: &["brave-browser", "brave"],
    },
    Known {
        name: "Firefox",
        kind: Kind::Firefox,
        mac_app: "Firefox.app/Contents/MacOS/firefox",
        windows: r"Mozilla Firefox\firefox.exe",
        commands: &["firefox"],
    },
];

/// Why a machine gets no picture, and what to do about it.
pub const NO_BROWSER: &str = "no browser was found to take a picture with: install one with \
     `encore component add browser/chromium`";

/// The browser to take pictures with: the one [`BROWSER_ENV`] names, the
/// `browser/chromium` component if it is installed, or the first of the known
/// ones installed. Installs nothing: a picture is not worth a 100 MB download
/// nobody asked for.
pub fn find() -> Option<Browser> {
    if let Some(path) = std::env::var_os(BROWSER_ENV).filter(|p| !p.is_empty()) {
        return Some(named(PathBuf::from(path)));
    }
    component().or_else(|| find_in(&install_dirs(), |cmd| which::which(cmd).ok()))
}

/// The `browser/chromium` component, if it is installed.
fn component() -> Option<Browser> {
    let manifest = encore_lib::components::Manifest::current();
    let entry = manifest.get("browser/chromium")?;
    let platform = encore_lib::components::Platform::host();
    let dir = encore_lib::components::locate(entry, platform)?.dir;
    let path = crate::components::cli::executable_in(entry, &dir, platform)?;
    path.is_file().then(|| Browser {
        name: format!("Chromium {}", entry.version),
        path,
        kind: Kind::Chromium,
    })
}

/// The browser at `path`, told apart by its name.
fn named(path: PathBuf) -> Browser {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let kind = if stem.to_lowercase().contains("firefox") {
        Kind::Firefox
    } else {
        Kind::Chromium
    };
    Browser {
        name: stem,
        path,
        kind,
    }
}

/// The directories browsers are installed under on this system, each with
/// whether it holds macOS app bundles.
fn install_dirs() -> Vec<(PathBuf, bool)> {
    let mut dirs = Vec::new();
    if cfg!(target_os = "macos") {
        dirs.push((PathBuf::from("/Applications"), true));
        // The user's own applications, not Encore's: `ENCORE_HOME` doesn't
        // move them.
        if let Some(home) = dirs::home_dir() {
            dirs.push((home.join("Applications"), true));
        }
    }
    if cfg!(windows) {
        for var in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
            if let Some(dir) = std::env::var_os(var).filter(|d| !d.is_empty()) {
                dirs.push((PathBuf::from(dir), false));
            }
        }
    }
    dirs
}

/// The first known browser installed under `dirs`, or else on `PATH` as
/// `which` finds commands.
fn find_in(dirs: &[(PathBuf, bool)], which: impl Fn(&str) -> Option<PathBuf>) -> Option<Browser> {
    KNOWN.iter().find_map(|known| {
        let installed = dirs.iter().find_map(|(dir, mac)| {
            let path = dir.join(if *mac { known.mac_app } else { known.windows });
            path.is_file().then_some(path)
        });
        let path = installed.or_else(|| known.commands.iter().find_map(|cmd| which(cmd)))?;
        Some(Browser {
            name: known.name.to_string(),
            path,
            kind: known.kind,
        })
    })
}

impl Browser {
    /// The arguments that have the browser write a picture of `url` to `out`,
    /// with its profile in `profile`, and exit.
    fn args(&self, url: &str, out: &Path, profile: &Path, size: Size) -> Vec<String> {
        let window = format!("{},{}", size.width, size.height);
        match self.kind {
            Kind::Chromium => vec![
                "--headless".into(),
                "--disable-gpu".into(),
                "--hide-scrollbars".into(),
                "--mute-audio".into(),
                "--no-first-run".into(),
                "--no-default-browser-check".into(),
                "--disable-extensions".into(),
                "--disable-sync".into(),
                // Keep out of the system keychain: a fresh profile otherwise
                // stores its encryption key there, which on macOS asks the
                // developer (and waits) when there is no login keychain.
                "--use-mock-keychain".into(),
                "--password-store=basic".into(),
                format!("--user-data-dir={}", profile.display()),
                format!("--window-size={window}"),
                format!("--virtual-time-budget={SETTLE_MS}"),
                format!("--screenshot={}", out.display()),
                url.into(),
            ],
            Kind::Firefox => vec![
                "--headless".into(),
                "--no-remote".into(),
                "--profile".into(),
                profile.display().to_string(),
                format!("--window-size={window}"),
                "--screenshot".into(),
                out.display().to_string(),
                url.into(),
            ],
        }
    }

    /// A picture of `url`, as a PNG, the size of the window.
    async fn capture(&self, url: &str, size: Size) -> Result<Bytes, ShotError> {
        let dir = tempfile::Builder::new()
            .prefix("encore-screenshot-")
            .tempdir()
            .map_err(|err| {
                ShotError::Failed(format!(
                    "failed to create temporary directory for screenshot: {err}"
                ))
            })?;
        let out = dir.path().join("page.png");
        let profile = dir.path().join("profile");
        std::fs::create_dir(&profile).map_err(|err| {
            ShotError::Failed(format!("failed to create browser profile directory: {err}"))
        })?;

        let mut child = tokio::process::Command::new(&self.path)
            .args(self.args(url, &out, &profile, size))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            // A browser that outlives its time is ended with the request.
            .kill_on_drop(true)
            .spawn()
            .map_err(|err| ShotError::Failed(format!("failed to start {}: {err}", self.name)))?;
        // Read beside the wait: a browser's helper processes can hold its
        // stderr open after it has exited, so its end isn't waited for.
        let stderr = child.stderr.take();
        let said = tokio::spawn(async move {
            let mut said = Vec::new();
            if let Some(mut stderr) = stderr {
                let _ = stderr.read_to_end(&mut said).await;
            }
            said
        });
        let exit = tokio::time::timeout(TIMEOUT, child.wait())
            .await
            .map_err(|_| ShotError::TimedOut(self.name.clone()))?;
        let said = match tokio::time::timeout(Duration::from_millis(500), said).await {
            Ok(Ok(said)) => said,
            _ => Vec::new(),
        };

        match std::fs::read(&out) {
            Ok(png) if png.starts_with(PNG_SIGNATURE) => Ok(Bytes::from(png)),
            _ => {
                let exit = match exit {
                    Ok(status) => status.to_string(),
                    Err(err) => err.to_string(),
                };
                Err(ShotError::Failed(format!(
                    "{} did not produce a screenshot ({exit}){}",
                    self.name,
                    last_lines(&said)
                )))
            }
        }
    }
}

/// The last few lines a browser wrote to stderr, to say why it failed.
fn last_lines(said: &[u8]) -> String {
    let text = String::from_utf8_lossy(said);
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let tail = &lines[lines.len().saturating_sub(5)..];
    if tail.is_empty() {
        String::new()
    } else {
        format!(":\n{}", tail.join("\n"))
    }
}

/// A picture of a page.
#[derive(Clone, Debug)]
pub struct Shot {
    pub png: Bytes,
    /// The page it is of.
    pub url: String,
    pub browser: String,
    pub size: Size,
    /// When it was begun, in milliseconds since the Unix epoch.
    pub taken_at_unix_ms: u64,
}

#[derive(Clone, Debug, thiserror::Error)]
pub enum ShotError {
    #[error("{0}")]
    Failed(String),
    #[error("{0} timed out after {secs}s while loading the page", secs = TIMEOUT.as_secs())]
    TimedOut(String),
}

/// The page a picture is taken of: which frontend of which checkout it is,
/// and where a browser reaches it.
pub struct Page<'a> {
    pub app_root: &'a Path,
    /// The app's storage key and the checkout's workspace name, which with
    /// the frontend's name say whose latest picture it is.
    pub app_key: &'a str,
    pub workspace: &'a str,
    pub frontend: &'a str,
    pub url: &'a str,
}

/// What is kept beside a frontend's latest picture.
#[derive(serde::Serialize, serde::Deserialize)]
struct KeptInfo {
    url: String,
    browser: String,
    width: u32,
    height: u32,
    taken_at_unix_ms: u64,
}

/// One picture of a page, being taken or taken.
struct Slot {
    begun: Instant,
    begun_unix_ms: u64,
    shot: OnceCell<Result<Shot, ShotError>>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    app_root: PathBuf,
    url: String,
    size: Size,
}

/// The pictures being taken and lately taken, so that requests for the same
/// page share one browser run rather than each starting their own; and each
/// frontend's latest picture, kept on disk so that it can be shown while the
/// frontend is not running, and after the daemon restarts.
pub struct Shots {
    slots: Mutex<HashMap<Key, Arc<Slot>>>,
    permits: Semaphore,
    /// Where the latest pictures are kept. `None` when the machine has no
    /// cache directory: nothing is kept then.
    kept: Option<PathBuf>,
}

impl Default for Shots {
    fn default() -> Self {
        Self::new(encore_lib::paths::cache_dir().map(|dir| dir.join("screenshots")))
    }
}

impl Shots {
    /// Pictures kept under `kept`.
    pub fn new(kept: Option<PathBuf>) -> Self {
        Self {
            slots: Mutex::default(),
            permits: Semaphore::new(CONCURRENT),
            kept,
        }
    }

    /// A picture of `page`, taken with `browser`. One begun at most
    /// `max_age` ago is answered if there is one, whether it has been taken
    /// yet or not; a failed one is not. A new one is kept as the frontend's
    /// latest.
    pub async fn take(
        &self,
        browser: &Browser,
        page: &Page<'_>,
        size: Size,
        max_age: Duration,
    ) -> Result<Shot, ShotError> {
        let key = Key {
            app_root: page.app_root.to_path_buf(),
            url: page.url.to_string(),
            size,
        };
        let slot = {
            let mut slots = self.slots.lock().expect("screenshot slots poisoned");
            slots.retain(|_, slot| slot.begun.elapsed() < KEEP);
            let usable = slots.get(&key).filter(|slot| {
                slot.begun.elapsed() <= max_age && !matches!(slot.shot.get(), Some(Err(_)))
            });
            match usable {
                Some(slot) => slot.clone(),
                None => {
                    let slot = Arc::new(Slot {
                        begun: Instant::now(),
                        begun_unix_ms: unix_ms(SystemTime::now()),
                        shot: OnceCell::new(),
                    });
                    slots.insert(key, slot.clone());
                    slot
                }
            }
        };
        slot.shot
            .get_or_init(|| async {
                let _permit = self.permits.acquire().await;
                let png = browser.capture(page.url, size).await?;
                let shot = Shot {
                    png,
                    url: page.url.to_string(),
                    browser: browser.name.clone(),
                    size,
                    taken_at_unix_ms: slot.begun_unix_ms,
                };
                if let Err(err) = self.keep(page, &shot).await {
                    tracing::warn!(
                        ?err,
                        frontend = page.frontend,
                        "could not keep the screenshot"
                    );
                }
                Ok(shot)
            })
            .await
            .clone()
    }

    /// The latest picture kept of the frontend `frontend` of the checkout
    /// `workspace` of the app `app_key`, if one has been taken.
    pub async fn latest(&self, app_key: &str, workspace: &str, frontend: &str) -> Option<Shot> {
        let base = self.kept_base(app_key, workspace, frontend)?;
        let info = tokio::fs::read(with_suffix(&base, ".json")).await.ok()?;
        let info: KeptInfo = serde_json::from_slice(&info).ok()?;
        let png = tokio::fs::read(with_suffix(&base, ".png")).await.ok()?;
        if !png.starts_with(PNG_SIGNATURE) {
            return None;
        }
        Some(Shot {
            png: Bytes::from(png),
            url: info.url,
            browser: info.browser,
            size: Size {
                width: info.width,
                height: info.height,
            },
            taken_at_unix_ms: info.taken_at_unix_ms,
        })
    }

    /// Keeps `shot` as the latest picture of `page`'s frontend. Each file is
    /// written beside its place and moved there, so a reader never sees half
    /// of one.
    async fn keep(&self, page: &Page<'_>, shot: &Shot) -> std::io::Result<()> {
        let Some(base) = self.kept_base(page.app_key, page.workspace, page.frontend) else {
            return Ok(());
        };
        if let Some(dir) = base.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        let info = serde_json::to_vec(&KeptInfo {
            url: shot.url.clone(),
            browser: shot.browser.clone(),
            width: shot.size.width,
            height: shot.size.height,
            taken_at_unix_ms: shot.taken_at_unix_ms,
        })?;
        for (suffix, bytes) in [(".png", &shot.png[..]), (".json", &info[..])] {
            let path = with_suffix(&base, suffix);
            let partial = with_suffix(&base, &format!("{suffix}.partial"));
            tokio::fs::write(&partial, bytes).await?;
            tokio::fs::rename(&partial, &path).await?;
        }
        Ok(())
    }

    /// Where a frontend's latest picture is kept, less its suffix: each name
    /// a directory name of its own (see
    /// [`data_dir_name`](crate::daemon::run::namespace::data_dir_name)).
    fn kept_base(&self, app_key: &str, workspace: &str, frontend: &str) -> Option<PathBuf> {
        use crate::daemon::run::namespace::data_dir_name;
        Some(
            self.kept
                .as_ref()?
                .join(data_dir_name(app_key))
                .join(data_dir_name(workspace))
                .join(data_dir_name(frontend)),
        )
    }
}

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

fn with_suffix(base: &Path, suffix: &str) -> PathBuf {
    let mut path = base.as_os_str().to_owned();
    path.push(suffix);
    PathBuf::from(path)
}

fn unix_ms(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_size_of_zero_is_the_default_and_a_large_one_is_held_to_the_largest() {
        assert_eq!(Size::asked(0, 600), Size::DEFAULT);
        assert_eq!(Size::asked(800, 0), Size::DEFAULT);
        assert_eq!(
            Size::asked(800, 600),
            Size {
                width: 800,
                height: 600
            }
        );
        assert_eq!(Size::asked(10_000, 10_000), Size::MAX);
    }

    #[test]
    fn a_named_browser_is_firefox_by_its_name() {
        assert_eq!(
            named(PathBuf::from("/opt/firefox/firefox")).kind,
            Kind::Firefox
        );
        assert_eq!(
            named(PathBuf::from("/usr/bin/chromium")).kind,
            Kind::Chromium
        );
    }

    #[test]
    fn chrome_is_preferred_over_firefox_and_an_app_bundle_over_path() {
        let dir = tempfile::tempdir().unwrap();
        let apps = dir.path().to_path_buf();
        for exe in [
            "Firefox.app/Contents/MacOS/firefox",
            "Google Chrome.app/Contents/MacOS/Google Chrome",
        ] {
            let path = apps.join(exe);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "").unwrap();
        }
        let on_path = |cmd: &str| (cmd == "chromium").then(|| PathBuf::from("/usr/bin/chromium"));

        let found = find_in(&[(apps.clone(), true)], on_path).unwrap();
        assert_eq!(found.name, "Google Chrome");
        assert_eq!(
            found.path,
            apps.join("Google Chrome.app/Contents/MacOS/Google Chrome")
        );

        // Without the bundles, PATH is looked in.
        let found = find_in(&[], on_path).unwrap();
        assert_eq!(found.name, "Chromium");
        assert!(find_in(&[], |_| None).is_none());
    }

    #[test]
    fn each_kind_is_told_where_to_write_the_picture_and_its_window_size() {
        let out = Path::new("/tmp/x/page.png");
        let profile = Path::new("/tmp/x/profile");
        let size = Size::asked(800, 600);

        let chrome =
            named(PathBuf::from("chrome")).args("http://localhost:3000", out, profile, size);
        assert!(chrome.contains(&"--headless".to_string()));
        assert!(chrome.contains(&"--screenshot=/tmp/x/page.png".to_string()));
        assert!(chrome.contains(&"--user-data-dir=/tmp/x/profile".to_string()));
        assert!(chrome.contains(&"--window-size=800,600".to_string()));
        assert!(chrome.contains(&"--use-mock-keychain".to_string()));
        assert_eq!(chrome.last().unwrap(), "http://localhost:3000");

        let firefox =
            named(PathBuf::from("firefox")).args("http://localhost:3000", out, profile, size);
        let at = |arg: &str| firefox.iter().position(|a| a == arg).unwrap();
        assert_eq!(firefox[at("--screenshot") + 1], "/tmp/x/page.png");
        assert_eq!(firefox[at("--profile") + 1], "/tmp/x/profile");
        assert!(firefox.contains(&"--window-size=800,600".to_string()));
        assert_eq!(firefox.last().unwrap(), "http://localhost:3000");
    }

    /// A stand-in browser: a script that writes a PNG where it is told to and
    /// counts its runs.
    #[cfg(unix)]
    fn fake_browser(dir: &Path) -> (Browser, PathBuf) {
        use std::os::unix::fs::PermissionsExt as _;
        let runs = dir.join("runs");
        let script = dir.join("fake-chrome");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho run >> '{runs}'\nsleep 0.2\nfor a in \"$@\"; do case \"$a\" in --screenshot=*) printf '\\211PNG\\r\\n\\032\\nfake' > \"${{a#--screenshot=}}\";; esac; done\n",
                runs = runs.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        (named(script), runs)
    }

    #[cfg(unix)]
    fn runs(path: &Path) -> usize {
        std::fs::read_to_string(path)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn requests_at_once_share_a_picture_and_a_later_one_takes_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let (browser, runs_file) = fake_browser(dir.path());
        let shots = Shots::new(Some(dir.path().join("kept")));
        let size = Size::DEFAULT;
        let page = page("http://localhost:4100");
        let recent = Duration::from_secs(60);

        let (a, b) = tokio::join!(
            shots.take(&browser, &page, size, recent),
            shots.take(&browser, &page, size, recent),
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert!(a.png.starts_with(PNG_SIGNATURE));
        assert_eq!(a.taken_at_unix_ms, b.taken_at_unix_ms);
        assert_eq!(runs(&runs_file), 1);

        // Recent enough: the same picture.
        shots.take(&browser, &page, size, recent).await.unwrap();
        assert_eq!(runs(&runs_file), 1);

        // Asked for a new one: taken again.
        shots
            .take(&browser, &page, size, Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(runs(&runs_file), 2);
    }

    #[cfg(unix)]
    fn page(url: &str) -> Page<'_> {
        Page {
            app_root: Path::new("/app"),
            app_key: "shop",
            workspace: "default",
            frontend: "web",
            url,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_latest_picture_of_a_frontend_is_kept_for_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let (browser, _) = fake_browser(dir.path());
        let kept = dir.path().join("kept");
        let shots = Shots::new(Some(kept.clone()));
        assert!(shots.latest("shop", "default", "web").await.is_none());

        shots
            .take(
                &browser,
                &page("http://localhost:4100"),
                Size::DEFAULT,
                Duration::ZERO,
            )
            .await
            .unwrap();
        let taken = shots
            .take(
                &browser,
                &page("http://localhost:4200"),
                Size::asked(800, 600),
                Duration::ZERO,
            )
            .await
            .unwrap();

        // A daemon started afresh finds the newest.
        let latest = Shots::new(Some(kept))
            .latest("shop", "default", "web")
            .await
            .unwrap();
        assert_eq!(latest.url, "http://localhost:4200");
        assert_eq!(latest.size, Size::asked(800, 600));
        assert_eq!(latest.taken_at_unix_ms, taken.taken_at_unix_ms);
        assert_eq!(latest.png, taken.png);

        // Each checkout and frontend has its own.
        assert!(shots.latest("shop", "feature", "web").await.is_none());
        assert!(shots.latest("shop", "default", "admin").await.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn names_that_are_not_plain_are_kept_inside_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let kept = dir.path().join("kept");
        let shots = Shots::new(Some(kept.clone()));
        let base = shots.kept_base("../up", "a/b", "..").unwrap();
        assert!(base.starts_with(&kept));
        assert_eq!(base.components().count(), kept.components().count() + 3);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_browser_that_writes_nothing_fails_with_what_it_said() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("broken-chrome");
        std::fs::write(&script, "#!/bin/sh\necho 'no display' >&2\nexit 3\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = named(script)
            .capture("http://localhost:4100", Size::DEFAULT)
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("did not produce a screenshot"),
            "{message}"
        );
        assert!(message.contains("no display"), "{message}");
    }
}
