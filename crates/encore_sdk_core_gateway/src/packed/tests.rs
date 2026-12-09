//! The layout, read back as a binding reads it: the decoder here follows the
//! module docs, not the encoder, so a change to one without the other fails.
//! Also the replies a binding writes, for the host's tests.

use std::net::IpAddr;
use std::time::SystemTime;

use encore_gateway::middleware::{RequestId, TraceContext};

use super::*;

/// An event as a binding decodes it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Decoded {
    pub kind: u8,
    pub flags: u8,
    pub middleware: u32,
    pub request: u64,
    pub event_id: u64,
    pub payload: Vec<u8>,
}

/// A batch's sequence number and events.
pub(crate) fn decode_batch(buf: &[u8]) -> (u64, Vec<Decoded>) {
    let mut r = Reader(buf);
    assert_eq!(r.u8().unwrap(), VERSION);
    r.take(3).unwrap();
    let count = r.u32().unwrap();
    let sequence = r.u64().unwrap();
    let mut events = Vec::new();
    for _ in 0..count {
        let kind = r.u8().unwrap();
        let flags = r.u8().unwrap();
        r.take(2).unwrap();
        let middleware = r.u32().unwrap();
        let request = r.u64().unwrap();
        let event_id = r.u64().unwrap();
        let payload = r.bytes().unwrap().to_vec();
        events.push(Decoded {
            kind,
            flags,
            middleware,
            request,
            event_id,
            payload,
        });
    }
    r.end().unwrap();
    (sequence, events)
}

/// A view, as a binding decodes it, leaving the reader after it.
fn decode_view(r: &mut Reader<'_>, id: u64) -> RequestView {
    let gateway = r.str().unwrap();
    let service = r.str().unwrap();
    let route = r.str().unwrap();
    let method = r.str().unwrap();
    let path = r.str().unwrap();
    let host = Some(r.str().unwrap()).filter(|h| !h.is_empty());
    let client_ip = Some(r.str().unwrap())
        .filter(|ip| !ip.is_empty())
        .map(|ip| ip.parse().unwrap());
    let params = r.pairs().unwrap();
    let headers = r.pairs().unwrap();
    let query = r.pairs().unwrap();
    let cookies = r.pairs().unwrap();
    let traceparent = r.str().unwrap();
    let tracestate = Some(r.str().unwrap()).filter(|s| !s.is_empty());
    let context = r.pairs().unwrap();
    let hooks = hooks(r.u8().unwrap());
    RequestView {
        id: RequestId(id),
        gateway,
        service,
        route,
        method,
        path,
        host,
        client_ip,
        params,
        headers,
        query,
        cookies,
        trace: (!traceparent.is_empty()).then_some(TraceContext {
            traceparent,
            tracestate,
        }),
        context,
        hooks,
    }
}

/// The view a `request` event carries.
pub(crate) fn view_of(event: &Decoded) -> RequestView {
    let mut r = Reader(&event.payload);
    let view = decode_view(&mut r, event.request);
    r.end().unwrap();
    view
}

fn pairs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn view() -> RequestView {
    RequestView {
        id: RequestId(7),
        gateway: "edge".into(),
        service: "users".into(),
        route: "/users/{id}".into(),
        method: "GET".into(),
        path: "/users/42".into(),
        host: Some("api.example.com".into()),
        client_ip: Some("10.0.0.1".parse::<IpAddr>().unwrap()),
        params: pairs(&[("id", "42")]),
        headers: pairs(&[
            ("authorization", "Bearer t"),
            ("x-many", "a"),
            ("x-many", "b"),
        ]),
        query: pairs(&[("page", "2")]),
        cookies: pairs(&[("session", "s")]),
        trace: Some(TraceContext {
            traceparent: "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01".into(),
            tracestate: Some("encore=r".into()),
        }),
        context: pairs(&[("user", "eyJpZCI6NDJ9")]),
        hooks: Hooks::REQUEST | Hooks::COMPLETE,
    }
}

#[test]
fn a_batch_holds_its_events_in_order() {
    let done = Completed {
        request: view(),
        status: 403,
        rejected_by: Some("auth".into()),
        error: None,
        received: SystemTime::UNIX_EPOCH + Duration::from_nanos(1_700_000_000_123_456_789),
        duration: Duration::from_millis(12),
        upstream_duration: None,
        request_body_size: 3,
        response_body_size: 120,
    };
    let event = |middleware, event_id, payload| Event {
        middleware,
        request: 7,
        event_id,
        payload,
    };
    let events = vec![
        event(1, 99, Payload::Request(Box::new(view()))),
        event(
            1,
            0,
            Payload::RequestBody {
                chunk: Bytes::from_static(b"a\0b"),
                end: true,
            },
        ),
        event(
            0,
            100,
            Payload::Response {
                status: 201,
                headers: pairs(&[("content-type", "application/json")]),
            },
        ),
        event(1, 0, Payload::Complete(Box::new(done))),
        event(1, 0, Payload::Finish),
    ];
    let (sequence, decoded) = decode_batch(&encode_batch(5, &events));
    assert_eq!(sequence, 5);
    let kinds: Vec<_> = decoded.iter().map(|e| (e.kind, e.flags)).collect();
    assert_eq!(
        kinds,
        [
            (KIND_REQUEST, FLAG_REPLY),
            (KIND_REQUEST_BODY, FLAG_END),
            (KIND_RESPONSE, FLAG_REPLY),
            (KIND_COMPLETE, 0),
            (KIND_FINISH, 0),
        ]
    );
    assert_eq!(
        (
            decoded[0].middleware,
            decoded[0].request,
            decoded[0].event_id
        ),
        (1, 7, 99)
    );
    assert_eq!(view_of(&decoded[0]), view());
    assert_eq!(decoded[1].payload, b"a\0b");

    let mut r = Reader(&decoded[2].payload);
    assert_eq!(r.u16().unwrap(), 201);
    assert_eq!(
        r.pairs().unwrap(),
        pairs(&[("content-type", "application/json")])
    );
    r.end().unwrap();

    let mut r = Reader(&decoded[3].payload);
    assert_eq!(decode_view(&mut r, 7), view());
    assert_eq!(r.u16().unwrap(), 403);
    assert_eq!(r.u8().unwrap(), COMPLETE_REJECTED_BY);
    assert_eq!(r.str().unwrap(), "auth");
    assert_eq!(r.str().unwrap(), "");
    assert_eq!(r.i64().unwrap(), 1_700_000_000_123_456_789);
    assert_eq!(r.u64().unwrap(), 12_000_000);
    assert_eq!(r.u64().unwrap(), 0);
    assert_eq!(r.u64().unwrap(), 3);
    assert_eq!(r.u64().unwrap(), 120);
    r.end().unwrap();

    assert!(decoded[4].payload.is_empty());
}

#[test]
fn a_view_without_optional_parts_reads_back_as_none() {
    let bare = RequestView {
        host: None,
        client_ip: None,
        trace: None,
        hooks: Hooks::NONE,
        ..view()
    };
    let event = Event {
        middleware: 0,
        request: 7,
        event_id: 1,
        payload: Payload::Request(Box::new(bare.clone())),
    };
    let (_, decoded) = decode_batch(&encode_batch(0, &[event]));
    assert_eq!(view_of(&decoded[0]), bare);
}

/// Replies, written as a binding writes them.
pub(crate) mod replies {
    use super::*;

    /// A header edit: op (0 set, 1 add, 2 remove), name, value.
    pub type Edit<'a> = (u8, &'a str, &'a str);

    /// A request let through with `edits`, `fields` set or unset, an
    /// attribute of each type, and `skip`.
    pub fn proceed(edits: &[Edit<'_>], fields: &[(&str, Option<&str>)], skip: Hooks) -> Vec<u8> {
        let mut w = Writer(Vec::new());
        w.u8(REPLY_CONTINUE);
        write_edits(&mut w, edits);
        w.u32(fields.len() as u32);
        for (name, value) in fields {
            w.str(name);
            w.u8(value.is_some() as u8);
            w.str(value.unwrap_or_default());
        }
        w.u32(4);
        w.str("s");
        w.u8(0);
        w.str("v");
        w.str("b");
        w.u8(1);
        w.u8(1);
        w.str("i");
        w.u8(2);
        w.u64((-3i64) as u64);
        w.str("f");
        w.u8(3);
        w.u64(1.5f64.to_bits());
        w.u8(hook_bits(skip));
        w.0
    }

    /// The request answered with `status`, `code` (empty: none), and
    /// `body`, if any; with a `retry-after` header.
    pub fn respond(status: u16, code: &str, message: &str, body: Option<&[u8]>) -> Vec<u8> {
        let mut w = Writer(Vec::new());
        w.u8(REPLY_RESPOND);
        w.u16(status);
        w.str(code);
        w.str(message);
        w.pairs(&pairs(&[("retry-after", "3")]));
        w.u8(body.is_some() as u8);
        let body = body.unwrap_or_default();
        w.u32(body.len() as u32);
        w.0.extend_from_slice(body);
        w.0
    }

    pub fn fail(panic: bool, message: &str) -> Vec<u8> {
        let mut w = Writer(Vec::new());
        w.u8(REPLY_FAIL);
        w.u8(panic as u8);
        w.str(message);
        w.0
    }

    pub fn response_edits(edits: &[Edit<'_>]) -> Vec<u8> {
        let mut w = Writer(Vec::new());
        w.u8(REPLY_CONTINUE);
        write_edits(&mut w, edits);
        w.0
    }

    fn write_edits(w: &mut Writer, edits: &[Edit<'_>]) {
        w.u32(edits.len() as u32);
        for (op, name, value) in edits {
            w.u8(*op);
            w.str(name);
            w.str(value);
        }
    }
}

#[test]
fn a_continue_reply_reads_as_the_decision() {
    let buf = replies::proceed(
        &[(0, "x-user", "42"), (1, "x-tag", "a"), (2, "x-drop", "")],
        &[("user", Some("eyJpZCI6NDJ9")), ("tenant", None)],
        Hooks::RESPONSE | Hooks::COMPLETE,
    );
    let Reply::Ok(Decision::Continue(cont)) = decode_request_reply(&buf).unwrap() else {
        panic!("not a continue");
    };
    assert_eq!(
        cont.header_edits,
        [
            HeaderEdit::Set {
                name: "x-user".into(),
                value: "42".into()
            },
            HeaderEdit::Add {
                name: "x-tag".into(),
                value: "a".into()
            },
            HeaderEdit::Remove {
                name: "x-drop".into()
            },
        ]
    );
    assert_eq!(
        cont.context,
        [
            ("user".to_string(), Some("eyJpZCI6NDJ9".to_string())),
            ("tenant".to_string(), None),
        ]
    );
    assert_eq!(
        cont.attributes,
        [
            ("s".to_string(), AttributeValue::String("v".into())),
            ("b".to_string(), AttributeValue::Bool(true)),
            ("i".to_string(), AttributeValue::Int(-3)),
            ("f".to_string(), AttributeValue::Float(1.5)),
        ]
    );
    assert_eq!(cont.skip, Hooks::RESPONSE | Hooks::COMPLETE);
}

#[test]
fn a_respond_reply_reads_as_the_rejection() {
    let buf = replies::respond(429, "resource_exhausted", "slow down", None);
    assert_eq!(
        decode_request_reply(&buf).unwrap(),
        Reply::Ok(Decision::Respond(Rejection {
            status: 429,
            code: Some("resource_exhausted".into()),
            message: "slow down".into(),
            headers: pairs(&[("retry-after", "3")]),
            body: None,
        }))
    );
    let buf = replies::respond(302, "", "", Some(b""));
    let Reply::Ok(Decision::Respond(rejection)) = decode_request_reply(&buf).unwrap() else {
        panic!("not a rejection");
    };
    assert_eq!(rejection.code, None);
    assert_eq!(rejection.body, Some(Bytes::new()));
}

#[test]
fn failures_and_response_edits_read_back() {
    assert_eq!(
        decode_request_reply(&replies::fail(false, "no db")).unwrap(),
        Reply::Error("no db".into())
    );
    assert_eq!(
        decode_response_reply(&replies::fail(true, "nil map")).unwrap(),
        Reply::Panic("nil map".into())
    );
    assert_eq!(
        decode_response_reply(&replies::response_edits(&[(0, "x-limit", "10")])).unwrap(),
        Reply::Ok(vec![HeaderEdit::Set {
            name: "x-limit".into(),
            value: "10".into()
        }])
    );
}

#[test]
fn a_malformed_reply_is_an_error() {
    let good = replies::proceed(&[], &[], Hooks::NONE);
    assert!(
        decode_request_reply(&good[..good.len() - 1])
            .unwrap_err()
            .contains("truncated")
    );
    let mut trailing = good.clone();
    trailing.push(0);
    assert!(
        decode_request_reply(&trailing)
            .unwrap_err()
            .contains("after the reply")
    );
    assert!(
        decode_request_reply(&[9])
            .unwrap_err()
            .contains("unknown reply kind")
    );
    // A response's reply cannot answer it with a rejection.
    assert!(decode_response_reply(&replies::respond(403, "", "", None)).is_err());
    assert!(decode_request_reply(&[]).is_err());
}
