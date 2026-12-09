//! End-to-end `Session` scenario tests over synthetic byte streams.
//!
//! Frontend bytes are produced with `postgres-protocol`'s serializers; backend
//! bytes are hand-encoded here (the `backend` helpers below mirror the wire
//! format `[tag][len][body]`).

use bytes::{BufMut, BytesMut};
use encore_pgproto::trace::{Event, OperationKind};
use encore_pgproto::value::ParamValue;
use encore_pgproto::{Direction, Session, TraceRecorder};
use postgres_protocol::IsNull;
use postgres_protocol::message::frontend as fe;

// ---- backend wire-frame encoders -------------------------------------------

/// Append a framed backend message `[tag][len=body+4][body]`.
fn frame(out: &mut BytesMut, tag: u8, body: &[u8]) {
    out.put_u8(tag);
    out.put_u32((body.len() + 4) as u32);
    out.put_slice(body);
}

fn cstr(body: &mut Vec<u8>, s: &str) {
    body.extend_from_slice(s.as_bytes());
    body.push(0);
}

/// `RowDescription` with the given `(name, type_oid)` columns.
fn row_description(out: &mut BytesMut, cols: &[(&str, u32)]) {
    let mut body = Vec::new();
    body.extend_from_slice(&(cols.len() as i16).to_be_bytes());
    for (name, type_oid) in cols {
        cstr(&mut body, name);
        body.extend_from_slice(&0u32.to_be_bytes()); // table_oid
        body.extend_from_slice(&0i16.to_be_bytes()); // column_id
        body.extend_from_slice(&type_oid.to_be_bytes());
        body.extend_from_slice(&(-1i16).to_be_bytes()); // type_size
        body.extend_from_slice(&(-1i32).to_be_bytes()); // type_modifier
        body.extend_from_slice(&0i16.to_be_bytes()); // format = text
    }
    frame(out, b'T', &body);
}

/// `DataRow` with the given text-format column values (`None` = NULL).
fn data_row(out: &mut BytesMut, vals: &[Option<&[u8]>]) {
    let mut body = Vec::new();
    body.extend_from_slice(&(vals.len() as i16).to_be_bytes());
    for v in vals {
        match v {
            Some(bytes) => {
                body.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
                body.extend_from_slice(bytes);
            }
            None => body.extend_from_slice(&(-1i32).to_be_bytes()),
        }
    }
    frame(out, b'D', &body);
}

fn command_complete(out: &mut BytesMut, tag: &str) {
    let mut body = Vec::new();
    cstr(&mut body, tag);
    frame(out, b'C', &body);
}

fn parameter_description(out: &mut BytesMut, oids: &[u32]) {
    let mut body = Vec::new();
    body.extend_from_slice(&(oids.len() as i16).to_be_bytes());
    for oid in oids {
        body.extend_from_slice(&oid.to_be_bytes());
    }
    frame(out, b't', &body);
}

fn ready_for_query(out: &mut BytesMut, status: u8) {
    frame(out, b'Z', &[status]);
}

fn portal_suspended(out: &mut BytesMut) {
    frame(out, b's', &[]);
}

fn parse_complete(out: &mut BytesMut) {
    frame(out, b'1', &[]);
}

fn bind_complete(out: &mut BytesMut) {
    frame(out, b'2', &[]);
}

fn error_response(out: &mut BytesMut, fields: &[(u8, &str)]) {
    let mut body = Vec::new();
    for (ty, val) in fields {
        body.push(*ty);
        cstr(&mut body, val);
    }
    body.push(0);
    frame(out, b'E', &body);
}

// ---- helpers ---------------------------------------------------------------

/// Feed a frontend buffer and a backend buffer through a fresh session and
/// return the accumulated operations plus the full event stream.
fn run(front: BytesMut, back: BytesMut) -> (Vec<encore_pgproto::Operation>, Vec<Event>) {
    let mut session = Session::new();
    let mut recorder = TraceRecorder::new();
    let mut events = Vec::new();

    let mut front = front;
    let mut back = back;
    for ev in session.feed(Direction::Frontend, &mut front).unwrap() {
        recorder.record(&ev);
        events.push(ev);
    }
    for ev in session.feed(Direction::Backend, &mut back).unwrap() {
        recorder.record(&ev);
        events.push(ev);
    }
    assert!(
        front.is_empty() && back.is_empty(),
        "buffers fully consumed"
    );
    (recorder.take(), events)
}

/// A `Bind` value serializer that writes the raw bytes (or NULL).
fn ser(
    v: Option<&[u8]>,
    out: &mut BytesMut,
) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
    match v {
        Some(b) => {
            out.put_slice(b);
            Ok(IsNull::No)
        }
        None => Ok(IsNull::Yes),
    }
}

// ---- scenarios -------------------------------------------------------------

#[test]
fn simple_query_counts_rows() {
    let mut front = BytesMut::new();
    fe::query("select id from users", &mut front).unwrap();

    let mut back = BytesMut::new();
    row_description(&mut back, &[("id", 23)]);
    data_row(&mut back, &[Some(b"1")]);
    data_row(&mut back, &[Some(b"2")]);
    command_complete(&mut back, "SELECT 2");
    ready_for_query(&mut back, b'I');

    let (ops, _events) = run(front, back);
    assert_eq!(ops.len(), 1);
    let op = &ops[0];
    assert_eq!(op.kind, OperationKind::SimpleQuery);
    assert_eq!(op.sql, "select id from users");
    assert_eq!(op.rows_scanned, Some(2));
    assert_eq!(op.command_tag.as_deref(), Some("SELECT 2"));
    assert_eq!(op.rows_affected, Some(2));
    assert!(!op.cursor_suspended);
    #[cfg(feature = "canonicalize")]
    assert_eq!(op.canonical.as_deref(), Some("select id from users"));
}

#[test]
fn extended_query_records_args_and_rows() {
    let mut front = BytesMut::new();
    fe::parse("s1", "select id from users where id = $1", [], &mut front).unwrap();
    fe::describe(b'S', "s1", &mut front).unwrap();
    fe::bind(
        "",
        "s1",
        [0i16], // one text-format param
        vec![Some(b"42".as_slice())],
        ser,
        [],
        &mut front,
    )
    .unwrap_or_else(|_| panic!("bind failed"));
    fe::execute("", 0, &mut front).unwrap();
    fe::sync(&mut front);

    let mut back = BytesMut::new();
    parse_complete(&mut back);
    parameter_description(&mut back, &[23]);
    row_description(&mut back, &[("id", 23)]);
    bind_complete(&mut back);
    data_row(&mut back, &[Some(b"42")]);
    command_complete(&mut back, "SELECT 1");
    ready_for_query(&mut back, b'I');

    let (ops, _events) = run(front, back);

    // Prepare op, then Execute op.
    assert_eq!(ops.len(), 2);
    assert_eq!(ops[0].kind, OperationKind::Prepare);
    assert_eq!(ops[0].statement.as_deref(), Some("s1"));

    let exec = &ops[1];
    assert_eq!(exec.kind, OperationKind::Execute);
    assert_eq!(exec.statement.as_deref(), Some("s1"));
    assert_eq!(exec.portal.as_deref(), Some(""));
    assert_eq!(exec.sql, "select id from users where id = $1");
    assert_eq!(exec.args, vec![ParamValue::Text("42".into())]);
    assert_eq!(exec.rows_scanned, Some(1));
    assert_eq!(exec.rows_affected, Some(1));
    assert_eq!(exec.command_tag.as_deref(), Some("SELECT 1"));
}

#[test]
fn cursor_fetch_reports_suspension() {
    let mut front = BytesMut::new();
    fe::parse(
        "c",
        "select n from generate_series(1, 100) n",
        [],
        &mut front,
    )
    .unwrap();
    fe::bind(
        "cur",
        "c",
        [],
        Vec::<Option<&[u8]>>::new(),
        ser,
        [],
        &mut front,
    )
    .unwrap_or_else(|_| panic!("bind failed"));
    fe::execute("cur", 10, &mut front).unwrap(); // fetch first 10

    let mut back = BytesMut::new();
    for i in 0..10u32 {
        data_row(&mut back, &[Some(i.to_string().as_bytes())]);
    }
    portal_suspended(&mut back);

    let (ops, _events) = run(front, back);
    // Prepare op, then the suspended Execute op.
    assert_eq!(ops.len(), 2);
    let exec = &ops[1];
    assert_eq!(exec.kind, OperationKind::Execute);
    assert_eq!(exec.portal.as_deref(), Some("cur"));
    assert_eq!(exec.rows_scanned, Some(10));
    assert!(exec.cursor_suspended);
    assert_eq!(exec.command_tag, None); // no CommandComplete yet
}

#[test]
fn error_is_attached_to_operation() {
    let mut front = BytesMut::new();
    fe::query("insert into t(id) values (1)", &mut front).unwrap();

    let mut back = BytesMut::new();
    error_response(
        &mut back,
        &[
            (b'S', "ERROR"),
            (b'C', "23505"),
            (b'M', "duplicate key value"),
        ],
    );
    ready_for_query(&mut back, b'E');

    let (ops, events) = run(front, back);
    assert_eq!(ops.len(), 1);
    let err = ops[0].error.as_ref().expect("error recorded");
    assert_eq!(err.code.as_deref(), Some("23505"));
    assert_eq!(err.message, "duplicate key value");
    assert_eq!(err.severity.as_deref(), Some("ERROR"));

    // The final ReadyForQuery reports a failed transaction.
    assert!(matches!(
        events.last(),
        Some(Event::ReadyForQuery {
            txn_status: encore_pgproto::trace::TxnStatus::Failed
        })
    ));
}

#[test]
#[cfg(feature = "canonicalize")]
fn canonicalization_replaces_literals() {
    let mut front = BytesMut::new();
    fe::query("select * from t where x = 1 and s = 'a'", &mut front).unwrap();
    let mut session = Session::new();
    let events = session.feed(Direction::Frontend, &mut front).unwrap();
    let Event::SimpleQuery { canonical, .. } = &events[0] else {
        panic!("expected SimpleQuery");
    };
    assert_eq!(
        canonical.as_deref(),
        Some("select * from t where x = $1 and s = $2")
    );
}

#[test]
fn backend_partial_frame_resumes() {
    // A DataRow split across two feeds should be buffered until complete.
    let mut full = BytesMut::new();
    row_description(&mut full, &[("id", 23)]);
    data_row(&mut full, &[Some(b"7")]);
    command_complete(&mut full, "SELECT 1");
    ready_for_query(&mut full, b'I');

    let mut session = Session::new();
    let mut recorder = TraceRecorder::new();

    // Prime an execute context so rows are attributed.
    let mut q = BytesMut::new();
    fe::query("select id from users", &mut q).unwrap();
    for ev in session.feed(Direction::Frontend, &mut q).unwrap() {
        recorder.record(&ev);
    }

    // Feed the backend bytes one at a time; parsing must never error and must
    // eventually produce the full event set.
    let mut buf = BytesMut::new();
    for byte in full.iter() {
        buf.put_u8(*byte);
        for ev in session.feed(Direction::Backend, &mut buf).unwrap() {
            recorder.record(&ev);
        }
    }
    let ops = recorder.take();
    assert_eq!(ops.len(), 1);
    assert_eq!(ops[0].rows_scanned, Some(1));
    assert_eq!(ops[0].command_tag.as_deref(), Some("SELECT 1"));
}
