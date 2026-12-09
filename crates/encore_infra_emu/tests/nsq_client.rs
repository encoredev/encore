//! End-to-end tests against `encore-nsq`, the NSQ client the Encore runtime
//! uses, proving the emulator is a drop-in `nsqd` for it.

use std::time::Duration;

use bytes::Bytes;
use encore_infra_emu::nsq::{Options, Server};
use encore_nsq::{Consumer, ConsumerConfig, Message, Producer, Publisher, Source};

fn consumer(addr: String, topic: &str, channel: &str) -> Consumer {
    Consumer::new(ConsumerConfig {
        topic: topic.into(),
        channel: channel.into(),
        max_in_flight: 10,
        sources: vec![Source::Nsqd(addr)],
    })
    .unwrap()
}

async fn next(consumer: &mut Consumer) -> Message {
    tokio::time::timeout(Duration::from_secs(10), consumer.next())
        .await
        .expect("timed out waiting for message")
        .expect("consumer ended")
}

#[tokio::test]
async fn producer_consumer_roundtrip() {
    let server = Server::start(Options::default()).await.unwrap();
    server.nsqd().create_channel("greetings", "default");
    let addr = server.endpoint();

    let publisher = Publisher::new(vec![Source::Nsqd(addr.clone())]);
    publisher
        .publish("greetings", vec![Bytes::from_static(b"hello world")])
        .await
        .unwrap();

    let mut consumer = consumer(addr, "greetings", "default");
    let msg = next(&mut consumer).await;
    assert_eq!(msg.body, "hello world");
    assert_eq!(msg.attempts, 1);
    msg.finish();
    consumer.close().await;
}

#[tokio::test]
async fn requeue_redelivers_with_incremented_attempt() {
    let server = Server::start(Options::default()).await.unwrap();
    server.nsqd().create_channel("work", "w");
    let addr = server.endpoint();

    let publisher = Publisher::new(vec![Source::Nsqd(addr.clone())]);
    publisher
        .publish("work", vec![Bytes::from_static(b"task")])
        .await
        .unwrap();

    let mut consumer = consumer(addr, "work", "w");
    let first = next(&mut consumer).await;
    assert_eq!(first.attempts, 1);
    first.requeue(Duration::from_millis(50));

    let second = next(&mut consumer).await;
    assert_eq!(second.body, "task");
    assert_eq!(second.attempts, 2);
    second.finish();
}

/// A publish is written out at once: ten publishes, each waiting for its
/// acknowledgement, take nowhere near ten of a batching client's flush
/// intervals (250ms for tokio-nsq).
#[tokio::test]
async fn a_publish_is_acknowledged_without_waiting_for_a_flush() {
    let server = Server::start(Options::default()).await.unwrap();
    let producer = Producer::new(server.endpoint());
    let mut connected = producer.connected();
    tokio::time::timeout(Duration::from_secs(10), connected.wait_for(|c| *c))
        .await
        .expect("connected in time")
        .unwrap();
    let started = std::time::Instant::now();
    for i in 0..10 {
        producer
            .publish("timing", Bytes::from(vec![i]))
            .await
            .unwrap();
    }
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(1),
        "ten publishes took {elapsed:?}"
    );
}

/// An MPUB's messages are each delivered.
#[tokio::test]
async fn a_batch_is_delivered_message_by_message() {
    let server = Server::start(Options::default()).await.unwrap();
    server.nsqd().create_channel("batch", "b");
    let addr = server.endpoint();

    let publisher = Publisher::new(vec![Source::Nsqd(addr.clone())]);
    publisher
        .publish(
            "batch",
            vec![Bytes::from_static(b"one"), Bytes::from_static(b"two")],
        )
        .await
        .unwrap();

    let mut consumer = consumer(addr, "batch", "b");
    let mut bodies = Vec::new();
    for _ in 0..2 {
        let msg = next(&mut consumer).await;
        bodies.push(msg.body.clone());
        msg.finish();
    }
    bodies.sort();
    assert_eq!(bodies, vec!["one", "two"]);
}
