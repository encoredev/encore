//! What a test did with its browser, in order: the statements of the test
//! (**steps**, which its adapter reports), what they had the browser do
//! (**actions**, read off the protocol), the requests the pages made, and
//! what the pages said went wrong. Each is a [`Span`], and each but a step
//! is the child of what caused it.
//!
//! What caused a request can't be read off the page: nothing follows a click
//! through the promises and timers it sets off. A test does one thing at a
//! time, though, so a request is put down to the last thing the test had
//! the browser do: the action under way, or the last one done. A statement
//! that only waits or reads, as most that follow a click do, takes nothing
//! over. Before the first action, it is the statement under way.

use std::sync::Mutex;
use std::time::SystemTime;

use tokio::sync::mpsc;

/// A span's id, as a trace has it.
pub type SpanId = [u8; 8];

/// What a [`Span`] is of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A statement of the test, as its adapter reported it.
    Step,
    /// Something the test had the browser do: a click, a navigation, typing.
    Action,
    /// A request a page made.
    Request,
    /// Something a page said went wrong: an error on its console, an
    /// exception nothing caught, a request that failed before it was sent.
    Problem,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Step => "step",
            Kind::Action => "action",
            Kind::Request => "request",
            Kind::Problem => "problem",
        }
    }
}

/// One thing a test's browser did. See the module docs.
#[derive(Debug, Clone)]
pub struct Span {
    pub id: SpanId,
    /// What caused it. `None` for what the test itself is the cause of.
    pub parent: Option<SpanId>,
    pub kind: Kind,
    /// What it is, to read: `click button "Pay"`, `POST http://…/orders`.
    pub name: String,
    pub start: SystemTime,
    pub end: SystemTime,
    /// Why it failed, if it did.
    pub error: Option<String>,
    /// More of what it is, by attribute name.
    pub attributes: Vec<(String, String)>,
}

/// The timeline of one browser. Cheap to share: everything that sees the
/// browser do something writes to the one.
pub struct Timeline {
    state: Mutex<State>,
    /// Handed each span as it ends.
    sink: Option<mpsc::UnboundedSender<Span>>,
}

#[derive(Default)]
struct State {
    /// The steps under way, outermost first.
    steps: Vec<Span>,
    /// The actions under way.
    actions: Vec<Span>,
    /// The last action begun.
    last_action: Option<SpanId>,
    /// Every span that has ended, in the order they did.
    ended: Vec<Span>,
}

fn new_id() -> SpanId {
    loop {
        let id: SpanId = rand::random();
        if id != [0; 8] {
            return id;
        }
    }
}

/// A trace id of its own, for spans that have no trace to be in.
pub fn new_trace_id() -> [u8; 16] {
    loop {
        let id: [u8; 16] = rand::random();
        if id != [0; 16] {
            return id;
        }
    }
}

/// Reads a span id written as 16 hex digits.
pub fn parse_id(hex: &str) -> Option<SpanId> {
    if hex.len() != 16 {
        return None;
    }
    let mut id = [0u8; 8];
    for (i, byte) in id.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(id)
}

/// A span id as 16 hex digits.
pub fn hex_id(id: &SpanId) -> String {
    id.iter().map(|b| format!("{b:02x}")).collect()
}

impl Timeline {
    pub fn new(sink: Option<mpsc::UnboundedSender<Span>>) -> Self {
        Timeline {
            state: Mutex::default(),
            sink,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn end(&self, state: &mut State, mut span: Span, error: Option<String>) {
        span.end = SystemTime::now().max(span.start);
        if error.is_some() {
            span.error = error;
        }
        if let Some(sink) = &self.sink {
            let _ = sink.send(span.clone());
        }
        state.ended.push(span);
    }

    /// What something that happens now is put down to: see the module docs.
    fn cause(state: &State) -> Option<SpanId> {
        state
            .actions
            .last()
            .map(|action| action.id)
            .or(state.last_action)
            .or_else(|| state.steps.last().map(|step| step.id))
    }

    /// What a request or a problem that shows now is put down to.
    pub fn current(&self) -> Option<SpanId> {
        Self::cause(&self.lock())
    }

    /// A statement of the test began.
    pub fn begin_step(&self, name: String, attributes: Vec<(String, String)>) -> SpanId {
        let mut state = self.lock();
        let now = SystemTime::now();
        let id = new_id();
        let parent = state.steps.last().map(|step| step.id);
        state.steps.push(Span {
            id,
            parent,
            kind: Kind::Step,
            name,
            start: now,
            end: now,
            error: None,
            attributes,
        });
        id
    }

    /// Takes back the step `id`: what began was no statement of the test's,
    /// as a call that only names what the next one acts on. Nothing is
    /// recorded of it, and what began inside it is its parent's: the word
    /// that takes it back may come after the next statement has begun.
    pub fn discard_step(&self, id: SpanId) {
        let mut state = self.lock();
        let Some(at) = state.steps.iter().position(|step| step.id == id) else {
            return;
        };
        let gone = state.steps.remove(at);
        let State {
            steps,
            actions,
            ended,
            ..
        } = &mut *state;
        for span in steps.iter_mut().chain(actions).chain(ended) {
            if span.parent == Some(gone.id) {
                span.parent = gone.parent;
            }
        }
    }

    /// The step `id` ended, with `error` if it failed. Steps begun inside it
    /// that have not ended end with it.
    pub fn end_step(&self, id: SpanId, error: Option<String>) {
        let mut state = self.lock();
        let Some(at) = state.steps.iter().position(|step| step.id == id) else {
            return;
        };
        let inner: Vec<Span> = state.steps.drain(at..).collect();
        for (i, span) in inner.into_iter().enumerate().rev() {
            let error = if i == 0 { error.clone() } else { None };
            self.end(&mut state, span, error);
        }
    }

    /// The test had the browser begin something.
    pub fn begin_action(&self, name: String, attributes: Vec<(String, String)>) -> SpanId {
        let mut state = self.lock();
        let now = SystemTime::now();
        let id = new_id();
        let parent = state.steps.last().map(|step| step.id);
        state.actions.push(Span {
            id,
            parent,
            kind: Kind::Action,
            name,
            start: now,
            end: now,
            error: None,
            attributes,
        });
        state.last_action = Some(id);
        id
    }

    /// Renames the action `id` while it is under way, as when what is typed
    /// grows.
    pub fn rename_action(&self, id: SpanId, name: String) {
        let mut state = self.lock();
        if let Some(action) = state.actions.iter_mut().find(|action| action.id == id) {
            action.name = name;
        }
    }

    /// The action `id` is done.
    pub fn end_action(&self, id: SpanId, error: Option<String>) {
        let mut state = self.lock();
        let Some(at) = state.actions.iter().position(|action| action.id == id) else {
            return;
        };
        let span = state.actions.remove(at);
        self.end(&mut state, span, error);
    }

    /// A request a page makes, begun now: its id and what it is put down to.
    /// Ended with [`end_request`](Self::end_request).
    pub fn begin_request(&self) -> (SpanId, Option<SpanId>, SystemTime) {
        (new_id(), self.current(), SystemTime::now())
    }

    /// A request begun with [`begin_request`](Self::begin_request) was
    /// answered, or failed.
    #[allow(clippy::too_many_arguments)]
    pub fn end_request(
        &self,
        id: SpanId,
        parent: Option<SpanId>,
        start: SystemTime,
        name: String,
        error: Option<String>,
        attributes: Vec<(String, String)>,
    ) {
        let mut state = self.lock();
        let span = Span {
            id,
            parent,
            kind: Kind::Request,
            name,
            start,
            end: start,
            error: None,
            attributes,
        };
        self.end(&mut state, span, error);
    }

    /// A page said something went wrong.
    pub fn problem(&self, name: String, message: String, attributes: Vec<(String, String)>) {
        let mut state = self.lock();
        let now = SystemTime::now();
        let span = Span {
            id: new_id(),
            parent: Self::cause(&state),
            kind: Kind::Problem,
            name,
            start: now,
            end: now,
            error: None,
            attributes,
        };
        self.end(&mut state, span, Some(message));
    }

    /// Ends what is still under way, and returns every span, oldest first.
    pub fn finish(&self) -> Vec<Span> {
        let mut state = self.lock();
        let actions = std::mem::take(&mut state.actions);
        for span in actions {
            self.end(&mut state, span, None);
        }
        let steps = std::mem::take(&mut state.steps);
        for span in steps.into_iter().rev() {
            self.end(&mut state, span, None);
        }
        let mut spans = state.ended.clone();
        spans.sort_by_key(|span| span.start);
        spans
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_is_put_down_to_the_last_thing_the_test_did() {
        let timeline = Timeline::new(None);
        assert_eq!(timeline.current(), None);

        let step = timeline.begin_step("page.click()".into(), vec![]);
        // The statement has done nothing with the browser yet.
        assert_eq!(timeline.current(), Some(step));

        let click = timeline.begin_action("click".into(), vec![]);
        assert_eq!(timeline.current(), Some(click));
        timeline.end_action(click, None);
        timeline.end_step(step, None);
        // What the click set off goes on after the statement returned.
        assert_eq!(timeline.current(), Some(click));

        // A statement that only waits for it takes nothing over.
        let wait = timeline.begin_step("page.waitFor()".into(), vec![]);
        assert_eq!(timeline.current(), Some(click));
        timeline.end_step(wait, None);

        // The next thing the browser is had to do does.
        let next = timeline.begin_action("press Enter".into(), vec![]);
        assert_eq!(timeline.current(), Some(next));
        timeline.end_action(next, None);

        let spans = timeline.finish();
        let click = spans.iter().find(|span| span.id == click).unwrap();
        assert_eq!(click.parent, Some(step));
    }

    #[test]
    fn a_step_ends_the_steps_begun_inside_it() {
        let timeline = Timeline::new(None);
        let outer = timeline.begin_step("outer".into(), vec![]);
        let inner = timeline.begin_step("inner".into(), vec![]);
        timeline.end_step(outer, Some("failed".into()));
        let spans = timeline.finish();
        assert_eq!(spans.len(), 2);
        let of = |id| spans.iter().find(|span| span.id == id).unwrap();
        assert_eq!(of(outer).error.as_deref(), Some("failed"));
        assert_eq!(of(inner).error, None);
        assert_eq!(of(inner).parent, Some(outer));
    }

    #[test]
    fn a_step_taken_back_leaves_what_began_inside_it() {
        let timeline = Timeline::new(None);
        let outer = timeline.begin_step("test.step()".into(), vec![]);
        // `page.locator("#x")`: begun as a step, then found to be none, but
        // not before the statement on what it gave has begun.
        let naming = timeline.begin_step("page.locator()".into(), vec![]);
        let click = timeline.begin_step("page.locator().click()".into(), vec![]);
        timeline.discard_step(naming);
        timeline.end_step(click, None);
        timeline.end_step(outer, None);

        let spans = timeline.finish();
        assert_eq!(spans.len(), 2);
        let click = spans.iter().find(|span| span.id == click).unwrap();
        assert_eq!(click.parent, Some(outer));
    }

    #[test]
    fn ids_read_back_from_hex() {
        let id = new_id();
        assert_eq!(parse_id(&hex_id(&id)), Some(id));
        assert_eq!(parse_id("xyz"), None);
    }
}
