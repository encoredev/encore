//! The Build TUI's state and update logic.
//!
//! An Elm-style split like `encore_run_tui`: [`Model`] holds the accumulated
//! build state; it folds [`BuildEvent`]s from the daemon and turns key presses
//! into local mutations plus optional [`TuiCommand`]s the host loop performs
//! (abort the build, quit).

use std::collections::VecDeque;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::event::*;

/// Cap on the log lines kept per service.
const MAX_LOGS_PER_SVC: usize = 1000;
/// Cap on the build-level (untagged) status lines kept.
const MAX_BUILD_LOGS: usize = 200;
/// Cap on the number of log lines rendered under an expanded row (the ring keeps
/// more; the window scrolls within them via the cursor). Shared with the view so
/// the model's line arithmetic matches what's drawn.
pub(crate) const EXPANDED_TAIL: usize = 200;

/// The spinner frames cycled on the 150ms tick.
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Rows the view pans per mouse-wheel notch.
const WHEEL_STEP: isize = 3;

/// One line of captured output. The daemon's emit time (`ts`) is kept separate
/// from the text so the view can render it as its own dimmed column; the wrap and
/// scroll math reserves that column's width via [`log_text_width`], so both agree
/// on how tall a line is.
#[derive(Clone, Debug)]
pub struct OutputLine {
    pub line: String,
    pub is_stderr: bool,
    /// `HH:MM:SS.mmm`, or empty when the source (e.g. the demo) left it unstamped.
    pub ts: String,
}

/// One service's row: its lifecycle state and its own (collapsible) log ring.
#[derive(Clone, Debug)]
pub struct SvcRow {
    pub name: String,
    pub state: BuildState,
    pub detail: Option<String>,
    pub log: VecDeque<OutputLine>,
    pub expanded: bool,
}

impl SvcRow {
    fn new(name: String) -> Self {
        Self {
            name,
            state: BuildState::Pending,
            detail: None,
            log: VecDeque::new(),
            expanded: false,
        }
    }

    /// The most recent output line, shown as a hint on the collapsed row.
    pub fn hint(&self) -> Option<&str> {
        self.log.back().map(|l| l.line.as_str())
    }
}

/// The number of columns of indent under which an expanded row's log lines (and
/// their wrapped continuations) sit. Shared by the model's row arithmetic and
/// the view so scrolling stays exact.
pub(crate) const LOG_INDENT: usize = 6;

/// The width of the timestamp column shown before each expanded log line:
/// `HH:MM:SS.mmm` (12) plus a separating space. Reserved unconditionally so the
/// column stays fixed and the model's row math agrees with the view regardless of
/// which lines happen to carry a stamp.
pub(crate) const TS_COL: usize = 13;

/// The available text width for a wrapped log line given the body width, after
/// the indent and the timestamp column are set aside.
pub(crate) fn log_text_width(body_width: usize) -> usize {
    body_width.saturating_sub(LOG_INDENT + TS_COL).max(1)
}

/// Hard-wraps `text` into chunks no wider than `width` characters. Returns at
/// least one (possibly empty) chunk. The view renders one chunk per row and the
/// model counts `.len()` of these, so both agree on how tall a line is.
pub(crate) fn wrap_chunks(text: &str, width: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return vec![String::new()];
    }
    chars
        .chunks(width.max(1))
        .map(|c| c.iter().collect())
        .collect()
}

/// The number of visual rows `text` occupies when wrapped to `width` columns.
fn wrapped_rows(text: &str, width: usize) -> usize {
    let n = text.chars().count();
    if n == 0 { 1 } else { n.div_ceil(width.max(1)) }
}

/// The number of visual rows a service row occupies at `body_width`: its header
/// plus, when expanded, each log line — or one "(no output yet)" row. With
/// `wrap` off every log line is a single (clipped) row.
fn service_rows(row: &SvcRow, body_width: usize, wrap: bool) -> usize {
    let mut n = 1; // header
    if row.expanded {
        if row.log.is_empty() {
            n += 1;
        } else {
            let text_w = log_text_width(body_width);
            let skip = row.log.len().saturating_sub(EXPANDED_TAIL);
            for entry in row.log.iter().skip(skip) {
                n += if wrap {
                    wrapped_rows(&entry.line, text_w)
                } else {
                    1
                };
            }
        }
    }
    n
}

/// What the whole screen is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    /// The service list (the at-rest view).
    List,
    /// The Problems view (diagnostics that blocked the build).
    Problems,
}

/// A text selection in screen-cell coordinates: a drag from `anchor` to `head`,
/// selected in reading order (row-major). The host highlights it and copies the
/// on-screen text under it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub anchor: (u16, u16),
    pub head: (u16, u16),
}

impl Selection {
    /// The `(start, end)` cells ordered so `start` precedes `end` in reading
    /// order (compare row, then column).
    pub fn ordered(&self) -> ((u16, u16), (u16, u16)) {
        let key = |(c, r): (u16, u16)| (r, c);
        if key(self.anchor) <= key(self.head) {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }
}

/// The Build TUI model.
pub struct Model {
    pub info: Option<BuildInfo>,
    pub services: Vec<SvcRow>,
    /// Build-level (untagged) output — the `==> …` status lines and warnings.
    pub build_log: VecDeque<OutputLine>,
    pub problems: Vec<Diagnostic>,

    pub view: View,
    /// The selected service row (index into `services`) — the "language" that
    /// expand/collapse acts on. Moved by the keyboard, never by the wheel.
    pub selected: usize,
    /// The List body's scroll offset, in visual (post-wrap) rows from the top.
    /// The wheel pans this directly; the keyboard nudges it only to keep the
    /// selected row on screen.
    pub scroll: usize,
    /// The List body's screen origin/size from the last render, so input
    /// handlers can map clicks to rows and do exact wrap/windowing math (all `0`
    /// until the first frame is drawn).
    pub body_top: u16,
    pub body_width: u16,
    pub body_height: u16,
    /// Whether long log lines wrap (toggled with `S`). When off, they're clipped
    /// to one row each.
    pub wrap: bool,
    /// The active/last text selection (screen-cell coords), highlighted by the
    /// host until the next key/scroll/press. `None` when nothing is selected.
    pub selection: Option<Selection>,
    /// The anchor of an in-progress left-drag and whether it has moved yet — set
    /// on press, cleared on release; distinguishes a click from a drag.
    drag_anchor: Option<(u16, u16)>,
    dragged: bool,
    /// Set when a drag ends: the host should copy this selection's on-screen text.
    copy_request: Option<Selection>,
    /// Scroll offset (from the top, in rendered lines) for the Problems view.
    pub problems_scroll: usize,

    pub spinner: usize,
    /// True once the user has asked to abort (first quit on a running build).
    pub stopping: bool,
    /// True once the build has reached a final state (finished or aborted).
    pub finished: bool,
    pub exit_code: Option<i32>,
    pub should_quit: bool,
    /// A transient status note shown in the footer.
    pub status_msg: Option<String>,
}

impl Default for Model {
    fn default() -> Self {
        Self {
            info: None,
            services: Vec::new(),
            build_log: VecDeque::new(),
            problems: Vec::new(),
            view: View::List,
            selected: 0,
            scroll: 0,
            body_top: 0,
            body_width: 0,
            body_height: 0,
            wrap: true,
            selection: None,
            drag_anchor: None,
            dragged: false,
            copy_request: None,
            problems_scroll: 0,
            spinner: 0,
            stopping: false,
            finished: false,
            exit_code: None,
            should_quit: false,
            status_msg: None,
        }
    }
}

impl Model {
    // ---- applying build events -------------------------------------------

    /// Folds a build event into the model.
    pub fn apply(&mut self, ev: BuildEvent) {
        match ev {
            BuildEvent::Started(info) => self.info = Some(info),
            // Once the user has aborted, ignore further lifecycle/output so the
            // frozen (Cancelled) picture isn't overwritten by in-flight events.
            BuildEvent::ServiceState(u) if !self.finished => self.upsert_service(u),
            BuildEvent::Output(o) if !self.finished => self.push_output(o),
            BuildEvent::ServiceState(_) | BuildEvent::Output(_) => {}
            BuildEvent::Diagnostic(d) => {
                if d.fatal {
                    self.view = View::Problems;
                }
                self.problems.push(d);
            }
            BuildEvent::Exit(code) => {
                if !self.finished {
                    self.exit_code = Some(code);
                    self.finished = true;
                    self.status_msg = Some(if code == 0 {
                        "build succeeded — press q to quit".into()
                    } else {
                        "build failed — press q to quit".into()
                    });
                }
            }
        }
    }

    fn upsert_service(&mut self, u: ServiceUpdate) {
        match self.services.iter_mut().find(|r| r.name == u.service) {
            Some(row) => {
                row.state = u.state;
                if u.detail.is_some() {
                    row.detail = u.detail;
                }
                // Surface a failure without the user hunting: auto-expand its log.
                if u.state == BuildState::Failed {
                    row.expanded = true;
                }
            }
            None => {
                let mut row = SvcRow::new(u.service);
                row.state = u.state;
                row.detail = u.detail;
                self.services.push(row);
                self.services.sort_by(|a, b| a.name.cmp(&b.name));
            }
        }
    }

    fn push_output(&mut self, o: OutputChunk) {
        let entry = OutputLine {
            line: o.line,
            is_stderr: o.is_stderr,
            ts: o.ts,
        };
        if o.service.is_empty() {
            self.build_log.push_back(entry);
            while self.build_log.len() > MAX_BUILD_LOGS {
                self.build_log.pop_front();
            }
            return;
        }
        // Route to the owning service, creating a placeholder row if output
        // somehow precedes the service's first state event.
        let row = match self.services.iter_mut().find(|r| r.name == o.service) {
            Some(row) => row,
            None => {
                self.services.push(SvcRow::new(o.service));
                self.services.sort_by(|a, b| a.name.cmp(&b.name));
                self.services.last_mut().expect("just pushed")
            }
        };
        row.log.push_back(entry);
        while row.log.len() > MAX_LOGS_PER_SVC {
            row.log.pop_front();
        }
    }

    // ---- derived ----------------------------------------------------------

    /// The number of services in a terminal state, and the total.
    pub fn progress(&self) -> (usize, usize) {
        let done = self
            .services
            .iter()
            .filter(|r| r.state.is_terminal())
            .count();
        (done, self.services.len())
    }

    /// Whether any service failed (or was cancelled) — the build didn't fully
    /// succeed.
    pub fn any_failed(&self) -> bool {
        self.services
            .iter()
            .any(|r| !r.state.is_ok() && r.state.is_terminal())
    }

    /// The current spinner frame.
    pub fn spinner_frame(&self) -> &'static str {
        SPINNER[self.spinner % SPINNER.len()]
    }

    // ---- input ------------------------------------------------------------

    /// Advances the spinner (on the host loop's tick).
    pub fn tick(&mut self) {
        if !self.finished {
            self.spinner = self.spinner.wrapping_add(1);
        }
    }

    /// Handles a key press, mutating view state and optionally returning a
    /// command for the host to run.
    pub fn on_key(&mut self, key: KeyEvent) -> Option<TuiCommand> {
        self.status_msg = None;
        self.clear_selection();
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

        // Ctrl-C / q: abort a running build, then quit on a second press.
        if (ctrl && key.code == KeyCode::Char('c')) || key.code == KeyCode::Char('q') {
            return Some(self.request_quit());
        }

        match key.code {
            KeyCode::Esc => {
                if self.view == View::Problems {
                    self.view = View::List;
                }
                None
            }
            KeyCode::Char('P') => {
                self.view = if self.view == View::Problems {
                    View::List
                } else {
                    self.problems_scroll = 0;
                    View::Problems
                };
                None
            }
            KeyCode::Char('a') => {
                self.toggle_all();
                None
            }
            KeyCode::Char('S') => {
                self.wrap = !self.wrap;
                self.ensure_selected_visible();
                None
            }
            KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Right | KeyCode::Char('l') => {
                self.toggle_selected();
                None
            }
            KeyCode::Left | KeyCode::Char('h') => {
                if let Some(row) = self.services.get_mut(self.selected) {
                    row.expanded = false;
                }
                self.ensure_selected_visible();
                None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if self.view == View::Problems {
                    self.problems_scroll = self.problems_scroll.saturating_add(1);
                } else {
                    self.move_selection(1);
                }
                None
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if self.view == View::Problems {
                    self.problems_scroll = self.problems_scroll.saturating_sub(1);
                } else {
                    self.move_selection(-1);
                }
                None
            }
            _ => None,
        }
    }

    /// Handles a mouse event. The wheel pans the view; a left press-drag-release
    /// makes a text selection (copied by the host on release); a left click that
    /// doesn't move toggles the section under it. Returns the clicked cell when
    /// the click landed on a log row (not a header), so the host can apply
    /// double/triple-click word/line selection there.
    pub fn on_mouse(&mut self, ev: crossterm::event::MouseEvent) -> Option<(u16, u16)> {
        use crossterm::event::{MouseButton, MouseEventKind};
        self.status_msg = None;
        match ev.kind {
            MouseEventKind::ScrollDown => {
                self.clear_selection();
                self.scroll_view(WHEEL_STEP);
                None
            }
            MouseEventKind::ScrollUp => {
                self.clear_selection();
                self.scroll_view(-WHEEL_STEP);
                None
            }
            MouseEventKind::Down(MouseButton::Left) => {
                // Begin a click-or-drag; drop any prior selection/highlight.
                self.clear_selection();
                self.drag_anchor = Some((ev.column, ev.row));
                None
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(anchor) = self.drag_anchor {
                    let head = (ev.column, ev.row);
                    if head != anchor {
                        self.dragged = true;
                    }
                    self.selection = Some(Selection { anchor, head });
                }
                None
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let mut clicked_log = None;
                if let Some(anchor) = self.drag_anchor {
                    let head = (ev.column, ev.row);
                    if self.dragged || head != anchor {
                        // A drag: keep the selection and ask the host to copy it.
                        let sel = Selection { anchor, head };
                        self.selection = Some(sel);
                        self.copy_request = Some(sel);
                    } else {
                        // A click: toggle the section, or report a log-row click.
                        self.selection = None;
                        clicked_log = self.click(ev.column, ev.row);
                    }
                }
                self.drag_anchor = None;
                self.dragged = false;
                clicked_log
            }
            _ => None,
        }
    }

    /// Sets the highlighted selection directly (the host uses this to show a
    /// double/triple-click word/line selection it computed from the buffer).
    pub fn set_selection(&mut self, sel: Selection) {
        self.selection = Some(sel);
    }

    /// Drops any selection and in-progress drag (on a keypress, scroll, or new
    /// press).
    fn clear_selection(&mut self) {
        self.selection = None;
        self.drag_anchor = None;
        self.dragged = false;
    }

    /// Takes a pending copy request (the host extracts and copies the text).
    pub fn take_copy_request(&mut self) -> Option<Selection> {
        self.copy_request.take()
    }

    /// Records that `chars` characters were copied, shown as a footer banner.
    pub fn set_copied(&mut self, chars: usize) {
        let plural = if chars == 1 { "" } else { "s" };
        self.status_msg = Some(format!("{chars} character{plural} copied"));
    }

    /// A left click at screen `(col, row)`: if it lands on a section header,
    /// select that section, toggle its expansion, and return `None`. If it lands
    /// on a log row instead, return the cell so the host can apply a double/
    /// triple-click word/line selection there. Clicks outside the list body do
    /// nothing.
    fn click(&mut self, col: u16, row: u16) -> Option<(u16, u16)> {
        if self.view != View::List || row < self.body_top {
            return None;
        }
        let rel = (row - self.body_top) as usize;
        if rel >= self.body_height as usize {
            return None;
        }
        match self.service_at_header_row(self.scroll + rel) {
            Some(idx) => {
                self.selected = idx;
                self.toggle_selected();
                None
            }
            None => Some((col, row)),
        }
    }

    /// Pans the current view by `delta` rows (wheel), clamped to its content.
    fn scroll_view(&mut self, delta: isize) {
        if self.view == View::Problems {
            self.problems_scroll = self.problems_scroll.saturating_add_signed(delta);
            return;
        }
        let max = self.max_list_scroll();
        self.scroll = self.scroll.saturating_add_signed(delta).min(max);
    }

    /// Handles a quit request (key or OS signal). The first request on a running
    /// build aborts it and freezes the final picture (there is no graceful
    /// drain and no post-abort `Exit`, so the model paints finality itself); a
    /// second request — or any request once the build is finished — quits.
    pub fn request_quit(&mut self) -> TuiCommand {
        if self.finished || self.stopping {
            self.should_quit = true;
            return TuiCommand::ForceQuit;
        }
        self.stopping = true;
        self.finished = true;
        self.exit_code = Some(130); // 128 + SIGINT
        for row in &mut self.services {
            if !row.state.is_terminal() {
                row.state = BuildState::Cancelled;
            }
        }
        self.status_msg = Some("cancelled — press q to quit".into());
        TuiCommand::Stop
    }

    fn toggle_selected(&mut self) {
        if let Some(row) = self.services.get_mut(self.selected) {
            row.expanded = !row.expanded;
        }
        self.ensure_selected_visible();
    }

    fn toggle_all(&mut self) {
        let expand = self.services.iter().any(|r| !r.expanded);
        for row in &mut self.services {
            row.expanded = expand;
        }
        self.ensure_selected_visible();
    }

    /// Moves the selection by `delta` services and scrolls just enough to keep
    /// the newly selected row on screen.
    fn move_selection(&mut self, delta: isize) {
        if self.services.is_empty() {
            return;
        }
        let last = self.services.len() as isize - 1;
        self.selected = (self.selected as isize + delta).clamp(0, last) as usize;
        self.ensure_selected_visible();
    }

    /// The largest valid List scroll offset: content rows beyond the viewport.
    fn max_list_scroll(&self) -> usize {
        let rows: usize = self
            .services
            .iter()
            .map(|r| service_rows(r, self.body_width as usize, self.wrap))
            .sum();
        rows.saturating_sub(self.body_height as usize)
    }

    /// The content visual-row where service `idx`'s header sits.
    fn header_row(&self, idx: usize) -> usize {
        self.services[..idx]
            .iter()
            .map(|r| service_rows(r, self.body_width as usize, self.wrap))
            .sum()
    }

    /// The service whose *header* sits on content visual-row `row`, if any
    /// (rows inside a service's log body return `None`).
    fn service_at_header_row(&self, row: usize) -> Option<usize> {
        let width = self.body_width as usize;
        let mut acc = 0;
        for (i, svc) in self.services.iter().enumerate() {
            if acc == row {
                return Some(i);
            }
            acc += service_rows(svc, width, self.wrap);
            if acc > row {
                return None;
            }
        }
        None
    }

    /// Nudges the List scroll so the selected row's header/body lie within the
    /// viewport, then clamps. The wheel never calls this — only the keyboard,
    /// which is the only input that changes the selection.
    fn ensure_selected_visible(&mut self) {
        let (width, height) = (self.body_width as usize, self.body_height as usize);
        if self.services.is_empty() || height == 0 {
            return;
        }
        self.selected = self.selected.min(self.services.len() - 1);
        let top = self.header_row(self.selected);
        let rows = service_rows(&self.services[self.selected], width, self.wrap);

        if top < self.scroll {
            // Off the top: pull the view up to the header.
            self.scroll = top;
        } else if top + rows > self.scroll + height {
            // Off the bottom: reveal the row's end, but never past its header.
            self.scroll = (top + rows - height).min(top);
        }
        self.scroll = self.scroll.min(self.max_list_scroll());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(service: &str, state: BuildState) -> BuildEvent {
        BuildEvent::ServiceState(ServiceUpdate {
            service: service.into(),
            state,
            detail: None,
        })
    }

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::empty())
    }

    #[test]
    fn service_state_upserts_by_name() {
        let mut m = Model::default();
        m.apply(state("users", BuildState::Pending));
        m.apply(state("users", BuildState::Building));
        assert_eq!(m.services.len(), 1);
        assert_eq!(m.services[0].state, BuildState::Building);
    }

    #[test]
    fn output_routes_to_its_service_and_build_level() {
        let mut m = Model::default();
        m.apply(state("users", BuildState::Building));
        m.apply(BuildEvent::Output(OutputChunk {
            service: "users".into(),
            line: "compiling".into(),
            is_stderr: false,
            ts: String::new(),
        }));
        m.apply(BuildEvent::Output(OutputChunk {
            service: String::new(),
            line: "==> building 1 service(s)".into(),
            is_stderr: false,
            ts: String::new(),
        }));
        assert_eq!(m.services[0].hint(), Some("compiling"));
        assert_eq!(m.build_log.len(), 1);
    }

    #[test]
    fn failure_auto_expands_the_row() {
        let mut m = Model::default();
        m.apply(state("users", BuildState::Building));
        assert!(!m.services[0].expanded);
        m.apply(state("users", BuildState::Failed));
        assert!(m.services[0].expanded);
    }

    #[test]
    fn exit_marks_finished_but_does_not_quit() {
        let mut m = Model::default();
        m.apply(BuildEvent::Exit(0));
        assert!(m.finished);
        assert_eq!(m.exit_code, Some(0));
        assert!(
            !m.should_quit,
            "a finished build must stay up until the user quits"
        );
    }

    #[test]
    fn quit_on_running_build_cancels_then_force_quits() {
        let mut m = Model::default();
        m.apply(state("users", BuildState::Building));

        // First quit: abort + freeze, but don't leave yet.
        let cmd = m.on_key(key('q'));
        assert_eq!(cmd, Some(TuiCommand::Stop));
        assert!(m.finished);
        assert!(!m.should_quit);
        assert_eq!(m.services[0].state, BuildState::Cancelled);
        assert_eq!(m.exit_code, Some(130));

        // Second quit: leave.
        let cmd = m.on_key(key('q'));
        assert_eq!(cmd, Some(TuiCommand::ForceQuit));
        assert!(m.should_quit);
    }

    #[test]
    fn quit_on_finished_build_leaves_immediately() {
        let mut m = Model::default();
        m.apply(BuildEvent::Exit(0));
        let cmd = m.on_key(key('q'));
        assert_eq!(cmd, Some(TuiCommand::ForceQuit));
        assert!(m.should_quit);
    }

    #[test]
    fn fatal_diagnostic_opens_problems_with_no_services() {
        let mut m = Model::default();
        m.apply(BuildEvent::Diagnostic(Diagnostic {
            severity: Severity::Error,
            summary: "2 build error(s)".into(),
            rendered: "boom".into(),
            fatal: true,
        }));
        assert_eq!(m.view, View::Problems);
        assert!(m.services.is_empty());
        assert_eq!(m.problems.len(), 1);
    }

    fn output(service: &str, line: &str) -> BuildEvent {
        BuildEvent::Output(OutputChunk {
            service: service.into(),
            line: line.into(),
            is_stderr: false,
            ts: String::new(),
        })
    }

    fn mouse(kind: crossterm::event::MouseEventKind) -> crossterm::event::MouseEvent {
        mouse_cr(kind, 0, 0)
    }

    fn mouse_at(kind: crossterm::event::MouseEventKind, row: u16) -> crossterm::event::MouseEvent {
        mouse_cr(kind, 0, row)
    }

    fn mouse_cr(
        kind: crossterm::event::MouseEventKind,
        col: u16,
        row: u16,
    ) -> crossterm::event::MouseEvent {
        crossterm::event::MouseEvent {
            kind,
            column: col,
            row,
            modifiers: KeyModifiers::empty(),
        }
    }

    /// A full press-and-release at `row` with no movement: a click.
    fn click_at(m: &mut Model, row: u16) {
        use crossterm::event::{MouseButton, MouseEventKind};
        m.on_mouse(mouse_at(MouseEventKind::Down(MouseButton::Left), row));
        m.on_mouse(mouse_at(MouseEventKind::Up(MouseButton::Left), row));
    }

    /// A press at `(c0,r0)`, drag to `(c1,r1)`, and release: a text selection.
    fn drag(m: &mut Model, c0: u16, r0: u16, c1: u16, r1: u16) {
        use crossterm::event::{MouseButton, MouseEventKind};
        m.on_mouse(mouse_cr(MouseEventKind::Down(MouseButton::Left), c0, r0));
        m.on_mouse(mouse_cr(MouseEventKind::Drag(MouseButton::Left), c1, r1));
        m.on_mouse(mouse_cr(MouseEventKind::Up(MouseButton::Left), c1, r1));
    }

    /// A model whose selected service is expanded with `n` short log lines and a
    /// small viewport, so its content overflows and can be scrolled.
    fn scrollable(n: usize) -> Model {
        let mut m = Model::default();
        m.apply(state("a", BuildState::Building));
        m.apply(state("b", BuildState::Building));
        m.services[0].expanded = true;
        for i in 0..n {
            m.apply(output("a", &format!("line {i}")));
        }
        m.body_width = 80;
        m.body_height = 4;
        m
    }

    #[test]
    fn wheel_pans_the_view_without_moving_the_selection() {
        use crossterm::event::MouseEventKind;
        let mut m = scrollable(20);
        assert_eq!((m.selected, m.scroll), (0, 0));

        m.on_mouse(mouse(MouseEventKind::ScrollDown));
        assert_eq!(m.selected, 0, "the wheel must not move the selection");
        assert_eq!(
            m.scroll, WHEEL_STEP as usize,
            "the view scrolled down one notch"
        );

        m.on_mouse(mouse(MouseEventKind::ScrollUp));
        assert_eq!((m.selected, m.scroll), (0, 0), "scrolled back to the top");
    }

    #[test]
    fn wheel_scroll_clamps_at_both_ends() {
        use crossterm::event::MouseEventKind;
        let mut m = scrollable(20);
        // a's block = header + 20 lines = 21 rows; b = 1 row → 22 total, height 4.
        let max = 22 - 4;
        for _ in 0..50 {
            m.on_mouse(mouse(MouseEventKind::ScrollDown));
        }
        assert_eq!(m.scroll, max, "cannot scroll past the last screenful");
        for _ in 0..50 {
            m.on_mouse(mouse(MouseEventKind::ScrollUp));
        }
        assert_eq!(m.scroll, 0, "cannot scroll above the top");
    }

    #[test]
    fn clicking_a_header_selects_and_toggles_that_section() {
        let mut m = Model::default();
        m.apply(state("a", BuildState::Building));
        m.apply(state("b", BuildState::Building));
        m.body_top = 0;
        m.body_width = 80;
        m.body_height = 10;

        // Collapsed: a's header is row 0, b's is row 1. Click b.
        click_at(&mut m, 1);
        assert_eq!(m.selected, 1, "selection jumped to the clicked section");
        assert!(m.services[1].expanded, "and the section toggled open");

        // Clicking it again collapses it (its header stays on row 1).
        click_at(&mut m, 1);
        assert!(!m.services[1].expanded);
    }

    #[test]
    fn clicking_a_log_line_reports_its_cell_without_toggling() {
        use crossterm::event::{MouseButton, MouseEventKind};
        let mut m = scrollable(5); // a expanded with 5 logs, selected; b collapsed
        m.body_top = 0;

        // a: header row 0, logs rows 1..=5. A click on a log row changes nothing
        // in the model but reports its cell so the host can word/line-select it.
        m.on_mouse(mouse_cr(MouseEventKind::Down(MouseButton::Left), 4, 2));
        let clicked = m.on_mouse(mouse_cr(MouseEventKind::Up(MouseButton::Left), 4, 2));
        assert_eq!(clicked, Some((4, 2)));
        assert_eq!(m.selected, 0, "selection unchanged");
        assert!(m.services[0].expanded, "expansion unchanged");

        // A header click toggles the section and reports nothing.
        m.on_mouse(mouse_cr(MouseEventKind::Down(MouseButton::Left), 0, 0));
        let clicked = m.on_mouse(mouse_cr(MouseEventKind::Up(MouseButton::Left), 0, 0));
        assert_eq!(clicked, None);
        assert!(
            !m.services[0].expanded,
            "the header click collapsed the section"
        );
    }

    #[test]
    fn dragging_selects_and_requests_a_copy_without_toggling() {
        let mut m = Model::default();
        m.apply(state("a", BuildState::Building));
        m.apply(state("b", BuildState::Building));
        m.body_top = 0;
        m.body_width = 80;
        m.body_height = 10;

        // Drag across b's header row instead of clicking it.
        drag(&mut m, 2, 1, 30, 1);
        assert!(m.selection.is_some(), "a selection is highlighted");
        assert!(
            !m.services[1].expanded,
            "a drag must not toggle the section"
        );

        // The finished drag hands the host exactly one copy request.
        assert_eq!(m.take_copy_request(), m.selection);
        assert!(m.take_copy_request().is_none(), "the request is taken once");
    }

    #[test]
    fn a_keypress_or_scroll_clears_the_selection() {
        use crossterm::event::MouseEventKind;
        let mut m = scrollable(20);
        drag(&mut m, 0, 0, 10, 1);
        assert!(m.selection.is_some());
        m.on_mouse(mouse(MouseEventKind::ScrollDown));
        assert!(m.selection.is_none(), "scrolling drops the selection");

        drag(&mut m, 0, 0, 10, 1);
        assert!(m.selection.is_some());
        m.on_key(key('j'));
        assert!(m.selection.is_none(), "a keypress drops the selection");
    }

    #[test]
    fn toggling_wrap_changes_the_scrollable_height() {
        let mut m = Model::default();
        m.apply(state("a", BuildState::Building));
        m.services[0].expanded = true;
        m.apply(output("a", &"x".repeat(300)));
        m.body_width = 80;
        m.body_height = 2;

        // Wrapped, the long line spans several rows and overflows the viewport.
        let wrapped_max = m.max_list_scroll();
        assert!(wrapped_max > 0);

        // [S] turns wrap off: the line clips to one row → header + 1 row fits.
        m.on_key(key('S'));
        assert!(!m.wrap);
        assert_eq!(m.max_list_scroll(), 0);

        // [S] again restores wrapping.
        m.on_key(key('S'));
        assert!(m.wrap);
        assert_eq!(m.max_list_scroll(), wrapped_max);
    }

    #[test]
    fn keyboard_selection_scrolls_to_keep_the_row_visible() {
        let mut m = scrollable(20);
        // Selecting b (the last row, at the very bottom) must pull it into view.
        m.on_key(key('j'));
        assert_eq!(m.selected, 1);
        assert!(
            m.scroll > 0,
            "the view followed the selection to the bottom"
        );
        // b's header (row 21) is within the 4-row window [scroll, scroll+4).
        assert!(m.scroll <= 21 && 21 < m.scroll + 4);
    }

    #[test]
    fn long_log_lines_wrap_into_multiple_rows() {
        // Header + a 200-char line wrapped to width 80. The indent (6) and the
        // timestamp column (13) leave 61 text cols, so 200 chars → 4 rows.
        let mut m = Model::default();
        m.apply(state("a", BuildState::Building));
        m.services[0].expanded = true;
        m.apply(output("a", &"x".repeat(200)));
        m.body_width = 80;
        m.body_height = 10;
        // 200 chars / 61 per row = 4 wrapped rows.
        assert_eq!(log_text_width(80), 61);
        assert_eq!(wrap_chunks(&"x".repeat(200), log_text_width(80)).len(), 4);
        // Scrolling is bounded by the wrapped height: 1 header + 4 rows = 5.
        assert_eq!(m.max_list_scroll(), 0, "5 rows fit in a 10-row viewport");
        m.body_height = 2;
        assert_eq!(
            m.max_list_scroll(),
            3,
            "5 wrapped rows overflow a 2-row viewport"
        );
    }

    #[test]
    fn expand_all_toggles() {
        let mut m = Model::default();
        m.apply(state("a", BuildState::Building));
        m.apply(state("b", BuildState::Building));
        m.on_key(key('a'));
        assert!(m.services.iter().all(|r| r.expanded));
        m.on_key(key('a'));
        assert!(m.services.iter().all(|r| !r.expanded));
    }
}
