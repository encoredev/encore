//! A gateway program through real pingora, its Middleware a binding on a
//! thread of its own, pulling and answering as the Go SDK does.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::thread::JoinHandle;

use encore_gateway::program::Listen;
use encore_sdk_core::shutdown::{ShutdownPhase, ShutdownResult};
use pb::service_discovery::Location;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::*;
use crate::packed::tests::{Decoded, decode_batch, replies, view_of};
use crate::packed::{FLAG_REPLY, KIND_COMPLETE, KIND_FINISH, KIND_REQUEST, KIND_RESPONSE};

/// The slice of a program hosting `edge`, routing `GET /users/{id}` to
/// `users`, behind the runtime proxy at `proxy`.
fn slice(proxy: SocketAddr) -> pb::RuntimeConfig {
    let gateway = pb::Gateway {
        rid: "gw:edge".into(),
        encore_name: "edge".into(),
        routes: vec![encore_gateway::Route {
            path: "/users/{id}".into(),
            methods: vec!["GET".into()],
            service: "users".into(),
            service_path: String::new(),
        }],
        ..Default::default()
    };
    let services = HashMap::from([(
        "users".to_string(),
        Location {
            base_url: format!("http://{proxy}/users"),
            auth_methods: Vec::new(),
        },
    )]);
    pb::RuntimeConfig {
        infra: Some(pb::Infrastructure {
            resources: Some(pb::infrastructure::Resources {
                gateways: vec![gateway],
                ..Default::default()
            }),
            credentials: None,
        }),
        deployment: Some(pb::Deployment {
            hosted_gateways: vec!["edge".into()],
            service_discovery: Some(pb::ServiceDiscovery {
                services,
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn env() -> ProgramEnv {
    ProgramEnv {
        listen: Listen::Tcp(SocketAddr::from(([127, 0, 0, 1], 0))),
        signing_socket: None,
        behind_front: false,
    }
}

/// An upstream recording the head of each request, answering `200
/// upstream`.
async fn proxy(seen: Arc<Mutex<Vec<String>>>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                seen.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..n]).to_lowercase());
                let resp =
                    "HTTP/1.1 200 OK\r\ncontent-length: 8\r\nconnection: close\r\n\r\nupstream";
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    addr
}

async fn get(addr: SocketAddr, path: &str) -> String {
    let mut conn = TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer t\r\n\
         connection: close\r\n\r\n"
    );
    conn.write_all(head.as_bytes()).await.unwrap();
    let mut resp = Vec::new();
    conn.read_to_end(&mut resp).await.unwrap();
    String::from_utf8_lossy(&resp).to_lowercase()
}

/// A binding: pulls until the gateway closes, answering each event awaiting
/// a reply with `answer`'s reply after its delay, and recording every event
/// and what each reply came to.
struct Binding {
    events: Arc<Mutex<Vec<Decoded>>>,
    replies: Arc<Mutex<Vec<Result<bool, String>>>>,
    thread: Option<JoinHandle<()>>,
}

type Answer = dyn Fn(&Decoded) -> (Duration, Vec<u8>) + Send + Sync;

impl Binding {
    fn start(host: Arc<Host>, answer: Arc<Answer>) -> Self {
        let events = Arc::new(Mutex::new(Vec::new()));
        let replies = Arc::new(Mutex::new(Vec::new()));
        let thread = {
            let (events, replies) = (events.clone(), replies.clone());
            std::thread::spawn(move || {
                loop {
                    match host.next(16, Duration::from_millis(50)) {
                        Next::Batch(batch) => {
                            let (_, batch) = decode_batch(&batch);
                            for event in batch {
                                events.lock().unwrap().push(event.clone());
                                if event.flags & FLAG_REPLY != 0 {
                                    let (delay, reply) = answer(&event);
                                    std::thread::sleep(delay);
                                    let replied = host.reply(event.event_id, &reply);
                                    replies.lock().unwrap().push(replied);
                                }
                            }
                        }
                        Next::Timeout => {}
                        Next::Closed => return,
                    }
                }
            })
        };
        Binding {
            events,
            replies,
            thread: Some(thread),
        }
    }

    /// The kinds of the events of `middleware`, with whether each awaited a
    /// reply.
    fn kinds(&self, middleware: u32) -> Vec<(u8, bool)> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.middleware == middleware)
            .map(|e| (e.kind, e.flags & FLAG_REPLY != 0))
            .collect()
    }
}

/// The address a program serving locally listens on.
fn tcp(listen: Listen) -> SocketAddr {
    match listen {
        Listen::Tcp(addr) => addr,
        Listen::Unix(path) => panic!("listening on {}", path.display()),
    }
}

/// Serves `host`'s gateway in front of a recording proxy, returning its
/// address, what the proxy saw, and the servers to stop.
async fn serve(host: &Host) -> (SocketAddr, Arc<Mutex<Vec<String>>>, Arc<Serving>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let proxy = proxy(seen.clone()).await;
    let serving = Arc::new(Serving::default());
    let listen = host
        .serve(
            &slice(proxy),
            &env(),
            &tokio::runtime::Handle::current(),
            &serving,
        )
        .unwrap();
    (tcp(listen), seen, serving)
}

/// Stops the gateway as the shutdown does, and waits for the binding to
/// hear it has closed.
async fn stop(serving: &Serving, binding: &mut Binding) {
    serving.stop();
    tokio::time::timeout(Duration::from_secs(15), serving.drained())
        .await
        .expect("the gateway drains");
    let thread = binding.thread.take().expect("a running binding");
    tokio::task::spawn_blocking(move || thread.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hooks_reach_the_binding_in_order_and_its_answers_apply() {
    let host = Arc::new(Host::new());
    let auth = host
        .register(
            r#"{"name": "auth", "interest": {"hooks": ["request", "response", "complete"],
                "reads": {"headers": ["authorization"]}}}"#,
        )
        .unwrap();
    // Takes `response` alone: told of the request without being waited for.
    let meter = host
        .register(r#"{"name": "meter", "interest": {"hooks": ["response"]}}"#)
        .unwrap();
    assert_eq!((auth, meter), (0, 1));
    let (addr, seen, serving) = serve(&host).await;
    let mut binding = Binding::start(
        host.clone(),
        Arc::new(move |event: &Decoded| {
            let reply = match (event.middleware, event.kind) {
                (0, KIND_REQUEST) => {
                    assert_eq!(
                        view_of(event).headers,
                        [("authorization".to_string(), "Bearer t".to_string())]
                    );
                    replies::proceed(
                        &[(0, "x-user", "42")],
                        &[("user", Some("eyJpZCI6NDJ9"))],
                        Hooks::NONE,
                    )
                }
                (0, KIND_RESPONSE) => replies::response_edits(&[(0, "x-checked", "yes")]),
                _ => replies::response_edits(&[(1, "x-metered", "1")]),
            };
            (Duration::ZERO, reply)
        }),
    );

    let resp = get(addr, "/users/7").await;
    assert!(resp.starts_with("http/1.1 200"), "{resp}");
    assert!(resp.contains("x-checked: yes"), "{resp}");
    assert!(resp.contains("x-metered: 1"), "{resp}");
    let forwarded = seen.lock().unwrap().clone();
    assert_eq!(forwarded.len(), 1);
    assert!(forwarded[0].contains("x-user: 42"), "{forwarded:?}");
    assert!(
        forwarded[0].contains("x-encore-meta-ctx-user: eyjpzci6ndj9"),
        "{forwarded:?}"
    );

    stop(&serving, &mut binding).await;
    assert_eq!(
        binding.kinds(auth),
        [
            (KIND_REQUEST, true),
            (KIND_RESPONSE, true),
            (KIND_COMPLETE, false),
            (KIND_FINISH, false),
        ]
    );
    assert_eq!(
        binding.kinds(meter),
        [
            (KIND_REQUEST, false),
            (KIND_RESPONSE, true),
            (KIND_FINISH, false),
        ]
    );
    assert!(
        binding
            .replies
            .lock()
            .unwrap()
            .iter()
            .all(|r| *r == Ok(true))
    );
    // Closed for good.
    assert!(matches!(
        host.next(1, Duration::from_millis(1)),
        Next::Closed
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_binding_answers_a_request_itself() {
    let host = Arc::new(Host::new());
    host.register(r#"{"name": "auth", "interest": {"hooks": ["request"]}}"#)
        .unwrap();
    let (addr, seen, serving) = serve(&host).await;
    let mut binding = Binding::start(
        host.clone(),
        Arc::new(|_: &Decoded| {
            (
                Duration::ZERO,
                replies::respond(403, "permission_denied", "not yours", None),
            )
        }),
    );

    let resp = get(addr, "/users/7").await;
    assert!(resp.starts_with("http/1.1 403"), "{resp}");
    assert!(resp.contains("retry-after: 3"), "{resp}");
    assert!(
        resp.ends_with(r#"{"code":"permission_denied","message":"not yours","details":null}"#),
        "{resp}"
    );
    assert!(seen.lock().unwrap().is_empty());
    stop(&serving, &mut binding).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_answer_expires_and_a_malformed_one_fails_the_hook() {
    let host = Arc::new(Host::new());
    host.register(r#"{"name": "slow", "interest": {"hooks": ["request"]}, "timeoutMs": 100}"#)
        .unwrap();
    let (addr, seen, serving) = serve(&host).await;
    let calls = Arc::new(Mutex::new(0));
    let mut binding = Binding::start(host.clone(), {
        let calls = calls.clone();
        Arc::new(move |_: &Decoded| {
            let mut calls = calls.lock().unwrap();
            *calls += 1;
            if *calls == 1 {
                (
                    Duration::from_millis(400),
                    replies::proceed(&[], &[], Hooks::NONE),
                )
            } else {
                (Duration::ZERO, vec![0xff])
            }
        })
    });

    // Failing closed: 503 for a timeout, 500 for anything else.
    let resp = get(addr, "/users/7").await;
    assert!(resp.starts_with("http/1.1 503"), "{resp}");
    // Once the binding, which answers one event at a time, has answered.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let resp = get(addr, "/users/7").await;
    assert!(resp.starts_with("http/1.1 500"), "{resp}");
    assert!(seen.lock().unwrap().is_empty());

    stop(&serving, &mut binding).await;
    let replies = binding.replies.lock().unwrap().clone();
    assert_eq!(replies[0], Ok(false));
    assert!(
        replies[1].as_ref().unwrap_err().contains("invalid"),
        "{replies:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn middleware_are_registered_before_serving_and_checked_then() {
    let host = Host::new();
    assert!(matches!(host.register("{}"), Err(Error::Spec(_))));
    host.register(r#"{"name": "auth", "interest": {"hooks": ["request"]}}"#)
        .unwrap();
    host.register(r#"{"name": "auth", "interest": {"hooks": ["complete"]}}"#)
        .unwrap();
    let serving = Serving::default();
    let err = host
        .serve(
            &slice(SocketAddr::from(([127, 0, 0, 1], 9))),
            &env(),
            &tokio::runtime::Handle::current(),
            &serving,
        )
        .unwrap_err();
    assert!(err.to_string().contains("two middleware"), "{err}");
    // Served once, if only in an attempt.
    assert!(matches!(
        host.register(r#"{"name": "late", "interest": {"hooks": ["request"]}}"#),
        Err(Error::Serving)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_the_check_on_a_binding_is_shown_the_propagation_mark() {
    let host = Arc::new(Host::new());
    host.register(r#"{"name": "auth", "interest": {"hooks": ["request"]}}"#)
        .unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let proxy = proxy(seen).await;
    let mut cfg = slice(proxy);
    cfg.deployment.as_mut().unwrap().observability = Some(pb::Observability {
        telemetry: Some(pb::Telemetry {
            check_propagation: true,
            ..Default::default()
        }),
        ..Default::default()
    });
    let serving = Serving::default();
    let addr = tcp(host
        .serve(&cfg, &env(), &tokio::runtime::Handle::current(), &serving)
        .unwrap());
    let mut binding = Binding::start(
        host.clone(),
        Arc::new(|_: &Decoded| (Duration::ZERO, replies::proceed(&[], &[], Hooks::NONE))),
    );

    let resp = get(addr, "/users/7").await;
    assert!(resp.starts_with("http/1.1 200"), "{resp}");
    stop(&serving, &mut binding).await;
    let events = binding.events.lock().unwrap().clone();
    let trace = view_of(&events[0]).trace.expect("a trace");
    assert_eq!(trace.tracestate.as_deref(), Some("encore=r"));
}

/// Whether a program at `addr` answers healthz with `status`.
async fn healthz_is(addr: SocketAddr, status: &str) -> bool {
    get(addr, "/__encore/healthz")
        .await
        .starts_with(&format!("http/1.1 {status}"))
}

#[test]
fn a_program_owning_the_port_drains_until_the_host_stops_waiting() {
    let rt = encore_sdk_core::Runtime::builder()
        .with_runtime_config(pb::RuntimeConfig::default())
        .build()
        .unwrap();
    let handle = rt.tokio_handle().clone();
    let controller = rt.shutdown_controller();
    // In a container, on the external port. Its Signing Service is never
    // asked: healthz is the program's alone.
    let env = ProgramEnv {
        listen: Listen::Tcp(SocketAddr::from(([127, 0, 0, 1], 0))),
        signing_socket: Some("/nonexistent/signing.sock".into()),
        behind_front: false,
    };
    let host = Host::new();
    let addr = tcp(host
        .serve(
            &slice(SocketAddr::from(([127, 0, 0, 1], 9))),
            &env,
            &handle,
            rt.resources().serving(),
        )
        .unwrap());

    handle.block_on(async {
        assert!(healthz_is(addr, "200").await);

        // The first signal starts the drain: healthz fails, and the program
        // still answers, past the shutdown's deadline, with nothing stopped.
        controller.begin(false);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !healthz_is(addr, "503").await {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the program starts draining");
        tokio::time::sleep(rt.shutdown_config().total + Duration::from_millis(500)).await;
        assert!(healthz_is(addr, "503").await);
        assert_eq!(controller.phase(), ShutdownPhase::NotStarted);

        // The second stops it, and the shutdown completes in time.
        controller.force_cleanup().unwrap();
        let result = tokio::time::timeout(Duration::from_secs(20), controller.completed())
            .await
            .expect("the shutdown completes")
            .unwrap();
        assert_eq!(result, ShutdownResult::Success);
        assert!(TcpStream::connect(addr).await.is_err(), "still listening");
        assert!(matches!(host.next(1, Duration::ZERO), Next::Closed));
    });
}

fn event(middleware: u32, request: u64, payload: Payload) -> Event {
    Event {
        middleware,
        request,
        event_id: 0,
        payload,
    }
}

fn bare_view(id: u64) -> RequestView {
    RequestView {
        id: RequestId(id),
        gateway: "edge".into(),
        service: "users".into(),
        route: "/users".into(),
        method: "GET".into(),
        path: "/users".into(),
        host: None,
        client_ip: None,
        params: Vec::new(),
        headers: Vec::new(),
        query: Vec::new(),
        cookies: Vec::new(),
        trace: None,
        context: Vec::new(),
        hooks: Hooks::REQUEST,
    }
}

/// A binding that stops pulling cannot make traffic grow the queue without
/// end: past the bound, a hook is refused at once as overloaded, and the
/// request it was for is not told of later either, until its `finish`.
#[test]
fn hooks_past_the_bound_are_refused_and_their_requests_left_untold() {
    let host = Host::new();
    let shared = &host.shared;
    for request in 0..HOOK_LIMIT as u64 {
        let response = Payload::Response {
            status: 200,
            headers: Vec::new(),
        };
        assert!(shared.push(event(0, request, response)));
    }

    let refused = HOOK_LIMIT as u64;
    let request = Payload::Request(Box::new(bare_view(refused)));
    assert!(!shared.push(event(0, refused, request)), "past the bound");
    let chunk = Payload::RequestBody {
        chunk: Bytes::from_static(b"x"),
        end: true,
    };
    assert!(
        !shared.push(event(0, refused, chunk)),
        "an untold request's body"
    );
    assert!(
        !shared.push(event(0, refused, Payload::Finish)),
        "an untold request's finish"
    );
    // Its finish forgot it.
    assert!(shared.queue.lock().unwrap().untold.is_empty());

    // The finish of a request the binding was told of is always queued.
    assert!(shared.push(event(0, 0, Payload::Finish)));

    // Once the binding takes events, hooks are queued again.
    let Next::Batch(_) = host.next(64, Duration::from_millis(10)) else {
        panic!("the queue has events");
    };
    let request = Payload::Request(Box::new(bare_view(refused + 1)));
    assert!(shared.push(event(0, refused + 1, request)));
}

#[tokio::test]
async fn a_refused_hook_fails_as_overloaded() {
    let host = Host::new();
    for request in 0..HOOK_LIMIT as u64 {
        let response = Payload::Response {
            status: 200,
            headers: Vec::new(),
        };
        host.shared.push(event(0, request, response));
    }
    let forwarder = Forwarder {
        id: 0,
        shared: Arc::clone(&host.shared),
        observe_request: false,
    };
    let err = forwarder
        .on_request(&bare_view(HOOK_LIMIT as u64))
        .await
        .unwrap_err();
    assert!(err.is_overloaded(), "{err}");
}

/// A binding in Rust takes the events unpacked and answers them so, as the
/// Python SDK does; an answer of the wrong kind fails the hook.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_binding_in_rust_takes_and_answers_events_unpacked() {
    use encore_gateway::middleware::{Continue, Rejection};

    let host = Arc::new(Host::new());
    host.register(
        r#"{"name": "auth", "interest": {"hooks": ["request", "response"],
            "reads": {"headers": ["authorization"]}}}"#,
    )
    .unwrap();
    let (addr, seen, serving) = serve(&host).await;
    let pulling = {
        let host = host.clone();
        std::thread::spawn(move || {
            let mut answered = Vec::new();
            loop {
                let events = match host.next_events(16, Duration::from_millis(50)) {
                    Events::Batch { events, .. } => events,
                    Events::Timeout => continue,
                    Events::Closed => return answered,
                };
                for event in events {
                    let answer = match &event.payload {
                        Payload::Request(view) if view.path == "/users/1" => host.answer_request(
                            event.event_id,
                            Reply::Ok(Decision::Continue(Continue {
                                header_edits: vec![HeaderEdit::Set {
                                    name: "x-user".into(),
                                    value: "1".into(),
                                }],
                                ..Default::default()
                            })),
                        ),
                        Payload::Request(view) if view.path == "/users/2" => host.answer_request(
                            event.event_id,
                            Reply::Ok(Decision::Respond(Rejection::error(
                                401,
                                "unauthenticated",
                                "who are you",
                            ))),
                        ),
                        // Answered as a `response` event: the hook fails.
                        Payload::Request(_) => {
                            host.answer_response(event.event_id, Reply::Ok(Vec::new()))
                        }
                        Payload::Response { status, .. } => {
                            assert_eq!(*status, 200);
                            host.answer_response(
                                event.event_id,
                                Reply::Ok(vec![HeaderEdit::Set {
                                    name: "x-checked".into(),
                                    value: "yes".into(),
                                }]),
                            )
                        }
                        _ => continue,
                    };
                    answered.push(answer);
                }
            }
        })
    };

    let resp = get(addr, "/users/1").await;
    assert!(resp.starts_with("http/1.1 200"), "{resp}");
    assert!(resp.contains("x-checked: yes"), "{resp}");
    assert!(seen.lock().unwrap()[0].contains("x-user: 1"));

    let resp = get(addr, "/users/2").await;
    assert!(resp.starts_with("http/1.1 401"), "{resp}");
    assert!(resp.contains(r#""code":"unauthenticated""#), "{resp}");

    // Failed closed, by default.
    let resp = get(addr, "/users/3").await;
    assert!(resp.starts_with("http/1.1 500"), "{resp}");
    assert_eq!(seen.lock().unwrap().len(), 1);

    serving.stop();
    tokio::time::timeout(Duration::from_secs(15), serving.drained())
        .await
        .expect("the gateway drains");
    let answered = tokio::task::spawn_blocking(move || pulling.join().unwrap())
        .await
        .unwrap();
    assert_eq!(
        answered,
        [
            Ok(true),
            Ok(true),
            Ok(true),
            Err("its binding answered the hook as another kind of hook".to_string()),
        ]
    );
    // An event no hook waits for any more is not an error.
    assert_eq!(
        host.answer_request(1 << 40, Reply::Error("late".into())),
        Ok(false)
    );
}

/// The event id of the one event `host` has queued.
fn only_event_id(host: &Host) -> u64 {
    let Events::Batch { events, .. } = host.next_events(64, Duration::from_secs(5)) else {
        panic!("an event is queued");
    };
    assert_eq!(events.len(), 1);
    events[0].event_id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hook_that_timed_out_in_the_binding_fails_as_timed_out() {
    let host = Arc::new(Host::new());
    let forwarder = Forwarder {
        id: 0,
        shared: Arc::clone(&host.shared),
        observe_request: false,
    };
    let hook = tokio::spawn(async move { forwarder.on_request(&bare_view(1)).await });
    let id = tokio::task::spawn_blocking({
        let host = Arc::clone(&host);
        move || only_event_id(&host)
    })
    .await
    .unwrap();
    // Waited for, for as long as it has been queued.
    let waited = host.waited(id).expect("the hook waits for its answer");
    assert!(waited < Duration::from_secs(5), "{waited:?}");

    assert_eq!(
        host.answer_request(id, Reply::Timeout("took longer than 5s".into())),
        Ok(true)
    );
    let err = hook.await.unwrap().unwrap_err();
    assert!(err.is_timed_out(), "{err}");
    assert_eq!(host.waited(id), None, "answered");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hook_the_gateway_gave_up_on_is_waited_for_no_more() {
    let host = Arc::new(Host::new());
    let forwarder = Forwarder {
        id: 0,
        shared: Arc::clone(&host.shared),
        observe_request: false,
    };
    // As the chain times a hook out: by dropping its future.
    let hook = tokio::spawn(async move {
        tokio::time::timeout(
            Duration::from_millis(50),
            forwarder.on_request(&bare_view(1)),
        )
        .await
    });
    let id = tokio::task::spawn_blocking({
        let host = Arc::clone(&host);
        move || only_event_id(&host)
    })
    .await
    .unwrap();
    assert!(hook.await.unwrap().is_err(), "timed out");

    // So a binding does not run it, and its answer is refused.
    assert_eq!(host.waited(id), None);
    assert_eq!(
        host.answer_request(id, Reply::Ok(Decision::proceed())),
        Ok(false)
    );
}
