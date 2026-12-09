//! Status codes, response cookies, body limits, wildcards and header names.

use encore_apimodel::*;

use crate::tests::run;

const PRELUDE: &str = "import { api, type Header, type Query, type Cookie, type HttpStatus, type CookieWithOptions, type Min, type Max, type MinLen, type MaxLen, type StartsWith, type IsEmail, type IsURL } from \"@encore.dev/framework\";\n";

fn analysis(src: &str) -> Analysis {
    run(&[("users/users.ts", &format!("{PRELUDE}{src}"))])
}

fn endpoint(src: &str) -> Endpoint {
    let a = analysis(src);
    assert!(a.diagnostics.is_empty(), "{src}\n{:#?}", a.diagnostics);
    a.api.endpoints[0].clone()
}

fn assert_problem(src: &str, wanted: &str) {
    let errs: Vec<String> = analysis(src)
        .diagnostics
        .into_iter()
        .map(|d| d.message)
        .collect();
    assert!(
        errs.iter().any(|e| e.contains(wanted)),
        "wanted {wanted:?}, got {errs:#?}"
    );
}

#[test]
fn a_response_field_may_be_the_status_code() {
    let ep = endpoint(
        "interface R { id: string; status: HttpStatus }\nexport const make = api({}, async (): Promise<R> => { throw new Error(); });\n",
    );
    let resp = ep.response.unwrap();
    assert_eq!(resp.status.as_deref(), Some("status"));
    let SchemaKind::Struct { fields, .. } = &resp.body.unwrap().kind else {
        panic!()
    };
    assert_eq!(
        fields.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
        ["id"]
    );
    assert_problem(
        "interface P { status: HttpStatus }\nexport const make = api({}, async (p: P): Promise<void> => {});\n",
        "only valid on response fields",
    );
    assert_problem(
        "interface R { a: HttpStatus; b: HttpStatus }\nexport const make = api({}, async (): Promise<R> => { throw new Error(); });\n",
        "both marked as `HttpStatus`",
    );
}

#[test]
fn a_response_field_may_set_a_cookie_with_options() {
    let ep = endpoint(
        "interface R { session: Cookie<CookieWithOptions, \"session\">; theme: Cookie<\"theme\">; name: string }\nexport const login = api({}, async (): Promise<R> => { throw new Error(); });\n",
    );
    let resp = ep.response.clone().unwrap();
    let names: Vec<&str> = resp.cookie.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["session", "theme"]);
    let entry = crate::codegen::descriptor(
        &ep,
        false,
        &Default::default(),
        &crate::codegen::Schemas::new(&[]),
    );
    assert_eq!(entry["response"]["cookies"][0]["name"], "session");
    assert_eq!(entry["response"]["cookies"][0]["field"], "session");
}

#[test]
fn the_body_limit_is_2_mib_unless_given() {
    let limit = |opts: &str| {
        endpoint(&format!(
            "interface P {{ name: string }}\nexport const put = api({opts}, async (p: P): Promise<void> => {{}});\n"
        ))
        .body_limit
    };
    assert_eq!(limit("{}"), Some(2 << 20));
    assert_eq!(limit("{ bodyLimit: 1024 }"), Some(1024));
    assert_eq!(limit("{ bodyLimit: null }"), None);
    let ep = endpoint(
        "interface P { name: string }\nexport const put = api({ bodyLimit: 10 }, async (p: P): Promise<void> => {});\n",
    );
    let entry = crate::codegen::descriptor(
        &ep,
        false,
        &Default::default(),
        &crate::codegen::Schemas::new(&[]),
    );
    assert_eq!(entry["bodyLimit"], 10);

    // A raw endpoint's too, as v1's.
    let raw = |opts: &str| {
        endpoint(&format!(
            "export const hook = api.raw({opts}, async (req, resp) => {{}});\n"
        ))
        .body_limit
    };
    assert_eq!(raw("{}"), Some(2 << 20));
    assert_eq!(raw("{ bodyLimit: 64 }"), Some(64));
    assert_eq!(raw("{ bodyLimit: null }"), None);
}

#[test]
fn a_wildcard_takes_the_rest_of_the_path() {
    let ep = endpoint(
        "interface P { rest: string }\nexport const file = api({ method: \"GET\", path: \"/files/*rest\" }, async (p: P): Promise<void> => {});\n",
    );
    assert_eq!(ep.path.template(), "/files/{*rest}");
    assert_eq!(ep.request[0].path[0].name, "rest");
    let entry = crate::codegen::descriptor(
        &ep,
        false,
        &Default::default(),
        &crate::codegen::Schemas::new(&[]),
    );
    assert_eq!(entry["path"], "/files/{*rest}");
    assert_problem(
        "interface P { rest: number }\nexport const file = api({ method: \"GET\", path: \"/files/*rest\" }, async (p: P): Promise<void> => {});\n",
        "binds wildcard `{*rest}`",
    );
}

#[test]
fn x_encore_headers_are_encores_own() {
    assert_problem(
        "interface P { t: Header<\"X-Encore-Trace\"> }\nexport const put = api({}, async (p: P): Promise<void> => {});\n",
        "reserved by Encore",
    );
    assert_problem(
        "interface R { t: Header<\"x-encore-meta\"> }\nexport const get = api({}, async (): Promise<R> => { throw new Error(); });\n",
        "reserved by Encore",
    );
}

// ---- validation -----------------------------------------------------------------------

/// The member `name` of the request type `P` declared in `src`.
fn request_field(a: &Analysis, name: &str) -> StructField {
    let p = a.api.types.iter().find(|t| t.ty.name == "P").expect("P");
    let SchemaKind::Struct { fields, .. } = &p.schema.kind else {
        panic!("not an object")
    };
    fields.iter().find(|f| f.name == name).expect(name).clone()
}

#[test]
fn validation_markers_group_and_alternate() {
    let a = analysis(
        "type Port = Min<1> & Max<65535>;\ninterface P { n: number & (Min<3> & Max<1000>); contact: string & (IsEmail | IsURL); code: string & (MaxLen<3> | (MinLen<10> & StartsWith<\"x-\">)); port: number & Port; tags: Array<string & MinLen<1>> & MaxLen<5> }\nexport const make = api({ method: \"POST\" }, async (p: P): Promise<void> => {});\n",
    );
    assert!(a.diagnostics.is_empty(), "{:#?}", a.diagnostics);
    let ep = a.api.endpoints[0].clone();
    assert_eq!(
        request_field(&a, "n").schema.rules,
        [Rule::Min("3".into()), Rule::Max("1000".into())]
    );
    assert_eq!(
        request_field(&a, "contact").schema.rules,
        [Rule::AnyOf(vec![vec![Rule::IsEmail], vec![Rule::IsUrl]])]
    );
    assert_eq!(
        request_field(&a, "code").schema.rules,
        [Rule::AnyOf(vec![
            vec![Rule::MaxLen(3)],
            vec![Rule::MinLen(10), Rule::StartsWith("x-".into())],
        ])]
    );
    // An alias of markers is the markers.
    assert_eq!(
        request_field(&a, "port").schema.rules,
        [Rule::Min("1".into()), Rule::Max("65535".into())]
    );
    assert_eq!(request_field(&a, "tags").schema.rules, [Rule::MaxLen(5)]);

    // The decoder's schema: the alternatives under its own keyword.
    let entry = crate::codegen::descriptor(
        &ep,
        false,
        &Default::default(),
        &crate::codegen::Schemas::new(&a.api.types),
    );
    let props = &entry["request"][0]["schema"]["$defs"]["P"]["properties"];
    assert_eq!(
        props["contact"],
        serde_json::json!({
            "type": "string",
            "x-encore-any-of": [[{ "format": "email" }, { "format": "uri" }]],
        })
    );
    assert_eq!(
        props["code"]["x-encore-any-of"],
        serde_json::json!([[{ "maxLength": 3 }, { "minLength": 10, "pattern": "^x-" }]])
    );
}

#[test]
fn a_rule_is_about_a_value_of_its_type() {
    for (field, wanted) in [
        (
            "n: number & MinLen<3>",
            "MinLen constrains a string or an array",
        ),
        ("s: string & Min<3>", "Min constrains a number"),
        ("b: boolean & IsEmail", "IsEmail constrains a string"),
        (
            "s: string[] & (IsURL | MaxLen<2>)",
            "IsURL constrains a string",
        ),
    ] {
        assert_problem(
            &format!(
                "interface P {{ {field} }}\nexport const make = api({{ method: \"POST\" }}, async (p: P): Promise<void> => {{}});\n"
            ),
            wanted,
        );
    }
}

// ---- markers and parameters ---------------------------------------------------------------

#[test]
fn an_alias_of_a_marker_is_the_marker() {
    let ep = endpoint(
        "type RequestId = Header<\"X-Request-Id\">;\ntype Page = Query<number> & Min<1>;\ninterface P { id: RequestId; page: Page; name: string }\nexport const make = api({ method: \"POST\" }, async (p: P): Promise<void> => {});\n",
    );
    let req = &ep.request[0];
    assert_eq!(req.header[0].name, "X-Request-Id");
    assert_eq!(req.query[0].name, "page");
    assert_eq!(req.query[0].schema.rules, [Rule::Min("1".into())]);
    assert!(req.body.is_some());
}

#[test]
fn a_named_parameter_type_is_read_through_its_name() {
    // An alias of a scalar, or an enum, has a text form.
    let ep = endpoint(
        "type Id = string;\nenum Sort { Asc = \"asc\", Desc = \"desc\" }\ntype Tags = string[];\ninterface P { id: Id; sort: Query<Sort>; tags: Query<Tags> }\nexport const list = api({ method: \"GET\", path: \"/u/:id\" }, async (p: P): Promise<void> => {});\n",
    );
    assert_eq!(ep.request[0].query.len(), 2);
    // An interface has none.
    assert_problem(
        "interface Filter { a: string }\ninterface P { filter: Query<Filter> }\nexport const list = api({ method: \"GET\" }, async (p: P): Promise<void> => {});\n",
        "the request field filter is a query parameter, which must be",
    );
    assert_problem(
        "interface Filter { a: string }\ninterface P { filter: Header<Filter> }\nexport const list = api({ method: \"POST\" }, async (p: P): Promise<void> => {});\n",
        "is a header, which must be",
    );
    assert_problem(
        "type Tags = string[];\ninterface P { id: Tags }\nexport const list = api({ method: \"GET\", path: \"/u/:id\" }, async (p: P): Promise<void> => {});\n",
        "is a path parameter, which must be",
    );
}

// ---- index signatures ------------------------------------------------------------------------

#[test]
fn an_index_signature_travels_in_the_body() {
    // A record is a body that is a map.
    let ep = endpoint(
        "export const put = api({ method: \"POST\" }, async (p: Record<string, number>): Promise<{ [key: string]: string }> => { throw new Error(); });\n",
    );
    let float = SchemaKind::Float {
        bits: 64,
        stringified: false,
    };
    assert!(matches!(
        &ep.request[0].body.as_ref().unwrap().kind,
        SchemaKind::Map { value, .. } if value.kind == float
    ));
    assert!(matches!(
        &ep.response.as_ref().unwrap().body.as_ref().unwrap().kind,
        SchemaKind::Map { value, .. } if value.kind == SchemaKind::String(StringFormat::Plain)
    ));
    let entry = crate::codegen::descriptor(
        &ep,
        false,
        &Default::default(),
        &crate::codegen::Schemas::new(&[]),
    );
    assert_eq!(
        entry["request"][0]["schema"],
        serde_json::json!({ "type": "object", "additionalProperties": { "type": "number" } })
    );

    // Beside fields, it is what the body's other members hold.
    let ep = endpoint(
        "interface P { id: string; trace: Header<\"X-Trace\">; [key: string]: string }\nexport const put = api({ method: \"POST\", path: \"/p/:id\" }, async (p: P): Promise<void> => {});\n",
    );
    assert!(matches!(
        &ep.request[0].body.as_ref().unwrap().kind,
        SchemaKind::Map { .. }
    ));
    let ep = endpoint(
        "interface P { id: string; name: string; [key: string]: string }\nexport const put = api({ method: \"POST\", path: \"/p/:id\" }, async (p: P): Promise<void> => {});\n",
    );
    assert!(matches!(
        &ep.request[0].body.as_ref().unwrap().kind,
        SchemaKind::Struct { fields, additional: Some(_) } if fields.len() == 1
    ));

    // A query string has no members of any name.
    assert_problem(
        "export const list = api({ method: \"GET\" }, async (p: Record<string, string>): Promise<void> => {});\n",
        "which only a JSON body can carry",
    );
}
