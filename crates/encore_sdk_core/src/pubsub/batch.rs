//! Publishing a batch in the chunks a provider takes in one request.

use std::collections::HashSet;
use std::future::Future;
use std::ops::Range;

use anyhow::{Result, anyhow};

use crate::pubsub::{MessageData, MessageId};

/// A batch as a provider publishes it: each message with its ordering key.
pub(super) type Batch = Vec<(MessageData, Option<String>)>;

// Only the providers' own batches are cut by size; the local one by its
// messages as encoded.
#[cfg(any(feature = "aws", feature = "gcp"))]
/// The bytes a message counts for against a provider's request limit: its
/// body, its attributes and its key.
pub(super) fn message_size(msg: &MessageData, ordering_key: Option<&str>) -> usize {
    msg.raw_body.len()
        + msg
            .attrs
            .iter()
            .map(|(k, v)| k.len() + v.len())
            .sum::<usize>()
        + ordering_key.map_or(0, str::len)
}

#[cfg(any(feature = "aws", feature = "gcp", feature = "local"))]
/// Splits `sizes` into runs of at most `max_count` messages whose sizes add
/// up to at most `max_bytes`. A message larger than `max_bytes` is a run of
/// its own, for the provider to refuse.
pub(super) fn chunks(
    sizes: impl IntoIterator<Item = usize>,
    max_count: usize,
    max_bytes: usize,
) -> Vec<Range<usize>> {
    cut(
        sizes.into_iter().map(|size| (size, None)),
        max_count,
        max_bytes,
    )
}

#[cfg(feature = "aws")]
/// Like [`chunks`], for a provider that answers for each message of a request
/// on its own: a run also holds at most one message of each ordering key, so
/// that a later message of a key is never sent along with an earlier one
/// that may fail.
pub(super) fn chunks_one_per_key<'a>(
    messages: impl IntoIterator<Item = (usize, Option<&'a str>)>,
    max_count: usize,
    max_bytes: usize,
) -> Vec<Range<usize>> {
    cut(messages, max_count, max_bytes)
}

#[cfg(any(feature = "aws", feature = "gcp", feature = "local"))]
/// Splits messages, each a size and the key it must not share a run with,
/// into runs.
fn cut<'a>(
    messages: impl IntoIterator<Item = (usize, Option<&'a str>)>,
    max_count: usize,
    max_bytes: usize,
) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let (mut start, mut bytes, mut end) = (0, 0, 0);
    let mut keys = HashSet::new();
    for (size, key) in messages {
        let full = end - start == max_count || bytes + size > max_bytes;
        let repeated = key.is_some_and(|k| keys.contains(k));
        if end > start && (full || repeated) {
            out.push(start..end);
            start = end;
            bytes = 0;
            keys.clear();
        }
        bytes += size;
        end += 1;
        keys.extend(key);
    }
    if end > start {
        out.push(start..end);
    }
    out
}

/// Publishes `batch` in the given runs of it with `send`, which answers for
/// each message of a run, in order.
///
/// Without ordering keys the runs are sent at once. With them they are sent
/// one after another, so the messages of one key are published in the order
/// given; once one of a key fails, the later ones of that key are not sent,
/// and fail saying so, so that they are never published out of order.
pub(super) async fn publish_in_chunks<T, F, Fut>(
    batch: Vec<(T, Option<String>)>,
    ranges: Vec<Range<usize>>,
    send: F,
) -> Vec<Result<MessageId>>
where
    F: Fn(Vec<(T, Option<String>)>) -> Fut,
    Fut: Future<Output = Vec<Result<MessageId>>>,
{
    let total = batch.len();
    let ordered = batch.iter().any(|(_, key)| key.is_some());
    let mut rest = batch.into_iter();
    let runs: Vec<Vec<(T, Option<String>)>> = ranges
        .iter()
        .map(|r| rest.by_ref().take(r.len()).collect())
        .collect();

    let mut results: Vec<Result<MessageId>> = Vec::with_capacity(total);
    if !ordered {
        let lens: Vec<usize> = runs.iter().map(Vec::len).collect();
        let answers = futures::future::join_all(runs.into_iter().map(&send)).await;
        for (len, answers) in lens.into_iter().zip(answers) {
            results.extend(fill(answers, len));
        }
        return results;
    }

    let mut failed: HashSet<String> = HashSet::new();
    for run in runs {
        // The messages of a key that already failed stay out of the run.
        let mut slots: Vec<Option<Result<MessageId>>> = Vec::with_capacity(run.len());
        let mut keys = Vec::with_capacity(run.len());
        let mut sent = Vec::with_capacity(run.len());
        for (msg, key) in run {
            match &key {
                Some(k) if failed.contains(k) => slots.push(Some(Err(skipped(k)))),
                _ => {
                    slots.push(None);
                    keys.push(key.clone());
                    sent.push((msg, key));
                }
            }
        }
        let count = sent.len();
        let mut answers = if count == 0 {
            Vec::new()
        } else {
            fill(send(sent).await, count)
        }
        .into_iter();
        let mut keys = keys.into_iter();
        for slot in slots.iter_mut().filter(|s| s.is_none()) {
            let answer = answers.next().expect("one answer for each message sent");
            let key = keys.next().expect("one key for each message sent");
            if let (Err(_), Some(key)) = (&answer, key) {
                failed.insert(key);
            }
            *slot = Some(answer);
        }
        results.extend(slots.into_iter().map(|s| s.expect("every slot answered")));
    }
    results
}

/// `answers`, made exactly `len` long: a provider that answered for fewer
/// messages than it was given leaves the rest unanswered, which is a failure.
fn fill(answers: Vec<Result<MessageId>>, len: usize) -> Vec<Result<MessageId>> {
    let mut answers = answers;
    answers.truncate(len);
    while answers.len() < len {
        answers.push(Err(anyhow!("the provider did not answer for the message")));
    }
    answers
}

/// Why a message of a key that already failed in the batch is not sent.
pub(super) fn skipped(key: &str) -> anyhow::Error {
    anyhow!(
        "not published: an earlier message in the batch with ordering key {key:?} failed, \
         and this one would have been published out of order"
    )
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::*;

    fn msg(body: &str, key: Option<&str>) -> (MessageData, Option<String>) {
        (
            MessageData {
                attrs: HashMap::new(),
                raw_body: body.as_bytes().to_vec(),
            },
            key.map(str::to_string),
        )
    }

    fn body(m: &(MessageData, Option<String>)) -> String {
        String::from_utf8(m.0.raw_body.clone()).unwrap()
    }

    #[cfg(any(feature = "aws", feature = "gcp", feature = "local"))]
    #[test]
    fn runs_are_cut_at_the_count_and_the_bytes() {
        assert_eq!(chunks([1, 1, 1, 1, 1], 2, 100), vec![0..2, 2..4, 4..5]);
        assert_eq!(chunks([4, 4, 4], 10, 8), vec![0..2, 2..3]);
        // Too large on its own: alone in its run.
        assert_eq!(chunks([1, 20, 1], 10, 8), vec![0..1, 1..2, 2..3]);
        assert_eq!(chunks([], 10, 8), Vec::<Range<usize>>::new());
    }

    #[cfg(feature = "aws")]
    #[test]
    fn a_run_holds_one_message_of_each_key() {
        let messages = [
            (1, Some("a")),
            (1, Some("b")),
            (1, None),
            (1, Some("a")),
            (1, None),
            (1, Some("b")),
            (1, Some("c")),
            (1, Some("b")),
        ];
        // The second run's keys are counted afresh: its b is its first.
        assert_eq!(
            chunks_one_per_key(messages, 10, 100),
            vec![0..3, 3..7, 7..8]
        );
        // One key throughout: one message a run.
        assert_eq!(
            chunks_one_per_key([(1, Some("a")); 3], 10, 100),
            vec![0..1, 1..2, 2..3]
        );
        // Without keys, cut at the count and the bytes alone.
        assert_eq!(chunks_one_per_key([(4, None); 3], 2, 100), vec![0..2, 2..3]);
        assert_eq!(chunks_one_per_key([(4, None); 3], 10, 8), vec![0..2, 2..3]);
    }

    #[tokio::test]
    async fn the_answers_come_back_in_the_order_given() {
        let batch = vec![msg("a", None), msg("b", None), msg("c", None)];
        let ranges = chunks(batch.iter().map(|_| 1), 2, 100);
        let results = publish_in_chunks(batch, ranges, |run| async move {
            run.iter().map(|m| Ok(body(m))).collect()
        })
        .await;
        let ids: Vec<_> = results.into_iter().map(Result::unwrap).collect();
        assert_eq!(ids, ["a", "b", "c"]);
    }

    #[tokio::test]
    async fn after_a_key_fails_its_later_messages_are_not_sent() {
        let batch = vec![
            msg("k1-a", Some("k1")),
            msg("k2-a", Some("k2")),
            msg("k1-b", Some("k1")),
            msg("k2-b", Some("k2")),
        ];
        let sent = Mutex::new(Vec::new());
        let results = publish_in_chunks(batch, vec![0..2, 2..4], |run| {
            let sent = &sent;
            async move {
                run.iter()
                    .map(|m| {
                        sent.lock().unwrap().push(body(m));
                        if body(m) == "k1-a" {
                            Err(anyhow!("refused"))
                        } else {
                            Ok(body(m))
                        }
                    })
                    .collect()
            }
        })
        .await;
        assert_eq!(*sent.lock().unwrap(), ["k1-a", "k2-a", "k2-b"]);
        assert!(results[0].is_err());
        assert_eq!(results[1].as_deref().unwrap(), "k2-a");
        let skipped = results[2].as_ref().unwrap_err().to_string();
        assert!(skipped.contains("\"k1\""), "{skipped}");
        assert_eq!(results[3].as_deref().unwrap(), "k2-b");
    }

    #[tokio::test]
    async fn a_message_the_provider_does_not_answer_for_fails() {
        let batch = vec![msg("a", None), msg("b", None)];
        let ranges = std::iter::once(0..2).collect();
        let results = publish_in_chunks(batch, ranges, |_| async { vec![Ok("a".into())] }).await;
        assert!(results[0].is_ok());
        assert!(results[1].is_err());
    }
}
