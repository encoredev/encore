//! The client against small fake nsqds and nsqlookupds, which answer as the
//! test says.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use encore_nsq::protocol::{Command, Frame, Message as Delivery, MsgId, read_command};
use encore_nsq::{
    Consumer, ConsumerConfig, InvalidName, Producer, PublishError, Publisher, Source,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

/// What a fake nsqd does in answer to a command.
enum Reply {
    Send(Frame),
    Close,
}

/// An nsqd that answers each command as `behave` says, given the number of
/// the connection it came on, and tells `events` of each command.
struct Nsqd {
    addr: String,
    events: mpsc::UnboundedReceiver<(usize, Command)>,
}

type Behave = Arc<dyn Fn(usize, &Command) -> Vec<Reply> + Send + Sync>;

async fn nsqd(behave: impl Fn(usize, &Command) -> Vec<Reply> + Send + Sync + 'static) -> Nsqd {
    let behave: Behave = Arc::new(behave);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let (tx, events) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut n = 0;
        while let Ok((stream, _)) = listener.accept().await {
            let (behave, tx) = (behave.clone(), tx.clone());
            tokio::spawn(async move {
                let (rd, mut wr) = stream.into_split();
                let mut rd = BufReader::new(rd);
                let mut magic = [0u8; 4];
                if rd.read_exact(&mut magic).await.is_err() {
                    return;
                }
                while let Ok(Some(cmd)) = read_command(&mut rd).await {
                    let replies = behave(n, &cmd);
                    _ = tx.send((n, cmd));
                    for reply in replies {
                        match reply {
                            Reply::Send(frame) => {
                                if wr.write_all(&frame.encode()).await.is_err() {
                                    return;
                                }
                            }
                            Reply::Close => return,
                        }
                    }
                }
            });
            n += 1;
        }
    });
    Nsqd { addr, events }
}

/// As nsqd answers: IDENTIFY with what it negotiated, SUB, PUB and MPUB
/// with OK, CLS with CLOSE_WAIT; the rest with nothing.
fn answer(cmd: &Command) -> Vec<Reply> {
    match cmd {
        Command::Identify(_) => vec![Reply::Send(Frame::response_str(
            r#"{"max_rdy_count":2500,"version":"1.3.0","msg_timeout":60000,"auth_required":false}"#,
        ))],
        Command::Sub { .. } | Command::Pub { .. } | Command::Mpub { .. } => {
            vec![Reply::Send(Frame::ok())]
        }
        Command::Cls => vec![Reply::Send(Frame::response_str("CLOSE_WAIT"))],
        _ => vec![],
    }
}

/// As [`answer`], and delivers a message with `body` on each connection, on
/// its first RDY above 0.
fn delivering(body: &'static str) -> impl Fn(usize, &Command) -> Vec<Reply> {
    let delivered = std::sync::Mutex::new(std::collections::HashSet::new());
    move |n, cmd| match cmd {
        Command::Rdy(count) if *count > 0 && delivered.lock().unwrap().insert(n) => {
            vec![Reply::Send(Frame::Message(Delivery {
                id: MsgId::from_counter(n as u64 + 1),
                body: Bytes::from_static(body.as_bytes()),
                timestamp: 1_700_000_000_000_000_000,
                attempts: 1,
            }))]
        }
        _ => answer(cmd),
    }
}

/// An address nothing listens on.
async fn nowhere() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap().to_string()
}

/// The next command `nsqd` received that `want` picks.
async fn next_event<T>(nsqd: &mut Nsqd, mut want: impl FnMut(usize, &Command) -> Option<T>) -> T {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let (n, cmd) = nsqd.events.recv().await.expect("the nsqd's events");
            if let Some(found) = want(n, &cmd) {
                return found;
            }
        }
    })
    .await
    .expect("the command, in time")
}

#[tokio::test]
async fn a_publish_is_answered_once_the_broker_has_acknowledged_it() {
    let mut nsqd = nsqd(|_, cmd| answer(cmd)).await;
    let publisher = Publisher::new(vec![Source::Nsqd(nsqd.addr.clone())]);

    // Before the producer is connected: it waits for it.
    publisher
        .publish("orders", vec![Bytes::from_static(b"one")])
        .await
        .unwrap();
    let body = next_event(&mut nsqd, |_, cmd| match cmd {
        Command::Pub { topic, body } if topic == "orders" => Some(body.clone()),
        _ => None,
    })
    .await;
    assert_eq!(body, "one");

    publisher
        .publish(
            "orders",
            vec![Bytes::from_static(b"two"), Bytes::from_static(b"three")],
        )
        .await
        .unwrap();
    let bodies = next_event(&mut nsqd, |_, cmd| match cmd {
        Command::Mpub { messages, .. } => Some(messages.clone()),
        _ => None,
    })
    .await;
    assert_eq!(bodies, vec!["two", "three"]);
}

#[tokio::test]
async fn publishes_go_to_a_broker_that_is_up() {
    let mut nsqd = nsqd(|_, cmd| answer(cmd)).await;
    let publisher = Publisher::new(vec![
        Source::Nsqd(nowhere().await),
        Source::Nsqd(nsqd.addr.clone()),
    ]);
    for i in 0..10 {
        publisher
            .publish("orders", vec![Bytes::from(format!("{i}"))])
            .await
            .unwrap();
    }
    for i in 0..10 {
        let body = next_event(&mut nsqd, |_, cmd| match cmd {
            Command::Pub { body, .. } => Some(body.clone()),
            _ => None,
        })
        .await;
        assert_eq!(body, format!("{i}"));
    }
}

/// A name is written into its command as it is: one that is not a name NSQ
/// takes, such as one with a newline in it, is refused before anything is
/// sent, where it would otherwise be read as a command of its own.
#[tokio::test]
async fn a_name_nsq_does_not_take_is_refused_before_it_is_sent() {
    let mut nsqd = nsqd(|_, cmd| answer(cmd)).await;
    let injected = "orders 0\nCLS\n";
    let body = || vec![Bytes::from_static(b"one")];

    let publisher = Publisher::new(vec![Source::Nsqd(nsqd.addr.clone())]);
    let err = publisher.publish(injected, body()).await.unwrap_err();
    assert!(matches!(err, PublishError::InvalidTopic(_)), "{err}");

    let producer = Producer::new(nsqd.addr.clone());
    let mut connected = producer.connected();
    tokio::time::timeout(Duration::from_secs(10), connected.wait_for(|c| *c))
        .await
        .expect("connected in time")
        .unwrap();
    let err = producer
        .publish(injected, Bytes::from_static(b"one"))
        .await
        .unwrap_err();
    assert!(matches!(err, PublishError::InvalidTopic(_)), "{err}");
    let err = producer
        .publish_multiple(injected, body())
        .await
        .unwrap_err();
    assert!(matches!(err, PublishError::InvalidTopic(_)), "{err}");

    for (topic, channel) in [(injected, "ship"), ("orders", "ship\nCLS")] {
        let err = Consumer::new(ConsumerConfig {
            topic: topic.into(),
            channel: channel.into(),
            max_in_flight: 1,
            sources: vec![Source::Nsqd(nsqd.addr.clone())],
        })
        .unwrap_err();
        assert!(matches!(err, InvalidName(_)), "{err}");
    }

    // Nothing reached the broker past the handshakes.
    publisher.publish("orders", body()).await.unwrap();
    let (_, first) = nsqd.events.recv().await.unwrap();
    assert!(matches!(first, Command::Identify(_)), "{first:?}");
    while let Ok((_, cmd)) = nsqd.events.try_recv() {
        match cmd {
            Command::Identify(_) => {}
            Command::Pub { topic, .. } => assert_eq!(topic, "orders"),
            other => panic!("{other:?} reached the broker"),
        }
    }
}

#[tokio::test]
async fn a_refused_publish_fails_and_is_not_sent_again() {
    let mut nsqd = nsqd(|_, cmd| match cmd {
        Command::Pub { .. } => vec![Reply::Send(Frame::error("E_BAD_TOPIC")), Reply::Close],
        _ => answer(cmd),
    })
    .await;
    let publisher = Publisher::new(vec![Source::Nsqd(nsqd.addr.clone())]);
    let err = publisher
        .publish("orders", vec![Bytes::from_static(b"one")])
        .await
        .unwrap_err();
    assert!(matches!(err, PublishError::Refused { .. }), "{err}");
    assert!(err.to_string().contains("E_BAD_TOPIC"), "{err}");

    // Sent once.
    let mut pubs = 0;
    while let Ok((_, cmd)) = nsqd.events.try_recv() {
        pubs += usize::from(matches!(cmd, Command::Pub { .. }));
    }
    assert_eq!(pubs, 1);
}

#[tokio::test]
async fn a_publish_the_broker_does_not_acknowledge_is_sent_again() {
    // The first connection takes the message, and answers nothing.
    let mut nsqd = nsqd(|n, cmd| match cmd {
        Command::Pub { .. } if n == 0 => vec![],
        _ => answer(cmd),
    })
    .await;
    let publisher = Publisher::new(vec![Source::Nsqd(nsqd.addr.clone())]);
    publisher
        .publish("orders", vec![Bytes::from_static(b"one")])
        .await
        .unwrap();
    for conn in [0, 1] {
        next_event(&mut nsqd, |n, cmd| {
            matches!(cmd, Command::Pub { .. })
                .then_some(n)
                .filter(|&n| n == conn)
        })
        .await;
    }
}

#[tokio::test]
async fn a_publish_a_broker_failed_to_store_goes_to_another() {
    // The first broker fails to store it, and closes the connection, as
    // nsqd does on its way down.
    let mut failing = nsqd(|_, cmd| match cmd {
        Command::Pub { .. } => vec![
            Reply::Send(Frame::error("E_PUB_FAILED PUB failed exiting")),
            Reply::Close,
        ],
        _ => answer(cmd),
    })
    .await;
    let mut up = nsqd(|_, cmd| answer(cmd)).await;
    let publisher = Publisher::new(vec![
        Source::Nsqd(failing.addr.clone()),
        Source::Nsqd(up.addr.clone()),
    ]);
    // Once both are connected, so that the first publish goes to the one
    // that fails.
    next_event(&mut failing, |_, cmd| {
        matches!(cmd, Command::Identify(_)).then_some(())
    })
    .await;
    next_event(&mut up, |_, cmd| {
        matches!(cmd, Command::Identify(_)).then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    for _ in 0..2 {
        publisher
            .publish("orders", vec![Bytes::from_static(b"one")])
            .await
            .unwrap();
    }
    next_event(&mut failing, |_, cmd| {
        matches!(cmd, Command::Pub { .. }).then_some(())
    })
    .await;
    for _ in 0..2 {
        next_event(&mut up, |_, cmd| {
            matches!(cmd, Command::Pub { .. }).then_some(())
        })
        .await;
    }
}

#[tokio::test]
async fn a_publish_answered_with_anything_but_ok_is_sent_again() {
    let mut nsqd = nsqd(|n, cmd| match cmd {
        Command::Pub { .. } if n == 0 => vec![Reply::Send(Frame::response_str("CLOSE_WAIT"))],
        _ => answer(cmd),
    })
    .await;
    let publisher = Publisher::new(vec![Source::Nsqd(nsqd.addr.clone())]);
    publisher
        .publish("orders", vec![Bytes::from_static(b"one")])
        .await
        .unwrap();
    for conn in [0, 1] {
        next_event(&mut nsqd, |n, cmd| {
            matches!(cmd, Command::Pub { .. })
                .then_some(n)
                .filter(|&n| n == conn)
        })
        .await;
    }
}

#[tokio::test]
async fn a_publish_fails_when_no_broker_connects_in_time() {
    let addr = nowhere().await;
    let publisher = Publisher::new(vec![Source::Nsqd(addr.clone())]);
    let err = publisher
        .publish("orders", vec![Bytes::from_static(b"one")])
        .await
        .unwrap_err();
    assert!(matches!(err, PublishError::NotConnected { .. }), "{err}");
    assert!(
        err.to_string()
            .contains(&format!("not connected to the NSQ broker at {addr}")),
        "{err}"
    );
}

#[tokio::test]
async fn messages_come_from_every_broker_and_are_answered_on_their_connection() {
    let mut a = nsqd(delivering("a")).await;
    let mut b = nsqd(delivering("b")).await;
    let mut consumer = Consumer::new(ConsumerConfig {
        topic: "orders".into(),
        channel: "ship".into(),
        max_in_flight: 2,
        sources: vec![Source::Nsqd(a.addr.clone()), Source::Nsqd(b.addr.clone())],
    })
    .unwrap();
    let mut got = Vec::new();
    for _ in 0..2 {
        let msg = tokio::time::timeout(Duration::from_secs(10), consumer.next())
            .await
            .expect("a message, in time")
            .unwrap();
        got.push(msg);
    }
    got.sort_by(|x, y| x.body.cmp(&y.body));
    let [from_a, from_b]: [_; 2] = got.try_into().unwrap();
    assert_eq!((&from_a.body[..], &from_b.body[..]), (&b"a"[..], &b"b"[..]));
    let (a_id, b_id) = (from_a.id, from_b.id);
    from_a.finish();
    from_b.requeue(Duration::from_secs(2));

    // Each subscribed, with a share of the messages in flight of its own.
    for nsqd in [&mut a, &mut b] {
        next_event(nsqd, |_, cmd| match cmd {
            Command::Sub { topic, channel } => {
                assert_eq!((topic.as_str(), channel.as_str()), ("orders", "ship"));
                Some(())
            }
            _ => None,
        })
        .await;
    }
    let finished = next_event(&mut a, |_, cmd| match cmd {
        Command::Fin(id) => Some(*id),
        Command::Req { .. } => panic!("a REQ to the wrong broker"),
        _ => None,
    })
    .await;
    assert_eq!(finished, a_id);
    let requeued = next_event(&mut b, |_, cmd| match cmd {
        Command::Req { id, delay_ms } => Some((*id, *delay_ms)),
        Command::Fin(_) => panic!("a FIN to the wrong broker"),
        _ => None,
    })
    .await;
    assert_eq!(requeued, (b_id, 2000));
}

#[tokio::test]
async fn with_fewer_messages_in_flight_than_brokers_each_broker_gets_its_turn() {
    let mut a = nsqd(|_, cmd| answer(cmd)).await;
    let mut b = nsqd(|_, cmd| answer(cmd)).await;
    let _consumer = Consumer::new(ConsumerConfig {
        topic: "orders".into(),
        channel: "ship".into(),
        max_in_flight: 1,
        sources: vec![Source::Nsqd(a.addr.clone()), Source::Nsqd(b.addr.clone())],
    })
    .unwrap();
    for nsqd in [&mut a, &mut b] {
        next_event(nsqd, |_, cmd| matches!(cmd, Command::Rdy(1)).then_some(())).await;
    }
}

#[tokio::test]
async fn closing_sends_the_answers_given_and_ends_the_connections() {
    let mut nsqd = nsqd(delivering("a")).await;
    let mut consumer = Consumer::new(ConsumerConfig {
        topic: "orders".into(),
        channel: "ship".into(),
        max_in_flight: 1,
        sources: vec![Source::Nsqd(nsqd.addr.clone())],
    })
    .unwrap();
    let msg = tokio::time::timeout(Duration::from_secs(10), consumer.next())
        .await
        .expect("a message, in time")
        .unwrap();
    let id = msg.id;
    msg.finish();
    tokio::time::timeout(Duration::from_secs(5), consumer.close())
        .await
        .expect("closed, in time");

    let finished = next_event(&mut nsqd, |_, cmd| match cmd {
        Command::Fin(fin) => Some(*fin),
        Command::Cls => panic!("CLS before the FIN"),
        _ => None,
    })
    .await;
    assert_eq!(finished, id);
    next_event(&mut nsqd, |_, cmd| {
        matches!(cmd, Command::Cls).then_some(())
    })
    .await;
}

/// An nsqlookupd that knows of the nsqd at `nsqd`, which has every topic.
async fn lookupd(nsqd: &str) -> String {
    let (host, port) = nsqd.rsplit_once(':').unwrap();
    let body = format!(
        r#"{{"channels":[],"producers":[{{"remote_address":"{nsqd}","hostname":"fake","broadcast_address":"{host}","tcp_port":{port},"http_port":0,"version":"1.3.0"}}]}}"#
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let body = body.clone();
            tokio::spawn(async move {
                let mut req = Vec::new();
                let mut buf = [0u8; 1024];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                    }
                }
                let line = String::from_utf8_lossy(&req);
                let found = line.starts_with("GET /nodes ")
                    || line.starts_with("GET /lookup?topic=orders ");
                let resp = if found {
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else {
                    "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        .to_string()
                };
                _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn brokers_are_found_through_nsqlookupd() {
    let mut nsqd = nsqd(delivering("a")).await;
    let lookupd = Source::parse(&format!("{}/", lookupd(&nsqd.addr).await));

    let publisher = Publisher::new(vec![lookupd.clone()]);
    publisher
        .publish("orders", vec![Bytes::from_static(b"one")])
        .await
        .unwrap();
    next_event(&mut nsqd, |_, cmd| {
        matches!(cmd, Command::Pub { .. }).then_some(())
    })
    .await;

    let mut consumer = Consumer::new(ConsumerConfig {
        topic: "orders".into(),
        channel: "ship".into(),
        max_in_flight: 1,
        sources: vec![lookupd],
    })
    .unwrap();
    let msg = tokio::time::timeout(Duration::from_secs(10), consumer.next())
        .await
        .expect("a message, in time")
        .unwrap();
    assert_eq!(msg.body, "a");
}
