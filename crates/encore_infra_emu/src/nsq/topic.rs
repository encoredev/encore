//! A topic: a named publish point that fans messages out to its channels.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use tokio::time::Instant;

use super::channel::{self, ChannelEvent, ChannelHandle, ChannelKey};
use super::error::{Error, Result};
use super::message::now_nanos;
use super::store::{Entry, LoadedChannel, Store, format_id};
use super::writer::{Write, Writer};
use super::{ChannelFilter, Description, Event, Filter, MAX_MESSAGE_SIZE, Observer, Published};

/// A topic. Publishing stores each message once, with a delivery on every
/// channel the topic has at that moment that takes it; a topic with no
/// channels keeps its messages as history only (nsqd drops them), which is
/// why subscriptions are created before anything is published.
pub struct Topic {
    name: String,
    store: Arc<Store>,
    writer: Writer,
    observer: Option<Observer>,
    paused: AtomicBool,
    channels: Mutex<BTreeMap<String, ChannelHandle>>,
    /// The filters of the channels that have one, by name.
    filters: Mutex<HashMap<String, ChannelFilter>>,
    /// Held while a publish stores its messages and hands them to the
    /// channels, so that a channel is handed the topic's messages in the
    /// order they are numbered: what it takes as the order they were
    /// published in.
    publishing: tokio::sync::Mutex<()>,
}

impl Topic {
    pub(super) fn new(
        name: String,
        store: Arc<Store>,
        writer: Writer,
        observer: Option<Observer>,
        paused: bool,
    ) -> Self {
        Topic {
            name,
            store,
            writer,
            observer,
            paused: AtomicBool::new(paused),
            channels: Mutex::new(BTreeMap::new()),
            filters: Mutex::new(HashMap::new()),
            publishing: tokio::sync::Mutex::new(()),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether the topic is paused: none of its channels is delivered to.
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    /// Pauses or resumes every channel of the topic, now and to come.
    pub(super) fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
        for handle in self.channels.lock().unwrap().values() {
            handle.send(ChannelEvent::TopicPaused(paused));
        }
    }

    /// Returns the channel of the given name, creating it if new. A channel
    /// the store had was loaded when the broker was opened, so one created
    /// here is new: it has nothing to read back, and is only recorded.
    pub(crate) fn get_or_create_channel(&self, name: &str) -> ChannelHandle {
        let mut channels = self.channels.lock().unwrap();
        channels
            .entry(name.to_string())
            .or_insert_with(|| {
                let key = ChannelKey::new(self.name.clone(), name);
                self.writer.send(Write::Channel(key.clone()));
                self.spawn_channel(key, None)
            })
            .clone()
    }

    /// Takes up a channel as the store had it, as the broker is opened.
    pub(super) fn restore_channel(&self, name: &str, loaded: LoadedChannel) {
        let key = ChannelKey::new(self.name.clone(), name);
        let handle = self.spawn_channel(key, Some(loaded));
        self.channels
            .lock()
            .unwrap()
            .insert(name.to_string(), handle);
    }

    fn spawn_channel(&self, key: ChannelKey, loaded: Option<LoadedChannel>) -> ChannelHandle {
        channel::spawn(
            key,
            self.store.clone(),
            self.writer.clone(),
            self.observer.clone(),
            self.is_paused(),
            loaded,
        )
    }

    /// Sets which messages published from now on the channel is handed:
    /// those `filter` takes, or with none all of them. Returns whether that
    /// changed, by the filters' keys.
    pub(super) fn set_filter(&self, channel: &str, filter: Option<ChannelFilter>) -> bool {
        let mut filters = self.filters.lock().unwrap();
        let old = match filter {
            Some(filter) => {
                let key = filter.key.clone();
                filters
                    .insert(channel.to_string(), filter)
                    .map(|old| old.key != key)
            }
            None => filters.remove(channel).map(|_| true),
        };
        old.unwrap_or(filters.contains_key(channel))
    }

    /// Holds back the topic's publishes while the guard is held.
    pub(super) async fn publishing(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.publishing.lock().await
    }

    /// The channel's filter, if it has one.
    pub(super) fn filter(&self, channel: &str) -> Option<Filter> {
        let filters = self.filters.lock().unwrap();
        filters.get(channel).map(|f| f.takes.clone())
    }

    /// The channel of the given name, if the topic has it.
    pub(crate) fn channel(&self, name: &str) -> Option<ChannelHandle> {
        self.channels.lock().unwrap().get(name).cloned()
    }

    /// The topic's channels, by name.
    pub(crate) fn channels(&self) -> Vec<(String, ChannelHandle)> {
        self.channels
            .lock()
            .unwrap()
            .iter()
            .map(|(name, handle)| (name.clone(), handle.clone()))
            .collect()
    }

    /// Stores messages, each with what the host says it is, and
    /// hands each to every channel that takes it, held for `delay` if one is
    /// given (DPUB).
    /// Returns once they are stored, with each one's id and the channels it
    /// was handed to. All or none are published: one too large refuses them
    /// all.
    pub(super) async fn publish(
        &self,
        messages: Vec<(Description, Bytes)>,
        delay: Option<Duration>,
    ) -> Result<Vec<Published>> {
        if let Some((_, body)) = messages.iter().find(|(_, b)| b.len() > MAX_MESSAGE_SIZE) {
            return Err(Error::TooLarge {
                size: body.len(),
                limit: MAX_MESSAGE_SIZE,
            });
        }
        let _publishing = self.publishing.lock().await;
        let channels = self.channels();
        // The channels each message is handed to.
        let routes: Vec<Vec<usize>> = {
            let filters = self.filters.lock().unwrap();
            messages
                .iter()
                .map(|(description, _)| {
                    (0..channels.len())
                        .filter(|&i| {
                            filters
                                .get(&channels[i].0)
                                .is_none_or(|f| (f.takes)(description))
                        })
                        .collect()
                })
                .collect()
        };
        let names: Vec<Vec<String>> = routes
            .iter()
            .map(|route| route.iter().map(|&i| channels[i].0.clone()).collect())
            .collect();
        let published_ns = now_nanos();
        let delay = delay.filter(|d| !d.is_zero());
        let due = delay.map(|d| (Instant::now() + d, published_ns + d.as_nanos() as i64));

        let seqs = {
            let store = self.store.clone();
            let topic = self.name.clone();
            let names = names.clone();
            let messages = messages.clone();
            let due_ns = due.map(|(_, ns)| ns);
            tokio::task::spawn_blocking(move || {
                store.insert_routed(&topic, &names, &messages, published_ns, due_ns)
            })
            .await
            .map_err(|err| Error::Other(format!("publish: {err}")))??
        };

        let mut published = Vec::with_capacity(seqs.len());
        for ((seq, (description, body)), (route, names)) in
            seqs.into_iter().zip(messages).zip(routes.iter().zip(names))
        {
            let key = description.key;
            let entry = Entry {
                seq,
                key: key.as_deref().map(Arc::from),
                ordering_key: description.ordering_key.as_deref().map(Arc::from),
                published_ns,
                size: body.len() as u32,
                attempts: 0,
                n: 0,
            };
            for &i in route {
                channels[i].1.send(ChannelEvent::Arrived {
                    entry: entry.clone(),
                    due,
                });
            }
            let id = format_id(seq);
            if let Some(observer) = &self.observer {
                observer(Event::Published {
                    topic: self.name.clone(),
                    id: id.clone(),
                    key,
                    size: body.len() as u64,
                    channels: names.clone(),
                });
            }
            published.push(Published {
                id,
                channels: names,
            });
        }
        Ok(published)
    }
}
