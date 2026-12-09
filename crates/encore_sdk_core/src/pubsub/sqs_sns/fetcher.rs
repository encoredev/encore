use std::fmt::Debug;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures::stream::{FuturesUnordered, StreamExt};
use tokio::sync::Semaphore;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub trait Fetcher: Clone + Sync + Send {
    type Item;
    type Error: Debug;

    #[allow(clippy::type_complexity)]
    fn fetch(
        self,
        max_items: usize,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<Self::Item>, Self::Error>> + Send + 'static>>;

    fn process(self, item: Self::Item) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>>;
}

#[derive(Debug, Clone)]
pub struct Config {
    /// The maximum number of items to process at once.
    pub max_concurrency: usize,

    /// The maximum number of items to fetch at once.
    pub max_batch_size: usize,

    /// The maximum number of fetches at once. There is one while the source
    /// keeps up, and more as it has a backlog.
    pub max_fetches: usize,
}

/// A fetch that returns items this soon had them waiting: the source has a
/// backlog.
const BACKLOG_WAIT: Duration = Duration::from_secs(1);

/// How many fetches in a row return waiting items before one more is made at
/// once.
const BACKLOG_STREAK: usize = 3;

/// How many fetches to make at once.
struct Fetches {
    count: usize,
    max: usize,
    streak: usize,
}

impl Fetches {
    fn new(max: usize) -> Self {
        Self {
            count: 1,
            max,
            streak: 0,
        }
    }

    /// Records a fetch that returned `items` after `took`.
    fn fetched(&mut self, items: usize, took: Duration) {
        // One that had to wait for its items is no sign of a backlog either:
        // of a trickle, each of several fetches gets some.
        if items == 0 || took > BACKLOG_WAIT {
            self.count = (self.count - 1).max(1);
            self.streak = 0;
        } else {
            self.streak += 1;
            if self.streak == BACKLOG_STREAK {
                self.count = (self.count + 1).min(self.max);
                self.streak = 0;
            }
        }
    }

    fn failed(&mut self) {
        self.count = 1;
        self.streak = 0;
    }
}

pub async fn process_concurrently<F: Fetcher>(cfg: Config, fetcher: F, cancel: CancellationToken) {
    // Semaphore representing work being processed, or fetched.
    let sem = Arc::new(Semaphore::new(cfg.max_concurrency));

    // The effective max batch size is the minimum of the maximum concurrency
    // and the maximum batch size.
    let max_batch = cfg.max_concurrency.min(cfg.max_batch_size);

    // Retry policy configuration.
    let base_sleep = Duration::from_millis(150);
    let max_sleep = Duration::from_secs(5);
    let mut err_sleep = base_sleep;

    let fetch = |delay: Duration| {
        let (sem, fetcher) = (sem.clone(), fetcher.clone());
        async move {
            tokio::time::sleep(delay).await;

            // Wait for a permit, and take the others available the batch has
            // room for.
            let permit = sem.clone().acquire_owned().await;
            let mut permits = vec![permit.expect("semaphore is closed")];
            while permits.len() < max_batch {
                match sem.clone().try_acquire_owned() {
                    Ok(permit) => permits.push(permit),
                    Err(_) => break,
                }
            }

            let start = Instant::now();
            let result = fetcher.fetch(permits.len()).await;
            (permits, result, start.elapsed())
        }
    };

    let mut fetches = Fetches::new(cfg.max_fetches.min(cfg.max_concurrency));
    let mut fetching = FuturesUnordered::new();
    let mut delay = Duration::ZERO;

    // Fetch work until cancelled.
    loop {
        while fetching.len() < fetches.count {
            fetching.push(fetch(std::mem::take(&mut delay)));
        }
        let (mut permits, result, took) = tokio::select! {
            Some(fetched) = fetching.next() => fetched,
            _ = cancel.cancelled() => { break; }
        };

        match result {
            Ok(work) => {
                err_sleep = base_sleep;
                fetches.fetched(work.len(), took);

                // Each item being processed holds a permit, given back also
                // when processing it panics. Those left over are given back
                // now, in case we fetched fewer items than the max.
                for item in work {
                    let permit = permits.pop();
                    let fut = fetcher.clone().process(item);
                    tokio::spawn(async move {
                        let _permit = permit;
                        fut.await;
                    });
                }
            }
            Err(err) => {
                tracing::error!("encore: pub/sub fetch error, retrying: {err:#?}");
                fetches.failed();
                delay = err_sleep;
                err_sleep = err_sleep.mul_f32(1.5).min(max_sleep);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet, VecDeque};
    use std::sync::Mutex;

    use super::*;

    /// A queue that, like a FIFO one, gives out no message of a group one of
    /// whose messages is out already.
    #[derive(Default)]
    struct Queue {
        messages: VecDeque<(&'static str, u32)>,
        locked: HashSet<&'static str>,
        /// What is being processed, of each group, and what was, in order.
        running: HashMap<&'static str, u32>,
        done: HashMap<&'static str, Vec<u32>>,
        /// How many each fetch asked for, how many fetches and messages there
        /// are at once, and the most there were.
        asked: Vec<usize>,
        fetching: usize,
        most_fetching: usize,
        most_running: usize,
    }

    #[derive(Clone, Default)]
    struct Fake {
        queue: Arc<Mutex<Queue>>,
        fail: bool,
        panic: bool,
    }

    impl Fake {
        fn new(messages: impl IntoIterator<Item = (&'static str, u32)>) -> Self {
            let fake = Self::default();
            fake.queue.lock().unwrap().messages = messages.into_iter().collect();
            fake
        }

        /// Processes the queue's messages for `time`.
        async fn run(&self, max_concurrency: usize, max_batch_size: usize, time: Duration) {
            let cancel = CancellationToken::new();
            let cfg = Config {
                max_concurrency,
                max_batch_size,
                max_fetches: 10,
            };
            let run = tokio::spawn(process_concurrently(cfg, self.clone(), cancel.clone()));
            tokio::time::sleep(time).await;
            cancel.cancel();
            run.await.unwrap();
            // Those it was waiting on are dropped.
            self.queue.lock().unwrap().fetching = 0;
        }
    }

    impl Fetcher for Fake {
        type Item = (&'static str, u32);
        type Error = String;

        fn fetch(
            self,
            max_items: usize,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<Self::Item>, String>> + Send>> {
            Box::pin(async move {
                let start = Instant::now();
                {
                    let mut q = self.queue.lock().unwrap();
                    q.asked.push(max_items);
                    q.fetching += 1;
                    q.most_fetching = q.most_fetching.max(q.fetching);
                }
                // Waits as long as a poll does, for a message.
                let items = loop {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    let mut q = self.queue.lock().unwrap();
                    let mut items = Vec::new();
                    let locked = q.locked.clone();
                    q.messages.retain(|msg| {
                        let take = items.len() < max_items && !locked.contains(msg.0);
                        if take {
                            items.push(*msg);
                        }
                        !take
                    });
                    q.locked.extend(items.iter().map(|msg| msg.0));
                    if !items.is_empty() || start.elapsed() > Duration::from_secs(20) || self.fail {
                        break items;
                    }
                };
                self.queue.lock().unwrap().fetching -= 1;
                if self.fail {
                    return Err("unavailable".to_string());
                }
                Ok(items)
            })
        }

        fn process(
            self,
            (group, n): (&'static str, u32),
        ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
            Box::pin(async move {
                assert!(!self.panic, "a message whose processing panics");
                {
                    let mut q = self.queue.lock().unwrap();
                    let other = q.running.insert(group, n);
                    assert_eq!(other, None, "{group}{n} overlaps another of its group");
                    q.most_running = q.most_running.max(q.running.len());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
                let mut q = self.queue.lock().unwrap();
                q.running.remove(group);
                q.done.entry(group).or_default().push(n);
                q.locked.remove(group);
            })
        }
    }

    const GROUPS: [&str; 8] = ["a", "b", "c", "d", "e", "f", "g", "h"];

    #[tokio::test(start_paused = true)]
    async fn messages_fetched_singly_are_in_order_within_their_group_and_beside_the_others() {
        let fake = Fake::new((0..20).flat_map(|n| GROUPS.map(|group| (group, n))));
        fake.run(100, 1, Duration::from_secs(60)).await;
        let q = fake.queue.lock().unwrap();
        for group in GROUPS {
            assert_eq!(q.done[group], (0..20).collect::<Vec<_>>(), "{group}");
        }
        assert!(q.most_fetching > 1, "{}", q.most_fetching);
        assert_eq!(q.most_running, GROUPS.len());
    }

    #[tokio::test(start_paused = true)]
    async fn no_more_is_processed_and_fetched_than_allowed() {
        let fake = Fake::new((0..20).flat_map(|n| GROUPS.map(|group| (group, n))));
        fake.run(3, 1, Duration::from_secs(60)).await;
        let q = fake.queue.lock().unwrap();
        assert_eq!(q.done.values().map(Vec::len).sum::<usize>(), 160);
        assert!(q.most_running <= 3, "{}", q.most_running);
        assert!(q.most_fetching <= 3, "{}", q.most_fetching);
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_queue_is_fetched_from_once_at_a_time() {
        // After a backlog.
        let fake = Fake::new((0..200).map(|n| ("a", n)).chain((0..200).map(|n| ("b", n))));
        fake.run(100, 1, Duration::from_secs(600)).await;
        let asked = fake.queue.lock().unwrap().asked.len();
        assert!(asked > 400, "{asked}");
        {
            let mut q = fake.queue.lock().unwrap();
            q.asked.clear();
            q.most_fetching = 0;
        }
        fake.run(100, 1, Duration::from_secs(600)).await;
        let q = fake.queue.lock().unwrap();
        assert_eq!(q.most_fetching, 1);
        assert!(q.asked.len() <= 31, "{}", q.asked.len());
    }

    #[tokio::test(start_paused = true)]
    async fn a_trickle_after_a_backlog_is_fetched_once_at_a_time() {
        let fake = Fake::new((0..20).flat_map(|n| GROUPS.map(|group| (group, n))));
        let trickle = {
            let queue = fake.queue.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(10)).await;
                for n in 20..200 {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    queue.lock().unwrap().messages.push_back(("a", n));
                }
                let q = queue.lock().unwrap();
                assert!(q.most_fetching > 1, "{}", q.most_fetching);
                q.fetching
            })
        };
        fake.run(100, 1, Duration::from_secs(400)).await;
        assert_eq!(trickle.await.unwrap(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_batch_is_what_there_is_room_for() {
        let fake = Fake::new(GROUPS.map(|group| (group, 0)));
        fake.run(5, 10, Duration::from_secs(1)).await;
        let q = fake.queue.lock().unwrap();
        assert_eq!(q.asked[0], 5);
        assert_eq!(q.done.len(), GROUPS.len());
    }

    #[tokio::test(start_paused = true)]
    async fn a_permit_is_given_back_when_processing_panics() {
        let mut fake = Fake::new(GROUPS.map(|group| (group, 0)));
        fake.panic = true;
        fake.run(2, 1, Duration::from_secs(60)).await;
        let q = fake.queue.lock().unwrap();
        assert!(q.messages.is_empty(), "{:?}", q.messages);
    }

    #[tokio::test(start_paused = true)]
    async fn a_source_that_fails_is_tried_less_often() {
        let mut fake = Fake::new([]);
        fake.fail = true;
        fake.run(100, 1, Duration::from_secs(60)).await;
        let q = fake.queue.lock().unwrap();
        assert_eq!(q.most_fetching, 1);
        // 150 ms, half as much again each time, up to 5 s.
        assert!((15..=25).contains(&q.asked.len()), "{}", q.asked.len());
    }

    #[test]
    fn fetches_grow_with_a_backlog_and_shrink_without() {
        let (soon, late) = (Duration::from_millis(10), Duration::from_secs(5));
        let mut fetches = Fetches::new(3);
        let mut after = |items, took| {
            fetches.fetched(items, took);
            fetches.count
        };
        // A trickle is no backlog.
        assert_eq!([(); 9].map(|()| after(1, late)), [1; 9]);
        assert_eq!([(); 3].map(|()| after(1, soon)), [1, 1, 2]);
        assert_eq!([(); 6].map(|()| after(1, soon)), [2, 2, 3, 3, 3, 3]);
        assert_eq!([(); 4].map(|()| after(0, late)), [2, 1, 1, 1]);
        // Nor is one once there was a backlog.
        assert_eq!([(); 6].map(|()| after(1, soon)), [1, 1, 2, 2, 2, 3]);
        assert_eq!([(); 3].map(|()| after(1, late)), [2, 1, 1]);
    }
}
