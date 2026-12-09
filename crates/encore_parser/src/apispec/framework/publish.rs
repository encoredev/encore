//! A service's framework endpoints as `encore gen openapi` publishes them
//! (ADR 0024): for people and the tools they bring, rather than for Encore's
//! generators, as [`super::document`] is.

use std::collections::BTreeMap;

use encore_apimodel::{Endpoint, Param, ServiceApi};
use serde_json::{Map, Value, json};

use super::Schemas;

/// The document of `api`'s endpoints: every endpoint `at` places, at the path
/// template it gives (a gateway's, or the endpoint's own), each method it
/// answers an operation. Beside what a client needs it has an endpoint's
/// summary, the cookies of its request, the headers of its response, and
/// its raw endpoints, as operations of any request and response (marked
/// `x-encore-raw`). A wildcard is a parameter as any other (`{rest}`), marked
/// `x-encore-wildcard`. `None` when `at` places none.
///
/// An operation's id is its endpoint's name, followed by `.<method>` when the
/// endpoint answers more than one. Its errors and its service are the merged
/// document's to add, which knows the service.
pub fn published(api: &ServiceApi, at: impl Fn(&Endpoint) -> Option<String>) -> Option<Value> {
    let mut cx = Schemas::new(&api.types);
    let mut paths: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    for ep in &api.endpoints {
        let Some(template) = at(ep) else {
            continue;
        };
        let methods: Vec<String> = ep
            .methods
            .iter()
            .map(|m| m.to_ascii_lowercase())
            .filter(|m| crate::apispec::openapi::METHODS.contains(&m.as_str()))
            .collect();
        for method in &methods {
            let mut op = operation(ep, method, &mut cx);
            if methods.len() > 1 {
                op["operationId"] = json!(format!("{}.{method}", ep.name));
            }
            paths
                .entry(unwildcard(&template))
                .or_default()
                .insert(method.clone(), op);
        }
    }
    if paths.is_empty() {
        return None;
    }
    Some(json!({
        "openapi": "3.1.0",
        "paths": paths,
        "components": { "schemas": cx.finish() },
    }))
}

/// `template` with its wildcard (`{*rest}`) a parameter (`{rest}`): OpenAPI
/// has no other kind.
fn unwildcard(template: &str) -> String {
    template.replace("{*", "{")
}

/// The operation of `ep` for `method` (lowercase).
fn operation(ep: &Endpoint, method: &str, cx: &mut Schemas<'_>) -> Value {
    let mut op = json!({ "operationId": ep.name });
    if let Some(doc) = &ep.doc {
        if let Some(summary) = summary(doc) {
            op["summary"] = json!(summary);
        }
        op["description"] = json!(doc);
    }
    if ep.raw {
        // Its handler reads the request and writes the response itself: of
        // either, only the path's parameters are known.
        let params: Vec<Value> = ep
            .path
            .params()
            .map(|name| path_param(ep, name, json!({ "type": "string" }), None))
            .collect();
        if !params.is_empty() {
            op["parameters"] = Value::Array(params);
        }
        op["responses"] = json!({
            "default": { "description": "The endpoint's handler writes its own response." },
        });
        op["x-encore-raw"] = json!(true);
        return op;
    }
    let upper = method.to_ascii_uppercase();
    if let Some(req) = ep.request.iter().find(|r| r.methods.contains(&upper)) {
        let mut params = Vec::new();
        for p in &req.path {
            let schema = cx.render(&p.schema);
            params.push(path_param(ep, &p.name, schema, p.doc.as_deref()));
        }
        let rest: [(&str, &[Param]); 3] = [
            ("query", &req.query),
            ("header", &req.header),
            ("cookie", &req.cookie),
        ];
        for (location, list) in rest {
            for p in list {
                params.push(param(p, location, cx));
            }
        }
        if !params.is_empty() {
            op["parameters"] = Value::Array(params);
        }
        if let Some(body) = &req.body {
            op["requestBody"] = json!({
                "required": true,
                "content": { "application/json": { "schema": cx.render(body) } },
            });
        }
    }
    let mut answer = json!({ "description": "Success response" });
    if let Some(res) = &ep.response {
        if !res.header.is_empty() {
            let mut headers = Map::new();
            for h in &res.header {
                let mut header = json!({ "schema": cx.render(&h.schema) });
                if let Some(doc) = &h.doc {
                    header["description"] = json!(doc);
                }
                if !h.optional {
                    header["required"] = json!(true);
                }
                headers.insert(h.name.clone(), header);
            }
            answer["headers"] = Value::Object(headers);
        }
        if let Some(body) = &res.body {
            answer["content"] = json!({ "application/json": { "schema": cx.render(body) } });
        }
    }
    // A response whose status code is a field's value may answer with any
    // success code, not only 200.
    let code = match ep.response.as_ref().is_some_and(|res| res.status.is_some()) {
        true => "2XX",
        false => "200",
    };
    op["responses"] = json!({ code: answer });
    if let Some(stream) = &ep.stream {
        let mut messages = Map::new();
        for (way, schema) in [
            ("incoming", &stream.incoming),
            ("outgoing", &stream.outgoing),
        ] {
            if let Some(schema) = schema {
                messages.insert(way.into(), cx.render(schema));
            }
        }
        op["x-encore-stream"] = Value::Object(messages);
    }
    op
}

/// The path parameter `name` of `ep`, of `schema`.
fn path_param(ep: &Endpoint, name: &str, schema: Value, doc: Option<&str>) -> Value {
    let mut param = json!({ "name": name, "in": "path", "required": true, "schema": schema });
    if let Some(doc) = doc {
        param["description"] = json!(doc);
    }
    if ep.path.is_wildcard(name) {
        param["x-encore-wildcard"] = json!(true);
    }
    param
}

/// The parameter `p`, in `location` (`query`, `header` or `cookie`).
fn param(p: &Param, location: &str, cx: &mut Schemas<'_>) -> Value {
    let mut param = json!({
        "name": p.name,
        "in": location,
        "required": !p.optional,
        "schema": cx.render(&p.schema),
    });
    if let Some(doc) = &p.doc {
        param["description"] = json!(doc);
    }
    param
}

/// An endpoint's summary: its doc's first sentence, when the doc says more
/// than that.
fn summary(doc: &str) -> Option<String> {
    let paragraph = doc.trim().split("\n\n").next()?;
    let words = paragraph.split_whitespace().collect::<Vec<_>>().join(" ");
    let first = match words.find(". ") {
        Some(end) => &words[..=end],
        None => &words,
    };
    let whole = doc.split_whitespace().collect::<Vec<_>>().join(" ");
    (!first.is_empty() && first != whole).then(|| first.to_string())
}

#[cfg(test)]
mod tests {
    use encore_apimodel::{
        DEFAULT_BODY_LIMIT, Expose, Handler, Path, Program, RequestEncoding, ResponseEncoding,
        Schema, SchemaKind, Segment, Stream, StringFormat,
    };

    use super::*;

    fn string() -> Schema {
        Schema::new(SchemaKind::String(StringFormat::Plain))
    }

    fn p(name: &str, optional: bool) -> Param {
        Param {
            name: name.into(),
            field: name.into(),
            schema: string(),
            optional,
            doc: None,
        }
    }

    fn endpoint(name: &str, path: &str, methods: &[&str]) -> Endpoint {
        Endpoint {
            name: name.into(),
            handler: Handler::TypeScript {
                module: "users.ts".into(),
                export: name.into(),
            },
            doc: None,
            raw: false,
            sensitive: false,
            expose: Expose::None,
            tags: BTreeMap::new(),
            path: encore_apimodel::path::parse(path).unwrap_or(Path {
                segments: vec![Segment::Literal("bad".into())],
            }),
            methods: methods.iter().map(|m| m.to_string()).collect(),
            request: Vec::new(),
            response: Some(ResponseEncoding::empty()),
            body_limit: Some(DEFAULT_BODY_LIMIT),
            stream: None,
        }
    }

    fn own_paths(eps: Vec<Endpoint>) -> Value {
        let api = ServiceApi {
            endpoints: eps,
            types: Vec::new(),
            program: Program::None,
        };
        published(&api, |ep| Some(ep.path.template())).expect("a document")
    }

    #[test]
    fn a_response_that_sets_its_status_is_any_success() {
        let mut ep = endpoint("Create", "/users", &["POST"]);
        let doc = own_paths(vec![ep.clone()]);
        assert!(doc["paths"]["/users"]["post"]["responses"]["200"].is_object());

        ep.response.as_mut().unwrap().status = Some("status".into());
        let doc = own_paths(vec![ep]);
        let responses = &doc["paths"]["/users"]["post"]["responses"];
        assert!(responses["2XX"].is_object(), "{responses}");
        assert!(responses.get("200").is_none());
    }

    #[test]
    fn an_operation_has_what_a_client_leaves_out() {
        let mut ep = endpoint("Get", "/users/{id}", &["GET"]);
        ep.doc = Some("Get returns a user. It is cached.".into());
        ep.tags = [("access".into(), "admin".into())].into();
        ep.request = vec![RequestEncoding {
            methods: vec!["GET".into()],
            path: vec![p("id", false)],
            header: vec![p("X-Locale", true)],
            query: vec![p("fields", true)],
            cookie: vec![p("session", false)],
            body: None,
        }];
        let res = ep.response.as_mut().unwrap();
        res.header = vec![p("X-Request-Id", false)];
        res.body = Some(string());
        let d = own_paths(vec![ep]);
        let op = &d["paths"]["/users/{id}"]["get"];
        assert_eq!(op["operationId"], "Get");
        assert_eq!(op["summary"], "Get returns a user.");
        assert_eq!(op["description"], "Get returns a user. It is cached.");
        // Encore key/value policy tags are never emitted as OpenAPI operation tags.
        assert!(op.get("tags").is_none());
        let params: Vec<(&str, &str, bool)> = op["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| {
                (
                    p["name"].as_str().unwrap(),
                    p["in"].as_str().unwrap(),
                    p["required"].as_bool().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            params,
            [
                ("id", "path", true),
                ("fields", "query", false),
                ("X-Locale", "header", false),
                ("session", "cookie", true),
            ]
        );
        let ok = &op["responses"]["200"];
        assert_eq!(
            ok["headers"]["X-Request-Id"],
            json!({ "schema": { "type": "string" }, "required": true })
        );
        assert_eq!(
            ok["content"]["application/json"]["schema"],
            json!({ "type": "string" })
        );
    }

    #[test]
    fn each_method_is_an_operation() {
        let mut ep = endpoint("Update", "/users/{id}", &["PATCH", "PUT"]);
        ep.request = vec![RequestEncoding {
            methods: vec!["PATCH".into(), "PUT".into()],
            path: vec![p("id", false)],
            header: Vec::new(),
            query: Vec::new(),
            cookie: Vec::new(),
            body: Some(string()),
        }];
        let d = own_paths(vec![ep, endpoint("One", "/one", &["DELETE"])]);
        let item = &d["paths"]["/users/{id}"];
        assert_eq!(item["patch"]["operationId"], "Update.patch");
        assert_eq!(item["put"]["operationId"], "Update.put");
        assert_eq!(item["put"]["requestBody"]["required"], true);
        assert_eq!(d["paths"]["/one"]["delete"]["operationId"], "One");
    }

    #[test]
    fn a_raw_endpoint_has_its_path_parameters() {
        let mut ep = endpoint("Hook", "/hooks/{name}/{*rest}", &["POST"]);
        ep.raw = true;
        ep.response = None;
        let d = own_paths(vec![ep]);
        let op = &d["paths"]["/hooks/{name}/{rest}"]["post"];
        assert_eq!(op["x-encore-raw"], true);
        assert_eq!(op["parameters"][0]["name"], "name");
        assert_eq!(op["parameters"][1]["name"], "rest");
        assert_eq!(op["parameters"][1]["x-encore-wildcard"], true);
        assert!(op["responses"]["default"].is_object());
    }

    #[test]
    fn a_stream_keeps_its_messages() {
        let mut ep = endpoint("Chat", "/chat", &["GET"]);
        ep.stream = Some(Stream {
            incoming: Some(string()),
            outgoing: Some(string()),
        });
        let d = own_paths(vec![ep]);
        assert_eq!(
            d["paths"]["/chat"]["get"]["x-encore-stream"],
            json!({ "incoming": { "type": "string" }, "outgoing": { "type": "string" } })
        );
    }

    #[test]
    fn only_what_at_places_is_published() {
        let api = ServiceApi {
            endpoints: vec![
                endpoint("Public", "/public", &["GET"]),
                endpoint("Private", "/private", &["GET"]),
            ],
            types: Vec::new(),
            program: Program::None,
        };
        let d = published(&api, |ep| {
            (ep.name == "Public").then(|| "/v1/public".to_string())
        })
        .unwrap();
        let paths: Vec<&String> = d["paths"].as_object().unwrap().keys().collect();
        assert_eq!(paths, ["/v1/public"]);
        assert_eq!(published(&api, |_| None), None);
    }

    #[test]
    fn a_summary_is_the_first_sentence_of_more() {
        assert_eq!(summary("Get gets."), None);
        assert_eq!(
            summary("Get gets a\nuser. Then more."),
            Some("Get gets a user.".into())
        );
        assert_eq!(summary("Get gets.\n\nMore here."), Some("Get gets.".into()));
    }
}
