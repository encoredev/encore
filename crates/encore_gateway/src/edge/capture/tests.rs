use super::*;
use crate::router::ProtoPath;
use encore_runtimecfg::scrub;
use encore_telemetry::redaction::wire::Withheld;

const MAX: usize = 1 << 10;

/// `bytes` in base64, padded.
fn encode(bytes: &[u8]) -> Vec<u8> {
    let mut out = bytes.to_vec();
    encode_in_place(&mut out);
    out
}

/// Rules redacting `secret` in JSON and field 1, a string, in protobuf, as
/// `json` and `protobuf` say.
fn rules(json: bool, protobuf: bool) -> Rules {
    Rules::of(
        json.then(|| vec![scrub::fields(&["secret"])]),
        protobuf.then(|| {
            vec![ProtoPath {
                numbers: vec![1],
                leaves_out: false,
            }]
        }),
    )
}

fn both() -> Rules {
    rules(true, true)
}

fn frame(flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![flags];
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// Field 1, a string, `pw`, and field 2, 7.
fn proto() -> Vec<u8> {
    [&[(1 << 3) | 2, 2][..], b"pw", &[2 << 3, 7]].concat()
}

fn proto_redacted() -> Vec<u8> {
    [&[(1 << 3) | 2, 10][..], b"[REDACTED]", &[2 << 3, 7]].concat()
}

fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.append(
            http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            value.parse().unwrap(),
        );
    }
    map
}

/// `body` recorded by `rules` with `headers`, fed in `chunks`.
fn recorded_in<'a>(
    rules: &Rules,
    headers: &HeaderMap,
    chunks: impl IntoIterator<Item = &'a [u8]>,
) -> Recorded {
    let mut recorder = Recorder::new(Some(Arc::new(rules.clone())), headers, MAX);
    for chunk in chunks {
        recorder.push(chunk);
    }
    recorder.finish()
}

/// `body` recorded by `rules` with `headers`, after checking that feeding it
/// whole, a byte at a time, and in random splits records the same.
fn recorded_with(rules: &Rules, headers: &HeaderMap, body: &[u8]) -> Recorded {
    let whole = recorded_in(rules, headers, [body]);
    let bytes = recorded_in(rules, headers, body.chunks(1));
    assert_eq!(bytes, whole, "a byte at a time");
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    for _ in 0..20 {
        let mut chunks = Vec::new();
        let mut rest = body;
        while !rest.is_empty() {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let n = 1 + (seed as usize) % rest.len().clamp(1, 9);
            let (chunk, tail) = rest.split_at(n.min(rest.len()));
            chunks.push(chunk);
            rest = tail;
        }
        assert_eq!(recorded_in(rules, headers, chunks), whole, "random splits");
    }
    whole
}

fn recorded(rules: &Rules, body: &[u8]) -> Recorded {
    recorded_with(rules, &HeaderMap::new(), body)
}

fn content(body: impl Into<Vec<u8>>) -> Recorded {
    Recorded::Content {
        body: body.into(),
        truncated: false,
    }
}

#[test]
fn a_message_is_redacted_by_the_first_format_it_is() {
    assert_eq!(
        recorded(&both(), br#"{"secret": "s", "n": 1}"#),
        content(&br#"{"secret": "[REDACTED]", "n": 1}"#[..])
    );
    assert_eq!(recorded(&both(), &proto()), content(proto_redacted()));
}

#[test]
fn json_framed_as_grpc_is_read_as_json() {
    // Mislabelled or not, the content decides.
    let body = frame(0, br#"{"secret":"s"}"#);
    let grpc = headers(&[("content-type", "application/grpc")]);
    assert_eq!(
        recorded_with(&both(), &grpc, &body),
        content(frame(0, br#"{"secret":"[REDACTED]"}"#))
    );
}

#[test]
fn protobuf_to_a_json_only_route_is_unrecognized() {
    let json = rules(true, false);
    assert_eq!(
        recorded(&json, &proto()),
        Recorded::Withheld(Withheld::Unrecognized)
    );
    assert_eq!(
        recorded(&json, &frame(0, &proto())),
        Recorded::Withheld(Withheld::Unrecognized)
    );
    // Nor text of neither format.
    assert_eq!(
        recorded(&both(), b"a,b\n\xff"),
        Recorded::Withheld(Withheld::Unrecognized)
    );
}

#[test]
fn frames_are_reassembled_trailers_and_end_of_stream_kept() {
    let trailers = frame(0x80, b"grpc-status: 0\r\ngrpc-message: ok\r\n");
    let body = [frame(0, &proto()), trailers.clone()].concat();
    assert_eq!(
        recorded(&both(), &body),
        content([frame(0, &proto_redacted()), trailers].concat())
    );
    let end = frame(0x02, br#"{"metadata":{}}"#);
    let body = [frame(0, &proto()), end.clone()].concat();
    assert_eq!(
        recorded(&both(), &body),
        content([frame(0, &proto_redacted()), end].concat())
    );
    // Only a trailers frame, an empty message.
    assert_eq!(
        recorded(&both(), &frame(0x80, b"")),
        content(frame(0x80, b""))
    );
    assert_eq!(recorded(&both(), &frame(0, b"")), content(frame(0, b"")));
}

#[test]
fn frames_that_do_not_read_as_their_flags_say_are_malformed() {
    for body in [
        // Trailers that are no header lines.
        [frame(0, &proto()), frame(0x80, b"\x00\x01")].concat(),
        [frame(0, &proto()), frame(0x80, b"no colon\r\n")].concat(),
        // An end of stream that is no JSON.
        [frame(0, &proto()), frame(0x02, b"{")].concat(),
        // A flag no protocol defines.
        [frame(0, &proto()), frame(0x04, b"x")].concat(),
        // Cut short, in a header and in a payload.
        frame(0, &proto())[..3].to_vec(),
        frame(0, &proto())[..7].to_vec(),
    ] {
        assert_eq!(
            recorded(&both(), &body),
            Recorded::Withheld(Withheld::Malformed),
            "{body:?}"
        );
    }
}

#[test]
fn grpc_web_text_is_found_without_its_content_type() {
    let frames = [frame(0, &proto()), frame(0x80, b"grpc-status: 0\r\n")].concat();
    let text = encode(&frames);
    assert!(text.starts_with(b"AA"));
    let want = encode(
        &[
            frame(0, &proto_redacted()),
            frame(0x80, b"grpc-status: 0\r\n"),
        ]
        .concat(),
    );
    assert_eq!(recorded(&both(), &text), content(want.clone()));
    // Padded chunks one after another.
    let chunked = [
        encode(&frame(0, &proto())),
        encode(&frame(0x80, b"grpc-status: 0\r\n")),
    ]
    .concat();
    assert_eq!(recorded(&both(), &chunked), content(want));
    // Base64 broken midway.
    let mut broken = text.clone();
    broken[8] = b'!';
    assert_eq!(
        recorded(&both(), &broken),
        Recorded::Withheld(Withheld::Malformed)
    );
    assert_eq!(
        recorded(&both(), &text[..text.len() - 1]),
        Recorded::Withheld(Withheld::Malformed)
    );
}

#[test]
fn a_second_message_is_a_stream() {
    let body = [frame(0, &proto()), frame(0, &proto())].concat();
    assert_eq!(
        recorded(&both(), &body),
        Recorded::Withheld(Withheld::Streaming)
    );
    assert_eq!(
        recorded(&both(), &encode(&body)),
        Recorded::Withheld(Withheld::Streaming)
    );
}

/// `bytes` gzipped.
fn gzip(bytes: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(bytes).unwrap();
    e.finish().unwrap()
}

/// `bytes` deflated, zlib-wrapped as HTTP's `deflate` is.
fn deflate(bytes: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(bytes).unwrap();
    e.finish().unwrap()
}

#[test]
fn a_gzip_or_deflate_body_is_inflated_as_it_comes_and_redacted() {
    let json = br#"{"secret": "s", "n": 1}"#;
    let redacted = br#"{"secret": "[REDACTED]", "n": 1}"#;
    for (encoding, encoded) in [
        ("gzip", gzip(json)),
        ("x-gzip", gzip(json)),
        ("deflate", deflate(json)),
    ] {
        let h = headers(&[("content-encoding", encoding)]);
        assert_eq!(
            recorded_with(&both(), &h, &encoded),
            content(&redacted[..]),
            "{encoding}"
        );
    }
    // A gRPC frame in a gzip body.
    let h = headers(&[("content-encoding", "gzip")]);
    assert_eq!(
        recorded_with(&both(), &h, &gzip(&frame(0, &proto()))),
        content(frame(0, &proto_redacted()))
    );
    // Recorded as sent where nothing is sensitive, inflated to be read.
    assert_eq!(
        recorded_with(&Rules::default(), &h, &gzip(b"a,b")),
        content(&b"a,b"[..])
    );
}

#[test]
fn a_compressed_frame_is_recorded_inflated() {
    for (encoding, compressed) in [("gzip", gzip(&proto())), ("deflate", deflate(&proto()))] {
        let h = headers(&[("grpc-encoding", encoding)]);
        let body = [frame(1, &compressed), frame(0x80, b"grpc-status: 0\r\n")].concat();
        let want = [
            frame(0, &proto_redacted()),
            frame(0x80, b"grpc-status: 0\r\n"),
        ]
        .concat();
        assert_eq!(
            recorded_with(&both(), &h, &body),
            content(want),
            "{encoding}"
        );
    }
}

#[test]
fn an_encoding_not_decoded_is_withheld_as_compressed() {
    for (name, value) in [
        ("content-encoding", "br"),
        ("content-encoding", "zstd"),
        ("content-encoding", "gzip, br"),
        ("grpc-encoding", "snappy"),
    ] {
        let h = headers(&[(name, value)]);
        assert_eq!(
            recorded_with(&both(), &h, &proto()),
            Recorded::Withheld(Withheld::Compressed),
            "{value}"
        );
        // A response's, known from its headers before its body.
        let mut recorder = Recorder::new(Some(Arc::new(both())), &h, MAX);
        recorder.push(&proto());
        assert_eq!(recorder.held(), 0);
        assert_eq!(recorder.finish(), Recorded::Withheld(Withheld::Compressed));
    }
    // A body's encoding, whatever its rules.
    let br = headers(&[("content-encoding", "br")]);
    assert_eq!(
        recorded_with(&Rules::default(), &br, b"x"),
        Recorded::Withheld(Withheld::Compressed)
    );
    let identity = headers(&[("grpc-encoding", "identity")]);
    assert_eq!(
        recorded_with(&both(), &identity, &proto()),
        content(proto_redacted())
    );
    // A frame's flag, its encoding not given.
    assert_eq!(
        recorded(&both(), &frame(1, b"zz")),
        Recorded::Withheld(Withheld::Compressed)
    );
}

#[test]
fn compressed_data_that_does_not_inflate_is_malformed() {
    let h = headers(&[("content-encoding", "gzip")]);
    let mut cut = gzip(br#"{"secret": "s"}"#);
    cut.truncate(cut.len() / 2);
    for body in [&b"not gzip"[..], &cut] {
        assert_eq!(
            recorded_with(&both(), &h, body),
            Recorded::Withheld(Withheld::Malformed),
            "{body:?}"
        );
    }
    let frames = headers(&[("grpc-encoding", "gzip")]);
    assert_eq!(
        recorded_with(&both(), &frames, &frame(1, b"zz")),
        Recorded::Withheld(Withheld::Malformed)
    );
}

#[test]
fn inflating_stops_at_the_size_limit() {
    // Far past the limit once inflated.
    let bomb = gzip(&vec![b'a'; 64 * MAX]);
    assert!(bomb.len() < MAX);
    let h = headers(&[("content-encoding", "gzip")]);
    for (rules, want) in [
        (both(), Recorded::Withheld(Withheld::TooLarge)),
        (
            Rules::default(),
            Recorded::Content {
                body: vec![b'a'; MAX],
                truncated: true,
            },
        ),
    ] {
        let mut recorder = Recorder::new(Some(Arc::new(rules)), &h, MAX);
        for chunk in bomb.chunks(64) {
            recorder.push(chunk);
            assert!(recorder.held() <= MAX);
        }
        assert_eq!(recorder.finish(), want);
    }
    let (peak, _) = tracking::peak(|| {
        let mut recorder = Recorder::new(Some(Arc::new(both())), &h, MAX);
        recorder.push(&bomb);
        recorder.finish()
    });
    // The recorded copy and the inflater's state, about 80 KiB with its
    // window: never the inflated bomb, 64 times the limit.
    assert!(peak < MAX + (128 << 10), "{peak}");
}

#[test]
fn without_rules_a_body_is_recorded_as_sent_unread() {
    let none = Rules::default();
    let body = [frame(0, b"one"), frame(0x80, b"grpc-status: 0\r\n")].concat();
    assert_eq!(recorded(&none, &body), content(body.clone()));
    // Its frames are counted, though: a stream is withheld.
    let two = [frame(0, b"one"), frame(1, b"two")].concat();
    assert_eq!(
        recorded(&none, &two),
        Recorded::Withheld(Withheld::Streaming)
    );
    // Recognized framing must remain valid.
    let unframed = [frame(0, b"one"), b"\x07rest".to_vec(), frame(0, b"x")].concat();
    assert_eq!(
        recorded(&none, &unframed),
        Recorded::Withheld(Withheld::Malformed)
    );
    // Cut at the size limit.
    let large = vec![b'x'; MAX + 10];
    assert_eq!(
        recorded(&none, &large),
        Recorded::Content {
            body: vec![b'x'; MAX],
            truncated: true
        }
    );
    // Nothing when withheld.
    let mut off = Recorder::new(None, &HeaderMap::new(), MAX);
    off.push(&body);
    assert_eq!(off.held(), 0);
    assert_eq!(off.finish(), Recorded::Nothing);
}

#[test]
fn server_sent_events_are_a_stream_whatever_the_rules() {
    let sse = headers(&[("content-type", "text/event-stream; charset=utf-8")]);
    for rules in [Rules::default(), both()] {
        let mut recorder = Recorder::new(Some(Arc::new(rules)), &sse, MAX);
        recorder.push(b"data: 1\n\n");
        assert_eq!(recorder.held(), 0);
        assert_eq!(recorder.finish(), Recorded::Withheld(Withheld::Streaming));
    }
}

#[test]
fn past_the_size_limit_with_rules_it_is_withheld() {
    let large = [br#"{"secret":""#.as_slice(), &vec![b'x'; MAX], b"\"}"].concat();
    assert_eq!(
        recorded(&both(), &large),
        Recorded::Withheld(Withheld::TooLarge)
    );
}

#[test]
fn an_empty_body_records_nothing() {
    assert_eq!(recorded(&both(), b""), content(Vec::new()));
}

#[test]
fn once_its_outcome_is_known_it_holds_nothing() {
    let rules = Some(Arc::new(both()));
    for (body, why) in [
        (frame(1, &[0; 64]), Withheld::Compressed),
        (
            [frame(0, b""), frame(0x04, &[0; 64])].concat(),
            Withheld::Malformed,
        ),
        (
            [frame(0, b""), frame(0, &[0; 64])].concat(),
            Withheld::Streaming,
        ),
        (
            [&b"{\"a\": \""[..], &[b'x'; MAX]].concat(),
            Withheld::TooLarge,
        ),
    ] {
        let mut recorder = Recorder::new(rules.clone(), &HeaderMap::new(), MAX);
        let mut held = Vec::new();
        for chunk in body.chunks(8) {
            recorder.push(chunk);
            held.push(recorder.held());
        }
        assert_eq!(*held.last().unwrap(), 0, "{why:?}");
        // More bytes keep it so.
        recorder.push(&[0; 64]);
        assert_eq!(recorder.held(), 0);
        assert_eq!(recorder.finish(), Recorded::Withheld(why));
    }
}

#[test]
fn a_frame_is_held_once_redacted_as_it_comes() {
    let mut recorder = Recorder::new(Some(Arc::new(both())), &HeaderMap::new(), MAX);
    let message = frame(0, &proto());
    recorder.push(&message[..5]);
    // Its header, and room for what redaction adds; not its payload.
    assert!(recorder.held() < 5 + 64 + 16, "{}", recorder.held());
    recorder.push(&message[5..]);
    // The redacted frame: never the raw one too.
    let redacted = frame(0, &proto_redacted()).len();
    assert!((redacted..5 + 64 + 32).contains(&recorder.held()));
}

#[test]
fn base64_round_trips() {
    for bytes in [&b""[..], b"a", b"ab", b"abc", b"abcd", &[0, 0xff, 0x80, 7]] {
        let text = encode(bytes);
        let mut decoded = Vec::new();
        for q in text.chunks(4) {
            let (b, n) = decode_quantum(q.try_into().unwrap()).unwrap();
            decoded.extend_from_slice(&b[..n]);
        }
        assert_eq!(decoded, bytes);
    }
}

/// Counts the bytes each thread holds allocated, and the most it held.
mod tracking {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    pub struct Tracking;

    thread_local! {
        static LIVE: Cell<isize> = const { Cell::new(0) };
        static PEAK: Cell<isize> = const { Cell::new(0) };
    }

    fn add(n: isize) {
        let _ = LIVE.try_with(|live| {
            let now = live.get() + n;
            live.set(now);
            let _ = PEAK.try_with(|peak| peak.set(peak.get().max(now)));
        });
    }

    // SAFETY: allocation operations forward the caller's pointers and layouts to System.
    unsafe impl GlobalAlloc for Tracking {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            add(layout.size() as isize);
            // SAFETY: the caller supplies a valid allocation layout.
            unsafe { System.alloc(layout) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            add(-(layout.size() as isize));
            // SAFETY: the caller supplies a live allocation and its original layout.
            unsafe { System.dealloc(ptr, layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            // The old block and the new are both held while the bytes move.
            add(new_size as isize);
            // SAFETY: the caller supplies the live allocation, original layout, and valid new size.
            let out = unsafe { System.realloc(ptr, layout, new_size) };
            add(-(layout.size() as isize));
            out
        }
    }

    #[global_allocator]
    static GLOBAL: Tracking = Tracking;

    /// The most bytes this thread held above what it held before `f`, and
    /// what `f` returned.
    pub fn peak<T>(f: impl FnOnce() -> T) -> (usize, T) {
        let base = LIVE.with(Cell::get);
        PEAK.with(|p| p.set(base));
        let out = f();
        let peak = PEAK.with(Cell::get) - base;
        (peak.max(0) as usize, out)
    }
}

/// The most a body of `body` holds, recorded by `rules` in 16 KiB chunks
/// until its recorded copy is in an exported record.
fn peak_of(rules: &Rules, body: &[u8]) -> usize {
    let rules = Some(Arc::new(rules.clone()));
    let (peak, recorded) = tracking::peak(|| {
        let mut recorder = Recorder::new(rules, &HeaderMap::new(), super::super::MAX_PAYLOAD_SIZE);
        for chunk in body.chunks(16 << 10) {
            recorder.push(chunk);
        }
        let recorded = recorder.finish();
        let Recorded::Content { body, truncated } = recorded else {
            panic!("{recorded:?}");
        };
        let value = super::super::payload_body(body, truncated).expect("a body");
        encore_telemetry::encode::body_to_otlp(value)
    });
    assert!(recorded.value.is_some());
    peak
}

/// A protobuf message of field 1, a string, and field 2, bytes, `len` long.
fn large_proto(len: usize) -> Vec<u8> {
    let mut out = vec![(1 << 3) | 2, 2, b'p', b'w', (2 << 3) | 2];
    let rest = len - out.len() - 3;
    out.extend_from_slice(&[
        (rest as u8 & 0x7f) | 0x80,
        ((rest >> 7) as u8 & 0x7f) | 0x80,
        (rest >> 14) as u8,
    ]);
    out.resize(len, b'x');
    out
}

#[test]
fn a_body_is_held_once() {
    const KIB: usize = 1024;
    let cap = super::super::MAX_PAYLOAD_SIZE;
    let rules = both();
    let unary = large_proto(cap);
    let framed = frame(0, &large_proto(cap - 5));
    let text = encode(&frame(0, &large_proto(cap / 4 * 3 - 5)));
    assert_eq!(text.len(), cap);
    let peaks = [
        ("unary", peak_of(&rules, &unary)),
        ("framed", peak_of(&rules, &framed)),
        ("grpc-web-text", peak_of(&rules, &text)),
    ];
    eprintln!("peaks (KiB): {:?}", peaks.map(|(n, p)| (n, p / KIB)));
    // One buffer, and, while it grows to take a longer `[REDACTED]`, the
    // block it moves to: never the raw body, a redacted copy and an event's.
    for (name, peak) in peaks {
        assert!(peak <= 2 * cap + 4 * KIB, "{name}: {}", peak / KIB);
    }
}

/// The most recording `body`, with `headers`, by `rules` holds, read in
/// 16 KiB chunks, and what it records.
fn peak_recording(rules: &Rules, headers: &HeaderMap, body: &[u8]) -> (usize, Recorded) {
    let rules = Some(Arc::new(rules.clone()));
    tracking::peak(|| {
        let mut recorder = Recorder::new(rules, headers, super::super::MAX_PAYLOAD_SIZE);
        for chunk in body.chunks(16 << 10) {
            recorder.push(chunk);
        }
        recorder.finish()
    })
}

#[test]
fn a_message_is_never_held_raw() {
    const KIB: usize = 1024;
    let len = super::super::MAX_PAYLOAD_SIZE - 64;
    // A 64 KiB Sensitive Value, its redacted copy a few bytes.
    let json = format!(r#"{{"secret": "{}", "n": 1}}"#, "x".repeat(len - 32));
    let mut proto = vec![(1 << 3) | 2];
    let value = len - 8;
    proto.extend_from_slice(&[
        (value as u8 & 0x7f) | 0x80,
        ((value >> 7) as u8 & 0x7f) | 0x80,
        (value >> 14) as u8,
    ]);
    proto.resize(proto.len() + value, b'x');
    proto.extend_from_slice(&[2 << 3, 7]);
    let grpc = headers(&[("grpc-encoding", "gzip")]);
    let none = HeaderMap::new();
    let cases = [
        ("json", &none, json.as_bytes().to_vec()),
        ("protobuf", &none, proto.clone()),
        ("framed", &none, frame(0, &proto)),
        ("compressed frame", &grpc, frame(1, &gzip(&proto))),
        (
            "gzip body",
            &headers(&[("content-encoding", "gzip")]),
            gzip(json.as_bytes()),
        ),
    ];
    let mut peaks = Vec::new();
    for (name, headers, body) in cases {
        let (peak, recorded) = peak_recording(&both(), headers, &body);
        let Recorded::Content { body: copy, .. } = recorded else {
            panic!("{name}: {recorded:?}");
        };
        assert!(copy.len() < 64, "{name}: {}", copy.len());
        peaks.push((name, peak / KIB));
        // The redacted copy, and an inflater's buffer and window; never the
        // message's bytes.
        let inflater = match name {
            "compressed frame" | "gzip body" => 80 * KIB,
            _ => 0,
        };
        assert!(peak <= inflater + 4 * KIB, "{name}: {} KiB", peak / KIB);
    }
    eprintln!("peaks (KiB): {peaks:?}");
}

#[test]
fn a_recorded_body_is_handed_on_not_copied() {
    use encore_telemetry::otlp::common::v1::any_value::Value;
    for body in [b"text".to_vec(), vec![0xff, 0, 1]] {
        let mut exact = Vec::with_capacity(body.len());
        exact.extend_from_slice(&body);
        let at = exact.as_ptr();
        let value = super::super::payload_body(exact, false).expect("a body");
        let otlp = encore_telemetry::encode::body_to_otlp(value);
        let moved = match otlp.value {
            Some(Value::StringValue(s)) => s.as_ptr(),
            Some(Value::BytesValue(b)) => b.as_ptr(),
            other => panic!("{other:?}"),
        };
        assert_eq!(moved, at, "{body:?}");
    }
}

#[test]
fn grpc_web_text_streams_are_withheld_without_body_rules() {
    let frames = [frame(0, b"one"), frame(0, b"two")].concat();
    for body in [
        encode(&frames),
        [encode(&frame(0, b"one")), encode(&frame(0, b"two"))].concat(),
    ] {
        assert_eq!(
            recorded(&Rules::default(), &body),
            Recorded::Withheld(Withheld::Streaming)
        );
    }
}

#[test]
fn trailer_credentials_are_redacted_with_or_without_body_rules() {
    let trailer = frame(0x80, b"authorization: Bearer secret\r\ngrpc-status: 0\r\n");
    let redacted = frame(0x80, b"authorization: [REDACTED]\r\ngrpc-status: 0\r\n");
    for rules in [Rules::default(), both()] {
        for (body, expected) in [
            (trailer.clone(), redacted.clone()),
            (encode(&trailer), encode(&redacted)),
        ] {
            assert_eq!(recorded(&rules, &body), content(expected));
        }
    }
}

#[test]
fn trailer_parameters_follow_the_exchange_header_policy() {
    let capture = EndpointCapture {
        response: Some(Arc::new(Rules::default())),
        params: crate::router::SensitiveParams {
            response_headers: vec!["set-token".into()],
            cookies: vec!["session".into()],
            ..Default::default()
        },
        ..Default::default()
    };
    let body = frame(
        0x80,
        b"Set-Token: secret\r\nauthorization: local\r\nset-cookie: session=secret; Path=/\r\n",
    );
    let expected = frame(0x80, b"Set-Token: [REDACTED]\r\nauthorization: local\r\nset-cookie: session=[REDACTED]; Path=/\r\n");
    let mut exchange = Exchange::new(
        Some(&capture),
        &HeaderMap::new(),
        MAX,
        super::super::Credentials::Recorded,
        &[],
    )
    .unwrap();
    exchange.response_start(&HeaderMap::new());
    for chunk in body.chunks(1) {
        exchange.response_body(chunk);
    }
    assert_eq!(exchange.response(), content(expected));
}

#[test]
fn unsupported_sensitive_bodies_are_withheld_without_reading() {
    use encore_runtimecfg::pb::{JsonRules, Omit, RedactionRules, redaction_rules};
    let omit = RedactionRules {
        rules: Some(redaction_rules::Rules::Omit(Omit {})),
    };
    let json = RedactionRules {
        rules: Some(redaction_rules::Rules::Json(JsonRules::default())),
    };
    for listed in [
        vec![omit.clone()],
        vec![omit.clone(), json.clone()],
        vec![json, omit],
    ] {
        let rules = Rules::listed(&listed).unwrap();
        assert!(!rules.is_empty());
        assert_eq!(
            recorded(&rules, b"secret"),
            Recorded::Withheld(Withheld::Unrecognized)
        );
    }
}

#[test]
fn malformed_frames_withhold_trailer_credentials() {
    let valid = [
        frame(0, b"{}"),
        frame(0x80, b"authorization: Bearer secret\r\n"),
    ]
    .concat();
    let sanitized = [
        frame(0, b"{}"),
        frame(0x80, b"authorization: [REDACTED]\r\n"),
    ]
    .concat();
    assert_eq!(recorded(&Rules::default(), &valid), content(sanitized));
    for body in [
        [valid.clone(), frame(0x04, b"")].concat(),
        valid[..valid.len() - 1].to_vec(),
        [valid.clone(), vec![0x80, 0]].concat(),
        [encode(&valid), b"!!!!".to_vec()].concat(),
        encode(&valid)[..encode(&valid).len() - 1].to_vec(),
    ] {
        assert_eq!(
            recorded(&Rules::default(), &body),
            Recorded::Withheld(Withheld::Malformed)
        );
    }
}
