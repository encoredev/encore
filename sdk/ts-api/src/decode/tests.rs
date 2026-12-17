use std::collections::HashMap;

use serde_json::{Value, json};

use super::*;

fn decoder(encoding: Value) -> Decoder {
    Decoder::new(serde_json::from_value(encoding).unwrap()).unwrap()
}

struct Req {
    method: &'static str,
    path: HashMap<String, String>,
    query: &'static str,
    headers: Vec<(String, String)>,
    body: &'static str,
}

impl Req {
    fn new(method: &'static str) -> Self {
        Self {
            method,
            path: HashMap::new(),
            query: "",
            headers: Vec::new(),
            body: "",
        }
    }
    fn path(mut self, k: &str, v: &str) -> Self {
        self.path.insert(k.into(), v.into());
        self
    }
    fn query(mut self, q: &'static str) -> Self {
        self.query = q;
        self
    }
    fn header(mut self, k: &str, v: &str) -> Self {
        self.headers.push((k.into(), v.into()));
        self
    }
    fn body(mut self, b: &'static str) -> Self {
        self.body = b;
        self
    }
    fn decode(&self, d: &Decoder) -> Result<Decoded, DecodeError> {
        d.decode(&Request {
            method: self.method,
            path_params: &self.path,
            query: self.query,
            headers: &self.headers,
            body: self.body.as_bytes(),
        })
    }
}

fn ok(d: &Decoder, r: Req) -> Value {
    match r.decode(d) {
        Ok(v) => v.value,
        Err(e) => panic!("decode failed: {e}"),
    }
}

fn err(d: &Decoder, r: Req) -> String {
    match r.decode(d) {
        Ok(v) => panic!("decoded {}", v.value),
        Err(e) => e.to_string(),
    }
}

/// GET /users/{id}?fields=…&limit=…, Accept-Language.
fn get_user() -> Decoder {
    decoder(json!({
        "methods": ["GET"],
        "params": [
            {"field": "id", "name": "id", "location": "path", "schema": {"type": "integer"}, "optional": false},
            {"field": "fields", "name": "fields", "location": "query", "schema": {"type": "array", "items": {"type": "string"}}, "optional": true},
            {"field": "limit", "name": "limit", "location": "query", "schema": {"type": "number", "minimum": 1}, "optional": true},
            {"field": "verbose", "name": "verbose", "location": "query", "schema": {"type": "boolean"}, "optional": true},
            {"field": "locale", "name": "Accept-Language", "location": "header", "schema": {"type": "string"}, "optional": true},
            {"field": "session", "name": "sid", "location": "cookie", "schema": {"type": "string"}, "optional": true},
        ],
        "schema": {
            "type": "object",
            "properties": {
                "id": {"type": "integer"},
                "fields": {"type": "array", "items": {"type": "string"}},
                "limit": {"type": "number", "minimum": 1},
                "verbose": {"type": "boolean"},
                "locale": {"type": "string"},
                "session": {"type": "string"},
            },
            "required": ["id"],
            "additionalProperties": false,
        },
    }))
}

#[test]
fn coerces_each_parameter_from_where_it_travels() {
    let d = get_user();
    let got = ok(
        &d,
        Req::new("GET")
            .path("id", "42")
            .query("fields=name&fields=email&limit=2.5&verbose=true")
            .header("accept-language", "sv")
            .header("Cookie", "a=b; sid=\"xyz\""),
    );
    assert_eq!(
        got,
        json!({"id": 42, "fields": ["name", "email"], "limit": 2.5, "verbose": true, "locale": "sv", "session": "xyz"})
    );
}

#[test]
fn query_values_are_unescaped() {
    let d = get_user();
    let got = ok(
        &d,
        Req::new("GET")
            .path("id", "1")
            .query("fields=a+b&fields=c%26d"),
    );
    assert_eq!(got["fields"], json!(["a b", "c&d"]));
}

#[test]
fn scalar_query_fields_use_only_the_first_value() {
    let d = decoder(json!({
        "params": [
            {"field": "count", "name": "n", "location": "query", "schema": {"type": "integer"}},
            {"field": "page", "name": "page", "location": "query", "schema": {"type": "integer"}},
        ]
    }));
    assert_eq!(
        ok(
            &d,
            Req::new("POST")
                .body(r#"{"count":3,"page":5}"#)
                .query("n&n=9&&ignore=x&%70age=2&page=bad")
        ),
        json!({"page": 2})
    );
    assert_eq!(
        err(&d, Req::new("GET").query("page=bad&page=3&n=no&n=1")),
        r#"the query parameter "n": "no" is not an integer; the query parameter "page": "bad" is not an integer"#
    );
}

#[test]
fn a_query_name_shared_with_an_array_keeps_every_value_in_order() {
    let d = decoder(json!({
        "params": [
            {"field": "first", "name": "my tag", "location": "query", "schema": {"type": "string"}},
            {"field": "tags", "name": "my tag", "location": "query", "schema": {"type": "array", "items": {"type": "string"}}},
        ]
    }));
    assert_eq!(
        ok(
            &d,
            Req::new("GET").query("my+tag=a%2Bb&other=X&my%20tag=%FF&my+tag&my+tag=x=y%zz")
        ),
        json!({"first": "a+b", "tags": ["a+b", "�", "", "x=y%zz"]})
    );
}

#[test]
fn cookie_values_are_unescaped() {
    let d = get_user();
    let session = |cookie: &str| {
        ok(&d, Req::new("GET").path("id", "1").header("Cookie", cookie))["session"].clone()
    };
    // As a response's cookie field sends them: as they are, but for `%`
    // and what a cookie value cannot hold.
    assert_eq!(session("sid=abc+/=="), json!("abc+/=="));
    assert_eq!(session("sid=a%20b%3Bc%25"), json!("a b;c%"));
    // Escapes that are not UTF-8 are left as they are.
    assert_eq!(session("sid=%FF"), json!("%FF"));
}

#[test]
fn cookies_keep_the_first_value_across_headers_and_share_wire_names() {
    let d = decoder(json!({
        "params": [
            {"field": "session", "name": "sid", "location": "cookie", "schema": {"type": "string"}},
            {"field": "version", "name": "v", "location": "cookie", "schema": {"type": "integer"}},
            {"field": "raw", "name": "v", "location": "cookie", "schema": {"type": "string"}},
            {"field": "other", "name": "v", "location": "query", "schema": {"type": "string"}},
            {"field": "last", "name": "end", "location": "cookie", "schema": {"type": "string"}}
        ]
    }));
    let body = r#"{"session":"body","last":"body"}"#;
    let req = Req::new("POST")
        .body(body)
        .query("v=query")
        .header("Cookie", "bad; SID=no; sid=; v =\"%32\"")
        .header("cOOkie", "sid=ignored; v=invalid; end=a+b%3D");
    assert_eq!(
        ok(&d, req),
        json!({"session": "", "version": 2, "raw": "2", "other": "query", "last": "a+b="})
    );
    assert_eq!(ok(&d, Req::new("POST").body(body)), json!({}));
    assert_eq!(
        ok(&d, Req::new("POST").body(body).header("Cookie", "sid=ok")),
        json!({"session": "ok"})
    );
    let invalid = Req::new("GET").header("Cookie", "v=bad; v=1");
    assert!(err(&d, invalid).contains("is not an integer"));
}

#[test]
fn an_empty_value_is_no_value_except_for_a_string() {
    let d = get_user();
    let got = ok(
        &d,
        Req::new("GET")
            .path("id", "1")
            .query("limit=&verbose=&fields=")
            .header("Accept-Language", ""),
    );
    assert_eq!(got, json!({"id": 1, "fields": [""], "locale": ""}));
}

#[test]
fn a_parameter_that_does_not_coerce_names_itself() {
    let d = get_user();
    assert_eq!(
        err(&d, Req::new("GET").path("id", "abc")),
        r#"the path parameter "id": "abc" is not an integer"#
    );
    assert_eq!(
        err(
            &d,
            Req::new("GET").path("id", "1").query("verbose=yes&limit=x")
        ),
        r#"the query parameter "limit": "x" is not a number; the query parameter "verbose": "yes" is not a boolean (true or false)"#
    );
}

#[test]
fn validation_failures_name_the_parameter() {
    let d = get_user();
    assert_eq!(
        err(&d, Req::new("GET").path("id", "1").query("limit=0")),
        r#"the query parameter "limit": must be at least 1"#
    );
    assert_eq!(
        err(&d, Req::new("GET")),
        r#"the path parameter "id": is required"#
    );
}

#[test]
fn a_get_ignores_the_body() {
    let d = get_user();
    let got = ok(
        &d,
        Req::new("GET")
            .path("id", "1")
            .body("{\"id\": 7, \"x\": 1}"),
    );
    assert_eq!(got, json!({"id": 1}));
}

/// POST /users/{id}: body fields beside a path param and a header.
fn update_user() -> Decoder {
    decoder(json!({
        "methods": ["POST", "PUT"],
        "params": [
            {"field": "id", "name": "id", "location": "path", "schema": {"type": "string"}, "optional": false},
            {"field": "token", "name": "X-Token", "location": "header", "schema": {"type": "string"}, "optional": true},
        ],
        "schema": {
            "type": "object",
            "properties": {
                "id": {"type": "string"},
                "token": {"type": "string"},
                "name": {"type": "string", "minLength": 2, "maxLength": 10},
                "email": {"type": "string", "format": "email"},
                "site": {"type": "string", "format": "uri"},
                "code": {"type": "string", "pattern": "^ab"},
                "role": {"enum": ["admin", "user"]},
                "profile": {"$ref": "#/$defs/Profile"},
            },
            "required": ["id", "name"],
            "$defs": {
                "Profile": {
                    "type": "object",
                    "properties": {
                        "born": {"type": "string", "format": "date-time", "x-encore-date": true},
                        "age": {"type": "integer", "maximum": 150},
                    },
                    "required": ["born"],
                },
            },
        },
    }))
}

#[test]
fn body_fields_join_the_params_and_params_win() {
    let d = update_user();
    let got = ok(
        &d,
        Req::new("POST")
            .path("id", "u1")
            .header("X-Token", "t")
            .body(r#"{"id": "spoofed", "token": "spoofed", "name": "ada"}"#),
    );
    assert_eq!(got, json!({"id": "u1", "token": "t", "name": "ada"}));

    // A header the request lacks is not taken from the body either.
    let got = ok(
        &d,
        Req::new("PUT")
            .path("id", "u1")
            .body(r#"{"token": "spoofed", "name": "ada"}"#),
    );
    assert_eq!(got, json!({"id": "u1", "name": "ada"}));
}

#[test]
fn an_empty_body_is_an_empty_object() {
    let d = update_user();
    assert_eq!(
        err(&d, Req::new("POST").path("id", "u1").body("  ")),
        "the field `name`: is required"
    );
}

#[test]
fn a_body_that_is_not_a_json_object_is_refused() {
    let d = update_user();
    assert!(
        err(&d, Req::new("POST").path("id", "u1").body("{"))
            .starts_with("the request body: is not valid JSON")
    );
    assert_eq!(
        err(&d, Req::new("POST").path("id", "u1").body("[1]")),
        "the request body: must be a JSON object, not an array"
    );
}

#[test]
fn body_validation_names_the_field() {
    let d = update_user();
    assert_eq!(
        err(
            &d,
            Req::new("POST")
                .path("id", "u1")
                .body(r#"{"name": "a", "role": "boss", "code": "xy"}"#)
        ),
        "the field `code`: must match the pattern `^ab`; \
         the field `name`: must be at least 2 characters long; \
         the field `role`: must be one of \"admin\", \"user\""
    );
    assert_eq!(
        err(
            &d,
            Req::new("POST").path("id", "u1").body(
                r#"{"name": "ada", "profile": {"born": "2000-01-01T00:00:00Z", "age": 200}}"#
            )
        ),
        "the field `profile.age`: must be at most 150"
    );
    assert_eq!(
        err(
            &d,
            Req::new("POST")
                .path("id", "u1")
                .body(r#"{"name": "ada", "profile": []}"#)
        ),
        "the field `profile`: expected an object, found an array"
    );
}

#[test]
fn formats_are_checked() {
    let d = update_user();
    assert_eq!(
        err(
            &d,
            Req::new("POST")
                .path("id", "u1")
                .body(r#"{"name": "ada", "email": "nope", "site": "not a url"}"#)
        ),
        "the field `email`: \"nope\" is not an email address; the field `site`: \"not a url\" is not a URL"
    );
    ok(
        &d,
        Req::new("POST").path("id", "u1").body(
            r#"{"name": "ada", "email": "ada@example.com", "site": "https://example.com/x"}"#,
        ),
    );
}

#[test]
fn patterns_check_each_request_and_stream_message_independently() {
    let schema = json!({
        "type": "object",
        "properties": {"code": {"$ref": "#/$defs/Code"}},
        "$defs": {"Code": {
            "type": "string", "pattern": r"^\w{3,24}$",
            "x-encore-any-of": [[{"pattern": "^a"}, {"pattern": "^b"}]],
        }},
    });
    let requests = decoder(json!({"methods": ["POST"], "schema": schema}));
    let messages = MessageDecoder::new(schema).unwrap();
    for (body, valid) in [
        (r#"{"code":"abc"}"#, true),
        (r#"{"code":"a!"}"#, false),
        (r#"{"code":"xyz"}"#, false),
        (r#"{"code":"bêta"}"#, true),
    ] {
        let request = Req::new("POST").body(body).decode(&requests);
        let message = messages.decode(body.as_bytes());
        assert_eq!(request.is_ok(), valid, "{body}");
        assert_eq!(message.is_ok(), valid, "{body}");
    }
}

#[test]
fn alternative_rules_take_any_one() {
    // `string & (IsEmail | IsURL)`, `string & (MaxLen<3> | (MinLen<10> &
    // StartsWith<"x-">))`, `number & (Max<0> | Min<10>)`.
    let d = decoder(json!({
        "methods": ["POST"],
        "params": [],
        "schema": {
            "type": "object",
            "properties": {
                "contact": {
                    "type": "string",
                    "x-encore-any-of": [[{ "format": "email" }, { "format": "uri" }]],
                },
                "code": {
                    "type": "string",
                    "x-encore-any-of": [[
                        { "maxLength": 3 },
                        { "minLength": 10, "pattern": "^x-" },
                    ]],
                },
                "n": {
                    "type": "number",
                    "x-encore-any-of": [[{ "maximum": 0 }, { "minimum": 10 }]],
                },
            },
            "required": [],
        },
    }));
    for body in [
        r#"{"contact": "ada@example.com"}"#,
        r#"{"contact": "https://example.com/ada"}"#,
        r#"{"code": "abc"}"#,
        r#"{"code": "x-0123456789"}"#,
        r#"{"n": -1}"#,
        r#"{"n": 12}"#,
    ] {
        ok(&d, Req::new("POST").body(body));
    }
    assert_eq!(
        err(&d, Req::new("POST").body(r#"{"contact": "nope"}"#)),
        "the field `contact`: \"nope\" is none of what it may be: an email address, or a URL"
    );
    assert_eq!(
        err(&d, Req::new("POST").body(r#"{"code": "abcdef"}"#)),
        "the field `code`: \"abcdef\" is none of what it may be: at most 3 characters long, \
         or at least 10 characters long and matching /^x-/"
    );
    assert_eq!(
        err(&d, Req::new("POST").body(r#"{"n": 5}"#)),
        "the field `n`: 5 is none of what it may be: at most 0, or at least 10"
    );
}

#[test]
fn dates_are_found_through_refs() {
    let d = update_user();
    let got = Req::new("POST")
        .path("id", "u1")
        .body(r#"{"name": "ada", "profile": {"born": "1970-01-01T00:00:01.5Z"}}"#)
        .decode(&d)
        .unwrap();
    assert_eq!(
        got.dates.child("profile").and_then(|p| p.child("born")),
        Some(&Dates::Here(1500.0))
    );
    // The value keeps the string; the napi layer swaps in the Date.
    assert_eq!(
        got.value["profile"]["born"],
        json!("1970-01-01T00:00:01.5Z")
    );

    assert_eq!(
        err(
            &d,
            Req::new("POST")
                .path("id", "u1")
                .body(r#"{"name": "ada", "profile": {"born": "yesterday"}}"#)
        ),
        "the field `profile.born`: \"yesterday\" is not a date and time, such as \"2026-01-02T15:04:05Z\" (RFC 3339)"
    );
}

#[test]
fn dates_in_arrays_unions_maps_and_params() {
    let d = decoder(json!({
        "methods": ["POST"],
        "params": [
            {"field": "since", "name": "since", "location": "query", "schema": {"type": "string", "format": "date-time", "x-encore-date": true}, "optional": true},
        ],
        "schema": {
            "type": "object",
            "properties": {
                "since": {"type": "string", "format": "date-time", "x-encore-date": true},
                "times": {"type": "array", "items": {"type": "string", "x-encore-date": true}},
                "maybe": {"anyOf": [{"type": "null"}, {"type": "string", "x-encore-date": true}]},
                "byName": {"type": "object", "additionalProperties": {"type": "string", "x-encore-date": true}},
            },
        },
    }));
    let got = Req::new("POST")
        .query("since=1970-01-01T00:00:02Z")
        .body(r#"{"times": ["1970-01-01T00:00:00Z", "1970-01-01T00:00:00.001Z"], "maybe": "1970-01-01T00:00:03Z", "byName": {"a": "1970-01-01T00:00:04Z"}}"#)
        .decode(&d)
        .unwrap();
    let dates = &got.dates;
    assert_eq!(dates.child("since"), Some(&Dates::Here(2000.0)));
    assert_eq!(
        dates.child("times").and_then(|t| t.child("1")),
        Some(&Dates::Here(1.0))
    );
    assert_eq!(dates.child("maybe"), Some(&Dates::Here(3000.0)));
    assert_eq!(
        dates.child("byName").and_then(|t| t.child("a")),
        Some(&Dates::Here(4000.0))
    );

    let got = Req::new("POST")
        .body(r#"{"maybe": null}"#)
        .decode(&d)
        .unwrap();
    assert_eq!(got.dates, Dates::None);
}

#[test]
fn enums_unions_and_header_arrays_coerce() {
    let d = decoder(json!({
        "methods": ["GET"],
        "params": [
            {"field": "sort", "name": "sort", "location": "query", "schema": {"enum": ["asc", "desc"]}, "optional": true},
            {"field": "n", "name": "n", "location": "query", "schema": {"enum": [1, 2, 3]}, "optional": true},
            {"field": "mixed", "name": "mixed", "location": "query", "schema": {"anyOf": [{"type": "integer"}, {"const": "all"}]}, "optional": true},
            {"field": "tags", "name": "X-Tag", "location": "header", "schema": {"type": "array", "items": {"type": "integer"}}, "optional": true},
        ],
        "schema": {
            "type": "object",
            "properties": {
                "sort": {"enum": ["asc", "desc"]},
                "n": {"enum": [1, 2, 3]},
                "mixed": {"anyOf": [{"type": "integer"}, {"const": "all"}]},
                "tags": {"type": "array", "items": {"type": "integer"}},
            },
        },
    }));
    let got = ok(
        &d,
        Req::new("GET")
            .query("sort=desc&n=2&mixed=all")
            .header("x-tag", "1")
            .header("X-Tag", "")
            .header("X-TAG", "3"),
    );
    assert_eq!(
        got,
        json!({"sort": "desc", "n": 2, "mixed": "all", "tags": [1, 3]})
    );
    assert_eq!(ok(&d, Req::new("GET").query("mixed=7"))["mixed"], json!(7));
    assert_eq!(
        err(&d, Req::new("GET").query("sort=up")),
        r#"the query parameter "sort": must be one of "asc", "desc""#
    );
}

#[test]
fn an_encoding_without_a_schema_decodes_its_params() {
    let d = decoder(json!({
        "methods": ["GET"],
        "params": [{"field": "q", "name": "q", "location": "query", "schema": {"type": "string"}, "optional": true}],
    }));
    assert_eq!(ok(&d, Req::new("GET").query("q=x")), json!({"q": "x"}));
}

#[test]
fn a_parameter_of_no_scalar_type_is_refused() {
    let e = Decoder::new(
        serde_json::from_value(json!({
            "methods": ["GET"],
            "params": [{"field": "f", "name": "f", "location": "query", "schema": {"type": "object"}, "optional": false}],
        }))
        .unwrap(),
    )
    .unwrap_err();
    assert!(e.0.contains("the query parameter \"f\""), "{e}");

    let e = Decoder::new(
        serde_json::from_value(json!({
            "methods": ["GET"],
            "params": [{"field": "f", "name": "f", "location": "path", "schema": {"type": "array", "items": {"type": "string"}}, "optional": false}],
        }))
        .unwrap(),
    )
    .unwrap_err();
    assert!(e.0.contains("cannot be an array"), "{e}");
}

#[test]
fn a_named_alias_of_a_scalar_coerces_as_the_scalar() {
    // `type UserId = number`, as codegen writes a parameter of it: a $ref
    // and the $defs it refers to.
    let alias = |def: Value| json!({"$ref": "#/$defs/A", "$defs": {"A": def}});
    let d = decoder(json!({
        "methods": ["GET"],
        "params": [
            {"field": "id", "name": "id", "location": "path", "schema": alias(json!({"type": "integer"})), "optional": false},
            {"field": "on", "name": "on", "location": "query", "schema": alias(json!({"type": "boolean"})), "optional": true},
            {"field": "ids", "name": "ids", "location": "query",
             "schema": {"type": "array", "items": {"$ref": "#/$defs/A"}, "$defs": {"A": {"type": "number"}}}, "optional": true},
        ],
        "schema": {
            "type": "object",
            "properties": {
                "id": {"$ref": "#/$defs/Id"},
                "on": {"$ref": "#/$defs/On"},
                "ids": {"type": "array", "items": {"$ref": "#/$defs/N"}},
            },
            "required": ["id"],
            "$defs": {"Id": {"type": "integer"}, "On": {"type": "boolean"}, "N": {"type": "number"}},
        },
    }));
    let got = ok(
        &d,
        Req::new("GET")
            .path("id", "42")
            .query("on=true&ids=1.5&ids=2"),
    );
    assert_eq!(got, json!({"id": 42, "on": true, "ids": [1.5, 2]}));
}

#[test]
fn members_the_schema_does_not_declare_never_reach_the_handler() {
    let d = update_user();
    let got = ok(
        &d,
        Req::new("POST").path("id", "u1").body(
            r#"{"name": "ada", "isAdmin": true, "profile": {"born": "2000-01-02T00:00:00Z", "role": "admin"}}"#,
        ),
    );
    assert_eq!(
        got,
        json!({"id": "u1", "name": "ada", "profile": {"born": "2000-01-02T00:00:00Z"}})
    );

    // A map (additionalProperties) keeps its entries; a value either of two
    // object branches could be keeps all of its members.
    let d = decoder(json!({
        "methods": ["POST"],
        "params": [],
        "schema": {
            "type": "object",
            "properties": {
                "labels": {"type": "object", "additionalProperties": {"type": "string"}},
                "shape": {"anyOf": [
                    {"type": "object", "properties": {"r": {"type": "number"}}},
                    {"type": "object", "properties": {"w": {"type": "number"}}},
                ]},
            },
            "required": [],
        },
    }));
    let got = ok(
        &d,
        Req::new("POST").body(r#"{"labels": {"a": "b"}, "shape": {"w": 2}, "extra": 1}"#),
    );
    assert_eq!(got, json!({"labels": {"a": "b"}, "shape": {"w": 2}}));
}

#[test]
fn a_value_nested_past_the_limit_is_refused() {
    // Nullable arrays of nullable arrays: each level is two steps of the
    // walk (the union, then the array), so it goes past the limit well
    // before the JSON parser's own, with a date at the bottom it would not
    // check.
    let mut schema = json!({"type": "string", "format": "date-time", "x-encore-date": true});
    let mut body = String::from("\"not a date\"");
    for _ in 0..(MAX_DEPTH / 2 + 2) {
        schema = json!({"anyOf": [{"type": "array", "items": schema}, {"type": "null"}]});
        body = format!("[{body}]");
    }
    let d = decoder(json!({
        "methods": ["POST"],
        "params": [],
        "schema": {"type": "object", "properties": {"deep": schema}, "required": ["deep"]},
    }));
    let body: &'static str = Box::leak(format!(r#"{{"deep": {body}}}"#).into_boxed_str());
    let e = err(&d, Req::new("POST").body(body));
    assert!(e.contains("nested too deeply"), "{e}");
}

#[test]
fn nullable_arrays_keep_validation_and_walk_nontrivial_branches() {
    let d = decoder(json!({
        "methods": ["POST"], "params": [],
        "schema": {
            "$defs": {
                "code": {"enum": ["GBP", "USD"]},
                "profile": {"type": "object", "properties": {"name": {"type": "string"}}},
                "email": {"type": "string", "format": "email"}
            },
            "properties": {
                "codes": {"items": {"anyOf": [{"$ref": "#/$defs/code"}, {"type": "null"}]}},
                "profiles": {"items": {"anyOf": [{"$ref": "#/$defs/profile"}, {"type": "null"}]}},
                "emails": {"items": {"anyOf": [{"$ref": "#/$defs/email"}, {"type": "null"}]}}
            }
        }
    }));
    let body = r#"{"codes":["USD",null],"profiles":[null,{"name":"ada","extra":1}]}"#;
    assert_eq!(
        ok(&d, Req::new("POST").body(body)),
        json!({"codes": ["USD", null], "profiles": [null, {"name": "ada"}]})
    );
    let invalid = err(&d, Req::new("POST").body(r#"{"codes":[null,"bad"]}"#));
    assert!(
        invalid.contains("codes[1]") && invalid.contains("GBP"),
        "{invalid}"
    );
    let invalid = err(&d, Req::new("POST").body(r#"{"emails":[null,"bad"]}"#));
    assert!(
        invalid.contains("emails[1]") && invalid.contains("email address"),
        "{invalid}"
    );
}
