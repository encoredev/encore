//! `encore_run_tui` — the full-screen terminal UI that `encore run` boots into.
//!
//! It shows the **feed**, what the run is doing — a row per request with what
//! it caused hanging under it, opening with where to reach the run — over a
//! one-line **status bar** of the services that are running. Two more views sit behind keys: the **Errors view** for
//! what is wrong and the **trace inspector** for one request taken apart. See
//! `DESIGN.md` for the shape and `docs/adr/` for the decisions.
//!
//! The crate is decoupled from *where* the events come from: [`run`] consumes a
//! channel of [`Stamped`] events and reports [`TuiCommand`]s back to the host
//! over a second channel. `encore_cli` wires the events to the daemon's `Run`
//! stream; the `demo` example wires them to a synthetic run, which keeps the UI
//! runnable and testable without a daemon.

mod app;
pub mod event;
mod host;
mod plain;
mod theme;
mod view;

use std::io;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, Event, EventStream, KeyEventKind, MouseEventKind,
};
use tokio::sync::mpsc;
use tokio_stream::StreamExt;

pub use event::{Exit, Outcome, RunEvent, Stamped, TuiCommand};

use app::{Action, Model};

/// How often the screen is redrawn while something on it changes with time
/// alone: a request in flight, a service coming up, a trace still arriving.
const TICK: Duration = Duration::from_millis(250);

/// Runs the interactive TUI against an event stream, reporting user intentions
/// to the host over `commands`. Returns the user's choice once the
/// terminal is restored, or the run's own exit code if it ended first.
///
/// `root` is the app's root directory, which the file paths in errors and
/// traces are relative to — where an editor is started from.
///
/// The host owns the terminal only for the duration of this call: `ratatui::init`
/// installs a panic hook that restores it, and it is restored explicitly on the
/// way out. The mouse is captured while it is, so the wheel scrolls the feed, a
/// click selects, and a drag selects text and copies it when let go. A click on
/// a URL asks the host to open it ([`TuiCommand::OpenUrl`]); URLs are also
/// hyperlinks, for a terminal that opens them itself on a modifier-click.
pub async fn run(
    mut events: mpsc::Receiver<Stamped>,
    commands: mpsc::UnboundedSender<TuiCommand>,
    root: PathBuf,
    opened: bool,
) -> io::Result<Outcome> {
    // Before anything reads input: the terminal answers on stdin.
    theme::detect();
    let mut terminal = init_terminal();
    // Let go of the mouse on a panic too, before ratatui's hook restores the
    // rest, or the shell is left reading mouse reports as input.
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = crossterm::execute!(io::stdout(), DisableMouseCapture);
        hook(info);
    }));
    let result = run_loop(&mut terminal, &mut events, &commands, &root, opened).await;
    restore_terminal();
    result
}

/// Takes the terminal over: the alternate screen, raw mode, the mouse.
fn init_terminal() -> ratatui::DefaultTerminal {
    let terminal = ratatui::init();
    let _ = crossterm::execute!(io::stdout(), EnableMouseCapture);
    terminal
}

/// Gives the terminal back as it was.
fn restore_terminal() {
    let _ = crossterm::execute!(io::stdout(), DisableMouseCapture);
    ratatui::restore();
}

async fn run_loop(
    terminal: &mut ratatui::DefaultTerminal,
    events: &mut mpsc::Receiver<Stamped>,
    commands: &mpsc::UnboundedSender<TuiCommand>,
    root: &std::path::Path,
    opened: bool,
) -> io::Result<Outcome> {
    let mut model = Model::default();
    model.opened = opened;
    let mut input = EventStream::new();
    let interrupt = encore_os::signal::interrupt();
    tokio::pin!(interrupt);
    let mut ticker = tokio::time::interval(TICK);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Whether what woke the loop could have changed the screen: the pointer
    // moving over it doesn't.
    let mut redraw = true;

    loop {
        if let Some(cmd) = model.tick(now_ms()) {
            let _ = commands.send(cmd);
        }
        if redraw {
            terminal.draw(|frame| {
                view::render(frame, &mut model);
                view::hyperlink(frame.buffer_mut(), &model.layout.links);
                theme::adapt(frame.buffer_mut());
            })?;
        }
        redraw = true;
        if model.exit.is_some() {
            break;
        }

        // A frame is drawn when something happens — an event, a key, a signal —
        // and on a timer only while something on screen is counting.
        let wake = tokio::select! {
            maybe_ev = events.recv() => Wake::Run(maybe_ev),
            maybe_input = input.next() => Wake::Input(maybe_input),
            _ = &mut interrupt => Wake::Signal,
            _ = ticker.tick(), if model.animating() => Wake::Tick,
        };

        match wake {
            Wake::Run(Some(ev)) => {
                model.apply(ev);
                // Take what else is already waiting before drawing: a burst of
                // output shouldn't cost a frame per line.
                while let Ok(ev) = events.try_recv() {
                    model.apply(ev);
                }
            }
            // A normal end includes an Exit. A broken stream must not leave
            // the user looking at a frozen screen.
            Wake::Run(None) => model.exit = Some(Exit::Ended(1)),
            Wake::Input(Some(Ok(Event::Mouse(mouse))))
                if mouse.kind == MouseEventKind::Moved && !model.is_dragging() =>
            {
                redraw = false;
            }
            Wake::Input(Some(Ok(event @ (Event::Key(_) | Event::Mouse(_))))) => {
                let action = match event {
                    Event::Key(key) if key.kind == KeyEventKind::Press => model.on_key(key),
                    Event::Mouse(mouse) => model.on_mouse(mouse),
                    _ => None,
                };
                match action {
                    Some(Action::Host(cmd)) => {
                        let _ = commands.send(cmd);
                    }
                    Some(Action::Copy(text)) => host::copy_to_clipboard(&text)?,
                    Some(Action::Replay(replay)) => {
                        // Its outcome shows up where every request's does: the
                        // feed.
                        tokio::spawn(host::replay(replay));
                    }
                    Some(Action::OpenEditor { file, line }) => {
                        // The editor needs the terminal; hand it over and take
                        // it back.
                        restore_terminal();
                        let opened = host::open_editor(root, &file, line).await;
                        *terminal = init_terminal();
                        if let Err(why) = opened {
                            model.status_msg = Some(why);
                        }
                    }
                    None => {}
                }
            }
            Wake::Input(Some(Ok(_))) => {} // a resize — redrawn next loop
            // Losing the terminal isn't a request to stop the app.
            Wake::Input(Some(Err(_)) | None) => model.exit = Some(Exit::Ended(0)),
            Wake::Signal => model.interrupt(),
            Wake::Tick => {}
        }
    }
    Ok(model.outcome())
}

/// The wall clock, in milliseconds since the Unix epoch — the same clock the
/// daemon stamps events with.
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

/// What woke the host loop's `select!`. Kept as an owned value so all model
/// mutation happens after the await rather than inside a branch.
enum Wake {
    Run(Option<Stamped>),
    Input(Option<Result<Event, io::Error>>),
    Signal,
    Tick,
}
