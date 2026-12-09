//! Byte-level tests of the NSQ TCP protocol, driven by a raw TCP client.

use std::sync::Arc;
use std::time::Duration;

use encore_infra_emu::nsq::{
    ChannelConfig, ChannelFilter, DeliveryState, Description, Event, MAX_MESSAGE_SIZE, Options,
    Outcome, QueuePage, Selection, Server,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const FRAME_RESPONSE: i32 = 0;
const FRAME_ERROR: i32 = 1;
const FRAME_MESSAGE: i32 = 2;

async fn start() -> Server {
    Server::start(Options::default()).await.unwrap()
}

/// A minimal raw NSQ client for exercising the wire protocol directly.
struct Client {
    stream: TcpStream,
}

struct ParsedMessage {
    attempts: u16,
    id: String,
    body: Vec<u8>,
}

impl Client {
    /// Connects and sends the V2 magic plus an IDENTIFY that disables heartbeats
    /// (so they never interleave with the frames a test reads).
    async fn connect(addr: &str) -> Client {
        let stream = TcpStream::connect(addr).await.unwrap();
        let mut client = Client { stream };
        client.stream.write_all(b"  V2").await.unwrap();
        client
            .identify(r#"{"feature_negotiation":true,"heartbeat_interval":-1}"#)
            .await;
        // The IDENTIFY feature-negotiation response is a JSON object.
        let (ft, data) = client.read_frame().await;
        assert_eq!(ft, FRAME_RESPONSE);
        let v: serde_json::Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(v["auth_required"], serde_json::json!(false));
        client
    }

    async fn identify(&mut self, json: &str) {
        self.stream.write_all(b"IDENTIFY\n").await.unwrap();
        self.write_body(json.as_bytes()).await;
    }

    async fn line(&mut self, line: &str) {
        self.stream.write_all(line.as_bytes()).await.unwrap();
        self.stream.write_all(b"\n").await.unwrap();
    }

    async fn publish(&mut self, topic: &str, body: &[u8]) {
        self.line(&format!("PUB {topic}")).await;
        self.write_body(body).await;
    }

    async fn write_body(&mut self, body: &[u8]) {
        self.stream
            .write_all(&(body.len() as u32).to_be_bytes())
            .await
            .unwrap();
        self.stream.write_all(body).await.unwrap();
    }

    async fn read_frame(&mut self) -> (i32, Vec<u8>) {
        let mut size = [0u8; 4];
        self.stream.read_exact(&mut size).await.unwrap();
        let size = u32::from_be_bytes(size) as usize;
        let mut frame_type = [0u8; 4];
        self.stream.read_exact(&mut frame_type).await.unwrap();
        let mut data = vec![0u8; size - 4];
        self.stream.read_exact(&mut data).await.unwrap();
        (i32::from_be_bytes(frame_type), data)
    }

    async fn read_response(&mut self) -> String {
        let (ft, data) = self.read_frame().await;
        assert_eq!(ft, FRAME_RESPONSE, "expected response frame");
        String::from_utf8(data).unwrap()
    }

    async fn read_error(&mut self) -> String {
        let (ft, data) = self.read_frame().await;
        assert_eq!(ft, FRAME_ERROR, "expected error frame");
        String::from_utf8(data).unwrap()
    }

    async fn read_message(&mut self) -> ParsedMessage {
        let (ft, data) = self.read_frame().await;
        assert_eq!(ft, FRAME_MESSAGE, "expected message frame");
        assert!(data.len() >= 26, "message frame too short");
        let attempts = u16::from_be_bytes([data[8], data[9]]);
        let id = String::from_utf8(data[10..26].to_vec()).unwrap();
        let body = data[26..].to_vec();
        ParsedMessage { attempts, id, body }
    }

    async fn subscribe(&mut self, topic: &str, channel: &str) {
        self.line(&format!("SUB {topic} {channel}")).await;
        assert_eq!(self.read_response().await, "OK");
    }
}

#[tokio::test]
async fn pub_sub_fin_roundtrip() {
    let server = start().await;
    server.nsqd().create_channel("orders", "worker");
    let addr = server.endpoint();

    let mut prod = Client::connect(&addr).await;
    prod.publish("orders", b"hello").await;
    assert_eq!(prod.read_response().await, "OK");

    let mut cons = Client::connect(&addr).await;
    cons.subscribe("orders", "worker").await;
    cons.line("RDY 1").await;

    let msg = cons.read_message().await;
    assert_eq!(msg.attempts, 1);
    assert_eq!(msg.body, b"hello");

    // FIN draws no response; the message should not be redelivered.
    cons.line(&format!("FIN {}", msg.id)).await;
}

#[tokio::test]
async fn req_redelivers_with_incremented_attempts() {
    let server = start().await;
    server.nsqd().create_channel("jobs", "w");
    let addr = server.endpoint();

    let mut prod = Client::connect(&addr).await;
    prod.publish("jobs", b"retry-me").await;
    assert_eq!(prod.read_response().await, "OK");

    let mut cons = Client::connect(&addr).await;
    cons.subscribe("jobs", "w").await;
    cons.line("RDY 1").await;

    let first = cons.read_message().await;
    assert_eq!(first.attempts, 1);

    // Requeue immediately; RDY is still 1, so it redelivers without a new RDY.
    cons.line(&format!("REQ {} 0", first.id)).await;

    let second = cons.read_message().await;
    assert_eq!(second.attempts, 2);
    assert_eq!(second.body, b"retry-me");
    assert_eq!(second.id, first.id);
}

#[tokio::test]
async fn topic_fans_out_to_every_channel() {
    let server = start().await;
    server.nsqd().create_channel("events", "audit");
    server.nsqd().create_channel("events", "billing");
    let addr = server.endpoint();

    let mut prod = Client::connect(&addr).await;
    prod.publish("events", b"signup").await;
    assert_eq!(prod.read_response().await, "OK");

    let mut audit = Client::connect(&addr).await;
    audit.subscribe("events", "audit").await;
    audit.line("RDY 1").await;
    assert_eq!(audit.read_message().await.body, b"signup");

    let mut billing = Client::connect(&addr).await;
    billing.subscribe("events", "billing").await;
    billing.line("RDY 1").await;
    assert_eq!(billing.read_message().await.body, b"signup");
}

#[tokio::test]
async fn consumers_on_one_channel_load_balance() {
    let server = start().await;
    server.nsqd().create_channel("tasks", "shared");
    let addr = server.endpoint();

    // Give each consumer capacity for two messages. RDY has no response, so
    // one consumer may become ready before the other; neither can take more
    // than its share while the other catches up.
    let mut a = Client::connect(&addr).await;
    a.subscribe("tasks", "shared").await;
    a.line("RDY 2").await;

    let mut b = Client::connect(&addr).await;
    b.subscribe("tasks", "shared").await;
    b.line("RDY 2").await;

    let mut prod = Client::connect(&addr).await;
    for i in 0..4 {
        prod.publish("tasks", format!("m{i}").as_bytes()).await;
        assert_eq!(prod.read_response().await, "OK");
    }

    // Each consumer should receive exactly two of the four messages, with no
    // message delivered to both.
    let mut bodies = Vec::new();
    for _ in 0..2 {
        bodies.push(a.read_message().await.body);
        bodies.push(b.read_message().await.body);
    }
    bodies.sort();
    assert_eq!(
        bodies,
        vec![
            b"m0".to_vec(),
            b"m1".to_vec(),
            b"m2".to_vec(),
            b"m3".to_vec()
        ]
    );
}

#[tokio::test]
async fn invalid_topic_name_is_rejected() {
    let server = start().await;
    let addr = server.endpoint();

    let mut cons = Client::connect(&addr).await;
    cons.line("SUB inv@lid worker").await;
    assert_eq!(cons.read_error().await, "E_BAD_TOPIC");
}

#[tokio::test]
async fn cls_returns_close_wait() {
    let server = start().await;
    let addr = server.endpoint();

    let mut cons = Client::connect(&addr).await;
    cons.line("CLS").await;
    assert_eq!(cons.read_response().await, "CLOSE_WAIT");
}

/// Polls a channel's queue until `n` messages are in `state`, returning it.
/// A channel takes what is published, and what its consumers say, on its own
/// task, so callers can't read it synchronously after a response.
async fn wait_for(
    server: &Server,
    topic: &str,
    channel: &str,
    state: DeliveryState,
    n: u64,
) -> QueuePage {
    for _ in 0..200 {
        let page = server
            .nsqd()
            .queue(topic, channel, vec![state], 0, 100)
            .await
            .unwrap();
        if page.total == n {
            return page;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!(
        "timed out waiting for {n} {} messages on {topic}/{channel}",
        state.as_str()
    );
}

/// Fails a message `times` times over, reading each redelivery.
async fn fail(cons: &mut Client, times: usize) -> String {
    let mut msg = cons.read_message().await;
    for i in 1..times {
        cons.line(&format!("REQ {} 0", msg.id)).await;
        msg = cons.read_message().await;
        assert_eq!(msg.attempts as usize, i + 1);
    }
    cons.line(&format!("REQ {} 0", msg.id)).await;
    msg.id
}

#[tokio::test]
async fn queue_shows_waiting_and_in_flight_messages() {
    let server = start().await;
    server.nsqd().create_channel("inv", "ch");

    // A channel that was created but has nothing is there, empty.
    let summary = &server.nsqd().channels().await[0];
    assert_eq!((summary.waiting, summary.in_flight), (0, 0));

    let addr = server.endpoint();
    let mut prod = Client::connect(&addr).await;
    for body in [b"a".as_slice(), b"b".as_slice()] {
        prod.publish("inv", body).await;
        assert_eq!(prod.read_response().await, "OK");
    }
    let page = wait_for(&server, "inv", "ch", DeliveryState::Waiting, 2).await;
    assert!(page.messages.iter().all(|m| m.attempts == 0 && m.size == 1));

    // One handed out and not yet finished is in flight, and says until when.
    let mut cons = Client::connect(&addr).await;
    cons.subscribe("inv", "ch").await;
    cons.line("RDY 1").await;
    let msg = cons.read_message().await;
    let page = wait_for(&server, "inv", "ch", DeliveryState::InFlight, 1).await;
    assert_eq!(page.messages[0].id, msg.id);
    assert_eq!(page.messages[0].attempts, 1);
    assert!(page.messages[0].due_unix_ns.is_some());

    cons.line(&format!("FIN {}", msg.id)).await;
    wait_for(&server, "inv", "ch", DeliveryState::Waiting, 0).await;
    wait_for(&server, "inv", "ch", DeliveryState::InFlight, 1).await;
}

#[tokio::test]
async fn deferred_publish_delays_delivery() {
    let server = start().await;
    server.nsqd().create_channel("dtopic", "dch");
    let addr = server.endpoint();

    let mut cons = Client::connect(&addr).await;
    cons.subscribe("dtopic", "dch").await;
    cons.line("RDY 1").await;

    let mut prod = Client::connect(&addr).await;
    prod.line("DPUB dtopic 200").await;
    prod.write_body(b"later").await;
    assert_eq!(prod.read_response().await, "OK");

    let started = std::time::Instant::now();
    let msg = cons.read_message().await;
    assert_eq!(msg.body, b"later");
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(150),
        "message delivered too early: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn every_publish_and_attempt_is_reported_to_the_observer() {
    // Whoever hosts the broker is told of each publish, by topic — with or
    // without a consumer connected — and of each attempt and how it ended.
    let seen = Arc::new(std::sync::Mutex::new(Vec::<Event>::new()));
    let observer = {
        let seen = seen.clone();
        Arc::new(move |e: Event| seen.lock().unwrap().push(e))
    };
    let server = Server::start(Options {
        observer: Some(observer),
        ..Default::default()
    })
    .await
    .unwrap();
    server.nsqd().create_channel("orders", "email");

    let addr = server.endpoint();
    let mut prod = Client::connect(&addr).await;
    for topic in ["orders", "orders", "unsubscribed"] {
        prod.publish(topic, b"x").await;
        assert_eq!(prod.read_response().await, "OK");
    }
    let published: Vec<String> = seen
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            Event::Published { topic, .. } => Some(topic.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(published, ["orders", "orders", "unsubscribed"]);

    let mut cons = Client::connect(&addr).await;
    cons.subscribe("orders", "email").await;
    cons.line("RDY 1").await;
    let msg = cons.read_message().await;
    cons.line(&format!("FIN {}", msg.id)).await;
    // With RDY 1, the second message is handed out only once the first is
    // finished.
    wait_for(&server, "orders", "email", DeliveryState::Waiting, 0).await;
    let ended = seen.lock().unwrap().iter().any(|e| {
        matches!(e, Event::AttemptEnded { id, outcome: Outcome::Acked, next: DeliveryState::Acked, attempt: 1, .. } if *id == msg.id)
    });
    assert!(ended);
}

#[tokio::test]
async fn a_message_too_large_is_refused_and_the_connection_carries_on() {
    let server = start().await;
    server.nsqd().create_channel("big", "c");
    let mut prod = Client::connect(&server.endpoint()).await;
    prod.publish("big", &vec![b'x'; MAX_MESSAGE_SIZE + 1]).await;
    assert_eq!(prod.read_error().await, "E_BAD_MESSAGE");
    prod.publish("big", b"small").await;
    assert_eq!(prod.read_response().await, "OK");
    wait_for(&server, "big", "c", DeliveryState::Waiting, 1).await;
}

#[tokio::test]
async fn a_message_that_used_up_its_attempts_is_a_dead_letter_until_released() {
    let server = start().await;
    let nsqd = server.nsqd();
    nsqd.configure_channel(
        "jobs",
        "w",
        ChannelConfig {
            max_attempts: Some(3),
            ..Default::default()
        },
    );
    let addr = server.endpoint();
    let mut prod = Client::connect(&addr).await;
    prod.publish("jobs", b"poison").await;
    assert_eq!(prod.read_response().await, "OK");

    let mut cons = Client::connect(&addr).await;
    cons.subscribe("jobs", "w").await;
    cons.line("RDY 1").await;
    // Two retries: three attempts, and then it is dead, not delivered again.
    let id = fail(&mut cons, 3).await;
    let dead = wait_for(&server, "jobs", "w", DeliveryState::Dead, 1).await;
    assert_eq!(dead.messages[0].id, id);
    assert_eq!(dead.messages[0].attempts, 3);
    let history = nsqd.message(&id).await.unwrap().unwrap();
    let log = &history.summary.deliveries[0].attempt_log;
    assert_eq!(log.len(), 3);
    assert!(log.iter().all(|a| a.outcome == Some(Outcome::Failed)));

    // Released, it is delivered again, counted from the start.
    let released = nsqd
        .release("jobs", Some("w"), &Selection::default())
        .await
        .unwrap();
    assert_eq!(released, 1);
    let again = cons.read_message().await;
    assert_eq!((again.id.as_str(), again.attempts), (id.as_str(), 1));
    cons.line(&format!("FIN {}", again.id)).await;
    wait_for(&server, "jobs", "w", DeliveryState::InFlight, 0).await;
    let history = nsqd.message(&id).await.unwrap().unwrap();
    let delivery = &history.summary.deliveries[0];
    assert_eq!(delivery.state, DeliveryState::Acked);
    assert_eq!(delivery.attempt_log.len(), 4, "every attempt is kept");
}

/// A broker whose messages say their region: a body `region:payload` has
/// the attribute `region`.
async fn regioned() -> Server {
    Server::start(Options {
        describe: Some(Arc::new(|body: &[u8]| {
            let region = String::from_utf8_lossy(body)
                .split_once(':')
                .map(|(region, _)| region.to_string())
                .unwrap_or_default();
            Description {
                attributes: [("region".to_string(), region)].into(),
                ..Default::default()
            }
        })),
        ..Default::default()
    })
    .await
    .unwrap()
}

/// A filter taking the messages in `region`.
fn in_region(region: &'static str) -> ChannelFilter {
    ChannelFilter {
        key: region.into(),
        takes: Arc::new(move |d: &Description| {
            d.attributes.get("region").map(String::as_str) == Some(region)
        }),
    }
}

#[tokio::test]
async fn a_message_in_flight_as_its_filter_changes_is_not_handed_out_again() {
    let server = regioned().await;
    let nsqd = server.nsqd();
    nsqd.create_channel("jobs", "w");
    let addr = server.endpoint();
    let mut prod = Client::connect(&addr).await;
    prod.publish("jobs", b"us:a").await;
    assert_eq!(prod.read_response().await, "OK");
    let mut cons = Client::connect(&addr).await;
    cons.subscribe("jobs", "w").await;
    cons.line("RDY 1").await;
    let us = cons.read_message().await;

    // In flight, it is not discarded by the change; failed, it is, rather
    // than handed out again.
    let discarded = nsqd
        .filter_channel("jobs", "w", Some(in_region("eu")))
        .await
        .unwrap();
    assert_eq!(discarded, 0);
    cons.line(&format!("REQ {} 0", us.id)).await;
    prod.publish("jobs", b"eu:b").await;
    assert_eq!(prod.read_response().await, "OK");
    let next = cons.read_message().await;
    assert_eq!(next.body, b"eu:b");
    let history = nsqd.message(&us.id).await.unwrap().unwrap();
    assert_eq!(
        history.summary.deliveries[0].state,
        DeliveryState::Discarded
    );
}

#[tokio::test]
async fn a_dead_letter_its_filter_now_excludes_is_discarded_not_released() {
    let server = regioned().await;
    let nsqd = server.nsqd();
    nsqd.configure_channel(
        "jobs",
        "w",
        ChannelConfig {
            max_attempts: Some(1),
            ..Default::default()
        },
    );
    let addr = server.endpoint();
    let mut prod = Client::connect(&addr).await;
    for body in [b"eu:a".as_slice(), b"us:b".as_slice()] {
        prod.publish("jobs", body).await;
        assert_eq!(prod.read_response().await, "OK");
    }
    let mut cons = Client::connect(&addr).await;
    cons.subscribe("jobs", "w").await;
    cons.line("RDY 1").await;
    let eu = fail(&mut cons, 1).await;
    let us = fail(&mut cons, 1).await;
    wait_for(&server, "jobs", "w", DeliveryState::Dead, 2).await;

    // A filter set since keeps the dead letters to look at.
    let discarded = nsqd
        .filter_channel("jobs", "w", Some(in_region("eu")))
        .await
        .unwrap();
    assert_eq!(discarded, 0);
    wait_for(&server, "jobs", "w", DeliveryState::Dead, 2).await;

    // Released, the one it excludes is discarded, and only the other is
    // delivered again.
    let released = nsqd
        .release("jobs", Some("w"), &Selection::default())
        .await
        .unwrap();
    assert_eq!(released, 1);
    let again = cons.read_message().await;
    assert_eq!(again.id, eu);
    let history = nsqd.message(&us).await.unwrap().unwrap();
    assert_eq!(
        history.summary.deliveries[0].state,
        DeliveryState::Discarded
    );
}

#[tokio::test]
async fn an_attempt_cut_short_by_the_consumer_leaving_is_not_counted() {
    let server = start().await;
    server.nsqd().configure_channel(
        "jobs",
        "w",
        ChannelConfig {
            max_attempts: Some(1),
            ..Default::default()
        },
    );
    let addr = server.endpoint();
    let mut prod = Client::connect(&addr).await;
    prod.publish("jobs", b"x").await;
    assert_eq!(prod.read_response().await, "OK");

    {
        let mut cons = Client::connect(&addr).await;
        cons.subscribe("jobs", "w").await;
        cons.line("RDY 1").await;
        assert_eq!(cons.read_message().await.attempts, 1);
    }
    // Not dead, though no retries are allowed: waiting, with no attempts.
    let page = wait_for(&server, "jobs", "w", DeliveryState::Waiting, 1).await;
    assert_eq!(page.messages[0].attempts, 0);
}

#[tokio::test]
async fn a_message_discarded_in_flight_goes_when_its_attempt_ends() {
    let server = start().await;
    let nsqd = server.nsqd();
    nsqd.create_channel("jobs", "w");
    let addr = server.endpoint();
    let mut prod = Client::connect(&addr).await;
    prod.publish("jobs", b"x").await;
    assert_eq!(prod.read_response().await, "OK");

    let mut cons = Client::connect(&addr).await;
    cons.subscribe("jobs", "w").await;
    cons.line("RDY 1").await;
    let msg = cons.read_message().await;
    let one = Selection {
        messages: vec![msg.id.clone()],
        ..Default::default()
    };
    assert_eq!(nsqd.discard("jobs", None, &one).await.unwrap(), 1);
    let page = wait_for(&server, "jobs", "w", DeliveryState::InFlight, 1).await;
    assert!(page.messages[0].discarding);

    // Failed, it would be retried; discarded, it is gone.
    cons.line(&format!("REQ {} 0", msg.id)).await;
    wait_for(&server, "jobs", "w", DeliveryState::InFlight, 0).await;
    wait_for(&server, "jobs", "w", DeliveryState::Waiting, 0).await;
    let history = nsqd.message(&msg.id).await.unwrap().unwrap();
    assert_eq!(
        history.summary.deliveries[0].state,
        DeliveryState::Discarded
    );
}

#[tokio::test]
async fn a_paused_channel_queues_and_delivers_once_resumed() {
    let server = start().await;
    let nsqd = server.nsqd();
    nsqd.create_channel("jobs", "w");
    nsqd.pause("jobs", Some("w")).await.unwrap();
    let addr = server.endpoint();

    let mut cons = Client::connect(&addr).await;
    cons.subscribe("jobs", "w").await;
    cons.line("RDY 1").await;
    let mut prod = Client::connect(&addr).await;
    prod.publish("jobs", b"held").await;
    assert_eq!(prod.read_response().await, "OK");
    wait_for(&server, "jobs", "w", DeliveryState::Waiting, 1).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    wait_for(&server, "jobs", "w", DeliveryState::Waiting, 1).await;

    nsqd.resume("jobs", Some("w")).await.unwrap();
    assert_eq!(cons.read_message().await.body, b"held");
}

#[tokio::test]
async fn a_broker_on_disk_carries_on_where_it_left_off() {
    let dir = tempfile::tempdir().unwrap();
    let opts = || Options {
        dir: Some(dir.path().to_path_buf()),
        ..Default::default()
    };
    let id = {
        let server = Server::start(opts()).await.unwrap();
        server.nsqd().create_channel("jobs", "w");
        let addr = server.endpoint();
        let mut prod = Client::connect(&addr).await;
        prod.publish("jobs", b"kept").await;
        assert_eq!(prod.read_response().await, "OK");
        // Handed out, and the broker goes away before it is finished.
        let mut cons = Client::connect(&addr).await;
        cons.subscribe("jobs", "w").await;
        cons.line("RDY 1").await;
        cons.read_message().await.id
    };

    let server = Server::start(opts()).await.unwrap();
    let page = wait_for(&server, "jobs", "w", DeliveryState::Waiting, 1).await;
    assert_eq!(page.messages[0].id, id);
    let mut cons = Client::connect(&server.endpoint()).await;
    cons.subscribe("jobs", "w").await;
    cons.line("RDY 1").await;
    let msg = cons.read_message().await;
    assert_eq!(
        (msg.id.as_str(), msg.attempts, msg.body.as_slice()),
        (id.as_str(), 1, b"kept".as_slice())
    );
}

/// Options for a broker whose messages say their ordering key: a body
/// `key:payload` is published with ordering key `key`, any other without.
fn ordered(dir: Option<std::path::PathBuf>) -> Options {
    Options {
        dir,
        describe: Some(Arc::new(|body: &[u8]| Description {
            ordering_key: std::str::from_utf8(body)
                .ok()
                .and_then(|b| b.split_once(':'))
                .map(|(key, _)| key.to_string()),
            ..Default::default()
        })),
        ..Default::default()
    }
}

/// Publishes each body, in order, waiting for each to be taken.
async fn publish_all(addr: &str, topic: &str, bodies: &[&str]) {
    let mut prod = Client::connect(addr).await;
    for body in bodies {
        prod.publish(topic, body.as_bytes()).await;
        assert_eq!(prod.read_response().await, "OK");
    }
}

/// Reads the next `n` messages, by body.
async fn read_bodies(cons: &mut Client, n: usize) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for _ in 0..n {
        let msg = cons.read_message().await;
        out.push((String::from_utf8(msg.body).unwrap(), msg.id));
    }
    out
}

/// Asserts nothing more is delivered for a while.
async fn nothing_more(cons: &mut Client) {
    let more = tokio::time::timeout(Duration::from_millis(150), cons.read_message()).await;
    assert!(
        more.is_err(),
        "delivered {:?}",
        more.map(|m| String::from_utf8(m.body).unwrap())
    );
}

fn sorted(mut bodies: Vec<String>) -> Vec<String> {
    bodies.sort();
    bodies
}

#[tokio::test]
async fn a_key_is_delivered_one_message_at_a_time_in_order_and_other_keys_alongside() {
    let server = Server::start(ordered(None)).await.unwrap();
    server.nsqd().create_channel("t", "c");
    let addr = server.endpoint();
    publish_all(&addr, "t", &["a:1", "a:2", "b:1", "plain", "a:3", "b:2"]).await;
    let page = wait_for(&server, "t", "c", DeliveryState::Waiting, 6).await;
    let keys: Vec<Option<&str>> = page
        .messages
        .iter()
        .map(|m| m.ordering_key.as_deref())
        .collect();
    // What can be delivered first, then what waits behind a head.
    assert_eq!(
        keys,
        [Some("a"), Some("b"), None, Some("a"), Some("a"), Some("b")]
    );

    let mut cons = Client::connect(&addr).await;
    cons.subscribe("t", "c").await;
    cons.line("RDY 10").await;
    // Each key's first, and what has no key: however much RDY is spare.
    let first = read_bodies(&mut cons, 3).await;
    let bodies: Vec<String> = first.iter().map(|(b, _)| b.clone()).collect();
    assert_eq!(sorted(bodies), ["a:1", "b:1", "plain"]);
    nothing_more(&mut cons).await;
    let summary = &server.nsqd().channels().await[0];
    assert_eq!((summary.in_flight, summary.waiting), (3, 3));

    // Each ack lets its key's next through, and only that.
    let id = |body: &str| first.iter().find(|(b, _)| b == body).unwrap().1.clone();
    cons.line(&format!("FIN {}", id("plain"))).await;
    nothing_more(&mut cons).await;
    cons.line(&format!("FIN {}", id("a:1"))).await;
    let (body, a2) = read_bodies(&mut cons, 1).await.remove(0);
    assert_eq!(body, "a:2");
    nothing_more(&mut cons).await;
    cons.line(&format!("FIN {}", id("b:1"))).await;
    cons.line(&format!("FIN {a2}")).await;
    let next = read_bodies(&mut cons, 2).await;
    let bodies: Vec<String> = next.iter().map(|(b, _)| b.clone()).collect();
    assert_eq!(sorted(bodies), ["a:3", "b:2"]);
}

#[tokio::test]
async fn a_failed_or_interrupted_message_is_delivered_again_before_the_next_of_its_key() {
    let server = Server::start(ordered(None)).await.unwrap();
    server.nsqd().create_channel("t", "c");
    let addr = server.endpoint();
    publish_all(&addr, "t", &["a:1", "a:2"]).await;

    let mut cons = Client::connect(&addr).await;
    cons.subscribe("t", "c").await;
    cons.line("RDY 10").await;
    let msg = cons.read_message().await;
    assert_eq!(msg.body, b"a:1");
    // Retried at once, and after a delay: a:1 again each time, not a:2.
    cons.line(&format!("REQ {} 0", msg.id)).await;
    let msg = cons.read_message().await;
    assert_eq!((msg.body.as_slice(), msg.attempts), (b"a:1".as_slice(), 2));
    cons.line(&format!("REQ {} 200", msg.id)).await;
    nothing_more(&mut cons).await;
    let msg = cons.read_message().await;
    assert_eq!((msg.body.as_slice(), msg.attempts), (b"a:1".as_slice(), 3));

    // The consumer goes away with it: the next consumer gets a:1 first.
    drop(cons);
    let mut cons = Client::connect(&addr).await;
    cons.subscribe("t", "c").await;
    cons.line("RDY 10").await;
    let msg = cons.read_message().await;
    assert_eq!(msg.body, b"a:1");
    nothing_more(&mut cons).await;
    cons.line(&format!("FIN {}", msg.id)).await;
    assert_eq!(cons.read_message().await.body, b"a:2");
}

#[tokio::test]
async fn a_message_timed_out_is_delivered_again_before_the_next_of_its_key() {
    let server = Server::start(ordered(None)).await.unwrap();
    server.nsqd().create_channel("t", "c");
    let addr = server.endpoint();
    publish_all(&addr, "t", &["a:1", "a:2"]).await;

    let mut cons = Client::connect(&addr).await;
    cons.identify(r#"{"msg_timeout":1000}"#).await;
    assert_eq!(cons.read_response().await, "OK");
    cons.subscribe("t", "c").await;
    cons.line("RDY 10").await;
    assert_eq!(cons.read_message().await.body, b"a:1");
    // Never finished: after the timeout it is a:1 again.
    let msg = cons.read_message().await;
    assert_eq!((msg.body.as_slice(), msg.attempts), (b"a:1".as_slice(), 2));
    cons.line(&format!("FIN {}", msg.id)).await;
    assert_eq!(cons.read_message().await.body, b"a:2");
}

#[tokio::test]
async fn a_dead_letter_lets_its_key_move_on_and_rejoins_at_the_back_once_released() {
    let server = Server::start(ordered(None)).await.unwrap();
    let nsqd = server.nsqd();
    nsqd.configure_channel(
        "t",
        "c",
        ChannelConfig {
            max_attempts: Some(1),
            ..Default::default()
        },
    );
    let addr = server.endpoint();
    publish_all(&addr, "t", &["a:1", "a:2", "a:3"]).await;

    let mut cons = Client::connect(&addr).await;
    cons.subscribe("t", "c").await;
    cons.line("RDY 10").await;
    let a1 = cons.read_message().await;
    assert_eq!(a1.body, b"a:1");
    cons.line(&format!("REQ {} 0", a1.id)).await;
    // Dead: the next of its key is delivered.
    let a2 = cons.read_message().await;
    assert_eq!(a2.body, b"a:2");
    wait_for(&server, "t", "c", DeliveryState::Dead, 1).await;

    // Released while a:2 is in flight, it waits behind a:3.
    assert_eq!(
        nsqd.release("t", Some("c"), &Selection::default())
            .await
            .unwrap(),
        1
    );
    nothing_more(&mut cons).await;
    cons.line(&format!("FIN {}", a2.id)).await;
    let a3 = cons.read_message().await;
    assert_eq!(a3.body, b"a:3");
    nothing_more(&mut cons).await;
    cons.line(&format!("FIN {}", a3.id)).await;
    let again = cons.read_message().await;
    assert_eq!((again.id, again.attempts), (a1.id, 1));
}

#[tokio::test]
async fn discarding_a_key_s_messages_lets_the_rest_of_its_line_through() {
    let server = Server::start(ordered(None)).await.unwrap();
    let nsqd = server.nsqd();
    nsqd.create_channel("t", "c");
    let addr = server.endpoint();
    publish_all(&addr, "t", &["a:1", "a:2", "a:3", "a:4"]).await;
    let page = wait_for(&server, "t", "c", DeliveryState::Waiting, 4).await;
    let ids: Vec<String> = page.messages.iter().map(|m| m.id.clone()).collect();

    // The head in flight, and one behind it, discarded.
    let mut cons = Client::connect(&addr).await;
    cons.subscribe("t", "c").await;
    cons.line("RDY 10").await;
    let a1 = cons.read_message().await;
    let pick = Selection {
        messages: vec![ids[0].clone(), ids[1].clone()],
        ..Default::default()
    };
    assert_eq!(nsqd.discard("t", None, &pick).await.unwrap(), 2);
    nothing_more(&mut cons).await;
    // Its attempt ends, and with it the head: a:2 is gone too, so a:3.
    cons.line(&format!("REQ {} 0", a1.id)).await;
    let a3 = cons.read_message().await;
    assert_eq!(a3.body, b"a:3");

    // A waiting head discarded: the next takes its place.
    nsqd.pause("t", Some("c")).await.unwrap();
    cons.line(&format!("FIN {}", a3.id)).await;
    wait_for(&server, "t", "c", DeliveryState::InFlight, 0).await;
    publish_all(&addr, "t", &["a:5"]).await;
    let pick = Selection {
        messages: vec![ids[3].clone()],
        ..Default::default()
    };
    assert_eq!(nsqd.discard("t", Some("c"), &pick).await.unwrap(), 1);
    nsqd.resume("t", Some("c")).await.unwrap();
    assert_eq!(cons.read_message().await.body, b"a:5");
}

#[tokio::test]
async fn a_key_s_line_carries_on_in_order_once_the_broker_is_opened_again() {
    let dir = tempfile::tempdir().unwrap();
    let opts = || ordered(Some(dir.path().to_path_buf()));
    {
        let server = Server::start(opts()).await.unwrap();
        server.nsqd().create_channel("t", "c");
        let addr = server.endpoint();
        publish_all(&addr, "t", &["a:1", "a:2", "b:1", "b:2"]).await;
        let mut cons = Client::connect(&addr).await;
        cons.subscribe("t", "c").await;
        cons.line("RDY 10").await;
        // a:1 is failed, to be retried later; b:1 is in flight as the
        // broker goes away.
        for (body, id) in read_bodies(&mut cons, 2).await {
            if body == "a:1" {
                cons.line(&format!("REQ {id} 500")).await;
            }
        }
        wait_for(&server, "t", "c", DeliveryState::Retrying, 1).await;
        server.nsqd().flush().await;
    }

    let server = Server::start(opts()).await.unwrap();
    let mut cons = Client::connect(&server.endpoint()).await;
    cons.subscribe("t", "c").await;
    cons.line("RDY 10").await;
    // b:1 again, not b:2; and nothing of a until a:1 is due.
    let b1 = cons.read_message().await;
    assert_eq!(b1.body, b"b:1");
    nothing_more(&mut cons).await;
    let a1 = cons.read_message().await;
    assert_eq!((a1.body.as_slice(), a1.attempts), (b"a:1".as_slice(), 2));
    cons.line(&format!("FIN {}", b1.id)).await;
    cons.line(&format!("FIN {}", a1.id)).await;
    let rest = read_bodies(&mut cons, 2).await;
    let bodies: Vec<String> = rest.into_iter().map(|(b, _)| b).collect();
    assert_eq!(sorted(bodies), ["a:2", "b:2"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_key_s_messages_published_at_once_are_delivered_in_the_order_they_are_numbered() {
    let server = Server::start(ordered(None)).await.unwrap();
    server.nsqd().create_channel("t", "c");
    let addr = server.endpoint();
    let (producers, each) = (8, 25);
    let mut publishing = Vec::new();
    for p in 0..producers {
        let addr = addr.clone();
        publishing.push(tokio::spawn(async move {
            let bodies: Vec<String> = (0..each).map(|i| format!("a:{p}-{i}")).collect();
            let bodies: Vec<&str> = bodies.iter().map(String::as_str).collect();
            publish_all(&addr, "t", &bodies).await;
        }));
    }
    for p in publishing {
        p.await.unwrap();
    }

    // A message's id is its number: each is delivered after every one
    // numbered before it.
    let mut cons = Client::connect(&addr).await;
    cons.subscribe("t", "c").await;
    cons.line("RDY 10").await;
    let mut last = String::new();
    for _ in 0..producers * each {
        let msg = cons.read_message().await;
        assert!(msg.id > last, "{} delivered after {last}", msg.id);
        last = msg.id.clone();
        cons.line(&format!("FIN {}", msg.id)).await;
    }
}

/// Publishes `body` to `topic`, held for `delay_ms` (DPUB).
async fn publish_deferred(addr: &str, topic: &str, body: &str, delay_ms: u64) {
    let mut prod = Client::connect(addr).await;
    prod.line(&format!("DPUB {topic} {delay_ms}")).await;
    prod.write_body(body.as_bytes()).await;
    assert_eq!(prod.read_response().await, "OK");
}

#[tokio::test]
async fn a_deferred_message_keeps_its_place_in_its_key_s_line() {
    let server = Server::start(ordered(None)).await.unwrap();
    server.nsqd().create_channel("t", "c");
    let addr = server.endpoint();
    let mut cons = Client::connect(&addr).await;
    cons.subscribe("t", "c").await;
    cons.line("RDY 10").await;

    // Deferred, it heads its line: what is published behind it waits for it.
    publish_deferred(&addr, "t", "a:1", 300).await;
    publish_all(&addr, "t", &["a:2", "b:1"]).await;
    assert_eq!(cons.read_message().await.body, b"b:1");
    nothing_more(&mut cons).await;
    let a1 = cons.read_message().await;
    assert_eq!(a1.body, b"a:1");
    nothing_more(&mut cons).await;
    cons.line(&format!("FIN {}", a1.id)).await;
    let a2 = cons.read_message().await;
    assert_eq!(a2.body, b"a:2");

    // Deferred behind a head, it waits its turn even once due, and what is
    // published behind it waits behind it.
    publish_deferred(&addr, "t", "a:3", 100).await;
    publish_all(&addr, "t", &["a:4"]).await;
    wait_for(&server, "t", "c", DeliveryState::Waiting, 2).await;
    nothing_more(&mut cons).await;
    cons.line(&format!("FIN {}", a2.id)).await;
    let a3 = cons.read_message().await;
    assert_eq!(a3.body, b"a:3");
    nothing_more(&mut cons).await;
    cons.line(&format!("FIN {}", a3.id)).await;
    assert_eq!(cons.read_message().await.body, b"a:4");
}

#[tokio::test]
async fn a_deferred_message_keeps_its_place_once_the_broker_is_opened_again() {
    let dir = tempfile::tempdir().unwrap();
    let opts = || ordered(Some(dir.path().to_path_buf()));
    {
        let server = Server::start(opts()).await.unwrap();
        server.nsqd().create_channel("t", "c");
        let addr = server.endpoint();
        publish_all(&addr, "t", &["a:1"]).await;
        publish_deferred(&addr, "t", "a:2", 600).await;
        publish_deferred(&addr, "t", "b:1", 600).await;
        publish_all(&addr, "t", &["a:3", "b:2"]).await;
        wait_for(&server, "t", "c", DeliveryState::Waiting, 3).await;
        server.nsqd().flush().await;
    }

    let server = Server::start(opts()).await.unwrap();
    let mut cons = Client::connect(&server.endpoint()).await;
    cons.subscribe("t", "c").await;
    cons.line("RDY 10").await;
    // a:1, and b:1 heading its line once due; a:2 holds up a:3 behind it.
    let a1 = cons.read_message().await;
    assert_eq!(a1.body, b"a:1");
    cons.line(&format!("FIN {}", a1.id)).await;
    nothing_more(&mut cons).await;
    let due = read_bodies(&mut cons, 2).await;
    let bodies: Vec<String> = due.iter().map(|(b, _)| b.clone()).collect();
    assert_eq!(sorted(bodies), ["a:2", "b:1"]);
    nothing_more(&mut cons).await;
    for (_, id) in &due {
        cons.line(&format!("FIN {id}")).await;
    }
    let rest = read_bodies(&mut cons, 2).await;
    let bodies: Vec<String> = rest.into_iter().map(|(b, _)| b).collect();
    assert_eq!(sorted(bodies), ["a:3", "b:2"]);
}

#[tokio::test]
async fn a_released_dead_letter_stays_at_the_back_of_its_line_once_the_broker_is_opened_again() {
    let dir = tempfile::tempdir().unwrap();
    let opts = || ordered(Some(dir.path().to_path_buf()));
    {
        let server = Server::start(opts()).await.unwrap();
        let nsqd = server.nsqd();
        nsqd.configure_channel(
            "t",
            "c",
            ChannelConfig {
                max_attempts: Some(1),
                ..Default::default()
            },
        );
        let addr = server.endpoint();
        publish_all(&addr, "t", &["a:1", "a:2", "a:3"]).await;
        let mut cons = Client::connect(&addr).await;
        cons.subscribe("t", "c").await;
        cons.line("RDY 10").await;
        // a:1 dead, a:2 in flight, then a:1 released behind a:3, and a:4
        // published behind it.
        let a1 = cons.read_message().await;
        cons.line(&format!("REQ {} 0", a1.id)).await;
        assert_eq!(cons.read_message().await.body, b"a:2");
        wait_for(&server, "t", "c", DeliveryState::Dead, 1).await;
        assert_eq!(
            nsqd.release("t", Some("c"), &Selection::default())
                .await
                .unwrap(),
            1
        );
        publish_all(&addr, "t", &["a:4"]).await;
        wait_for(&server, "t", "c", DeliveryState::Waiting, 3).await;
        nsqd.flush().await;
    }

    let server = Server::start(opts()).await.unwrap();
    let mut cons = Client::connect(&server.endpoint()).await;
    cons.subscribe("t", "c").await;
    cons.line("RDY 10").await;
    let mut order = Vec::new();
    for _ in 0..4 {
        let msg = cons.read_message().await;
        nothing_more(&mut cons).await;
        order.push(String::from_utf8(msg.body).unwrap());
        cons.line(&format!("FIN {}", msg.id)).await;
    }
    assert_eq!(order, ["a:2", "a:3", "a:1", "a:4"]);
}

#[tokio::test]
async fn a_released_dead_letter_is_listed_behind_the_messages_it_is_queued_behind() {
    let dir = tempfile::tempdir().unwrap();
    let opts = || ordered(Some(dir.path().to_path_buf()));
    // The bodies of a page's messages, in the order listed.
    async fn listed(server: &Server, offset: usize, limit: usize) -> Vec<String> {
        let page = server
            .nsqd()
            .queue("t", "c", vec![DeliveryState::Waiting], offset, limit)
            .await
            .unwrap();
        let mut bodies = Vec::new();
        for m in page.messages {
            let detail = server.nsqd().message(&m.id).await.unwrap().unwrap();
            bodies.push(String::from_utf8(detail.body.to_vec()).unwrap());
        }
        bodies
    }
    {
        let server = Server::start(opts()).await.unwrap();
        let nsqd = server.nsqd();
        nsqd.configure_channel(
            "t",
            "c",
            ChannelConfig {
                max_attempts: Some(1),
                ..Default::default()
            },
        );
        let addr = server.endpoint();
        publish_all(&addr, "t", &["a:1", "a:2", "a:3"]).await;
        let mut cons = Client::connect(&addr).await;
        cons.subscribe("t", "c").await;
        cons.line("RDY 10").await;
        // a:1 dead, a:2 in flight, then a:1 released behind a:3, and a:4
        // published behind it.
        let a1 = cons.read_message().await;
        cons.line(&format!("REQ {} 0", a1.id)).await;
        assert_eq!(cons.read_message().await.body, b"a:2");
        wait_for(&server, "t", "c", DeliveryState::Dead, 1).await;
        nsqd.release("t", Some("c"), &Selection::default())
            .await
            .unwrap();
        publish_all(&addr, "t", &["a:4"]).await;
        wait_for(&server, "t", "c", DeliveryState::Waiting, 3).await;
        assert_eq!(listed(&server, 0, 10).await, ["a:3", "a:1", "a:4"]);
        // A page is taken from the line as it is delivered.
        assert_eq!(listed(&server, 1, 1).await, ["a:1"]);
        nsqd.flush().await;
    }

    // Opened again, a:2's attempt was cut off and it heads the line again.
    let server = Server::start(opts()).await.unwrap();
    assert_eq!(listed(&server, 0, 10).await, ["a:2", "a:3", "a:1", "a:4"]);
}
