//! Stream endpoints: `api.streamIn()`, `api.streamOut()` and
//! `api.streamInOut()` (parser ADR 0021).

use encore_apimodel::*;

use crate::tests::run;

const TYPES: &str = r#"
import { api, Header, Query, MinLen } from "@encore.dev/framework";
interface Join { room: string; name?: string; token: Header<"X-Token"> }
interface Who { name: string }
interface Post { text: string & MinLen<1> }
interface Said { by: string; at: Date }
"#;

fn endpoint(src: &str) -> Endpoint {
    let a = run(&[("users/users.ts", &format!("{TYPES}{src}"))]);
    assert!(a.diagnostics.is_empty(), "{:#?}", a.diagnostics);
    a.api.endpoints.into_iter().next().expect("an endpoint")
}

fn error(src: &str) -> String {
    let a = run(&[("users/users.ts", &format!("{TYPES}{src}"))]);
    assert!(a.api.endpoints.is_empty(), "{:#?}", a.api.endpoints);
    a.diagnostics
        .into_iter()
        .map(|d| d.message)
        .collect::<Vec<_>>()
        .join("\n")
}

fn name(schema: &Option<Schema>) -> Option<&str> {
    match &schema.as_ref()?.kind {
        SchemaKind::Ref { ty, .. } => Some(&ty.name),
        other => panic!("a named type, not {other:?}"),
    }
}

/// An endpoint's incoming and outgoing messages, its response, and whether
/// it has a handshake.
fn messages(ep: &Endpoint) -> (Option<&str>, Option<&str>, Option<&str>, bool) {
    let stream = ep.stream.as_ref().expect("a stream");
    assert_eq!(ep.methods, ["GET"]);
    assert_eq!(ep.body_limit, None);
    (
        name(&stream.incoming),
        name(&stream.outgoing),
        name(&ep.response.as_ref().unwrap().body),
        !ep.request.is_empty(),
    )
}

#[test]
fn every_form_v1_takes() {
    let (post, said) = (Some("Post"), Some("Said"));
    for (src, want) in [
        (
            "api.streamInOut<Post, Said>({}, async (stream) => {})",
            (post, said, None, false),
        ),
        (
            "api.streamInOut<Who, Post, Said>({}, async (who, stream) => {})",
            (post, said, None, true),
        ),
        (
            "api.streamOut<Said>({}, async (stream) => {})",
            (None, said, None, false),
        ),
        (
            "api.streamOut<Who, Said>({}, async (who, stream) => {})",
            (None, said, None, true),
        ),
        (
            "api.streamIn<Post>({}, async (stream) => {})",
            (post, None, None, false),
        ),
        (
            "api.streamIn<Who, Post>({}, async (who, stream) => {})",
            (post, None, None, true),
        ),
        (
            "api.streamIn<Post, Said>({}, async (stream) => { throw 0; })",
            (post, None, said, false),
        ),
        (
            "api.streamIn<Who, Post, Said>({}, async (who, stream) => { throw 0; })",
            (post, None, said, true),
        ),
        (
            "api.streamIn<Who, Post, void>({}, async (who, stream) => {})",
            (post, None, None, true),
        ),
        // The response from the handler's annotation.
        (
            "api.streamIn<Post>({}, async (stream): Promise<Said> => { throw 0; })",
            (post, None, said, false),
        ),
        (
            "api.streamIn<Post>({}, async (stream): Promise<void> => {})",
            (post, None, None, false),
        ),
        // A handler that ignores its parameters, one written elsewhere, and
        // a function expression.
        (
            "api.streamInOut<Who, Post, Said>({}, async (who) => {})",
            (post, said, None, true),
        ),
        (
            "api.streamInOut<Who, Post, Said>({}, handler)",
            (post, said, None, true),
        ),
        (
            "api.streamOut<Said>({}, async function (stream) {})",
            (None, said, None, false),
        ),
    ] {
        let ep = endpoint(&format!("export const s = {src};"));
        assert_eq!(messages(&ep), want, "{src}");
        assert_eq!(ep.path.template(), "/users.s");
    }
}

#[test]
fn the_handshake_is_a_gets_request() {
    let ep = endpoint(
        "export const chat = api.streamInOut<Join, Post, Said>({ path: \"/chat/:room\" }, async (p, stream) => {});",
    );
    let [enc] = ep.request.as_slice() else {
        panic!("one encoding: {:#?}", ep.request)
    };
    assert_eq!(enc.path[0].name, "room");
    assert_eq!(enc.query[0].name, "name");
    assert_eq!(enc.header[0].name, "X-Token");
    assert_eq!(enc.body, None);
}

#[test]
fn a_message_may_be_a_union() {
    let ep = endpoint("export const s = api.streamIn<Post | Said>({}, async (stream) => {});");
    let Some(Schema {
        kind: SchemaKind::Union(parts),
        ..
    }) = ep.stream.unwrap().incoming
    else {
        panic!("a union")
    };
    assert_eq!(parts.len(), 2);
}

#[test]
fn the_descriptor_says_what_the_client_sends() {
    let a = run(&[(
        "users/users.ts",
        &format!(
            "{TYPES}export const chat = api.streamInOut<Post, Said>({{}}, async (s) => {{}});\n\
             export const logs = api.streamOut<Said>({{}}, async (s) => {{}});\n"
        ),
    )]);
    let schemas = crate::codegen::Schemas::new(&a.api.types);
    let of = |name: &str| {
        let ep = a.api.endpoints.iter().find(|e| e.name == name).unwrap();
        crate::codegen::descriptor(ep, false, &Default::default(), &schemas)
    };
    let chat = of("chat");
    assert_eq!(chat["stream"]["direction"], "inout");
    let incoming = &chat["stream"]["incoming"];
    assert_eq!(incoming["$ref"], "#/$defs/Post", "{incoming}");
    assert_eq!(
        incoming["$defs"]["Post"]["properties"]["text"]["minLength"],
        1
    );
    let logs = of("logs");
    assert_eq!(
        logs["stream"],
        serde_json::json!({ "direction": "out", "response": false })
    );
}

#[test]
fn refuses_what_is_no_stream() {
    for (src, why) in [
        (
            "api.streamInOut({}, async (stream) => {})",
            "takes <Incoming, Outgoing>",
        ),
        (
            "api.streamOut<Who, Post, Said>({}, async (stream) => {})",
            "takes <Outgoing>",
        ),
        (
            "api.streamInOut<Post, Said>({}, async (who, stream) => {})",
            "takes 2 parameters",
        ),
        (
            "api.streamIn<Post, Said>({}, handler)",
            "needs its handler written in the call",
        ),
        (
            "api.streamIn<Post>({ method: \"POST\" }, async (s) => {})",
            "`method` cannot be set on `api.streamIn(…)`",
        ),
        (
            "api.streamIn<Post>({ bodyLimit: 1 }, async (s) => {})",
            "`bodyLimit` cannot be set",
        ),
        (
            "api.streamIn<Post>({ path: \"/x/:id\" }, async (s) => {})",
            "path `/x/{id}` has parameters",
        ),
        (
            "api.streamIn<Join>({}, async (s) => {})",
            "field `token` is marked to travel outside the message",
        ),
        (
            "api.streamOut<Join>({}, async (s) => {})",
            "field `token` is marked to travel outside the message",
        ),
        (
            "api.streamIn<Post, Join>({}, async (s) => { throw 0; })",
            "the response field `token`",
        ),
    ] {
        let got = error(&format!("export const s = {src};"));
        assert!(got.contains(why), "{src}: {got}");
    }
}
