//! `encore_build_tui` — the full-screen terminal UI `encore build` renders into
//! on a TTY (a trimmed sibling of `encore_run_tui`).
//!
//! It shows an overall build-status header and a list of services whose logs can
//! be collapsed and expanded individually, folded from a [`BuildEvent`] stream.
//! The crate is decoupled from *where* the events come from: [`run`] consumes a
//! channel of [`BuildEvent`]s and reports [`TuiCommand`]s back to the host over a
//! second channel; [`run_plain`] renders the same stream as plain lines for the
//! non-TTY / `--ui=plain` path. `encore_cli` wires the events to the daemon's
//! `Build` stream; the `demo` example wires them to a synthetic build, which
//! keeps the UI runnable and testable without a daemon.
//!
//! Cancellation differs from `run`: the `Build` RPC is a one-way server stream,
//! so an abort is "drop the stream", and no final `Exit` can follow it. The model
//! therefore paints its own finality on a stop (see [`app::Model::request_quit`])
//! rather than waiting for an `Exit` that can't arrive, and it does **not**
//! auto-quit when a build finishes on its own — the final frame stays up until
//! the user quits.

mod app;
pub mod event;
mod plain;
mod theme;
mod view;

use std::io;
use std::io::Write;
use std::pin::Pin;
use std::time::{Duration, Instant};

use crossterm::event::{DisableMouseCapture, EnableMouseCapture, Event, EventStream, KeyEventKind};
use crossterm::execute;
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;
use tokio_stream::StreamExt;

pub use event::{BuildEvent, TuiCommand};

use app::{Model, Selection};

/// Renders a build non-interactively (the `--ui=plain` / non-TTY path),
/// returning the process exit code once the stream ends.
pub async fn run_plain(events: mpsc::Receiver<BuildEvent>) -> i32 {
    plain::run(events).await
}

/// Runs the interactive TUI against a [`BuildEvent`] stream, reporting
/// completion, abort and quit to the host over `commands`. Returns the build's
/// exit code once the user quits.
///
/// The host owns the terminal only for the duration of this call: `ratatui::init`
/// installs a panic hook that restores it, and it is restored explicitly on the
/// way out.
pub async fn run(
    events: mpsc::Receiver<BuildEvent>,
    commands: mpsc::UnboundedSender<TuiCommand>,
) -> io::Result<i32> {
    run_with_interrupt(events, commands, Box::pin(encore_os::signal::interrupt())).await
}

type Interrupt<'a> = Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>>;

/// Continue listening for interrupts from the host's setup phase, including
/// while terminal detection and drawing are blocking the input loop.
pub async fn run_with_interrupt(
    mut events: mpsc::Receiver<BuildEvent>,
    commands: mpsc::UnboundedSender<TuiCommand>,
    interrupt: Interrupt<'_>,
) -> io::Result<i32> {
    // Before anything reads input: the terminal answers on stdin.
    theme::detect();
    let mut terminal = ratatui::init();
    // Capture the mouse so the wheel scrolls the view (rather than the terminal
    // translating it into arrow keys, which would move the selection), and so
    // drags become text selections copied via OSC 52. Holding Shift/Option while
    // dragging still yields the terminal's own native selection.
    let _ = execute!(io::stdout(), EnableMouseCapture);
    let result = run_loop(&mut terminal, &mut events, &commands, interrupt).await;
    let _ = execute!(io::stdout(), DisableMouseCapture);
    ratatui::restore();
    result
}

async fn run_loop(
    terminal: &mut ratatui::DefaultTerminal,
    events: &mut mpsc::Receiver<BuildEvent>,
    commands: &mpsc::UnboundedSender<TuiCommand>,
    mut interrupt: Interrupt<'_>,
) -> io::Result<i32> {
    let mut model = Model::default();
    let mut input = EventStream::new();
    let mut ticker = tokio::time::interval(Duration::from_millis(150));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    // Once the event stream closes we stop reading it but keep draining input so
    // the final frame is visible until the user quits.
    let mut stream_open = true;
    // The last completed log-row click (time, cell, consecutive count) — used to
    // recognise double/triple clicks for word/line selection.
    let mut last_click: Option<(Instant, (u16, u16), u8)> = None;
    // A copy of the frame we just drew. Copying reads text back from this rather
    // than the terminal's live buffer: after `draw` returns, ratatui has swapped
    // to the next (reset, all-blank) buffer, so the rendered cells only survive
    // here.
    let mut screen = Buffer::empty(Rect::default());

    loop {
        terminal.draw(|frame| {
            view::render(frame, &mut model);
            if let Some(sel) = model.selection {
                highlight_selection(frame, sel);
            }
            theme::adapt(frame.buffer_mut());
            screen.clone_from(frame.buffer_mut());
        })?;
        if model.should_quit {
            break;
        }

        // What woke us. Kept as an owned value so all model mutation happens
        // after the await, never inside a branch that overlaps another's borrow.
        let wake = tokio::select! {
            // Honor an interrupt received during startup or a draw before
            // accepting an Exit that is still in the event queue.
            biased;
            _ = &mut interrupt => Wake::Signal,
            maybe_input = input.next() => Wake::Input(maybe_input),
            maybe_ev = events.recv(), if stream_open => Wake::Build(maybe_ev),
            _ = ticker.tick() => Wake::Tick,
        };

        match wake {
            Wake::Build(Some(BuildEvent::Exit(code))) if !model.finished => {
                model.apply(BuildEvent::Exit(code));
                let _ = commands.send(TuiCommand::Finished(code));
            }
            Wake::Build(Some(ev)) => model.apply(ev),
            Wake::Build(None) => stream_open = false,
            Wake::Input(Some(Ok(Event::Key(key)))) if key.kind == KeyEventKind::Press => {
                if let Some(cmd) = model.on_key(key) {
                    let _ = commands.send(cmd);
                }
            }
            Wake::Input(Some(Ok(Event::Mouse(mouse)))) => {
                let clicked = model.on_mouse(mouse);
                // A finished drag asks us to copy its on-screen text. Read it back
                // from the frame we just drew and push it to the clipboard.
                if let Some(sel) = model.take_copy_request() {
                    copy_selection(&screen, &mut model, sel);
                }
                // A click on a log row: count consecutive clicks on the same cell
                // to promote a double-click to word-select and a triple to line.
                if let Some(cell) = clicked {
                    let count = next_click_count(&mut last_click, cell);
                    if count >= 2 {
                        let sel = if count >= 3 {
                            line_span(&screen, cell.1)
                        } else {
                            word_span(&screen, cell.0, cell.1)
                        };
                        if let Some(sel) = sel {
                            model.set_selection(sel);
                            copy_selection(&screen, &mut model, sel);
                        }
                    }
                } else {
                    last_click = None; // a drag/scroll/toggle breaks the chain
                }
            }
            Wake::Input(Some(Ok(_))) => {} // resize/etc. — redraw next loop
            Wake::Input(Some(Err(_)) | None) => break, // input closed
            Wake::Tick => model.tick(),
            Wake::Signal => {
                interrupt = Box::pin(encore_os::signal::interrupt());
                let _ = commands.send(model.request_quit());
            }
        }
    }
    Ok(model.exit_code.unwrap_or(0))
}

/// What woke the host loop's `select!`.
enum Wake {
    Build(Option<BuildEvent>),
    Input(Option<Result<Event, io::Error>>),
    Tick,
    Signal,
}

/// How close two clicks on the same cell must be to count as a double/triple.
const MULTI_CLICK: Duration = Duration::from_millis(400);

/// Advances the consecutive-click counter for a click on `cell`: `1` for a fresh
/// click, `2`/`3` when it lands on the same cell within [`MULTI_CLICK`]. Caps at
/// `3` (a fourth click starts over).
fn next_click_count(last: &mut Option<(Instant, (u16, u16), u8)>, cell: (u16, u16)) -> u8 {
    let now = Instant::now();
    let count = match *last {
        Some((t, p, c)) if p == cell && c < 3 && now.duration_since(t) <= MULTI_CLICK => c + 1,
        _ => 1,
    };
    *last = Some((now, cell, count));
    count
}

/// The word (run of non-whitespace) under `(col, row)` in the drawn buffer, or
/// `None` if that cell is blank.
fn word_span(buf: &Buffer, col: u16, row: u16) -> Option<Selection> {
    let area = buf.area;
    if row >= area.height || col >= area.width {
        return None;
    }
    let is_word = |c: u16| !buf[(c, row)].symbol().trim().is_empty();
    if !is_word(col) {
        return None;
    }
    let mut start = col;
    while start > 0 && is_word(start - 1) {
        start -= 1;
    }
    let mut end = col;
    while end + 1 < area.width && is_word(end + 1) {
        end += 1;
    }
    Some(Selection {
        anchor: (start, row),
        head: (end, row),
    })
}

/// The whole screen row `row` as a selection (trailing blanks are trimmed when
/// the text is extracted).
fn line_span(buf: &Buffer, row: u16) -> Option<Selection> {
    let area = buf.area;
    if row >= area.height {
        return None;
    }
    Some(Selection {
        anchor: (0, row),
        head: (area.width.saturating_sub(1), row),
    })
}

/// Extracts the on-screen text under `sel` from the last drawn frame, copies it
/// to the clipboard, and sets the "N characters copied" banner. A blank
/// selection copies nothing.
fn copy_selection(screen: &Buffer, model: &mut Model, sel: Selection) {
    let text = selection_text(screen, sel);
    if text.is_empty() {
        return;
    }
    let _ = copy_to_clipboard(&text);
    model.set_copied(text.chars().count());
}

/// The inclusive `[start, end]` column span selected on screen row `r`.
fn row_span(sel: Selection, r: u16, width: u16) -> (u16, u16) {
    let ((c0, r0), (c1, r1)) = sel.ordered();
    let last = width.saturating_sub(1);
    if r0 == r1 {
        (c0.min(last), c1.min(last))
    } else if r == r0 {
        (c0.min(last), last)
    } else if r == r1 {
        (0, c1.min(last))
    } else {
        (0, last)
    }
}

/// Paints the selection as reverse-video over whatever was drawn. Runs after the
/// widgets so it overlays the final buffer.
fn highlight_selection(frame: &mut Frame, sel: Selection) {
    let area = frame.area();
    let ((_, r0), (_, r1)) = sel.ordered();
    let buf = frame.buffer_mut();
    for r in r0..=r1.min(area.height.saturating_sub(1)) {
        let (start, end) = row_span(sel, r, area.width);
        for c in start..=end {
            buf[(c, r)].set_style(Style::default().add_modifier(Modifier::REVERSED));
        }
    }
}

/// Extracts the on-screen text under `sel` from the drawn buffer, one line per
/// screen row with trailing blanks trimmed.
fn selection_text(buf: &Buffer, sel: Selection) -> String {
    let area = buf.area;
    let ((_, r0), (_, r1)) = sel.ordered();
    let mut out = String::new();
    let last_row = r1.min(area.height.saturating_sub(1));
    for r in r0..=last_row {
        let (start, end) = row_span(sel, r, area.width);
        let mut line = String::new();
        for c in start..=end {
            line.push_str(buf[(c, r)].symbol());
        }
        out.push_str(line.trim_end());
        if r != last_row {
            out.push('\n');
        }
    }
    out
}

/// Copies `text` to the system clipboard via the terminal's OSC 52 escape, which
/// works locally and over SSH (terminals that disable OSC 52 simply ignore it).
fn copy_to_clipboard(text: &str) -> io::Result<()> {
    let mut out = io::stdout();
    write!(out, "\x1b]52;c;{}\x07", base64_encode(text.as_bytes()))?;
    out.flush()
}

/// Minimal standard-alphabet base64 (no external dependency, OSC 52's encoding).
fn base64_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        let n = ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32);
        out.push(ALPHABET[(n >> 18 & 63) as usize] as char);
        out.push(ALPHABET[(n >> 12 & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6 & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc_4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn selection_text_reads_the_cells_under_the_selection() {
        let buf = Buffer::with_lines(["hello world", "second line"]);

        // A single-row span copies just that run.
        let one_row = Selection {
            anchor: (0, 0),
            head: (4, 0),
        };
        assert_eq!(selection_text(&buf, one_row), "hello");

        // A multi-row span runs to end-of-row, then from the start of the next —
        // and is order-independent (dragging upward gives the same text).
        let two_rows = Selection {
            anchor: (6, 0),
            head: (5, 1),
        };
        assert_eq!(selection_text(&buf, two_rows), "world\nsecond");
        let upward = Selection {
            anchor: (5, 1),
            head: (6, 0),
        };
        assert_eq!(selection_text(&buf, upward), "world\nsecond");
    }

    #[test]
    fn word_span_selects_the_run_of_non_whitespace() {
        // cols: 0,1 blank · 2..=6 "hello" · 7 blank · 8..=12 "world" · 13,14 blank
        let buf = Buffer::with_lines(["  hello world  "]);

        let hello = word_span(&buf, 4, 0).unwrap();
        assert_eq!(
            hello,
            Selection {
                anchor: (2, 0),
                head: (6, 0)
            }
        );
        assert_eq!(selection_text(&buf, hello), "hello");

        assert_eq!(
            selection_text(&buf, word_span(&buf, 10, 0).unwrap()),
            "world"
        );
        assert!(word_span(&buf, 0, 0).is_none(), "a blank cell has no word");
    }

    #[test]
    fn line_span_selects_the_whole_row_trimming_trailing_blanks() {
        let buf = Buffer::with_lines(["  hello world  "]);
        let line = line_span(&buf, 0).unwrap();
        assert_eq!(selection_text(&buf, line), "  hello world");
    }

    #[test]
    fn copies_read_the_drawn_frame_not_the_swapped_buffer() {
        use crate::event::{BuildEvent, BuildState, OutputChunk, ServiceUpdate};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        // A model with one expanded service showing a log line.
        let mut model = Model::default();
        model.apply(BuildEvent::ServiceState(ServiceUpdate {
            service: "svc".into(),
            state: BuildState::Building,
            detail: None,
        }));
        model.services[0].expanded = true;
        model.apply(BuildEvent::Output(OutputChunk {
            service: "svc".into(),
            line: "hello-world".into(),
            is_stderr: false,
            ts: String::new(),
        }));

        let mut terminal = Terminal::new(TestBackend::new(48, 8)).unwrap();
        let mut screen = Buffer::empty(Rect::default());
        terminal
            .draw(|frame| {
                view::render(frame, &mut model);
                screen.clone_from(frame.buffer_mut());
            })
            .unwrap();

        let all_rows = |buf: &Buffer| -> String {
            (0..buf.area.height)
                .map(|r| selection_text(buf, line_span(buf, r).unwrap()))
                .collect::<Vec<_>>()
                .join("\n")
        };

        // The clone holds the rendered text…
        assert!(
            all_rows(&screen).contains("hello-world"),
            "screen: {:?}",
            all_rows(&screen)
        );
        // …while the terminal's live buffer, swapped after `draw`, is the blank
        // next frame — the trap that made copies come back as spaces.
        assert!(
            !all_rows(terminal.current_buffer_mut()).contains("hello-world"),
            "post-draw live buffer must be the blank swapped frame",
        );
    }

    #[test]
    fn click_count_promotes_only_on_the_same_cell_in_time() {
        let mut last = None;
        assert_eq!(next_click_count(&mut last, (3, 5)), 1);
        assert_eq!(next_click_count(&mut last, (3, 5)), 2, "double");
        assert_eq!(next_click_count(&mut last, (3, 5)), 3, "triple");
        assert_eq!(
            next_click_count(&mut last, (3, 5)),
            1,
            "a fourth click restarts"
        );
        // A different cell resets the run.
        assert_eq!(next_click_count(&mut last, (3, 5)), 2);
        assert_eq!(next_click_count(&mut last, (9, 5)), 1);
    }
}
