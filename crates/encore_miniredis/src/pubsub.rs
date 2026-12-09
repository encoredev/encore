/// Pub/Sub message delivery infrastructure.
///
/// Channels, patterns and payloads are kept as raw bytes, as in Redis:
/// publishers may send any binary payload (compressed or serialized data).
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use tokio::sync::mpsc;

use crate::keys::glob_match_bytes;

/// A message delivered to a pub/sub subscriber.
pub struct PubsubMessage {
    /// "message" or "pmessage"
    pub kind: &'static str,
    /// The pattern that matched (for pmessage only)
    pub pattern: Option<Bytes>,
    /// The channel the message was published to
    pub channel: Bytes,
    /// The message payload
    pub data: Bytes,
}

/// Per-subscriber state: channels, patterns, and message sender.
pub struct SubscriberInner {
    pub channels: HashSet<Bytes>,
    pub patterns: Vec<Bytes>,
    pub tx: mpsc::UnboundedSender<PubsubMessage>,
}

/// Handle to a subscriber, stored in the global registry.
pub type SubscriberHandle = Arc<Mutex<SubscriberInner>>;

/// Global pub/sub subscriber registry.
pub struct PubsubRegistry {
    subscribers: Vec<SubscriberHandle>,
}

impl Default for PubsubRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl PubsubRegistry {
    pub fn new() -> Self {
        PubsubRegistry {
            subscribers: Vec::new(),
        }
    }

    pub fn add(&mut self, handle: SubscriberHandle) {
        self.subscribers.push(handle);
    }

    pub fn remove(&mut self, handle: &SubscriberHandle) {
        self.subscribers.retain(|s| !Arc::ptr_eq(s, handle));
    }

    /// Publish a message to all matching subscribers. Returns total delivery count.
    pub fn publish(&self, channel: &[u8], message: &[u8]) -> i64 {
        let channel = Bytes::copy_from_slice(channel);
        let message = Bytes::copy_from_slice(message);
        let mut count = 0i64;
        for sub in &self.subscribers {
            let inner = sub.lock().unwrap();
            // Check direct channel subscription
            if inner.channels.contains(&channel) {
                let _ = inner.tx.send(PubsubMessage {
                    kind: "message",
                    pattern: None,
                    channel: channel.clone(),
                    data: message.clone(),
                });
                count += 1;
            }
            // Check pattern subscriptions
            for pattern in &inner.patterns {
                if glob_match_bytes(pattern, &channel) {
                    let _ = inner.tx.send(PubsubMessage {
                        kind: "pmessage",
                        pattern: Some(pattern.clone()),
                        channel: channel.clone(),
                        data: message.clone(),
                    });
                    count += 1;
                    break; // only one match per subscriber
                }
            }
        }
        count
    }

    /// Return all unique channels that have at least one subscriber, optionally filtered by pattern.
    pub fn active_channels(&self, pattern: Option<&[u8]>) -> Vec<Bytes> {
        let mut channels = HashSet::new();
        for sub in &self.subscribers {
            let inner = sub.lock().unwrap();
            for ch in &inner.channels {
                channels.insert(ch.clone());
            }
        }
        let mut result: Vec<Bytes> = if let Some(pat) = pattern {
            channels
                .into_iter()
                .filter(|ch| glob_match_bytes(pat, ch))
                .collect()
        } else {
            channels.into_iter().collect()
        };
        result.sort();
        result
    }

    /// Count subscribers for a specific channel (direct subscriptions only).
    pub fn numsub(&self, channel: &[u8]) -> i64 {
        let mut count = 0i64;
        for sub in &self.subscribers {
            let inner = sub.lock().unwrap();
            if inner.channels.contains(channel) {
                count += 1;
            }
        }
        count
    }

    /// Total number of pattern subscriptions across all subscribers.
    pub fn numpat(&self) -> i64 {
        let mut count = 0i64;
        for sub in &self.subscribers {
            let inner = sub.lock().unwrap();
            count += inner.patterns.len() as i64;
        }
        count
    }
}

/// Per-connection pub/sub context.
pub struct PubsubCtx {
    /// Shared handle registered in the global registry.
    pub handle: SubscriberHandle,
    /// Receiver for pub/sub messages.
    pub rx: mpsc::UnboundedReceiver<PubsubMessage>,
}

impl PubsubCtx {
    /// Create a new pub/sub context. Returns the context and registers it in the registry.
    pub fn new(registry: &mut PubsubRegistry) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let inner = SubscriberInner {
            channels: HashSet::new(),
            patterns: Vec::new(),
            tx,
        };
        let handle = Arc::new(Mutex::new(inner));
        registry.add(handle.clone());
        PubsubCtx { handle, rx }
    }

    /// Subscribe to a channel. Returns the total subscription count.
    pub fn subscribe(&self, channel: Bytes) -> usize {
        let mut inner = self.handle.lock().unwrap();
        inner.channels.insert(channel);
        inner.channels.len() + inner.patterns.len()
    }

    /// Unsubscribe from a channel. Returns the total subscription count.
    pub fn unsubscribe(&self, channel: &[u8]) -> usize {
        let mut inner = self.handle.lock().unwrap();
        inner.channels.remove(channel);
        inner.channels.len() + inner.patterns.len()
    }

    /// Subscribe to a pattern. Returns the total subscription count.
    pub fn psubscribe(&self, pattern: Bytes) -> usize {
        let mut inner = self.handle.lock().unwrap();
        inner.patterns.push(pattern);
        inner.channels.len() + inner.patterns.len()
    }

    /// Unsubscribe from a pattern. Returns the total subscription count.
    pub fn punsubscribe(&self, pattern: &[u8]) -> usize {
        let mut inner = self.handle.lock().unwrap();
        inner.patterns.retain(|p| p != pattern);
        inner.channels.len() + inner.patterns.len()
    }

    /// Get all subscribed channel names.
    pub fn channels(&self) -> Vec<Bytes> {
        let inner = self.handle.lock().unwrap();
        let mut channels: Vec<Bytes> = inner.channels.iter().cloned().collect();
        channels.sort();
        channels
    }

    /// Get all subscribed pattern strings.
    pub fn patterns(&self) -> Vec<Bytes> {
        let inner = self.handle.lock().unwrap();
        inner.patterns.clone()
    }

    /// Total subscription count (channels + patterns).
    pub fn total_count(&self) -> usize {
        let inner = self.handle.lock().unwrap();
        inner.channels.len() + inner.patterns.len()
    }
}
