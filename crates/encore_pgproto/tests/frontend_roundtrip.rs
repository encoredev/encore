//! Round-trip tests: serialize frontend messages with `postgres-protocol`'s
//! writers, then parse them back with our parser and assert the fields match.

use bytes::{BufMut, BytesMut};
use encore_pgproto::frontend::{Close, Describe, Execute, Message, Parse, Query, Target};
use encore_pgproto::value::{FORMAT_BINARY, FORMAT_TEXT};
use postgres_protocol::IsNull;
use postgres_protocol::message::frontend as fe;

/// Parse exactly one message out of `buf`, asserting the buffer is fully consumed.
fn parse_one(buf: &mut BytesMut) -> Message {
    let msg = Message::parse(buf)
        .expect("parse should succeed")
        .expect("a complete message");
    assert!(buf.is_empty(), "buffer should be fully consumed");
    msg
}

#[test]
fn query() {
    let mut buf = BytesMut::new();
    fe::query("select 1", &mut buf).unwrap();
    assert_eq!(
        parse_one(&mut buf),
        Message::Query(Query {
            sql: "select 1".into()
        })
    );
}

#[test]
fn parse_message() {
    let mut buf = BytesMut::new();
    fe::parse("stmt1", "select * from t where id = $1", [23u32], &mut buf).unwrap();
    assert_eq!(
        parse_one(&mut buf),
        Message::Parse(Parse {
            statement: "stmt1".into(),
            query: "select * from t where id = $1".into(),
            param_types: vec![23],
        })
    );
}

#[test]
fn bind_message() {
    let mut buf = BytesMut::new();
    // One text param "42", one NULL param. Serializer decides text-vs-null per value.
    let values: Vec<Option<&[u8]>> = vec![Some(b"42".as_slice()), None];
    fe::bind(
        "portal1",
        "stmt1",
        [FORMAT_TEXT, FORMAT_TEXT],
        values,
        |v, out| match v {
            Some(bytes) => {
                out.put_slice(bytes);
                Ok(IsNull::No)
            }
            None => Ok(IsNull::Yes),
        },
        [FORMAT_BINARY],
        &mut buf,
    )
    .unwrap_or_else(|_| panic!("bind failed"));

    let Message::Bind(bind) = parse_one(&mut buf) else {
        panic!("expected Bind");
    };
    assert_eq!(bind.portal, "portal1");
    assert_eq!(bind.statement, "stmt1");
    assert_eq!(bind.param_formats, vec![FORMAT_TEXT, FORMAT_TEXT]);
    assert_eq!(bind.result_formats, vec![FORMAT_BINARY]);
    assert_eq!(bind.params.len(), 2);
    assert_eq!(bind.params[0].as_deref(), Some(b"42".as_slice()));
    assert_eq!(bind.params[1], None);
}

#[test]
fn describe_statement_and_portal() {
    let mut buf = BytesMut::new();
    fe::describe(b'S', "stmt1", &mut buf).unwrap();
    assert_eq!(
        parse_one(&mut buf),
        Message::Describe(Describe {
            target: Target::Statement,
            name: "stmt1".into(),
        })
    );

    fe::describe(b'P', "portal1", &mut buf).unwrap();
    assert_eq!(
        parse_one(&mut buf),
        Message::Describe(Describe {
            target: Target::Portal,
            name: "portal1".into(),
        })
    );
}

#[test]
fn execute_message() {
    let mut buf = BytesMut::new();
    fe::execute("portal1", 100, &mut buf).unwrap();
    assert_eq!(
        parse_one(&mut buf),
        Message::Execute(Execute {
            portal: "portal1".into(),
            max_rows: 100,
        })
    );
}

#[test]
fn close_message() {
    let mut buf = BytesMut::new();
    fe::close(b'S', "stmt1", &mut buf).unwrap();
    assert_eq!(
        parse_one(&mut buf),
        Message::Close(Close {
            target: Target::Statement,
            name: "stmt1".into(),
        })
    );
}

#[test]
fn control_messages() {
    let mut buf = BytesMut::new();
    fe::sync(&mut buf);
    assert_eq!(parse_one(&mut buf), Message::Sync);

    fe::flush(&mut buf);
    assert_eq!(parse_one(&mut buf), Message::Flush);

    fe::terminate(&mut buf);
    assert_eq!(parse_one(&mut buf), Message::Terminate);

    fe::copy_done(&mut buf);
    assert_eq!(parse_one(&mut buf), Message::CopyDone);

    fe::copy_fail("boom", &mut buf).unwrap();
    assert_eq!(parse_one(&mut buf), Message::CopyFail("boom".into()));
}

#[test]
fn multiple_messages_in_one_buffer() {
    let mut buf = BytesMut::new();
    fe::parse("s", "select 1", [], &mut buf).unwrap();
    fe::sync(&mut buf);

    let first = Message::parse(&mut buf).unwrap().unwrap();
    assert!(matches!(first, Message::Parse(_)));
    let second = Message::parse(&mut buf).unwrap().unwrap();
    assert_eq!(second, Message::Sync);
    assert!(buf.is_empty());
}

#[test]
fn partial_frame_returns_none_then_resumes() {
    let mut full = BytesMut::new();
    fe::query("select 42", &mut full).unwrap();

    // Feed all but the last byte: no complete message yet.
    let split_at = full.len() - 1;
    let mut buf = BytesMut::from(&full[..split_at]);
    assert_eq!(Message::parse(&mut buf).unwrap(), None);
    // The buffer is left intact for the next attempt.
    assert_eq!(buf.len(), split_at);

    // Append the final byte and the message parses.
    buf.extend_from_slice(&full[split_at..]);
    assert_eq!(
        Message::parse(&mut buf).unwrap(),
        Some(Message::Query(Query {
            sql: "select 42".into()
        }))
    );
    assert!(buf.is_empty());
}
