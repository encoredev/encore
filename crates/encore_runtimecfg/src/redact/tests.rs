use crate::scrub;

use super::*;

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

/// Field 1, a string, `pw`.
const PROTO: &[u8] = &[(1 << 3) | 2, 2, b'p', b'w'];

/// [`PROTO`] redacted.
fn redacted_proto() -> Vec<u8> {
    [&[(1 << 3) | 2, 10][..], b"[REDACTED]"].concat()
}

/// `message` read in chunks of `size` bytes.
fn in_chunks(rules: &Rules, message: &[u8], size: usize) -> Result<Vec<u8>, Unreadable> {
    let mut out = b"head".to_vec();
    let mut reader = Message::new(out.len());
    for chunk in message.chunks(size.max(1)) {
        reader.push(rules, chunk, &mut out)?;
    }
    reader.finish(rules, &mut out)?;
    assert_eq!(&out[..4], b"head");
    Ok(out[4..].to_vec())
}

/// `message` read whole and in every chunking up to 16 bytes: the same.
fn read(rules: &Rules, message: &[u8]) -> Result<Vec<u8>, Unreadable> {
    let whole = in_chunks(rules, message, message.len());
    for size in 1..16 {
        assert_eq!(in_chunks(rules, message, size), whole, "{size}");
    }
    whole
}

#[test]
fn a_message_is_the_format_its_content_says_whatever_the_body_claims() {
    let both = rules(true, true);
    assert_eq!(
        read(&both, br#"{"secret":"s"}"#).unwrap(),
        br#"{"secret":"[REDACTED]"}"#
    );
    assert_eq!(read(&both, PROTO).unwrap(), redacted_proto());
    // Empty: a message with no fields.
    assert_eq!(read(&both, b"").unwrap(), b"");
    assert_eq!(
        read(&rules(true, false), b""),
        Err(Unreadable::Unrecognized)
    );
}

#[test]
fn a_message_of_a_format_not_listed_is_unrecognized() {
    assert_eq!(
        read(&rules(true, false), PROTO),
        Err(Unreadable::Unrecognized)
    );
    assert_eq!(
        read(&rules(false, true), br#"{"secret":"s"}"#),
        Err(Unreadable::Unrecognized)
    );
    // Not one JSON value, nor wire-valid.
    assert_eq!(
        read(&rules(true, true), b"{} {} \xff"),
        Err(Unreadable::Unrecognized)
    );
    assert_eq!(
        read(&rules(true, true), b"a,b"),
        Err(Unreadable::Unrecognized)
    );
}

#[test]
fn an_ambiguous_start_is_read_as_json_then_again_as_protobuf() {
    let both = rules(true, true);
    // Field 4, length-delimited: a `"`, and `"…` as JSON, a string never
    // closed.
    let quote = [&[(4 << 3) | 2, 3][..], b"abc", PROTO].concat();
    assert_eq!(quote[0], b'"');
    let want = [&[(4 << 3) | 2, 3][..], b"abc", &redacted_proto()].concat();
    assert_eq!(read(&both, &quote).unwrap(), want);
    // Field 6, a varint, `0`: a digit.
    let digit = [&[(6 << 3), 7][..], PROTO].concat();
    assert_eq!(digit[0], b'0');
    let want = [&[(6 << 3), 7][..], &redacted_proto()].concat();
    assert_eq!(read(&both, &digit).unwrap(), want);
    // Whitespace, then 0x0A, field 1, length-delimited.
    let blank = [&[(4 << 3), 1][..], PROTO].concat();
    assert_eq!(blank[0], b' ');
    let want = [&[(4 << 3), 1][..], &redacted_proto()].concat();
    assert_eq!(read(&both, &blank).unwrap(), want);
    assert_eq!(read(&both, b"\n\x02pw").unwrap(), redacted_proto());
    // JSON after whitespace is JSON; only one format listed, that one.
    assert_eq!(
        read(&both, b" \n{\"secret\": 1}").unwrap(),
        b" \n{\"secret\": \"[REDACTED]\"}"
    );
    assert_eq!(
        read(&rules(false, true), b"\n\x02pw").unwrap(),
        redacted_proto()
    );
    assert_eq!(read(&rules(true, false), b" {}").unwrap(), b" {}");
    // JSON of another shape than its paths describe: read again too.
    assert_eq!(read(&both, b"\n\x02pw").unwrap(), redacted_proto());
    let string = [&[(4 << 3) | 2, 1, b's'][..], PROTO].concat();
    let want = [&[(4 << 3) | 2, 1, b's'][..], &redacted_proto()].concat();
    assert_eq!(read(&both, &string).unwrap(), want);
    assert_eq!(read(&both, b"\"s\""), Err(Unreadable::Malformed));
}

#[test]
fn json_still_valid_past_the_replay_limit_is_json() {
    let both = rules(true, true);
    // A protobuf message that reads as the start of a JSON object with a
    // key longer than the limit, ` {"…`: field 4, 123; field 4, its tag a
    // `"`; then field 5, its tag a `*`. Committed to JSON, it is malformed.
    let mut long = vec![4 << 3, b'{', (4 << 3) | 2, 0x7f];
    long.extend(std::iter::repeat_n(b'a', 0x7f));
    while long.len() <= REPLAY_LIMIT {
        long.extend_from_slice(&[(5 << 3) | 2, 0x7f]);
        long.extend(std::iter::repeat_n(b'a', 0x7f));
    }
    assert_eq!(&long[..3], b" {\"");
    assert!(protobuf::is_message(&long));
    assert_eq!(read(&both, &long), Err(Unreadable::Malformed));
    // Within the limit, it is protobuf.
    let short = &long[..4 + 0x7f];
    assert!(protobuf::is_message(short));
    assert_eq!(read(&both, short).unwrap(), short);
    // A JSON document longer than the limit is redacted.
    let doc = format!(
        r#" {{"pad": "{}", "secret": 1}}"#,
        "x".repeat(2 * REPLAY_LIMIT)
    );
    let want = doc.replace("\"secret\": 1", "\"secret\": \"[REDACTED]\"");
    assert_eq!(read(&both, doc.as_bytes()).unwrap(), want.as_bytes());
}

#[test]
fn a_message_that_stops_being_its_format_late_is_malformed() {
    let json = rules(true, false);
    let doc = format!(r#"{{"pad": "{}", "secret": "#, "x".repeat(REPLAY_LIMIT));
    assert_eq!(read(&json, doc.as_bytes()), Err(Unreadable::Malformed));
    let doc = format!(r#"{{"pad": "{}"}} x"#, "x".repeat(REPLAY_LIMIT));
    assert_eq!(read(&json, doc.as_bytes()), Err(Unreadable::Malformed));
    // Early: not JSON at all.
    assert_eq!(
        read(&json, br#"{"secret": "#),
        Err(Unreadable::Unrecognized)
    );
    let proto = rules(false, true);
    let mut message = vec![(2 << 3) | 2, 0x80, 0x10];
    message.extend(std::iter::repeat_n(b'z', 0x800));
    message.push(0xff);
    assert_eq!(read(&proto, &message), Err(Unreadable::Malformed));
}

#[test]
fn json_shape_errors_cannot_replay_secrets_as_protobuf() {
    let both = Rules::of(
        Some(vec![
            scrub::fields(&["bad", "inner"]),
            scrub::fields(&["secret"]),
        ]),
        Some(vec![ProtoPath {
            numbers: vec![2],
            leaves_out: false,
        }]),
    );
    for doc in [
        r#"{"bad":0,"secret":"password"}   "#,
        r#"{"secret":"password","bad":0}   "#,
        r#"[{"bad":0,"secret":"password"}] "#,
    ] {
        assert_eq!(doc.len(), 32);
        // Field 1 wraps the JSON as an unclassified protobuf string.
        let body = [b"\n ".as_slice(), doc.as_bytes()].concat();
        assert!(protobuf::is_message(&body));
        assert!(serde_json::from_slice::<serde_json::Value>(&body).is_ok());
        assert_eq!(read(&both, &body), Err(Unreadable::Malformed));
    }
}

#[test]
fn a_path_through_a_value_of_another_shape_is_malformed() {
    let mut json = rules(true, false);
    json.json = Some(vec![scrub::fields(&["secret", "inner"])]);
    assert_eq!(
        read(&json, br#"{"secret":"s"}"#),
        Err(Unreadable::Malformed)
    );
    let mut proto = rules(false, true);
    proto.protobuf = Some(vec![ProtoPath {
        numbers: vec![1, 1],
        leaves_out: false,
    }]);
    // Field 1 a varint, not a message.
    assert_eq!(read(&proto, &[1 << 3, 1]), Err(Unreadable::Malformed));
}

/// [`rules`], with forms redacting `card` where `form`.
fn with_form(json: bool, form: bool, protobuf: bool) -> Rules {
    Rules {
        form: form.then(|| crate::pb::FormRules {
            fields: vec!["card".into()],
            ..Default::default()
        }),
        ..rules(json, protobuf)
    }
}

#[test]
fn a_form_is_read_after_json_and_before_protobuf() {
    let all = with_form(true, true, true);
    assert_eq!(read(&all, b"card=4242&n=1").unwrap(), b"card=REDACTED&n=1");
    // A digit or a literal's start: JSON, then a form.
    assert_eq!(read(&all, b"1=2&card=3").unwrap(), b"1=2&card=REDACTED");
    assert_eq!(read(&all, b"true=1").unwrap(), b"true=1");
    // JSON is JSON.
    assert_eq!(
        read(&all, br#"{"secret": 1}"#).unwrap(),
        br#"{"secret": "[REDACTED]"}"#
    );
    // Field 12, fixed64, its tag an `a`: not a form either.
    let fixed = [&[(12 << 3) | 1][..], &[0xff; 8], PROTO].concat();
    let want = [&[(12 << 3) | 1][..], &[0xff; 8], &redacted_proto()].concat();
    assert_eq!(read(&all, &fixed).unwrap(), want);
    // Whitespace starts no form: JSON, then protobuf.
    assert_eq!(read(&all, b"\n\x02pw").unwrap(), redacted_proto());
    // A route listing forms alone.
    let form = with_form(false, true, false);
    assert_eq!(read(&form, b"card=1").unwrap(), b"card=REDACTED");
    assert_eq!(read(&form, PROTO), Err(Unreadable::Unrecognized));
    assert_eq!(read(&form, br#"{"card":1}"#), Err(Unreadable::Unrecognized));
}

#[test]
fn a_whole_form_redacts_names_and_values_in_every_chunking() {
    let listed = vec![crate::pb::RedactionRules {
        rules: Some(crate::pb::redaction_rules::Rules::Form(
            crate::pb::FormRules {
                whole: true,
                ..Default::default()
            },
        )),
    }];
    let rules = Rules::listed(&listed).unwrap();
    assert_eq!(
        read(&rules, b"secret=4242&card%5Bpin%5D=1234").unwrap(),
        b"REDACTED"
    );
    assert!(read(&rules, b"secret=%zz").is_err());
}
