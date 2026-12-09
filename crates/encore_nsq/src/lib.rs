//! An NSQ client for Encore's Pub/Sub, and the NSQ protocol it shares with
//! the local broker.
//!
//! - [`Publisher`] publishes to any of several nsqds, found directly or
//!   through nsqlookupd, and answers each publish once a broker has
//!   acknowledged it, or why none did.
//! - [`Consumer`] receives a topic's messages for a channel from every nsqd
//!   that has them.
//! - [`protocol`] is the wire format, for a client and a broker alike.
//!
//! Connections are tried again for as long as they are wanted, whatever
//! ended them, at most [`RECONNECT_MAX_WAIT`] apart.

use std::future::Future;
use std::time::Duration;

mod conn;
mod consumer;
mod lookup;
mod producer;
pub mod protocol;
mod publisher;

pub use consumer::{Consumer, ConsumerConfig, Message};
pub use producer::{ANSWER_TIMEOUT, Producer, PublishError};
pub use publisher::{CONNECT_WAIT, Publisher};

/// The longest wait between attempts to connect to a broker.
pub const RECONNECT_MAX_WAIT: Duration = Duration::from_secs(5);

/// A topic or channel name NSQ does not take: one that is not
/// `[.a-zA-Z0-9_-]`, 1 to 64 bytes with any `#ephemeral` marker. Commands
/// carry names unquoted, so one is checked before it is sent.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0:?} is not a valid NSQ topic or channel name")]
pub struct InvalidName(pub String);

impl InvalidName {
    /// `Ok` when `name` is valid.
    pub fn check(name: &str) -> Result<(), InvalidName> {
        if protocol::valid_name(name) {
            Ok(())
        } else {
            Err(InvalidName(name.to_string()))
        }
    }
}

/// Where to find nsqds.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Source {
    /// An nsqd's TCP address, `host:port`.
    Nsqd(String),
    /// An nsqlookupd's HTTP address, `http://host:port`: the nsqds it knows.
    Lookupd(String),
}

impl Source {
    /// An `http://` or `https://` address is an nsqlookupd's, as in v1;
    /// anything else an nsqd's.
    pub fn parse(addr: &str) -> Source {
        let addr = addr.trim();
        if addr.starts_with("http://") || addr.starts_with("https://") {
            Source::Lookupd(addr.trim_end_matches('/').to_string())
        } else {
            Source::Nsqd(addr.to_string())
        }
    }
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Source::Nsqd(addr) | Source::Lookupd(addr) => f.write_str(addr),
        }
    }
}

/// A task that is aborted when dropped.
pub(crate) struct Task(tokio::task::JoinHandle<()>);

impl Task {
    pub fn spawn(fut: impl Future<Output = ()> + Send + 'static) -> Task {
        Task(tokio::spawn(fut))
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The wait before connecting again: twice as long each time, from
/// [`Backoff::MIN`] to [`RECONNECT_MAX_WAIT`], and back to the start after a
/// connection that lasted.
pub(crate) struct Backoff {
    next: Duration,
}

impl Backoff {
    const MIN: Duration = Duration::from_millis(100);

    /// How long a connection must last for the wait to start over.
    const LASTED: Duration = Duration::from_secs(10);

    pub fn new() -> Self {
        Backoff { next: Self::MIN }
    }

    /// The wait after a connection that lasted `lasted`, or `None` for one
    /// that could not be made.
    pub fn after(&mut self, lasted: Option<Duration>) -> Duration {
        if lasted.is_some_and(|l| l >= Self::LASTED) {
            self.next = Self::MIN;
        }
        let wait = self.next;
        self.next = (self.next * 2).min(RECONNECT_MAX_WAIT);
        wait
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_http_address_is_a_lookupd_s() {
        assert_eq!(Source::parse("nsq:4150"), Source::Nsqd("nsq:4150".into()));
        assert_eq!(
            Source::parse(" http://lookupd:4161/ "),
            Source::Lookupd("http://lookupd:4161".into())
        );
        assert_eq!(
            Source::parse("https://lookupd"),
            Source::Lookupd("https://lookupd".into())
        );
    }

    #[test]
    fn the_wait_doubles_to_its_most_and_starts_over_after_a_lasting_connection() {
        let mut backoff = Backoff::new();
        let waits: Vec<_> = (0..8).map(|_| backoff.after(None)).collect();
        assert_eq!(waits[0], Duration::from_millis(100));
        assert_eq!(waits[1], Duration::from_millis(200));
        assert_eq!(*waits.last().unwrap(), RECONNECT_MAX_WAIT);
        assert_eq!(
            backoff.after(Some(Duration::from_secs(1))),
            RECONNECT_MAX_WAIT
        );
        assert_eq!(backoff.after(Some(Duration::from_secs(60))), Backoff::MIN);
    }
}
