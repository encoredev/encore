//! What a [`smoketest!`](crate::smoketest) runs on: a copy of a fixture app,
//! a daemon of its own, and the `encore` command to run in it.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// The variable naming the `encore` to test.
pub const BIN_ENV: &str = "ENCORE_SMOKE_BIN";

/// The variables passed on from the environment the tests run in: what finds
/// and runs the toolchains the fixtures build with, and nothing else. A
/// credential the runner holds, a cloud's or a token, is not for the
/// fixtures, whose code the change under test controls; nor is an
/// `ENCORE_*` the developer set for their own use, which could change what
/// is tested.
///
/// `ENCORE_POSTGRES_ROOT` is the Postgres build the native driver runs: a
/// distribution bundles one, but `target/debug/encore` is pointed at one.
/// `ENCORE_COMPONENTS_URL` is where the components the distribution pins are
/// downloaded from: CI serves the build's own, which no release has published
/// yet.
const PASSED_ON: &[&str] = &[
    "ENCORE_POSTGRES_ROOT",
    "ENCORE_COMPONENTS_URL",
    // What Windows itself, and programs built for it, need to start, and where
    // the toolchains keep their caches there.
    "SystemRoot",
    "SystemDrive",
    "windir",
    "ComSpec",
    "PATHEXT",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
    "PATH",
    "USER",
    "LOGNAME",
    "SHELL",
    "TMPDIR",
    "LANG",
    // Reaching package registries from behind a proxy, or a private CA.
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    // Where the toolchains are, and how they fetch; see `toolchain_dirs`.
    "RUSTUP_TOOLCHAIN",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "GOROOT",
    "GOPATH",
    "GOCACHE",
    "GOMODCACHE",
    "GOPROXY",
    "GOPRIVATE",
    "GONOSUMDB",
    "GOFLAGS",
    "UV_CACHE_DIR",
    "UV_PYTHON_INSTALL_DIR",
    "DOCKER_CONFIG",
];

/// How long the daemon, or a Postgres cluster, has to start or stop.
const TIMEOUT: Duration = Duration::from_secs(60);

/// Numbers the tests of this process, whose directories are told apart by it.
static NEXT: AtomicUsize = AtomicUsize::new(0);

/// Sets up the test `name` on a copy of `fixture`, or returns `None`, saying
/// so, when [`BIN_ENV`] names no `encore` to test.
pub fn setup(name: &str, fixture: &str) -> Option<(App, TestCommand)> {
    setup_under(name, fixture, None)
}

/// [`setup`], with the test's directory, which holds the copy and the home
/// directory, named for `under` too, when given. `under` is a user's name as
/// it is in their home directory's path, such as `Jane Doé` in
/// `C:\Users\Jane Doé`, where Encore keeps its state and a developer their
/// apps: with what a path must be quoted for, and what it must be encoded for.
pub fn setup_under(name: &str, fixture: &str, under: Option<&str>) -> Option<(App, TestCommand)> {
    let Some(bin) = std::env::var_os(BIN_ENV).filter(|bin| !bin.is_empty()) else {
        eprintln!("skipping {name}: set {BIN_ENV} to the encore to test");
        return None;
    };
    let app = App::new(repo_root().join(bin), fixture, under);
    let cmd = app.command();
    Some((app, cmd))
}

/// A copy of a fixture app, with a daemon of its own.
///
/// Its directory holds the copy, at the fixture's path under `tests/`; the
/// home directory `encore` and its daemon run with (`home/`), where the daemon
/// keeps its socket, state and databases; and the daemon's logs.
pub struct App {
    bin: PathBuf,
    root: PathBuf,
    dir: PathBuf,
    env: BTreeMap<OsString, OsString>,
    daemon: Option<Child>,
    /// Held until the daemon has stopped, after [`Drop`] for `App` has run.
    _slot: BuildSlot,
}

impl App {
    fn new(bin: PathBuf, fixture: &str, under: Option<&str>) -> App {
        assert!(bin.is_file(), "{BIN_ENV}: there is no {}", bin.display());

        let mut name = format!(
            "{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        if let Some(under) = under {
            name.push(' ');
            name.push_str(under);
        }
        let root = scratch_dir().join(name);
        if root.exists() {
            fs::remove_dir_all(&root).unwrap();
        }
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        // Taken before the copy is made, so that the copy is newer than
        // whatever the slot's last holder built.
        let slot = BuildSlot::take();
        let dir = root.join(fixture);
        let packages = copy_fixture(&repo_root().join("tests").join(fixture), &dir);
        slot.configure(&root, &packages);

        let mut app = App {
            env: environment(&root, &home),
            bin,
            root,
            dir,
            daemon: None,
            _slot: slot,
        };
        app.start_daemon();
        app
    }

    /// The app's directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The `ENCORE_HOME` its `encore` and daemon run with.
    pub fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    /// Runs `program` with `args` in the app's directory `dir`, with the
    /// environment `encore` runs in, for a step a developer takes by hand,
    /// such as installing a frontend's packages. Fails the test if it fails.
    pub fn run(&self, program: &str, args: &[&str], dir: &str) {
        let output = Command::new(program)
            .args(args)
            .current_dir(self.dir.join(dir))
            .env_clear()
            .envs(&self.env)
            .output()
            .unwrap_or_else(|e| panic!("{program}: {e}"));
        assert!(
            output.status.success(),
            "{program} {} in {dir} exited with {}:\n{}{}",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    /// Replaces `from` with `to` in the app's file `path`, as a developer
    /// editing it would. `from` must be in the file once.
    pub fn edit(&self, path: &str, from: &str, to: &str) {
        let file = self.dir.join(path);
        let content =
            fs::read_to_string(&file).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
        assert_eq!(
            content.matches(from).count(),
            1,
            "{} should hold {from:?} once",
            file.display()
        );
        fs::write(&file, content.replace(from, to)).unwrap();
    }

    /// An `encore` command, run in the app's directory.
    pub fn command(&self) -> TestCommand {
        let mut cmd = Command::new(&self.bin);
        cmd.current_dir(&self.dir).env_clear().envs(&self.env);
        TestCommand {
            cmd,
            stdin: None,
            dir: self.dir.clone(),
            root: self.root.clone(),
        }
    }

    /// Starts the app's daemon, and waits until it serves. Started here, and
    /// not by the first command as for a developer, so that it is this test's
    /// to stop.
    fn start_daemon(&mut self) {
        let log = self.root.join("daemon.out");
        let out = fs::File::create(&log).unwrap();
        let mut cmd = Command::new(&self.bin);
        cmd.args(["daemon", "--foreground"])
            .current_dir(&self.root)
            .env_clear()
            .envs(&self.env)
            // Use the CLI tests' port range. Another fixture can otherwise
            // claim a service's port between reservation and startup.
            .env("ENCORE_TEST_RESERVED_PORTS", "1")
            .stdin(Stdio::null())
            .stdout(out.try_clone().unwrap())
            .stderr(out);
        // In a group of its own, which is what Windows can interrupt: see `stop`.
        if cfg!(windows) {
            encore_os::process::new_process_group(&mut cmd);
        }
        let daemon = cmd.spawn().unwrap();
        let daemon = self.daemon.insert(daemon);

        let socket = daemon_socket(&self.root.join("home"));
        let deadline = Instant::now() + TIMEOUT;
        while !serves(&socket) {
            if let Some(status) = daemon.try_wait().unwrap() {
                panic!(
                    "the daemon exited ({status}) before it served:\n{}",
                    fs::read_to_string(&log).unwrap_or_default()
                );
            }
            assert!(
                Instant::now() < deadline,
                "the daemon didn't serve at {} within {}s; see {}",
                socket.display(),
                TIMEOUT.as_secs(),
                log.display()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        if let Some(daemon) = self.daemon.take() {
            stop(daemon);
        }
        // The daemon leaves the clusters it started running, as it does for a
        // developer, whose next daemon finds them up.
        stop_postgres(&self.root.join("home"));
        if std::thread::panicking() {
            remove_build_outputs(&self.root);
            eprintln!("kept the test's directory: {}", self.root.display());
        } else {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

/// An `encore` command of an [`App`].
pub struct TestCommand {
    cmd: Command,
    stdin: Option<Vec<u8>>,
    dir: PathBuf,
    root: PathBuf,
}

impl TestCommand {
    pub fn arg(&mut self, arg: impl AsRef<OsStr>) -> &mut TestCommand {
        self.cmd.arg(arg);
        self
    }

    pub fn args<I, A>(&mut self, args: I) -> &mut TestCommand
    where
        I: IntoIterator<Item = A>,
        A: AsRef<OsStr>,
    {
        self.cmd.args(args);
        self
    }

    /// Sets `key` in the command's environment only: the app's daemon, which
    /// started with the test's, doesn't have it.
    pub fn env(&mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> &mut TestCommand {
        self.cmd.env(key, value);
        self
    }

    /// Gives the command `input` on stdin.
    pub fn stdin(&mut self, input: impl Into<Vec<u8>>) -> &mut TestCommand {
        self.stdin = Some(input.into());
        self
    }

    /// Gives the command the app's file `name` on stdin.
    pub fn stdin_file(&mut self, name: impl AsRef<Path>) -> &mut TestCommand {
        let path = self.dir.join(name);
        let input = fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        self.stdin(input)
    }

    /// The command as a failure shows it: `encore` and its arguments. Not
    /// its environment, which holds the developer's, or CI's, credentials.
    fn display(&self) -> String {
        let args: Vec<_> = self.cmd.get_args().map(|a| a.to_string_lossy()).collect();
        format!("encore {}  (in {})", args.join(" "), self.dir.display())
    }

    /// Runs the command, however it exits.
    pub fn output(&mut self) -> Output {
        let mut child = self
            .cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let input = self.stdin.clone().unwrap_or_default();
        // Written beside the command rather than before it, which could block
        // on a full stdout pipe before it reads.
        let writer = std::thread::spawn(move || stdin.write_all(&input));
        let pid = child.id();
        let output = child.wait_with_output().unwrap();
        let _ = writer.join();
        fs::write(self.root.join(format!("{pid}.stdout.log")), &output.stdout).unwrap();
        fs::write(self.root.join(format!("{pid}.err")), &output.stderr).unwrap();
        output
    }

    /// Runs the command and returns its stdout, failing the test, with all it
    /// printed, if it exits with an error.
    pub fn stdout(&mut self) -> String {
        let output = self.output();
        if !output.status.success() {
            panic!(
                "\n\n==========\n{}\nexited with {}\n\nstdout:\n{}\n\nstderr:\n{}\n\nthe daemon's log: {}\n",
                self.display(),
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
                self.root.join("daemon.out").display(),
            );
        }
        String::from_utf8(output.stdout).unwrap()
    }

    /// Runs the command, expecting it to fail, and returns its stdout and
    /// stderr, failing the test if it succeeds.
    pub fn failure(&mut self) -> (String, String) {
        let output = self.output();
        if output.status.success() {
            panic!(
                "\n\n==========\n{}\nsucceeded, but should have failed\n\nstdout:\n{}\n",
                self.display(),
                String::from_utf8_lossy(&output.stdout),
            );
        }
        (
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    }

    /// Runs `encore check` with the spec at `spec`, relative to the
    /// repository's root, and returns its output, [normalized].
    ///
    /// [normalized]: crate::expect::normalize
    pub fn check(&mut self, spec: &str) -> String {
        let path = repo_root().join(spec);
        let spec = fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        // Long enough for a Rust app's first build.
        self.args(["check", "--timeout", "600"]).stdin(spec);
        crate::expect::normalize(&self.stdout())
    }

    /// Runs `encore test`, and summarizes the results it reports
    /// (`--report-dir`) a line for each service, whatever its language:
    ///
    /// ```text
    /// hello_world (go test): 2 tests, 0 failed, exit 0
    /// ```
    ///
    /// The runners' own output, which names a failing test and says why it
    /// failed, is printed for the test harness to show should the test fail.
    pub fn test_report(&mut self) -> String {
        let dir = self.root.join("test-report");
        self.args(["test", "--report-dir"]).arg(&dir);
        let output = self.output();
        println!(
            "{}\nstdout:\n{}\nstderr:\n{}",
            self.display(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let manifest = fs::read_to_string(dir.join("manifest.json")).unwrap_or_else(|e| {
            panic!(
                "{}: {e}\n\n{}\nexited with {}:\n{}",
                dir.display(),
                self.display(),
                output.status,
                String::from_utf8_lossy(&output.stderr)
            )
        });
        let manifest: serde_json::Value = serde_json::from_str(&manifest).unwrap();
        let suite = regex::Regex::new(r"<testsuite\s[^>]*").unwrap();
        let count = |attrs: &str, name: &str| -> u64 {
            regex::Regex::new(&format!(r#"\b{name}="(\d+)""#))
                .unwrap()
                .captures(attrs)
                .map_or(0, |c| c[1].parse().unwrap())
        };
        let mut summary = String::new();
        for svc in manifest["services"].as_array().unwrap() {
            let junit = svc["junit"]
                .as_str()
                .and_then(|path| fs::read_to_string(dir.join(path)).ok())
                .unwrap_or_default();
            let (mut tests, mut failed) = (0, 0);
            for attrs in suite.find_iter(&junit) {
                tests += count(attrs.as_str(), "tests");
                failed += count(attrs.as_str(), "failures") + count(attrs.as_str(), "errors");
            }
            summary.push_str(&format!(
                "{} ({}): {tests} tests, {failed} failed, exit {}\n",
                svc["name"].as_str().unwrap(),
                svc["runner"].as_str().unwrap_or("no runner"),
                svc["exit_code"]
            ));
        }
        summary
    }

    /// Starts the command, for one that runs until it is stopped, such as
    /// `encore run`. Its stderr goes to `<pid>.err` in the test's directory.
    pub fn spawn(&mut self) -> Running {
        // In a group of its own, as a terminal runs it, for `interrupt`.
        encore_os::process::new_process_group(&mut self.cmd);
        let mut child = self
            .cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = self.root.join(format!("{}.err", child.id()));
        let mut err = child.stderr.take().unwrap();
        let mut file = fs::File::create(&stderr).unwrap();
        std::thread::spawn(move || std::io::copy(&mut err, &mut file));

        // Read beside the test, so that it can wait for a line with a timeout.
        let (tx, lines) = mpsc::channel();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut stdout_log =
            fs::File::create(self.root.join(format!("{}.stdout.log", child.id()))).unwrap();
        std::thread::spawn(move || {
            for line in stdout.lines() {
                let Ok(line) = line else { break };
                let _ = writeln!(stdout_log, "{line}");
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Running {
            cmd: self.display(),
            child: Some(child),
            lines,
            seen: Vec::new(),
            stderr,
            daemon_log: self.root.join("daemon.out"),
        }
    }
}

/// A command a [`TestCommand`] started, which is killed, if it still runs,
/// when this is dropped.
pub struct Running {
    cmd: String,
    child: Option<Child>,
    lines: mpsc::Receiver<String>,
    seen: Vec<String>,
    stderr: PathBuf,
    daemon_log: PathBuf,
}

impl Running {
    /// Waits for the first line on stdout that `f` maps to `Some`, and returns
    /// what it did, failing the test if the command exits first or prints no
    /// such line within `timeout`.
    pub fn wait_for<T>(&mut self, timeout: Duration, mut f: impl FnMut(&str) -> Option<T>) -> T {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) => {
                    let found = f(&line);
                    self.seen.push(line);
                    if let Some(found) = found {
                        return found;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => self.fail(&format!(
                    "printed no such line within {}s",
                    timeout.as_secs()
                )),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let status = self.child.as_mut().unwrap().wait().unwrap();
                    self.fail(&format!("exited ({status}) before it printed such a line"))
                }
            }
        }
    }

    /// Interrupts the command, as Ctrl-C does, and returns how it exited and
    /// the rest of what it printed on stdout.
    pub fn interrupt(&mut self) -> (ExitStatus, Vec<String>) {
        let mut child = self.child.take().unwrap();
        if let Err(e) = encore_os::process::interrupt(&mut child) {
            self.fail(&format!("couldn't interrupt it: {e}"));
        }
        let deadline = Instant::now() + TIMEOUT;
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                self.fail(&format!(
                    "didn't exit within {}s of an interrupt",
                    TIMEOUT.as_secs()
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        // The reader stops at the end of stdout, which the exit closed.
        let rest = self.lines.iter().collect();
        (status, rest)
    }

    fn fail(&self, what: &str) -> ! {
        panic!(
            "\n\n==========\n{}\n{what}\n\nstdout so far:\n{}\n\nstderr: {}\nthe daemon's log: {}\n",
            self.cmd,
            self.seen.join("\n"),
            self.stderr.display(),
            self.daemon_log.display(),
        )
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Running {
    /// Waits for `encore run --json` to say where the app's gateway is (its
    /// only one), and returns its URL.
    pub fn gateway(&mut self) -> String {
        self.wait_for(TIMEOUT, |line| {
            let record: serde_json::Value = serde_json::from_str(line).ok()?;
            (record["ev"] == "gateway").then(|| record["url"].as_str().unwrap().to_string())
        })
    }

    /// Waits for `encore run --json` to finish reloading the services an edit
    /// affected, failing the test if any failed to rebuild.
    pub fn reloaded(&mut self) {
        let errors = self.wait_for(Duration::from_secs(600), |line| {
            let record: serde_json::Value = serde_json::from_str(line).ok()?;
            (record["ev"] == "reload.end").then(|| record["errors"].as_u64().unwrap())
        });
        assert_eq!(
            errors,
            0,
            "the reload failed; see {}",
            self.stderr.display()
        );
    }
}

/// Requests `url` until it answers `want`, compared as [`normalize`] has
/// them, so that JSON need not be formatted the same, and fails the test if
/// it hasn't within ten minutes: long enough for a Rust service's first
/// build, which a request waits for.
///
/// [`normalize`]: crate::expect::normalize
pub fn answers(url: &str, want: &str) {
    let want = crate::expect::normalize(want);
    let deadline = Instant::now() + Duration::from_secs(600);
    let mut got = String::new();
    while Instant::now() < deadline {
        let output = Command::new("curl").args(["-s", url]).output().unwrap();
        got = crate::expect::normalize(&String::from_utf8_lossy(&output.stdout));
        if got == want {
            return;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    panic!("{url} answers {got:?}, not {want:?}");
}

/// The body of a GET of `url`, failing the test if the request fails.
pub fn get(url: &str) -> String {
    let output = Command::new("curl").args(["-fsS", url]).output().unwrap();
    assert!(
        output.status.success(),
        "GET {url}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

/// The repository's root.
pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Where the tests' directories go. Short: the daemon's socket is in it, and
/// on macOS a Unix socket's path is at most 104 bytes, which a path under
/// `$TMPDIR` comes close to on its own.
fn scratch_dir() -> PathBuf {
    if cfg!(unix) {
        PathBuf::from("/tmp/encore-smoke")
    } else {
        std::env::temp_dir().join("encore-smoke")
    }
}

/// Removes what building the apps under `dir` left there, which a rebuild
/// makes again: a failed test's directory is kept to be read, and a Rust
/// app's `target` alone takes gigabytes, so a run with many failures would
/// fill the disk.
fn remove_build_outputs(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        // Not through a link: node_modules links to packages elsewhere.
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let path = entry.path();
        match entry.file_name().to_str() {
            Some("target" | "node_modules" | ".venv") => {
                let _ = fs::remove_dir_all(&path);
            }
            _ => remove_build_outputs(&path),
        }
    }
}

/// Copies the fixture at `from` to `to`: the files git has, or would, so not
/// what using it left behind, such as a `.venv` or `node_modules`. Each copy
/// is modified now, as a file a developer writes is, whatever the fixture's
/// was (which a copy on macOS keeps): see [`BuildSlot`]. Returns the names of
/// the Rust packages the fixture has.
fn copy_fixture(from: &Path, to: &Path) -> Vec<String> {
    let output = Command::new("git")
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .current_dir(from)
        .output()
        .unwrap_or_else(|e| panic!("git ls-files in {}: {e}", from.display()));
    assert!(
        output.status.success(),
        "git ls-files in {}: {}",
        from.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    let files = String::from_utf8(output.stdout).unwrap();
    let mut packages = Vec::new();
    for file in files.split('\0').filter(|f| !f.is_empty()) {
        let source = from.join(file);
        // Deleted, but not yet from the index.
        if !source.is_file() {
            continue;
        }
        let dest = to.join(file);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::copy(&source, &dest).unwrap();
        fs::File::options()
            .write(true)
            .open(&dest)
            .and_then(|f| f.set_modified(std::time::SystemTime::now()))
            .unwrap_or_else(|e| panic!("{}: {e}", dest.display()));
        match dest.file_name().and_then(|name| name.to_str()) {
            Some("go.mod") => anchor_replaces(&dest, source.parent().unwrap(), from),
            Some("Cargo.toml") => {
                packages.extend(package_name(&fs::read_to_string(&dest).unwrap()))
            }
            _ => {}
        }
    }
    packages
}

/// The name of the package a `Cargo.toml` holding `manifest` declares, if it
/// declares one (rather than only a workspace).
fn package_name(manifest: &str) -> Option<String> {
    let re = regex::Regex::new(r#"(?ms)^\[package\]\s*$.*?^name\s*=\s*"([^"]+)""#).unwrap();
    re.captures(manifest).map(|caps| caps[1].to_string())
}

/// Where a test's Rust packages are built in the build directory the tests
/// share (`CARGO_BUILD_BUILD_DIR`, see [`environment`]), apart from the
/// other tests' copies of them.
///
/// Cargo keys a workspace's own package in a build directory by its path
/// relative to the workspace's root, which every copy of a fixture has the
/// same, and takes what it built as fresh when the package's files are older
/// than that. So a test could be given the binary another test had built
/// from its copy, as edited: `basics::rs` answered "no such user" after
/// `run.rs`'s `reload_rs` had made it say so in its own.
///
/// Each test holds a slot, numbered, which no other test, of this process or
/// another, holds while it does: the lowest one free, whose lock file under
/// the scratch directory it keeps locked. Its packages are built with as many
/// codegen units as its number says (`[profile.dev.package.<name>]`, in a
/// `.cargo/config.toml` in the test's directory, which Cargo finds above the
/// app), which Cargo keys them by too: the copies of a fixture that run at
/// once are built apart, and the packages Encore's SDK depends on, which
/// that leaves alone, are built once for all. A slot is taken before the
/// fixture is copied, and given up once the daemon, and with it any build
/// of the test's, has stopped: its next holder's files are newer than any
/// build of the last holder's, and Cargo builds them again.
struct BuildSlot {
    number: usize,
    _lock: fs::File,
}

impl BuildSlot {
    /// Takes the lowest slot no test holds.
    fn take() -> BuildSlot {
        let dir = scratch_dir().join("build-slots");
        fs::create_dir_all(&dir).unwrap();
        for number in 0.. {
            let path = dir.join(number.to_string());
            let lock = fs::File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
                .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            match lock.try_lock() {
                Ok(()) => {
                    return BuildSlot {
                        number,
                        _lock: lock,
                    };
                }
                Err(fs::TryLockError::WouldBlock) => continue,
                Err(fs::TryLockError::Error(e)) => panic!("{}: {e}", path.display()),
            }
        }
        unreachable!("no slot is free")
    }

    /// Has Cargo build `packages`, a test's, in this slot, from Cargo's
    /// configuration in the test's directory `root`.
    fn configure(&self, root: &Path, packages: &[String]) {
        if packages.is_empty() {
            return;
        }
        let mut config = String::from(
            "# The smoke tests' build slot for this test's packages: see\n\
             # `BuildSlot` in tests/smoke/src/util.rs.\n",
        );
        for package in packages {
            config.push_str(&format!(
                "\n[profile.dev.package.\"{package}\"]\ncodegen-units = {}\n",
                1000 + self.number
            ));
        }
        fs::create_dir_all(root.join(".cargo")).unwrap();
        fs::write(root.join(".cargo").join("config.toml"), config).unwrap();
    }
}

/// Rewrites the `replace` directives of the copied `go.mod` at `copy` that
/// reach outside the fixture, relative to where it was (`dir`, in the
/// fixture `fixture`): they are made absolute.
///
/// Fixtures replace `sdk.encore.dev/v2` (and `framework.encore.dev/v2`) with the
/// checkout's SDK (`../../../sdk/go`), which is kept: the SDK tested is this
/// checkout's, which no module proxy has, from the first time the parser
/// lists the app's dependencies. Without it, that listing would download the
/// `v2.0.0` the fixtures require, as the templates do, before the `encore`
/// tested puts the app on its own SDK (see the CLI's `sdk_deps`), and say
/// that no proxy has it. A distribution that is no release then replaces it
/// with its own `runtime/go` component, built from the same sources. (Other
/// languages' fixtures need nothing: for an SDK path that does not exist, the
/// daemon provides its own.)
fn anchor_replaces(copy: &Path, dir: &Path, fixture: &Path) {
    let fixture = dunce::canonicalize(fixture).unwrap();
    let re = regex::Regex::new(r"=>\s*(\.\.?/\S+)").unwrap();
    let text = fs::read_to_string(copy).unwrap();
    let mut anchored = String::new();
    for line in text.split_inclusive('\n') {
        let target = re
            .captures(line)
            .and_then(|caps| Some((caps.get(0)?, dunce::canonicalize(dir.join(&caps[1])).ok()?)));
        match target {
            Some((arrow, target)) if !target.starts_with(&fixture) => {
                anchored.push_str(&line[..arrow.start()]);
                anchored.push_str(&format!("=> {}", target.display()));
                anchored.push_str(&line[arrow.end()..]);
            }
            _ => anchored.push_str(line),
        }
    }
    fs::write(copy, anchored.as_bytes()).unwrap();
}

/// The environment `encore` and its daemon run in: what [`PASSED_ON`] lets
/// through of the tests' own, with Encore's home, and the home directory, the
/// test's, so that the daemon's socket, state and databases are the test's.
fn environment(root: &Path, home: &Path) -> BTreeMap<OsString, OsString> {
    let mut env: BTreeMap<OsString, OsString> = std::env::vars_os()
        .filter(|(name, _)| {
            let name = name.to_string_lossy();
            // Windows doesn't tell a variable name's case apart.
            let passed = |p: &&str| *p == name || (cfg!(windows) && p.eq_ignore_ascii_case(&name));
            // `CARGO_TARGET_<triple>_*`: how the Rust apps are linked, such
            // as with a faster linker than the platform's.
            PASSED_ON.iter().any(passed)
                || name.starts_with("LC_")
                || name.starts_with("CARGO_TARGET_")
        })
        .collect();
    for (name, value) in toolchain_dirs() {
        env.entry(name.into()).or_insert(value);
    }
    // Encore's own state, on every OS: Windows ignores HOME for it.
    env.insert("ENCORE_HOME".into(), home.into());
    env.insert("HOME".into(), home.into());
    env.insert(
        "ENCORE_DAEMON_LOG_PATH".into(),
        root.join("daemon.log").into(),
    );
    // The dashboard's port is fixed, and the developer's daemon may have it.
    env.insert("ENCORE_DEVDASH_LISTEN_ADDR".into(), "127.0.0.1:0".into());
    env.insert("DISABLE_ENCORE_TELEMETRY".into(), "1".into());
    // The Rust apps build the same few hundred crates, Encore's SDK and what
    // it depends on: built once, into a build directory the tests share,
    // rather than by every test, all at once. Each app's binaries still go
    // to its own target directory, and its own packages are built apart from
    // other tests' copies of them (see `BuildSlot`).
    env.insert(
        "CARGO_BUILD_BUILD_DIR".into(),
        scratch_dir().join("cargo-build").into(),
    );
    // Nothing reads the apps' debug info, which takes much of their build
    // time and disk.
    env.insert("CARGO_PROFILE_DEV_DEBUG".into(), "0".into());
    env
}

/// Where the toolchains the apps build with keep their caches and installs,
/// which are in the developer's home: without them, each test would download
/// its packages, and Python, again.
fn toolchain_dirs() -> Vec<(&'static str, OsString)> {
    let mut dirs = Vec::new();
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    if let Some(home) = home.map(PathBuf::from) {
        dirs.push(("CARGO_HOME", home.join(".cargo").into()));
        dirs.push(("RUSTUP_HOME", home.join(".rustup").into()));
        dirs.push(("DOCKER_CONFIG", home.join(".docker").into()));
    }
    let tools: [(&str, &[&str], &str); 4] = [
        ("uv", &["cache", "dir"], "UV_CACHE_DIR"),
        ("uv", &["python", "dir"], "UV_PYTHON_INSTALL_DIR"),
        ("go", &["env", "GOPATH"], "GOPATH"),
        ("go", &["env", "GOCACHE"], "GOCACHE"),
    ];
    for (program, args, name) in tools {
        let Ok(output) = Command::new(program).args(args).output() else {
            continue;
        };
        let dir = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if output.status.success() && !dir.is_empty() {
            dirs.push((name, dir.into()));
        }
    }
    dirs
}

/// The daemon's socket, for a daemon whose `ENCORE_HOME` is `home`: moved
/// to `/tmp` when the path is too long for a socket, as the daemon does.
fn daemon_socket(home: &Path) -> PathBuf {
    encore_os::ipc::socket_path(home.join("cache").join("encore.sock"))
        .expect("make the daemon's socket directory")
}

/// Whether a daemon serves at `socket`, a Unix socket on Windows too.
fn serves(socket: &Path) -> bool {
    use socket2::{Domain, SockAddr, Socket, Type};

    let Ok(addr) = SockAddr::unix(socket) else {
        return false;
    };
    Socket::new(Domain::UNIX, Type::STREAM, None).is_ok_and(|s| s.connect(&addr).is_ok())
}

/// Stops the daemon as a developer does, so that it stops what it runs: as
/// `kill` does on Unix, and as Ctrl-Break does on Windows, which has no SIGTERM.
fn stop(mut daemon: Child) {
    #[cfg(unix)]
    signal(daemon.id(), "TERM");
    #[cfg(windows)]
    let _ = encore_os::process::interrupt(&mut daemon);
    let deadline = Instant::now() + TIMEOUT;
    while daemon.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            eprintln!(
                "the daemon didn't stop within {}s; killing it",
                TIMEOUT.as_secs()
            );
            let _ = daemon.kill();
            let _ = daemon.wait();
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Stops the Postgres clusters under `dir`: each data directory's
/// `postmaster.pid` names its server, which a fast shutdown stops. Windows
/// has no signal to send it, so there it is ended, with what it started.
fn stop_postgres(dir: &Path) {
    for pid_file in find(dir, "postmaster.pid") {
        let Some(pid) = fs::read_to_string(&pid_file)
            .ok()
            .and_then(|s| s.lines().next()?.trim().parse::<u32>().ok())
        else {
            continue;
        };
        #[cfg(unix)]
        {
            signal(pid, "INT");
            let deadline = Instant::now() + TIMEOUT;
            while pid_file.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        #[cfg(windows)]
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .output();
    }
}

/// The files named `name` under `dir`.
fn find(dir: &Path, name: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return found;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            found.extend(find(&entry.path(), name));
        } else if entry.file_name() == name {
            found.push(entry.path());
        }
    }
    found
}

/// Sends the signal `name` to the process `pid`.
#[cfg(unix)]
fn signal(pid: u32, name: &str) {
    let _ = Command::new("kill")
        .arg(format!("-{name}"))
        .arg(pid.to_string())
        .status();
}

#[cfg(test)]
mod tests {
    use super::{anchor_replaces, fs, package_name};

    #[test]
    fn go_fixture_replacements_use_go_compatible_paths() {
        let root = tempfile::tempdir().unwrap();
        let fixture = root.path().join("fixture");
        let sdk = root.path().join("sdk");
        fs::create_dir(&fixture).unwrap();
        fs::create_dir(&sdk).unwrap();
        let copied = root.path().join("go.mod");
        fs::write(&copied, "replace sdk.example/v2 => ../sdk\n").unwrap();

        anchor_replaces(&copied, &fixture, &fixture);

        let module = fs::read_to_string(copied).unwrap();
        let path = module
            .trim()
            .strip_prefix("replace sdk.example/v2 => ")
            .unwrap();
        assert!(
            !path.starts_with(r"\\?\"),
            "verbatim path in go.mod: {path}"
        );
        assert_eq!(
            fs::canonicalize(path).unwrap(),
            fs::canonicalize(sdk).unwrap()
        );
    }

    #[test]
    fn a_manifest_names_its_package_not_its_dependencies() {
        let manifest = r#"
[package]
name = "basics"
version = "0.1.0"

[dependencies]
encore-dev = { path = "../encore" }
"#;
        assert_eq!(package_name(manifest).as_deref(), Some("basics"));
        let workspace = "[workspace]\nmembers = [\"basics\"]\n";
        assert_eq!(package_name(workspace), None);
    }
}
