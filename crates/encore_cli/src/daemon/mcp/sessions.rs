//! The sessions of clients of earlier revisions: what they subscribed to.
//!
//! The current revision keeps no session, and the server keeps none for its
//! clients: a request says all it needs. A client of an earlier revision has
//! no such request for what it wants to hear of. It subscribes with
//! `resources/subscribe`, one request, and hears on a GET stream, another,
//! with nothing in it to say what for. So its `initialize` begins a session,
//! whose id it sends with each request after (`Mcp-Session-Id`), and the
//! session holds what the client said it is and what it subscribed to.
//! Nothing else: every request of a session is answered as one with none
//! would be.
//!
//! Sessions are kept in memory. The daemon restarting ends them, and a client
//! that sends the id of one that has ended is answered 404, which those
//! revisions have it answer by initializing again. One that has gone unused
//! for a day, with no stream open, is forgotten.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::watch;

use super::clients::ClientInfo;

/// The header a session's id is sent in, both ways.
pub(super) const HEADER: &str = "mcp-session-id";

/// How long a session with no stream open is kept unused.
const IDLE: Duration = Duration::from_secs(24 * 60 * 60);

/// The sessions there are, by id.
#[derive(Default)]
pub(super) struct Sessions {
    open: Mutex<HashMap<String, Arc<Session>>>,
}

/// One client's session.
pub(super) struct Session {
    /// What the client said it is, in `initialize`.
    pub(super) client: Option<ClientInfo>,
    /// The workspaces it is subscribed to: each one's URI, and its app root.
    subscribed: watch::Sender<HashMap<String, PathBuf>>,
    /// When a request last came in it.
    used: Mutex<Instant>,
}

impl Sessions {
    /// Begins a session for `client`, returning its id. Forgets the sessions
    /// no longer in use.
    pub(super) fn begin(&self, client: Option<ClientInfo>) -> String {
        let id = new_id();
        let session = Session {
            client,
            subscribed: watch::channel(HashMap::new()).0,
            used: Mutex::new(Instant::now()),
        };
        let mut open = self.open.lock().expect("MCP sessions poisoned");
        open.retain(|_, session| session.in_use());
        open.insert(id.clone(), Arc::new(session));
        id
    }

    /// The session `id` names, if it has not ended, noted as used just now.
    pub(super) fn get(&self, id: &str) -> Option<Arc<Session>> {
        let session = self
            .open
            .lock()
            .expect("MCP sessions poisoned")
            .get(id)
            .cloned()?;
        *session.used.lock().expect("MCP session poisoned") = Instant::now();
        Some(session)
    }

    /// Ends the session `id` names, returning whether there was one. A stream
    /// open in it ends.
    pub(super) fn end(&self, id: &str) -> bool {
        self.open
            .lock()
            .expect("MCP sessions poisoned")
            .remove(id)
            .is_some()
    }
}

impl Session {
    /// Whether the session is to be kept: a stream is open in it, or a
    /// request came in it lately.
    fn in_use(&self) -> bool {
        self.subscribed.receiver_count() > 0
            || self.used.lock().expect("MCP session poisoned").elapsed() < IDLE
    }

    /// Subscribes the session to the workspace at `uri`, whose app root is
    /// `root`.
    pub(super) fn subscribe(&self, uri: String, root: PathBuf) {
        self.subscribed.send_if_modified(|subscribed| {
            subscribed.insert(uri, root.clone()).as_ref() != Some(&root)
        });
    }

    pub(super) fn unsubscribe(&self, uri: &str) {
        self.subscribed
            .send_if_modified(|subscribed| subscribed.remove(uri).is_some());
    }

    /// What the session is subscribed to, as it changes. It stops changing
    /// when the session ends.
    pub(super) fn subscriptions(&self) -> watch::Receiver<HashMap<String, PathBuf>> {
        self.subscribed.subscribe()
    }
}

/// A session id nobody can guess: 128 random bits, in hex.
fn new_id() -> String {
    use ring::rand::SecureRandom as _;
    let mut bytes = [0u8; 16];
    ring::rand::SystemRandom::new()
        .fill(&mut bytes)
        .expect("the system's random number generator works");
    hex::encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_is_found_by_its_id_until_it_ends() {
        let sessions = Sessions::default();
        let id = sessions.begin(None);
        assert_eq!(id.len(), 32);
        assert_ne!(sessions.begin(None), id, "ids are not reused");
        assert!(sessions.get(&id).is_some());
        assert!(sessions.end(&id));
        assert!(sessions.get(&id).is_none());
        assert!(!sessions.end(&id));
    }

    #[test]
    fn a_stream_hears_what_its_session_subscribes_to_and_ends_with_it() {
        let sessions = Sessions::default();
        let id = sessions.begin(None);
        let session = sessions.get(&id).unwrap();
        let mut subscribed = session.subscriptions();
        session.subscribe(
            "encore://apps/shop/workspaces/default".into(),
            "/shop".into(),
        );
        assert!(subscribed.has_changed().unwrap());
        assert_eq!(subscribed.borrow_and_update().len(), 1);
        // Subscribing again to the same is no change.
        session.subscribe(
            "encore://apps/shop/workspaces/default".into(),
            "/shop".into(),
        );
        assert!(!subscribed.has_changed().unwrap());
        session.unsubscribe("encore://apps/shop/workspaces/default");
        assert!(subscribed.borrow_and_update().is_empty());

        sessions.end(&id);
        drop(session);
        assert!(subscribed.has_changed().is_err(), "the session ended");
    }
}
