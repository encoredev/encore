//! A publisher: publishes to any of several nsqds.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::lookup::{LOOKUP_INTERVAL, Lookup};
use crate::producer::{Producer, PublishError};
use crate::protocol::Command;
use crate::{InvalidName, Source, Task};

/// How long a publish waits for a broker to be connected, when none is,
/// before it fails: long enough for one to reconnect after it dropped the
/// connection, or refused a message, which ends it.
pub const CONNECT_WAIT: Duration = Duration::from_secs(5);

/// How many times a message is sent, at most, while no broker acknowledges
/// it: as v1. A message sent again after its connection ended may have been
/// published the first time, and is then published twice; delivery is at
/// least once, and the envelope's id is the same.
const MAX_SENDS: usize = 3;

/// Publishes to any of several nsqds: each publish to the next connected one
/// in turn. The nsqds are given, or found through nsqlookupd, which is asked
/// again every [`LOOKUP_INTERVAL`].
pub struct Publisher {
    inner: Arc<Inner>,
    _lookup: Option<Task>,
}

struct Inner {
    sources: Vec<Source>,
    /// The nsqds given, and those nsqlookupd knows of, by address.
    producers: RwLock<Vec<Arc<Producer>>>,
    /// Where the next publish starts looking for a connected nsqd.
    next: AtomicUsize,
    /// Notified each time a producer connects.
    on_connect: Arc<Notify>,
}

impl std::fmt::Debug for Publisher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Publisher")
            .field("sources", &self.inner.sources)
            .finish()
    }
}

impl Publisher {
    pub fn new(sources: Vec<Source>) -> Publisher {
        let on_connect = Arc::new(Notify::new());
        let mut producers = Vec::new();
        let mut lookupds = Vec::new();
        for source in &sources {
            match source {
                Source::Nsqd(addr) => producers.push(Arc::new(Producer::notifying(
                    addr.clone(),
                    Some(on_connect.clone()),
                ))),
                Source::Lookupd(url) => lookupds.push(url.clone()),
            }
        }
        let inner = Arc::new(Inner {
            sources,
            producers: RwLock::new(producers),
            next: AtomicUsize::new(0),
            on_connect,
        });
        let lookup = (!lookupds.is_empty()).then(|| Task::spawn(discover(inner.clone(), lookupds)));
        Publisher {
            inner,
            _lookup: lookup,
        }
    }

    /// Publishes `bodies` to `topic`: one with a PUB, more with one MPUB,
    /// which a broker takes or refuses whole. Answered once a broker has
    /// acknowledged them, or with why none did.
    pub async fn publish(&self, topic: &str, mut bodies: Vec<Bytes>) -> Result<(), PublishError> {
        InvalidName::check(topic)?;
        let cmd = match bodies.len() {
            0 => return Ok(()),
            1 => Command::Pub {
                topic: topic.to_string(),
                body: bodies.pop().expect("one body"),
            },
            _ => Command::Mpub {
                topic: topic.to_string(),
                messages: bodies,
            },
        };
        let mut sends = 0;
        let mut unanswered = None;
        let mut deadline = Instant::now() + CONNECT_WAIT;
        loop {
            // A broker that connects from here on is tried.
            let connected = self.inner.on_connect.notified();
            tokio::pin!(connected);
            connected.as_mut().enable();

            let producers = self.inner.producers.read().unwrap().clone();
            let first = self.inner.next.fetch_add(1, Ordering::Relaxed);
            for i in 0..producers.len() {
                let producer = &producers[(first + i) % producers.len()];
                if !producer.is_connected() {
                    continue;
                }
                match producer.send(cmd.clone()).await {
                    Ok(()) => return Ok(()),
                    Err(err @ PublishError::Refused { .. }) => return Err(err),
                    Err(PublishError::NotSent { .. }) => {}
                    // Unanswered, or failed to store: sent again, to the
                    // next broker connected.
                    Err(err) => {
                        sends += 1;
                        if sends >= MAX_SENDS {
                            return Err(err);
                        }
                        unanswered = Some(err);
                        deadline = Instant::now() + CONNECT_WAIT;
                    }
                }
            }
            if tokio::time::timeout_at(deadline, connected).await.is_err() {
                return Err(unanswered.unwrap_or_else(|| PublishError::NotConnected {
                    brokers: self.brokers(),
                    waited: CONNECT_WAIT,
                }));
            }
        }
    }

    /// The brokers it publishes to, as an error names them.
    fn brokers(&self) -> String {
        match self.inner.sources.as_slice() {
            [Source::Nsqd(addr)] => format!("the NSQ broker at {addr}"),
            [Source::Lookupd(url)] => format!("any NSQ broker nsqlookupd at {url} knows of"),
            sources => {
                let names: Vec<String> = sources
                    .iter()
                    .map(|source| match source {
                        Source::Nsqd(addr) => addr.clone(),
                        Source::Lookupd(url) => format!("those nsqlookupd at {url} knows of"),
                    })
                    .collect();
                format!("any of the NSQ brokers at {}", names.join(", "))
            }
        }
    }
}

/// Keeps a producer for each nsqd nsqlookupd knows of, and none for one it
/// no longer does: once every nsqlookupd has answered without it.
async fn discover(inner: Arc<Inner>, lookupds: Vec<String>) {
    let lookup = Lookup::new();
    let given: Vec<String> = inner
        .sources
        .iter()
        .filter_map(|source| match source {
            Source::Nsqd(addr) => Some(addr.clone()),
            Source::Lookupd(_) => None,
        })
        .collect();
    loop {
        if let Some(listing) = lookup.listing(&lookupds, None).await {
            let mut producers = inner.producers.write().unwrap();
            // An nsqlookupd did not answer: those there are stay.
            let previous: Vec<String> = if listing.complete {
                Vec::new()
            } else {
                producers.iter().map(|p| p.addr().to_string()).collect()
            };
            let mut have: HashMap<String, Arc<Producer>> = producers
                .drain(..)
                .map(|p| (p.addr().to_string(), p))
                .collect();
            let mut keep: Vec<Arc<Producer>> = Vec::new();
            for addr in given.iter().chain(&previous).chain(&listing.nsqds) {
                if keep.iter().any(|p| p.addr() == addr) {
                    continue;
                }
                keep.push(have.remove(addr).unwrap_or_else(|| {
                    Arc::new(Producer::notifying(
                        addr.clone(),
                        Some(inner.on_connect.clone()),
                    ))
                }));
            }
            *producers = keep;
        }
        tokio::time::sleep(LOOKUP_INTERVAL).await;
    }
}
