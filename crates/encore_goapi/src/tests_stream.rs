//! Stream endpoints: methods taking a `*api.StreamIn`, `*api.StreamOut` or
//! `*api.StreamInOut` (parser ADRs 0021 and 0023).

use encore_gotypes::testing::{TestDatabase, TestWorkspace};

use crate::model::*;
use crate::{Analysis, ServiceKey, analyze};

fn run(body: &str) -> Analysis {
    let db = TestDatabase::new();
    let src = format!(
        "package users\n\nimport (\n\t\"context\"\n\n\t\"framework.encore.dev/v2/api\"\n)\n\n\
         var _ context.Context\n\ntype Service struct{{}}\n\n\
         type Join struct {{\n\tRoom string `path:\"room\"`\n\tName string\n\tToken string `header:\"X-Token\"`\n}}\n\n\
         type Post struct {{\n\tText string `json:\"text\"`\n}}\n\n\
         type Said struct {{\n\tBy string `json:\"by\"`\n}}\n\n{body}"
    );
    let (ws, _) = TestWorkspace::new().file("users/users.go", &src).build(&db);
    let key = ServiceKey::new(&db, "users".to_string(), "/app/users".to_string());
    analyze(&db, ws, key).clone()
}

fn endpoint(body: &str) -> Endpoint {
    let a = run(body);
    assert!(a.diagnostics.is_empty(), "{:#?}", a.diagnostics);
    a.api.endpoints.into_iter().next().expect("an endpoint")
}

fn error(body: &str) -> String {
    let a = run(body);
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

fn messages(ep: &Endpoint) -> (Option<&str>, Option<&str>, Option<&str>) {
    let stream = ep.stream.as_ref().expect("a stream");
    (
        name(&stream.incoming),
        name(&stream.outgoing),
        name(&ep.response.as_ref().unwrap().body),
    )
}

#[test]
fn a_stream_both_ways_with_a_handshake() {
    let ep = endpoint(
        "var API = api.Service[*Service]{Routes: {\"/chat/{room}\": {Handle: api.HandleStreamInOutReq((*Service).Chat)}}}\n\
         func (s *Service) Chat(ctx context.Context, p *Join, stream *api.StreamInOut[Post, Said]) error { return nil }\n",
    );
    assert_eq!(messages(&ep), (Some("Post"), Some("Said"), None));
    assert_eq!(ep.methods, ["GET"]);
    assert!(!ep.raw);
    assert_eq!(ep.body_limit, None);
    let [enc] = ep.request.as_slice() else {
        panic!("one encoding: {:#?}", ep.request)
    };
    assert_eq!(enc.path[0].name, "room");
    assert_eq!(enc.query[0].name, "name");
    assert_eq!(enc.header[0].name, "X-Token");
    assert_eq!(enc.body, None);
}

#[test]
fn a_stream_in() {
    let ep = endpoint(
        "var API = api.Service[*Service]{Routes: {\"/users.Upload\": {Handle: api.HandleStreamIn((*Service).Upload)}}}\n\
         func (s *Service) Upload(ctx context.Context, stream *api.StreamIn[Post]) error { return nil }\n",
    );
    assert_eq!(messages(&ep), (Some("Post"), None, None));
    assert!(ep.request.is_empty());
    assert_eq!(ep.path.template(), "/users.Upload");
}

#[test]
fn a_stream_in_with_a_response() {
    let ep = endpoint(
        "type Up struct{ Name string }\n\n\
         var API = api.Service[*Service]{Routes: {\"/upload\": {Handle: api.HandleStreamInReqResp((*Service).Upload)}}}\n\
         func (s *Service) Upload(ctx context.Context, p *Up, stream *api.StreamIn[Post]) (*Said, error) { return nil, nil }\n",
    );
    assert_eq!(messages(&ep), (Some("Post"), None, Some("Said")));
    assert_eq!(ep.request[0].query[0].name, "name");
}

#[test]
fn a_stream_out() {
    let ep = endpoint(
        "var API = api.Service[*Service]{Routes: {\"/logs\": {Handle: api.HandleStreamOut((*Service).Logs)}}}\n\
         func (s *Service) Logs(ctx context.Context, stream *api.StreamOut[Said]) error { return nil }\n",
    );
    assert_eq!(messages(&ep), (None, Some("Said"), None));
}

#[test]
fn a_message_may_be_any_json() {
    let ep = endpoint(
        "var API = api.Service[*Service]{Routes: {\"/nums\": {Handle: api.HandleStreamInOut((*Service).Nums)}}}\n\
         func (s *Service) Nums(ctx context.Context, stream *api.StreamInOut[[]int, *Said]) error { return nil }\n",
    );
    let stream = ep.stream.unwrap();
    assert!(matches!(
        stream.incoming.unwrap().kind,
        SchemaKind::Array { .. }
    ));
    assert!(stream.outgoing.unwrap().nullable);
}

#[test]
fn refuses_a_signature_that_is_no_streams() {
    for (adapter, signature, why) in [
        (
            "HandleStreamOut",
            "(ctx context.Context, stream *api.StreamOut[Said]) (*Said, error)",
            "a response of a StreamOut",
        ),
        (
            "HandleStreamInOut",
            "(ctx context.Context, stream *api.StreamInOut[Post, Said]) (*Said, error)",
            "a response of a StreamInOut",
        ),
        (
            "HandleStreamIn",
            "(ctx context.Context, stream *api.StreamIn[Post])",
            "no error",
        ),
        (
            "HandleStreamIn",
            "(stream *api.StreamIn[Post]) error",
            "no context",
        ),
        (
            "HandleStreamIn",
            "(ctx context.Context, stream api.StreamIn[Post]) error",
            "no pointer",
        ),
        (
            "HandleStreamInOut",
            "(ctx context.Context, stream *api.StreamInOut[Post]) error",
            "one type of two",
        ),
        (
            "HandleStreamInReq",
            "(ctx context.Context, p, q *Join, stream *api.StreamIn[Post]) error",
            "two handshakes",
        ),
    ] {
        let got = error(&format!(
            "var API = api.Service[*Service]{{Routes: {{\"/{why}\": {{Handle: api.{adapter}((*Service).M)}}}}}}\n\
             func (s *Service) M{signature} {{ panic(0) }}\n"
        ));
        assert!(
            got.contains("invalid stream endpoint signature"),
            "{why}: {got}"
        );
    }
}

#[test]
fn refuses_options_a_handshake_has_no_say_in() {
    let got = error(
        "var API = api.Service[*Service]{Routes: {\"POST /m\": {BodyLimit: api.KiB, Handle: api.HandleStreamIn((*Service).M)}}}\n\
         func (s *Service) M(ctx context.Context, stream *api.StreamIn[Post]) error { return nil }\n",
    );
    assert!(got.contains("only supports `GET`"), "{got}");
    assert!(got.contains("`BodyLimit` cannot be set"), "{got}");
    let got = error(
        "var API = api.Service[*Service]{Routes: {\"/m\": {Handle: api.Raw((*Service).M)}}}\n\
         func (s *Service) M(ctx context.Context, stream *api.StreamIn[Post]) error { return nil }\n",
    );
    assert!(
        got.contains("does not match the chosen `api` adapter"),
        "{got}"
    );
}

#[test]
fn refuses_message_fields_placed_outside_the_message() {
    for (adapter, ty) in [
        ("HandleStreamIn", "*api.StreamIn[Join]"),
        ("HandleStreamOut", "*api.StreamOut[*Join]"),
    ] {
        let got = error(&format!(
            "var API = api.Service[*Service]{{Routes: {{\"/m\": {{Handle: api.{adapter}((*Service).M)}}}}}}\n\
             func (s *Service) M(ctx context.Context, stream {ty}) error {{ return nil }}\n"
        ));
        assert!(
            got.contains("field `Token` is tagged to travel outside the message"),
            "{ty}: {got}"
        );
    }
}

#[test]
fn allows_explicit_get_and_inherited_body_limit_on_streams() {
    let a = run("var API = api.Service[*Service]{\n\
             BodyLimit: api.MiB,\n\
             Routes: {\n\
                 \"GET /chat/{room}\": {Handle: api.HandleStreamInOutReq((*Service).Chat)},\n\
                 \"/logs\": {Methods: []string{\"GET\"}, Handle: api.HandleStreamOut((*Service).Logs)},\n\
             },\n\
             Groups: {\n\
                 \"/g\": {\n\
                     BodyLimit: api.KiB,\n\
                     Routes: {\n\
                         \"/upload\": {Handle: api.HandleStreamIn((*Service).Upload)},\n\
                     },\n\
                 },\n\
             },\n\
         }\n\
         func (s *Service) Chat(ctx context.Context, p *Join, stream *api.StreamInOut[Post, Said]) error { return nil }\n\
         func (s *Service) Logs(ctx context.Context, stream *api.StreamOut[Said]) error { return nil }\n\
         func (s *Service) Upload(ctx context.Context, stream *api.StreamIn[Post]) error { return nil }\n");
    assert!(a.diagnostics.is_empty(), "{:#?}", a.diagnostics);
    assert_eq!(a.api.endpoints.len(), 3);
    for ep in &a.api.endpoints {
        assert_eq!(ep.methods, ["GET"], "endpoint {}", ep.name);
        assert_eq!(ep.body_limit, None, "endpoint {}", ep.name);
        assert!(ep.stream.is_some(), "endpoint {}", ep.name);
    }

    // Route-level BodyLimit (including api.NoBodyLimit) and non-GET methods are still refused.
    let got = error(
        "var API = api.Service[*Service]{Routes: {\"GET,POST /m\": {BodyLimit: api.NoBodyLimit, Handle: api.HandleStreamIn((*Service).M)}}}\n\
         func (s *Service) M(ctx context.Context, stream *api.StreamIn[Post]) error { return nil }\n",
    );
    assert!(got.contains("only supports `GET`"), "{got}");
    assert!(got.contains("`BodyLimit` cannot be set"), "{got}");
}

#[test]
fn parses_all_stateless_stream_adapters() {
    let a = run("var API = api.Stateless{\n\
             Routes: api.StatelessRoutes{\n\
                 \"/s1\": {Handle: api.FuncStreamIn(S1)},\n\
                 \"/s2/{room}\": {Handle: api.FuncStreamInReq(S2)},\n\
                 \"/s3\": {Handle: api.FuncStreamInResp(S3)},\n\
                 \"/s4/{room}\": {Handle: api.FuncStreamInReqResp(S4)},\n\
                 \"/s5\": {Handle: api.FuncStreamOut(S5)},\n\
                 \"/s6/{room}\": {Handle: api.FuncStreamOutReq(S6)},\n\
                 \"/s7\": {Handle: api.FuncStreamInOut(S7)},\n\
                 \"GET /s8/{room}\": {Handle: api.FuncStreamInOutReq(S8)},\n\
             },\n\
         }\n\
         func S1(ctx context.Context, s *api.StreamIn[Post]) error { return nil }\n\
         func S2(ctx context.Context, p *Join, s *api.StreamIn[Post]) error { return nil }\n\
         func S3(ctx context.Context, s *api.StreamIn[Post]) (*Said, error) { return nil, nil }\n\
         func S4(ctx context.Context, p *Join, s *api.StreamIn[Post]) (*Said, error) { return nil, nil }\n\
         func S5(ctx context.Context, s *api.StreamOut[Said]) error { return nil }\n\
         func S6(ctx context.Context, p *Join, s *api.StreamOut[Said]) error { return nil }\n\
         func S7(ctx context.Context, s *api.StreamInOut[Post, Said]) error { return nil }\n\
         func S8(ctx context.Context, p *Join, s *api.StreamInOut[Post, Said]) error { return nil }\n");
    assert!(a.diagnostics.is_empty(), "{:#?}", a.diagnostics);
    assert_eq!(a.api.endpoints.len(), 8);
    for ep in &a.api.endpoints {
        assert_eq!(ep.methods, ["GET"], "endpoint {}", ep.name);
        assert!(ep.stream.is_some(), "endpoint {}", ep.name);
    }
}
