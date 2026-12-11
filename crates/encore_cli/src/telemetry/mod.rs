//! Product telemetry: which features are used, reported to Encore Cloud under
//! an anonymous id.
//!
//! Ported from the Go CLI and sharing its `telemetry.json`, so an install keeps
//! its id and its opt-out whichever binary it runs. See [`config`] for the
//! file, and `encore telemetry` ([`command`]) for turning it off.
//!
//! Two rules shape everything here:
//!
//! * **Telemetry never costs a command anything.** Every failure is logged at
//!   debug level and dropped. A client command never waits for the network:
//!   it keeps its events and, on its way out, hands them to a detached
//!   process of its own to send (see [`courier`]). The daemon, which keeps
//!   running, sends from a background thread.
//! * **The file is the truth.** It is read again for every event rather than
//!   held in memory, so `encore telemetry disable`, a logout's new id, or the
//!   Go CLI changing it take effect in a running daemon with nothing to notify.
//!
//! Short-lived commands deliver what they sent because [`flush`] runs on every
//! way out of the process: the end of `main`, [`crate::exit`], and
//! [`crate::report`]'s failure paths.

mod command;
mod config;
mod courier;

use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use encore_platform::telemetry::Message;
use encore_platform::{CredentialStore, PlatformClient, Secret};

pub(crate) use command::{TelemetryArgs, run};
use config::{Config, Empty, Overrides, Store};
pub(crate) use courier::run as run_courier;

/// Free-form event properties, as the platform takes them.
pub(crate) type Properties = serde_json::Map<String, serde_json::Value>;

/// How long one event may take to deliver, token refresh included.
const SEND_TIMEOUT: Duration = Duration::from_secs(5);

/// How long after an event is sent the process may wait for it to be
/// delivered, at [`send_sync`] or exit.
///
/// Measured from the event rather than from each wait, so a [`send_sync`] that
/// gave up and the flush at exit after it share one budget instead of each
/// spending their own. Long enough for a round trip to the platform, short
/// enough that nobody notices it on a command that was already finishing.
const FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

/// The most events waiting to be sent at once; more are dropped.
///
/// A command sends a handful, but the daemon sends one for each MCP tool call
/// and keeps running, and a platform that is slow to answer takes up to
/// [`SEND_TIMEOUT`] for each. Without a bound, a long outage would keep every
/// event in memory.
const MAX_PENDING: usize = 1000;

/// How long whether telemetry is on is taken as read, when asked on a
/// request's path, before it is read again in the background: a `telemetry
/// disable` takes effect about this long after.
const SNAPSHOT_TTL: Duration = Duration::from_secs(5);

/// How long sending stops after an event fails to send, doubling with each
/// failure in a row up to [`MAX_FAILURE_PAUSE`].
///
/// A platform that is down, or a network that drops what is sent to it, would
/// otherwise cost every event the full [`SEND_TIMEOUT`], and a lookup of the
/// platform's address that hangs outlives the timeout on a thread of its own:
/// the pause bounds how many such lookups a long outage leaves behind.
const FAILURE_PAUSE: Duration = Duration::from_secs(60);
const MAX_FAILURE_PAUSE: Duration = Duration::from_secs(60 * 60);

/// Reports `event` in the background.
pub(crate) fn send(event: &str, properties: Properties) {
    enqueue(Event::new(event, properties, false));
}

/// Reports `event` in the background, unless this install already has.
///
/// A failed send forgets the event again, so it is retried the next time.
pub(crate) fn send_once(event: &str, properties: Properties) {
    enqueue(Event::new(event, properties, true));
}

/// Reports `event` in the background, with `property` saying whether this
/// install has sent the once-event `earlier` (see [`send_once`]).
///
/// That is read as the event goes, with the rest of the file, so that the
/// caller never waits on the file system for it.
pub(crate) fn send_noting_sent(event: &str, properties: Properties, property: &str, earlier: &str) {
    let mut event = Event::new(event, properties, false);
    event.noting_sent = Some(NotingSent {
        property: property.to_owned(),
        earlier: earlier.to_owned(),
    });
    enqueue(event);
}

/// Reports `event` and sees it on its way at once, rather than at the
/// [`flush`] on the way out of the process.
///
/// For events that a process exit right after would otherwise lose, where the
/// caller cannot rely on reaching [`flush`]: before an exec, say.
pub(crate) fn send_sync(event: &str, properties: Properties) {
    enqueue(Event::new(event, properties, false));
    flush();
}

/// Whether this install had sent the once-event `event` (see [`send_once`])
/// when this client command started, as [`startup`] read it.
///
/// Touches nothing: false in the daemon, which does not run [`startup`].
pub(crate) fn sent(event: &str) -> bool {
    STARTED
        .get()
        .is_some_and(|started| started.sent.contains(event))
}

/// Whether events are sent: telemetry is on and there is somewhere to keep
/// its state.
///
/// For a caller that would otherwise do work only an event needs, such as
/// asking an agent for what an event reports. Safe to call on a request's
/// path: it never touches the file system (see [`Client::enabled`]).
pub(crate) fn enabled() -> bool {
    global().is_some_and(|client| client.enabled())
}

/// Sees the events sent so far on their way.
///
/// A client command hands them to a detached process to send (see
/// [`courier`]) and returns at once; anything else waits, briefly, for them to
/// be delivered. Returns at once when there are none, so calling it on every
/// exit path costs the commands that sent nothing nothing.
pub(crate) fn flush() {
    if let Some(started) = STARTED.get()
        && started.hand_off
    {
        let events = std::mem::take(&mut *started.events.lock().unwrap_or_else(|e| e.into_inner()));
        if !events.is_empty() {
            courier::hand_off(&events);
        }
        return;
    }
    if let Some(client) = global() {
        client.flush();
    }
}

/// Gives this install a new anonymous id.
///
/// Called on logout, because the platform links the id to whoever was logged
/// in when it reported, and cannot link it to a second account.
pub(crate) fn rotate_anon_id() {
    if let Some(client) = global() {
        client.telemetry.update(|config| {
            config.rotate_anon_id();
            true
        });
    }
}

/// Starts reading whether telemetry is on, for a process that does not run
/// [`startup`]: the daemon, which must not save the variables of whichever
/// shell started it. As it starts, so that what it is first asked is answered
/// from the file rather than as off (see [`Client::enabled`]); in the
/// background, so that a file system slow to answer does not hold up its
/// start.
pub(crate) fn prime() {
    if let Some(client) = global() {
        client.refresh_in_background();
    }
}

/// Settles the environment's overrides and shows the first-run notice.
///
/// Called once, before the command runs. `notice` is false for the commands
/// whose output is not a place for it.
pub(crate) fn startup(notice: bool) {
    let Some(client) = global() else {
        return;
    };
    let (show, config) = client.telemetry.startup(notice);
    if show {
        command::print_notice();
    }
    let _ = STARTED.set(Started {
        // In debug mode the events are sent from this process, so that what
        // is sent is printed where it can be seen.
        hand_off: !config.effective_debug(client.telemetry.overrides),
        sent: config.sent_events.into_keys().collect(),
        events: Mutex::new(Vec::new()),
    });
    // Before anything asks, so that the first answer is the file's.
    client.refresh();
}

/// What a client command's process holds for telemetry: set by [`startup`],
/// which only the client commands run.
struct Started {
    /// Whether events are handed to a detached process at [`flush`] (see
    /// [`courier`]) rather than sent from this one.
    hand_off: bool,
    /// The once-events this install had sent when the command started.
    sent: BTreeSet<String>,
    /// The events waiting to be handed off.
    events: Mutex<Vec<Event>>,
}

static STARTED: OnceLock<Started> = OnceLock::new();

/// The process's telemetry, or `None` when there is nowhere to keep it.
///
/// Always `None` under test: the tests exercise [`Telemetry`] directly, and
/// nothing a test runs should report to the real platform.
fn global() -> Option<&'static Arc<Client>> {
    static GLOBAL: OnceLock<Option<Arc<Client>>> = OnceLock::new();
    GLOBAL
        .get_or_init(|| {
            if cfg!(test) {
                return None;
            }
            let store = Store::from_env()?;
            Some(Arc::new(Client::new(
                FLUSH_TIMEOUT,
                Telemetry {
                    store,
                    overrides: Overrides::from_env(),
                    transport: Arc::new(PlatformTransport::default()),
                    send_timeout: SEND_TIMEOUT,
                },
            )))
        })
        .as_ref()
}

fn enqueue(event: Event) {
    let Some(client) = global() else {
        return;
    };
    // Checked here as well as at delivery, so a disabled install never starts
    // the background thread, or a process to hand off to, at all.
    if !client.enabled() {
        return;
    }
    if let Some(started) = STARTED.get()
        && started.hand_off
    {
        let mut events = started.events.lock().unwrap_or_else(|e| e.into_inner());
        if events.len() < MAX_PENDING {
            events.push(event);
        }
        return;
    }
    client.enqueue(event);
}

/// One event waiting to be sent. Serialized to be handed to the
/// [`courier`].
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct Event {
    name: String,
    properties: Properties,
    once: bool,
    /// A property to set, as the event goes, to whether a once-event was sent
    /// before: see [`send_noting_sent`].
    #[serde(default)]
    noting_sent: Option<NotingSent>,
}

impl Event {
    fn new(name: &str, properties: Properties, once: bool) -> Self {
        Event {
            name: name.to_owned(),
            properties,
            once,
            noting_sent: None,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct NotingSent {
    property: String,
    earlier: String,
}

/// Where events go. A trait so the tests can stand in for the platform.
///
/// The future is spelled out rather than left to `#[async_trait]`, whose
/// expansion trips clippy's `double_must_use` on current toolchains.
trait Transport: Send + Sync {
    fn send<'a>(&'a self, message: &'a Message) -> SendFuture<'a>;
}

type SendFuture<'a> = Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>>;

/// The real thing: the platform's `telemetry` mutation.
#[derive(Default)]
struct PlatformTransport {
    /// Built on first use, so a command that sends nothing never builds a TLS
    /// client for it.
    client: OnceLock<Option<PlatformClient>>,
}

impl Transport for PlatformTransport {
    fn send<'a>(&'a self, message: &'a Message) -> SendFuture<'a> {
        Box::pin(async move {
            let client = self
                .client
                .get_or_init(|| crate::session::client::<encore_platform::PlatformError>().ok())
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("no platform client"))?;
            let token = token();
            let accepted =
                encore_platform::telemetry::send(client, message, token.as_ref()).await?;
            anyhow::ensure!(accepted, "the platform did not accept the event");
            Ok(())
        })
    }
}

/// The logged-in user's token, or `None` to report anonymously.
///
/// Anything short of a usable token means anonymous, not failure. Only a
/// stored token that has not expired is used: refreshing one is not something
/// reporting an event should do as a side effect. A refresh cut short by the
/// send's timeout could lose the token the platform issued in its place, and
/// one racing a login could have the stored credentials removed; either logs
/// the machine out. Nor is there an `$ENCORE_AUTH_KEY` fallback, since
/// exchanging a key logs the machine in. The platform links an anonymous event
/// to its user anyway, by the id an earlier event linked.
fn token() -> Option<Secret> {
    let credentials = CredentialStore::from_env().ok()?.load().ok()??;
    if credentials.is_expired(chrono::Utc::now()) {
        tracing::debug!("reporting telemetry anonymously: the stored token has expired");
        return None;
    }
    Some(credentials.access_token)
}

/// Deciding whether and what to send, and keeping the file in step.
struct Telemetry {
    store: Store,
    overrides: Overrides,
    transport: Arc<dyn Transport>,
    /// [`SEND_TIMEOUT`], but for the tests.
    send_timeout: Duration,
}

impl Telemetry {
    /// Whether telemetry is on, as the file says, without creating it or
    /// taking its lock: no file is off.
    fn peek_enabled(&self) -> bool {
        self.store
            .peek()
            .is_some_and(|config| config.effective_enabled(self.overrides))
    }

    /// Settles the environment's overrides, and says whether to show the
    /// first-run notice, which is then recorded as shown.
    ///
    /// Shown only when events would be sent: a file that says enabled but has
    /// no id sends nothing, and neither does the disable variable.
    fn startup(&self, notice: bool) -> (bool, Config) {
        let overrides = self.overrides;
        let config = self.update(|config| config.apply_overrides(overrides));
        let show = notice && config.effective_enabled(overrides) && !config.shown_warning;
        if show {
            self.update(|config| {
                config.shown_warning = true;
                true
            });
        }
        (show, config)
    }

    /// Changes the stored configuration, saving it if `change` says it changed.
    /// Returns the configuration as it now is.
    fn update(&self, change: impl FnOnce(&mut Config) -> bool) -> Config {
        self.store.update(change)
    }

    /// Sends one event, if telemetry is on and — for a once-event — it has not
    /// been sent before.
    async fn deliver(&self, event: &Event) -> anyhow::Result<()> {
        // Without creating a file that is not there, which takes the lock
        // every process of the CLI takes as it starts (`encore mcp` too): one
        // that went missing since the process started means off.
        let Some(config) = self.store.peek() else {
            return Ok(());
        };
        if !config.effective_enabled(self.overrides) {
            return Ok(());
        }
        if event.once && !self.claim(&event.name) {
            return Ok(());
        }

        let mut properties = event.properties.clone();
        if let Some(noting) = &event.noting_sent {
            let sent = config.sent_events.contains_key(&noting.earlier);
            properties.insert(noting.property.clone(), serde_json::Value::Bool(sent));
        }
        // The Go CLI reports under the same event names and the same id, so
        // this is what tells the two apart. Set last, so no caller — the dev
        // dash included — can report an event as not from v2.
        properties.insert("v2".to_owned(), serde_json::Value::Bool(true));
        let message = Message {
            event: event.name.clone(),
            anonymous_id: config.anon_id.clone(),
            properties,
        };
        if config.effective_debug(self.overrides) {
            log_debug(&message);
        }

        let timeout = self.send_timeout;
        let result = match tokio::time::timeout(timeout, self.transport.send(&message)).await {
            Ok(result) => result,
            Err(_) => Err(anyhow::anyhow!("timed out after {timeout:?}")),
        };
        if result.is_err() && event.once {
            self.release(&event.name);
        }
        result
    }

    /// Records a once-event as sent, reporting whether it was not already and
    /// telemetry is still on.
    ///
    /// Recorded *before* sending, so of two processes racing to send it only
    /// one does; [`release`](Self::release) undoes it if the send fails.
    /// Whether telemetry is on is asked again here, under the file's lock: a
    /// `telemetry disable` may have come while this waited for it.
    fn claim(&self, event: &str) -> bool {
        let overrides = self.overrides;
        let mut claimed = false;
        self.update(|config| {
            if !config.effective_enabled(overrides) {
                return false;
            }
            claimed = config
                .sent_events
                .insert(event.to_owned(), Empty {})
                .is_none();
            claimed
        });
        claimed
    }

    fn release(&self, event: &str) {
        self.update(|config| config.sent_events.remove(event).is_some());
    }
}

/// How long sending stops after a failure that follows `failures` others in a
/// row: [`FAILURE_PAUSE`], doubled for each, up to [`MAX_FAILURE_PAUSE`].
fn failure_pause(failures: u32) -> Duration {
    FAILURE_PAUSE
        .saturating_mul(2u32.saturating_pow(failures.min(16)))
        .min(MAX_FAILURE_PAUSE)
}

/// Writes an event as it is sent, in `ENCORE_TELEMETRY_DEBUG` mode.
///
/// To the daemon's log when this is the daemon, and to stderr otherwise: the
/// client commands install no logger, and a debug mode that printed nowhere
/// would not be one.
fn log_debug(message: &Message) {
    let json = serde_json::to_string(message).unwrap_or_else(|err| err.to_string());
    if tracing::dispatcher::has_been_set() {
        tracing::info!("[telemetry] {json}");
    } else {
        // Not `eprintln!`, which panics when stderr is gone.
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), "[telemetry] {json}");
    }
}

/// [`Telemetry`] with a background thread to send from.
struct Client {
    telemetry: Arc<Telemetry>,
    /// The thread's inbox, opened by the first event. `None` inside when the
    /// thread could not be started, in which case events are dropped.
    queue: OnceLock<Option<mpsc::Sender<Event>>>,
    /// [`FLUSH_TIMEOUT`], but for the tests.
    flush_timeout: Duration,
    pending: Mutex<Pending>,
    /// Signalled when [`Pending::count`] falls to zero.
    drained: Condvar,
    /// Whether telemetry is on, and when that was read: see
    /// [`enabled`](Self::enabled).
    snapshot: Mutex<Option<(Instant, bool)>>,
    /// Whether the snapshot is being read again.
    refreshing: AtomicBool,
}

/// Events enqueued and not yet finished with.
#[derive(Default)]
struct Pending {
    count: usize,
    /// When waiting for them stops being worth it: [`FLUSH_TIMEOUT`] after the
    /// latest was enqueued.
    deadline: Option<Instant>,
}

impl Client {
    fn new(flush_timeout: Duration, telemetry: Telemetry) -> Self {
        Client {
            telemetry: Arc::new(telemetry),
            queue: OnceLock::new(),
            flush_timeout,
            pending: Mutex::new(Pending::default()),
            drained: Condvar::new(),
            snapshot: Mutex::new(None),
            refreshing: AtomicBool::new(false),
        }
    }

    /// Whether telemetry is on, as it was last read, without touching the
    /// file system: a request must not wait on a file system that is slow to
    /// answer. Once the snapshot is [`SNAPSHOT_TTL`] old it is read again, on a
    /// thread of its own; until then, and until it is first read, the answer
    /// is the old one, or off.
    ///
    /// It is first read as a process starts: by [`startup`], which creates
    /// the file, or for the daemon by [`prime`]. No file means off too:
    /// creating one takes the lock another process may hold.
    /// [`Telemetry::deliver`] reads the file properly before each event goes.
    fn enabled(self: &Arc<Self>) -> bool {
        let cached = *self.snapshot.lock().unwrap_or_else(|err| err.into_inner());
        if let Some((read, enabled)) = cached
            && read.elapsed() < SNAPSHOT_TTL
        {
            return enabled;
        }
        self.refresh_in_background();
        cached.is_some_and(|(_, enabled)| enabled)
    }

    /// Reads the snapshot again on a thread of its own, unless one already
    /// is: one that hangs on the file system holds up nothing else.
    fn refresh_in_background(self: &Arc<Self>) {
        if self.refreshing.swap(true, Ordering::AcqRel) {
            return;
        }
        /// Says the read is over when dropped, however it ends: one that
        /// panicked must not stop the snapshot from ever being read again.
        struct Done(Arc<Client>);
        impl Drop for Done {
            fn drop(&mut self) {
                self.0.refreshing.store(false, Ordering::Release);
            }
        }
        let done = Done(Arc::clone(self));
        // The snapshot is taken as fresh until the read replaces it, so that
        // the requests meanwhile neither start another nor, should no thread
        // start, try again before it is stale again. One that found it stale
        // before another request did this finds it fresh now, and is done.
        {
            let mut snapshot = self.snapshot.lock().unwrap_or_else(|err| err.into_inner());
            if let Some((read, _)) = *snapshot
                && read.elapsed() < SNAPSHOT_TTL
            {
                return;
            }
            let enabled = snapshot.is_some_and(|(_, enabled)| enabled);
            *snapshot = Some((Instant::now(), enabled));
        }
        // A thread that does not start is not said, as there is no one
        // waiting on it to tell: this is a request's path, and a log line can
        // block.
        let _ = std::thread::Builder::new()
            .name("encore-telemetry-config".to_owned())
            .spawn(move || {
                done.0.refresh();
                drop(done);
            });
    }

    /// Reads whether telemetry is on into the snapshot.
    fn refresh(&self) -> bool {
        let enabled = self.telemetry.peek_enabled();
        *self.snapshot.lock().unwrap_or_else(|err| err.into_inner()) =
            Some((Instant::now(), enabled));
        enabled
    }

    fn enqueue(self: &Arc<Self>, event: Event) {
        let Some(queue) = self.queue.get_or_init(|| self.start()) else {
            return;
        };
        let full = {
            let mut pending = self.pending.lock().unwrap_or_else(|err| err.into_inner());
            let full = pending.count >= MAX_PENDING;
            if !full {
                pending.count += 1;
                pending.deadline = Some(Instant::now() + self.flush_timeout);
            }
            full
        };
        // Dropped without a word: this is a request's path, and the platform
        // being unreachable is said by the sends that fail.
        if full {
            return;
        }
        if queue.send(event).is_err() {
            self.finished();
        }
    }

    /// Starts the sending thread.
    ///
    /// A thread with its own single-threaded runtime rather than a task on the
    /// caller's: most commands own a runtime only for a moment, and a task on
    /// one would die with it. One event at a time, which is plenty for a
    /// handful per command.
    fn start(self: &Arc<Self>) -> Option<mpsc::Sender<Event>> {
        let (tx, rx) = mpsc::channel::<Event>();
        let client = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("encore-telemetry".to_owned())
            .spawn(move || {
                // One blocking thread: a lookup of the platform's address that
                // hangs keeps the one it runs on, and those after it wait for it
                // rather than each taking another.
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .max_blocking_threads(1)
                    // Its threads' lines stay off stderr too (see the daemon's
                    // `is_telemetry_line`).
                    .thread_name("encore-telemetry")
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(err) => {
                        tracing::debug!(error = %err, "start telemetry runtime");
                        // Drain, so nothing waits on events that will never go.
                        for _ in rx {
                            client.finished();
                        }
                        return;
                    }
                };
                let mut paused_until: Option<Instant> = None;
                let mut failures = 0u32;
                for event in rx {
                    if paused_until.is_some_and(|until| Instant::now() < until) {
                        tracing::debug!(event = %event.name, "dropping telemetry: sending is paused");
                    } else {
                        match runtime.block_on(client.telemetry.deliver(&event)) {
                            Ok(()) => failures = 0,
                            Err(err) => {
                                tracing::debug!(event = %event.name, error = %err, "send telemetry");
                                let pause = failure_pause(failures);
                                failures = failures.saturating_add(1);
                                paused_until = Some(Instant::now() + pause);
                            }
                        }
                    }
                    client.finished();
                }
            });
        // A thread that cannot be started means no telemetry, said nowhere:
        // this runs on the first event's path, which may be a request's.
        spawned.ok().map(|_| tx)
    }

    fn finished(&self) {
        let mut pending = self.pending.lock().unwrap_or_else(|err| err.into_inner());
        pending.count = pending.count.saturating_sub(1);
        if pending.count == 0 {
            self.drained.notify_all();
        }
    }

    /// Waits until every enqueued event is finished with, or the latest one's
    /// deadline passes.
    fn flush(&self) {
        let mut pending = self.pending.lock().unwrap_or_else(|err| err.into_inner());
        while pending.count > 0 {
            let left = pending
                .deadline
                .and_then(|deadline| deadline.checked_duration_since(Instant::now()));
            let Some(left) = left else {
                tracing::debug!(pending = pending.count, "giving up on unsent telemetry");
                return;
            };
            pending = self
                .drained
                .wait_timeout(pending, left)
                .unwrap_or_else(|err| err.into_inner())
                .0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A transport that records what it was given, and fails when told to.
    #[derive(Default)]
    struct Recorder {
        sent: Mutex<Vec<Message>>,
        fail: std::sync::atomic::AtomicBool,
        /// Holds every send until released, to exercise the timeouts.
        hang: std::sync::atomic::AtomicBool,
    }

    impl Recorder {
        fn events(&self) -> Vec<String> {
            self.sent
                .lock()
                .unwrap()
                .iter()
                .map(|m| m.event.clone())
                .collect()
        }

        fn fail(&self, fail: bool) {
            self.fail.store(fail, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl Transport for Recorder {
        fn send<'a>(&'a self, message: &'a Message) -> SendFuture<'a> {
            Box::pin(async move {
                if self.hang.load(std::sync::atomic::Ordering::SeqCst) {
                    std::future::pending::<()>().await;
                }
                self.sent.lock().unwrap().push(message.clone());
                if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                    anyhow::bail!("refused");
                }
                Ok(())
            })
        }
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        telemetry: Telemetry,
        transport: Arc<Recorder>,
    }

    fn fixture(overrides: Overrides) -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let transport = Arc::new(Recorder::default());
        let telemetry = Telemetry {
            store: Store::at(tmp.path().join("telemetry.json")),
            overrides,
            transport: transport.clone(),
            send_timeout: Duration::from_millis(50),
        };
        // As `startup` makes it, which every process that sends runs first.
        telemetry.store.load();
        Fixture {
            _tmp: tmp,
            telemetry,
            transport,
        }
    }

    fn event(name: &str, once: bool) -> Event {
        Event::new(
            name,
            serde_json::json!({"response": true})
                .as_object()
                .unwrap()
                .clone(),
            once,
        )
    }

    #[tokio::test]
    async fn notes_as_it_sends_whether_an_earlier_once_event_was_sent() {
        let f = fixture(Overrides::default());
        let mut problem = event("run.problem", false);
        problem.noting_sent = Some(NotingSent {
            property: "ran_before".to_owned(),
            earlier: "first_run_ok".to_owned(),
        });

        f.telemetry.deliver(&problem).await.unwrap();
        f.telemetry
            .deliver(&event("first_run_ok", true))
            .await
            .unwrap();
        f.telemetry.deliver(&problem).await.unwrap();

        let sent = f.transport.sent.lock().unwrap();
        assert_eq!(sent[0].properties["ran_before"], false);
        assert_eq!(sent[2].properties["ran_before"], true);
    }

    #[tokio::test]
    async fn a_once_event_is_not_claimed_once_telemetry_is_off() {
        let f = fixture(Overrides::default());
        // As `telemetry disable` would, while the event waited for the lock.
        f.telemetry.update(|config| config.set_enabled(false));

        assert!(!f.telemetry.claim("first_test_run"));
        assert!(
            !f.telemetry
                .store
                .load()
                .sent_events
                .contains_key("first_test_run")
        );
    }

    #[test]
    fn an_event_survives_the_hand_off() {
        let mut sent = event("run.problem", false);
        sent.noting_sent = Some(NotingSent {
            property: "ran_before".to_owned(),
            earlier: "first_run_ok".to_owned(),
        });
        let json = serde_json::to_string(&vec![sent]).unwrap();
        let got: Vec<Event> = serde_json::from_str(&json).unwrap();
        assert_eq!(got[0].name, "run.problem");
        assert_eq!(got[0].properties["response"], true);
        assert_eq!(got[0].noting_sent.as_ref().unwrap().earlier, "first_run_ok");
    }

    #[tokio::test]
    async fn sends_under_the_stored_id_with_the_given_properties() {
        let f = fixture(Overrides::default());
        let id = f.telemetry.store.load().anon_id;

        f.telemetry
            .deliver(&event("app.create.run", false))
            .await
            .unwrap();

        let sent = f.transport.sent.lock().unwrap();
        assert_eq!(sent[0].event, "app.create.run");
        assert_eq!(sent[0].anonymous_id, id);
        assert_eq!(sent[0].properties["response"], true);
    }

    #[tokio::test]
    async fn every_event_is_tagged_as_from_v2() {
        let f = fixture(Overrides::default());
        let mut spoofed = event("page.view.traces", false);
        spoofed
            .properties
            .insert("v2".to_owned(), serde_json::Value::Bool(false));

        f.telemetry
            .deliver(&event("app.create", false))
            .await
            .unwrap();
        f.telemetry.deliver(&spoofed).await.unwrap();

        let sent = f.transport.sent.lock().unwrap();
        assert_eq!(sent[0].properties["v2"], true);
        assert_eq!(sent[0].properties["response"], true);
        assert_eq!(sent[1].properties["v2"], true);
    }

    #[tokio::test]
    async fn a_disabled_install_sends_nothing() {
        let f = fixture(Overrides::default());
        f.telemetry.update(|config| config.set_enabled(false));

        f.telemetry
            .deliver(&event("app.create", false))
            .await
            .unwrap();

        assert!(f.transport.events().is_empty());
    }

    #[tokio::test]
    async fn the_disable_variable_sends_nothing_whatever_the_file_says() {
        let f = fixture(Overrides {
            disabled: true,
            debug: false,
        });

        f.telemetry
            .deliver(&event("app.create", false))
            .await
            .unwrap();

        assert!(f.transport.events().is_empty());
        assert!(!f.telemetry.peek_enabled());
        // An override, not a change to the file: that is `startup`'s job.
        assert!(f.telemetry.store.load().enabled);
    }

    #[tokio::test]
    async fn a_once_event_is_sent_once() {
        let f = fixture(Overrides::default());

        f.telemetry.deliver(&event("first", true)).await.unwrap();
        f.telemetry.deliver(&event("first", true)).await.unwrap();
        // Ordinary events are not deduplicated.
        f.telemetry.deliver(&event("other", false)).await.unwrap();
        f.telemetry.deliver(&event("other", false)).await.unwrap();

        assert_eq!(f.transport.events(), ["first", "other", "other"]);
        assert!(f.telemetry.store.load().sent_events.contains_key("first"));
    }

    #[tokio::test]
    async fn a_failed_once_event_is_forgotten_so_it_is_tried_again() {
        let f = fixture(Overrides::default());

        f.transport.fail(true);
        assert!(f.telemetry.deliver(&event("first", true)).await.is_err());
        // Forgotten in the file, not just in memory: the next process retries.
        assert!(!f.telemetry.store.load().sent_events.contains_key("first"));

        f.transport.fail(false);
        f.telemetry.deliver(&event("first", true)).await.unwrap();

        assert_eq!(f.transport.events(), ["first", "first"]);
        assert!(f.telemetry.store.load().sent_events.contains_key("first"));
    }

    #[tokio::test]
    async fn a_once_event_already_recorded_by_the_go_cli_is_not_sent() {
        let f = fixture(Overrides::default());
        std::fs::write(
            f.telemetry.store.path(),
            r#"{"enabled":true,"anon_id":"x","sent_events":{"first":{}},"shown_warning":true,"debug":false}"#,
        )
        .unwrap();

        f.telemetry.deliver(&event("first", true)).await.unwrap();

        assert!(f.transport.events().is_empty());
    }

    #[tokio::test]
    async fn a_rotated_id_is_used_from_the_next_event() {
        // The file is read per event, which is what lets a logout in one
        // process change the id a running daemon reports under.
        let f = fixture(Overrides::default());
        f.telemetry.deliver(&event("a", false)).await.unwrap();

        f.telemetry.update(|config| {
            config.rotate_anon_id();
            true
        });
        f.telemetry.deliver(&event("b", false)).await.unwrap();

        let sent = f.transport.sent.lock().unwrap();
        assert_ne!(sent[0].anonymous_id, sent[1].anonymous_id);
        assert_eq!(sent[1].anonymous_id, f.telemetry.store.load().anon_id);
    }

    #[tokio::test]
    async fn a_send_that_hangs_gives_up() {
        let f = fixture(Overrides::default());
        f.transport
            .hang
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let result = f.telemetry.deliver(&event("first", true)).await;

        assert!(result.is_err());
        // A timeout is a failure like any other, so the once-event is retried.
        assert!(!f.telemetry.store.load().sent_events.contains_key("first"));
    }

    #[test]
    fn the_notice_is_shown_once_and_only_when_events_would_be_sent() {
        let f = fixture(Overrides::default());
        assert!(f.telemetry.startup(true).0);
        assert!(!f.telemetry.startup(true).0);

        // Enabled, but with no id to report under.
        let f = fixture(Overrides::default());
        f.telemetry.update(|config| {
            config.anon_id.clear();
            true
        });
        assert!(!f.telemetry.startup(true).0);
        assert!(!f.telemetry.store.load().shown_warning);

        let f = fixture(Overrides {
            disabled: true,
            ..Default::default()
        });
        assert!(!f.telemetry.startup(true).0);
    }

    #[test]
    fn flush_delivers_what_was_enqueued() {
        let f = fixture(Overrides::default());
        let transport = f.transport.clone();
        let client = Arc::new(Client::new(Duration::from_secs(10), f.telemetry));

        client.enqueue(event("a", false));
        client.enqueue(event("b", false));
        client.flush();

        assert_eq!(transport.events(), ["a", "b"]);
    }

    #[test]
    fn flush_with_nothing_pending_returns_at_once() {
        let f = fixture(Overrides::default());
        let client = Arc::new(Client::new(Duration::from_secs(10), f.telemetry));

        let started = Instant::now();
        client.flush();

        assert!(started.elapsed() < Duration::from_secs(1));
        // And never started a thread to do it.
        assert!(client.queue.get().is_none());
    }

    #[test]
    fn whether_telemetry_is_on_is_read_without_creating_the_file() {
        let f = fixture(Overrides::default());
        let path = f.telemetry.store.path().to_path_buf();
        std::fs::remove_file(&path).unwrap();
        let client = Arc::new(Client::new(Duration::from_secs(1), f.telemetry));

        // No file is off, and reading does not make one.
        assert!(!client.refresh());
        assert!(!path.exists());
        assert!(!client.enabled());

        client.telemetry.store.load();
        // What was last read, while it is fresh.
        assert!(!client.enabled());
        // Once it is not, the old answer, and it is read again in the
        // background.
        let stale = Instant::now() - SNAPSHOT_TTL;
        *client.snapshot.lock().unwrap() = Some((stale, false));
        assert!(!client.enabled());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !client.enabled() {
            assert!(Instant::now() < deadline, "the snapshot was not read again");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[tokio::test]
    async fn a_file_gone_missing_sends_nothing_and_is_not_made_again() {
        let f = fixture(Overrides::default());
        let path = f.telemetry.store.path().to_path_buf();
        std::fs::remove_file(&path).unwrap();

        f.telemetry.deliver(&event("a", false)).await.unwrap();

        assert!(f.transport.events().is_empty());
        assert!(!path.exists());
    }

    #[test]
    fn sending_pauses_longer_with_each_failure_in_a_row() {
        assert_eq!(failure_pause(0), FAILURE_PAUSE);
        assert_eq!(failure_pause(1), FAILURE_PAUSE * 2);
        assert_eq!(failure_pause(2), FAILURE_PAUSE * 4);
        assert_eq!(failure_pause(10), MAX_FAILURE_PAUSE);
        assert_eq!(failure_pause(u32::MAX), MAX_FAILURE_PAUSE);
    }

    #[test]
    fn events_beyond_the_bound_are_dropped_while_the_platform_hangs() {
        let mut f = fixture(Overrides::default());
        f.telemetry.send_timeout = Duration::from_secs(10);
        f.transport
            .hang
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let client = Arc::new(Client::new(Duration::from_millis(100), f.telemetry));

        let started = Instant::now();
        for i in 0..MAX_PENDING + 50 {
            client.enqueue(event(&format!("e{i}"), false));
        }

        // Enqueueing never waits on the platform.
        assert!(started.elapsed() < Duration::from_secs(1));
        let pending = client.pending.lock().unwrap().count;
        assert_eq!(pending, MAX_PENDING);
    }

    #[test]
    fn flush_gives_up_on_a_send_that_does_not_finish() {
        let mut f = fixture(Overrides::default());
        // Outlasting the flush, so it is the flush that gives up.
        f.telemetry.send_timeout = Duration::from_secs(10);
        f.transport
            .hang
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let client = Arc::new(Client::new(Duration::from_millis(200), f.telemetry));

        client.enqueue(event("a", false));
        let started = Instant::now();
        client.flush();
        let first = started.elapsed();
        // A second flush — `send_sync`, then exit — does not wait all over
        // again for the same event.
        client.flush();

        assert!(first >= Duration::from_millis(150), "{first:?}");
        assert!(
            started.elapsed() < Duration::from_millis(400),
            "{:?}",
            started.elapsed()
        );
    }
}
