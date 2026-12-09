//! The propagation check (`encore_gateway` ADR 0003): whether a service
//! carries the context of the request it handles through to the calls it
//! makes for it.
//!
//! Wherever Encore hands a service a request, it gives the request's
//! `tracestate` the **mark**, a member `encore=r`, or `encore=rc` when the
//! request carries Request Context fields ([`with_mark`]). A span's children
//! inherit its `tracestate`, and every SDK's W3C propagator sends it on, so a
//! service that carries its request's context through to its client sends
//! the mark back on its calls. Egress, and locally the run proxy,
//! [`classify`] each call by it, and report a call that lost its context
//! through a [`Reporter`]. A call is never refused for it.
//!
//! Everything here is pure, so the gateway, the run proxy and the SDK core
//! share it.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::semconv::value::encore_propagation;

/// The `tracestate` member key of the mark.
pub const MARK_KEY: &str = "encore";

/// The mark of a request without Request Context fields.
pub const MARK_REQUEST: &str = "r";

/// The mark of a request with Request Context fields: a call made for it
/// should carry them too.
pub const MARK_REQUEST_WITH_CONTEXT: &str = "rc";

/// The header name prefix of a Request Context field, as
/// `encore_reqauth::reqctx` defines the wire format: what tells a request
/// carries fields.
pub const CONTEXT_HEADER_PREFIX: &str = "x-encore-meta-ctx-";

/// The Pub/Sub attribute name prefix of a Request Context field, as
/// `encore_reqauth::reqctx` defines it: what tells a message carries fields.
pub const CONTEXT_ATTRIBUTE_PREFIX: &str = "encore_ctx_";

/// The Request Context field Encore itself declares under test: the id of
/// the test a call or a message was made for, which travels with everything
/// the test causes (`x-encore-meta-ctx-encore-test`, and on messages
/// `encore_ctx_encore-test`), so that what the app did for a test can be
/// found. No app declares a field of an `encore-` name.
pub const TEST_FIELD: &str = "encore-test";

/// The most members a `tracestate` has (W3C Trace Context).
const MAX_MEMBERS: usize = 32;

/// The mark of a request, as it carries Request Context fields or not.
pub fn mark(carries_context: bool) -> &'static str {
    if carries_context {
        MARK_REQUEST_WITH_CONTEXT
    } else {
        MARK_REQUEST
    }
}

/// Whether `name`, a header name in lowercase, is a Request Context field's.
pub fn is_context_header(name: &str) -> bool {
    name.starts_with(CONTEXT_HEADER_PREFIX)
}

/// Whether `name`, a Pub/Sub message attribute, is a Request Context
/// field's.
pub fn is_context_attribute(name: &str) -> bool {
    name.starts_with(CONTEXT_ATTRIBUTE_PREFIX)
}

/// `tracestate`, a request's `tracestate` if it has one, with the mark of a
/// request that carries Request Context fields or not. As W3C Trace Context
/// has a vendor update its member: the mark goes first, any `encore` member
/// the request came with is replaced, the other members follow in their
/// order, and members past the 32 a `tracestate` may have are dropped from
/// the end. Empty members are dropped; the others are kept as they are.
pub fn with_mark(tracestate: Option<&str>, carries_context: bool) -> String {
    let mut out = format!("{MARK_KEY}={}", mark(carries_context));
    let others = tracestate
        .into_iter()
        .flat_map(|s| s.split(','))
        .map(str::trim)
        .filter(|m| !m.is_empty() && member_key(m) != MARK_KEY)
        .take(MAX_MEMBERS - 1);
    for member in others {
        out.push(',');
        out.push_str(member);
    }
    out
}

/// The value of the mark in `tracestate`, if it has one.
pub fn mark_of(tracestate: &str) -> Option<&str> {
    tracestate
        .split(',')
        .map(str::trim)
        .find_map(|m| m.split_once('=').filter(|(k, _)| k.trim() == MARK_KEY))
        .map(|(_, v)| v.trim())
}

/// A list member's key: what precedes its `=`.
fn member_key(member: &str) -> &str {
    member.split_once('=').map_or(member, |(k, _)| k).trim()
}

/// How a call carried its request's context, as [`classify`] judges it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Verdict {
    /// No `traceparent`: the client is not instrumented.
    Untraced,
    /// A `traceparent` without the mark: the call started a trace of its
    /// own; the context was dropped between handler and client.
    Detached,
    /// The mark says the request had Request Context fields, and the call
    /// carries none: the trace propagates, the fields do not.
    ContextDropped,
    /// The mark, and fields where it says the request had them.
    Propagated,
}

impl Verdict {
    /// As `encore.propagation` has it.
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Untraced => encore_propagation::UNTRACED,
            Verdict::Detached => encore_propagation::DETACHED,
            Verdict::ContextDropped => encore_propagation::CONTEXT_DROPPED,
            Verdict::Propagated => encore_propagation::PROPAGATED,
        }
    }

    /// Whether the call lost its request's context, and is reported.
    pub fn is_broken(self) -> bool {
        self != Verdict::Propagated
    }

    /// What a call with this verdict says about the service that made it,
    /// for the warning about it.
    pub fn explain(self) -> &'static str {
        match self {
            Verdict::Untraced => {
                "a service called another without trace context: its HTTP client is not \
                 instrumented, so the call's trace and Request Context are lost"
            }
            Verdict::Detached => {
                "a service called another in a trace of its own: the context of the request it \
                 was handling did not reach its HTTP client, or it called outside any request, \
                 so the call's trace and Request Context are lost"
            }
            Verdict::ContextDropped => {
                "a service called another without its request's Request Context: the trace \
                 propagates and the fields do not, as its HTTP client does not inject them"
            }
            Verdict::Propagated => "a service's call carried its request's context",
        }
    }
}

impl std::fmt::Display for Verdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How a call carried the context of the request it was made for: whether it
/// has a valid `traceparent`, its `tracestate` (all of the call's, joined),
/// and whether it carries any Request Context field.
pub fn classify(traceparent: bool, tracestate: Option<&str>, carries_context: bool) -> Verdict {
    if !traceparent {
        return Verdict::Untraced;
    }
    match tracestate.and_then(mark_of) {
        Some(MARK_REQUEST) => Verdict::Propagated,
        Some(MARK_REQUEST_WITH_CONTEXT) if carries_context => Verdict::Propagated,
        Some(MARK_REQUEST_WITH_CONTEXT) => Verdict::ContextDropped,
        // No mark, or one the edge never sets: the context the call carries
        // is not the one its request was handed, so a mark overwritten or
        // garbled cannot hide a lost context.
        _ => Verdict::Detached,
    }
}

/// How often the same broken call is reported again.
pub const REPORT_EVERY: Duration = Duration::from_secs(10 * 60);

/// How many distinct broken calls a [`Reporter`] remembers.
pub const REMEMBERED_CALLS: usize = 1024;

/// Decides when a broken call is reported, so a service that drops its
/// context on every call does not flood the logs: the first of a caller's
/// calls to a callee's path with a verdict is reported, then at most once
/// every [`REPORT_EVERY`], with how many there were since the last report.
/// Calls in the last interval are counted in the next report, if there is
/// one.
///
/// It remembers at most [`REMEMBERED_CALLS`] calls; past that, those last
/// reported longest ago are forgotten, and reported afresh if seen again.
#[derive(Debug)]
pub struct Reporter {
    every: Duration,
    capacity: usize,
    seen: Mutex<HashMap<CallKey, Seen>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CallKey {
    caller: Option<String>,
    callee: String,
    path: String,
    verdict: Verdict,
}

#[derive(Debug, Clone, Copy)]
struct Seen {
    /// When the call was last reported.
    reported: Instant,
    /// How many times it was made since, unreported.
    since: u64,
}

impl Default for Reporter {
    fn default() -> Self {
        Self::new(REPORT_EVERY, REMEMBERED_CALLS)
    }
}

impl Reporter {
    /// Reports a call again at most once `every`, remembering at most
    /// `capacity` calls.
    pub fn new(every: Duration, capacity: usize) -> Self {
        Reporter {
            every,
            capacity: capacity.max(1),
            seen: Mutex::default(),
        }
    }

    /// Notes a call from `caller`, if known, to `path` on `callee` judged
    /// `verdict`, at `now`. Returns how many such calls to report, this one
    /// included, when it is time to report them; none otherwise.
    pub fn note(
        &self,
        caller: Option<&str>,
        callee: &str,
        path: &str,
        verdict: Verdict,
        now: Instant,
    ) -> Option<u64> {
        let key = CallKey {
            caller: caller.map(str::to_string),
            callee: callee.to_string(),
            path: path.to_string(),
            verdict,
        };
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = seen.get_mut(&key) {
            entry.since += 1;
            if now.saturating_duration_since(entry.reported) < self.every {
                return None;
            }
            let count = entry.since;
            *entry = Seen {
                reported: now,
                since: 0,
            };
            return Some(count);
        }
        if seen.len() >= self.capacity {
            self.forget(&mut seen, now);
        }
        seen.insert(
            key,
            Seen {
                reported: now,
                since: 0,
            },
        );
        Some(1)
    }

    /// Makes room for a call: forgets those not reported within the
    /// interval, which are reported afresh anyway when seen again, and if
    /// that frees nothing, the one reported longest ago.
    fn forget(&self, seen: &mut HashMap<CallKey, Seen>, now: Instant) {
        seen.retain(|_, s| now.saturating_duration_since(s.reported) < self.every);
        if seen.len() < self.capacity {
            return;
        }
        let oldest = seen
            .iter()
            .min_by_key(|(_, s)| s.reported)
            .map(|(k, _)| k.clone());
        if let Some(oldest) = oldest {
            seen.remove(&oldest);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mark_goes_first_and_replaces_any_other() {
        assert_eq!(with_mark(None, false), "encore=r");
        assert_eq!(with_mark(Some(""), true), "encore=rc");
        assert_eq!(
            with_mark(Some("congo=t61rcWkgMzE, rojo=00f067aa0ba902b7"), false),
            "encore=r,congo=t61rcWkgMzE,rojo=00f067aa0ba902b7"
        );
        assert_eq!(
            with_mark(Some("rojo=1,encore=r,,congo=2"), true),
            "encore=rc,rojo=1,congo=2"
        );
        assert_eq!(with_mark(Some("encore=rc"), false), "encore=r");
    }

    #[test]
    fn a_full_tracestate_drops_members_from_the_end() {
        let members: Vec<String> = (0..32).map(|i| format!("k{i}=v")).collect();
        let marked = with_mark(Some(&members.join(",")), false);
        let marked: Vec<&str> = marked.split(',').collect();
        assert_eq!(marked.len(), 32);
        assert_eq!(marked[0], "encore=r");
        assert_eq!(marked[1], "k0=v");
        assert_eq!(marked[31], "k30=v");
    }

    #[test]
    fn the_mark_is_read_wherever_it_is() {
        assert_eq!(mark_of("encore=r"), Some("r"));
        assert_eq!(mark_of("rojo=1, encore=rc"), Some("rc"));
        assert_eq!(mark_of("rojo=1"), None);
        assert_eq!(mark_of("encored=r"), None);
        assert_eq!(mark_of(""), None);
    }

    #[test]
    fn calls_are_classified_by_the_mark() {
        use Verdict::*;
        assert_eq!(classify(false, Some("encore=rc"), true), Untraced);
        assert_eq!(classify(true, None, false), Detached);
        assert_eq!(classify(true, Some("rojo=1"), true), Detached);
        assert_eq!(classify(true, Some("encore=rc"), false), ContextDropped);
        assert_eq!(classify(true, Some("encore=rc"), true), Propagated);
        assert_eq!(classify(true, Some("rojo=1,encore=r"), false), Propagated);
        // A service may set fields of its own on a call.
        assert_eq!(classify(true, Some("encore=r"), true), Propagated);
        // A mark the edge never sets hides nothing.
        assert_eq!(classify(true, Some("encore=garbage"), false), Detached);
        assert_eq!(classify(true, Some("encore=garbage"), true), Detached);
        assert!(!Propagated.is_broken());
        for broken in [Untraced, Detached, ContextDropped] {
            assert!(broken.is_broken());
        }
        assert_eq!(ContextDropped.to_string(), "context_dropped");
    }

    #[test]
    fn prefixes_tell_request_context() {
        assert_eq!(mark(true), "rc");
        assert_eq!(mark(false), "r");
        assert!(is_context_header("x-encore-meta-ctx-user"));
        assert!(!is_context_header("x-encore-meta-caller"));
        assert!(is_context_attribute("encore_ctx_user"));
        assert!(!is_context_attribute("encore_traceparent"));
    }

    #[test]
    fn a_call_is_reported_first_then_once_an_interval_with_a_count() {
        let reporter = Reporter::new(Duration::from_secs(600), 16);
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let note =
            |caller, verdict, secs| reporter.note(caller, "billing", "/charge", verdict, at(secs));

        assert_eq!(note(None, Verdict::Detached, 0), Some(1));
        assert_eq!(note(None, Verdict::Detached, 1), None);
        assert_eq!(note(None, Verdict::Detached, 599), None);
        // Another verdict, or caller, is another call.
        assert_eq!(note(None, Verdict::Untraced, 2), Some(1));
        assert_eq!(note(Some("api:a.B"), Verdict::Detached, 3), Some(1));
        // The interval is over: the two since, and this one.
        assert_eq!(note(None, Verdict::Detached, 600), Some(3));
        assert_eq!(note(None, Verdict::Detached, 601), None);
        assert_eq!(note(None, Verdict::Detached, 1200), Some(2));
    }

    #[test]
    fn a_reporter_remembers_a_bounded_number_of_calls() {
        let reporter = Reporter::new(Duration::from_secs(600), 2);
        let now = Instant::now();
        let note = |path, at| reporter.note(None, "billing", path, Verdict::Detached, at);

        assert_eq!(note("/a", now), Some(1));
        assert_eq!(note("/b", now + Duration::from_secs(1)), Some(1));
        // Full: `/a`, reported longest ago, is forgotten for `/c`.
        assert_eq!(note("/c", now + Duration::from_secs(2)), Some(1));
        assert_eq!(reporter.seen.lock().unwrap().len(), 2);
        assert_eq!(note("/b", now + Duration::from_secs(3)), None);
        assert_eq!(note("/a", now + Duration::from_secs(4)), Some(1));
    }
}
