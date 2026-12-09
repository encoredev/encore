//! The IDs of relays: one for each public request this gateway relays to
//! another container's, and a record of those it has served from others, so it
//! serves each once.
//!
//! A relay's signature covers its ID ([`MetaKey::RelayId`]), so a captured
//! relay cannot be given another, and a signature verifies only within
//! [`MAX_SKEW`] of when it was made, so once an ID has been remembered for
//! twice that, no relay carrying it can verify again and it is forgotten.
//!
//! [`MetaKey::RelayId`]: encore_reqauth::meta::MetaKey::RelayId

use std::collections::hash_map::RandomState;
use std::collections::{HashSet, VecDeque};
use std::hash::BuildHasher;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// How far from its making a call's signature still verifies
/// (`encore_reqauth::svcauth`).
const MAX_SKEW: Duration = Duration::from_secs(120);

/// How long a relay's ID is remembered: from the earliest a relay carrying it
/// can verify to the latest, with a second to spare for the clock reading the
/// signature was checked at.
const REMEMBERED: Duration = Duration::from_secs(2 * MAX_SKEW.as_secs() + 1);

/// The header a relay's ID goes in.
pub(super) const RELAY_ID_HEADER: &str = "x-encore-relay-id";

pub(super) struct RelayIds {
    /// What sets this gateway's IDs apart from every other's: random, drawn
    /// once.
    prefix: u64,
    next: AtomicU64,
    served: Mutex<Served>,
}

#[derive(Default)]
struct Served {
    ids: HashSet<String>,
    /// The IDs in `ids`, oldest first, with when each was served.
    order: VecDeque<(Instant, String)>,
}

impl RelayIds {
    pub(super) fn new() -> Self {
        RelayIds {
            prefix: RandomState::new().hash_one(Instant::now()),
            next: AtomicU64::new(0),
            served: Mutex::new(Served::default()),
        }
    }

    /// The ID of the next relay this gateway sends.
    pub(super) fn next(&self) -> String {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        format!("{:016x}-{n}", self.prefix)
    }

    /// Whether a relay with `id` is one not served before, at `now`, which it
    /// is from then on.
    pub(super) fn first(&self, id: &str, now: Instant) -> bool {
        let mut served = self.served.lock().unwrap_or_else(|e| e.into_inner());
        while let Some((at, _)) = served.order.front() {
            if now.saturating_duration_since(*at) < REMEMBERED {
                break;
            }
            let (_, expired) = served.order.pop_front().expect("checked above");
            served.ids.remove(&expired);
        }
        if !served.ids.insert(id.to_string()) {
            return false;
        }
        served.order.push_back((now, id.to_string()));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_relay_is_served_once_until_no_copy_of_it_can_verify() {
        let ids = RelayIds::new();
        let start = Instant::now();
        let id = ids.next();
        assert!(ids.first(&id, start));
        assert!(!ids.first(&id, start + MAX_SKEW), "a replay is refused");
        assert!(ids.first(&ids.next(), start), "another relay is served");
        // By now its signature is too old to verify, so it is forgotten.
        assert!(ids.first(&id, start + REMEMBERED));
    }

    #[test]
    fn ids_differ_between_relays_and_gateways() {
        let (a, b) = (RelayIds::new(), RelayIds::new());
        assert_ne!(a.next(), a.next());
        assert_ne!(a.next(), b.next());
    }
}
