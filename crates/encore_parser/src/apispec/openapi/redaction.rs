//! An OpenAPI operation's Scrub Paths: where the Schema, Parameter, and
//! Header objects it uses are marked `x-encore: {sensitive: true}`.
//!
//! Bodies count in JSON media types (`application/json`, `*+json`), by path,
//! and in forms (`application/x-www-form-urlencoded`), by the top-level
//! fields holding a Sensitive Value anywhere, each redacted whole; the
//! request body is the union over its media types, the response body the
//! union over every response and its media types. `allOf`, `oneOf`,
//! and `anyOf` contribute every branch, and an array's items a step into
//! each element.
//!
//! A `$ref` back into a schema already on the path cannot be unrolled into
//! finitely many paths. When the schema it re-enters holds a Sensitive Value
//! anywhere, the path ends there, redacting the re-entering value whole:
//! over-redaction, never a leak. Otherwise it contributes nothing.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use encore_api_annotations::openapi::sensitive_value;
use serde_json::{Map, Value};

use crate::ir::{Diagnostic, JsonFieldPath, JsonStep, OpenApiRedaction};

use super::super::{file_error, sensitive_mark_error};

/// The edge from a schema to a subschema, as a Scrub Path sees it.
enum Edge<'a> {
    /// An object property.
    Field(&'a str),
    /// Array items: each element.
    Items,
    /// Composition branches: the same location.
    Same,
    /// The value under any key.
    MapValue,
    /// The member names (`propertyNames`).
    MapKey,
}

/// Derives Scrub Paths across one document, reporting each malformed mark
/// once however many operations reach it.
pub(super) struct Walker<'a> {
    doc: &'a Value,
    file_id: u32,
    pub(super) diags: Vec<Diagnostic>,
    /// The JSON pointers already diagnosed.
    reported: HashSet<String>,
    /// Referenced schemas already walked without finding a Sensitive Value.
    /// Only an empty result is reusable regardless of where a cycle closes.
    unmarked: HashSet<&'a str>,
}

impl<'a> Walker<'a> {
    pub(super) fn new(doc: &'a Value, file_id: u32) -> Self {
        Walker {
            doc,
            file_id,
            diags: Vec::new(),
            reported: HashSet::new(),
            unmarked: HashSet::new(),
        }
    }

    /// The Redaction of the operation `op` (at JSON pointer `op_ptr`) of the
    /// path item `item` (at `item_ptr`).
    pub(super) fn operation(
        &mut self,
        item: &'a Map<String, Value>,
        item_ptr: &str,
        op: &'a Map<String, Value>,
        op_ptr: &str,
    ) -> OpenApiRedaction {
        let mut redaction = OpenApiRedaction::default();

        // Parameters: the operation's override the path item's by name and
        // location.
        let mut params: BTreeMap<(String, String), (&Value, String)> = BTreeMap::new();
        for (level, ptr) in [(item, item_ptr), (op, op_ptr)] {
            let Some(list) = level.get("parameters").and_then(Value::as_array) else {
                continue;
            };
            for (i, param) in list.iter().enumerate() {
                let (param, ptr) = self.resolve(param, format!("{ptr}/parameters/{i}"));
                let Some(obj) = param.as_object() else {
                    continue;
                };
                let (Some(name), Some(location)) = (
                    obj.get("name").and_then(Value::as_str),
                    obj.get("in").and_then(Value::as_str),
                ) else {
                    continue;
                };
                params.insert((location.to_string(), name.to_string()), (param, ptr));
            }
        }
        for ((location, name), (param, ptr)) in params {
            if !self.carrier(param, &ptr) {
                continue;
            }
            match location.as_str() {
                "header" => redaction.request_headers.push(name.to_ascii_lowercase()),
                "query" => redaction.query.push(name),
                "path" => redaction.path_params.push(name),
                "cookie" => redaction.cookies.push(name),
                _ => {}
            }
        }

        if let Some(body) = op.get("requestBody") {
            let (body, ptr) = self.resolve(body, format!("{op_ptr}/requestBody"));
            let content = self.content(body, &ptr);
            redaction.request_body = content.json;
            redaction.request_json = content.takes_json;
            redaction.request_form = content.form;
            redaction.request_form_whole = content.whole_form;
            redaction.omit_request_body = content.omit;
        }

        if let Some(responses) = op.get("responses").and_then(Value::as_object) {
            for (status, response) in responses {
                if status.starts_with("x-") {
                    continue;
                }
                let (response, ptr) =
                    self.resolve(response, format!("{op_ptr}/responses/{}", escape(status)));
                let content = self.content(response, &ptr);
                redaction.response_body.extend(content.json);
                redaction.response_json |= content.takes_json;
                redaction.response_form_whole |= content.whole_form;
                redaction.omit_response_body |= content.omit;
                if let Some(fields) = content.form {
                    redaction
                        .response_form
                        .get_or_insert_with(Vec::new)
                        .extend(fields);
                }
                let Some(headers) = response.get("headers").and_then(Value::as_object) else {
                    continue;
                };
                for (name, header) in headers {
                    let (header, ptr) =
                        self.resolve(header, format!("{ptr}/headers/{}", escape(name)));
                    if self.carrier(header, &ptr) {
                        redaction.response_headers.push(name.to_ascii_lowercase());
                    }
                }
            }
        }

        JsonFieldPath::normalize(&mut redaction.request_body);
        JsonFieldPath::normalize(&mut redaction.response_body);
        for names in [
            &mut redaction.request_headers,
            &mut redaction.response_headers,
            &mut redaction.query,
            &mut redaction.path_params,
            &mut redaction.cookies,
        ]
        .into_iter()
        .chain(redaction.request_form.as_mut())
        .chain(redaction.response_form.as_mut())
        {
            names.sort();
            names.dedup();
        }
        redaction
    }

    /// Checks the marks of every reusable component, so one no operation
    /// uses is still diagnosed.
    pub(super) fn components(&mut self) {
        let doc = self.doc;
        let Some(components) = doc.get("components").and_then(Value::as_object) else {
            return;
        };
        if let Some(schemas) = components.get("schemas").and_then(Value::as_object) {
            for (name, schema) in schemas {
                let target = format!("/components/schemas/{}", escape(name));
                if self.unmarked.contains(target.as_str()) {
                    continue;
                }
                let mut stack = vec![target.clone()];
                self.schema(schema, &format!("#{target}"), &mut stack);
            }
        }
        for kind in ["parameters", "headers"] {
            if let Some(items) = components.get(kind).and_then(Value::as_object) {
                for (name, item) in items {
                    self.carrier(item, &format!("#/components/{kind}/{}", escape(name)));
                }
            }
        }
    }

    /// Whether a Parameter or Header object carries a Sensitive Value: it is
    /// marked, or its schema holds one anywhere. A value cannot be redacted
    /// in part, so a parameter holding one is redacted whole.
    fn carrier(&mut self, obj: &'a Value, ptr: &str) -> bool {
        let Some(map) = obj.as_object() else {
            return false;
        };
        let mut sensitive = self.marked(map, ptr);
        if let Some(schema) = map.get("schema") {
            sensitive |= !self
                .schema(schema, &format!("{ptr}/schema"), &mut Vec::new())
                .is_empty();
        }
        if let Some(content) = map.get("content").and_then(Value::as_object) {
            for (media, media_obj) in content {
                if let Some(schema) = media_obj.get("schema") {
                    let ptr = format!("{ptr}/content/{}/schema", escape(media));
                    sensitive |= !self.schema(schema, &ptr, &mut Vec::new()).is_empty();
                }
            }
        }
        sensitive
    }

    /// Where a Request Body or Response object's content holds Sensitive
    /// Values, by media type.
    fn content(&mut self, obj: &'a Value, ptr: &str) -> Content {
        let mut out = Content::default();
        let Some(content) = obj.get("content").and_then(Value::as_object) else {
            return out;
        };
        for (media, media_obj) in content {
            let ptr = format!("{ptr}/content/{}", escape(media));
            if media
                .split('/')
                .next()
                .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("multipart"))
            {
                for (part, encoding) in media_obj
                    .get("encoding")
                    .and_then(Value::as_object)
                    .into_iter()
                    .flatten()
                {
                    for (name, header) in encoding
                        .get("headers")
                        .and_then(Value::as_object)
                        .into_iter()
                        .flatten()
                    {
                        let ptr =
                            format!("{ptr}/encoding/{}/headers/{}", escape(part), escape(name));
                        let (header, ptr) = self.resolve(header, ptr);
                        out.omit |= self.carrier(header, &ptr);
                    }
                }
            }
            let schema = media_obj.get("schema");
            let ptr = format!("{ptr}/schema");
            if is_json(media) {
                out.takes_json = true;
                if let Some(schema) = schema {
                    out.json.extend(
                        self.schema(schema, &ptr, &mut Vec::new())
                            .into_iter()
                            .map(|steps| JsonFieldPath { steps }),
                    );
                }
            } else if is_form(media) {
                let fields = out.form.get_or_insert_with(Vec::new);
                if let Some(schema) = schema {
                    let paths = self.schema(schema, &ptr, &mut Vec::new());
                    for path in paths {
                        match path.first() {
                            Some(JsonStep::Key(name)) => fields.push(name.clone()),
                            _ => out.whole_form = true,
                        }
                    }
                }
            } else if let Some(schema) = schema {
                out.omit |= !self.schema(schema, &ptr, &mut Vec::new()).is_empty();
            }
        }
        out
    }

    /// The paths to the Sensitive Values in `schema` (at `ptr`), relative to
    /// it. `stack` holds the `$ref` targets on the path to it.
    fn schema(
        &mut self,
        schema: &'a Value,
        ptr: &str,
        stack: &mut Vec<String>,
    ) -> Vec<Vec<JsonStep>> {
        let Some(obj) = schema.as_object() else {
            return Vec::new();
        };
        if self.marked(obj, ptr) {
            return vec![Vec::new()];
        }
        let mut paths = Vec::new();
        // A `$ref`'s siblings apply too, as OpenAPI 3.1 reads them.
        if let Some(target) = internal_ref(obj)
            && !self.unmarked.contains(target)
        {
            if stack.iter().any(|t| t == target) {
                if self.reaches(target) {
                    paths.push(Vec::new());
                }
            } else if let Some(resolved) = self.doc.pointer(target) {
                stack.push(target.to_string());
                paths = self.schema(resolved, &format!("#{target}"), stack);
                stack.pop();
                if paths.is_empty() {
                    self.unmarked.insert(target);
                }
            }
        }
        for (edge, child, child_ptr) in children(obj, ptr) {
            let sub = self.schema(child, &child_ptr, stack);
            match edge {
                Edge::Field(key) => paths.extend(sub.into_iter().map(|p| {
                    let mut path = vec![JsonStep::Key(key.to_string())];
                    path.extend(p);
                    path
                })),
                Edge::Same => paths.extend(sub),
                Edge::Items => paths.extend(sub.into_iter().map(|p| {
                    let mut path = vec![JsonStep::AnyIndex];
                    path.extend(p);
                    path
                })),
                Edge::MapValue => paths.extend(sub.into_iter().map(|p| {
                    let mut path = vec![JsonStep::AnyKey];
                    path.extend(p);
                    path
                })),
                Edge::MapKey => {
                    if !sub.is_empty() {
                        paths.push(vec![JsonStep::MapKey]);
                    }
                }
            }
        }
        paths
    }

    /// Whether the schema at the JSON pointer `target` holds a Sensitive
    /// Value anywhere, through any `$ref`.
    fn reaches(&self, target: &str) -> bool {
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        let mut pending: Vec<&Value> = Vec::new();
        if let Some(schema) = self.doc.pointer(target) {
            seen.insert(target);
            pending.push(schema);
        }
        while let Some(schema) = pending.pop() {
            let Some(obj) = schema.as_object() else {
                continue;
            };
            // A malformed mark reads as unmarked; the walk reports it.
            if sensitive_value(obj).unwrap_or(false) {
                return true;
            }
            if let Some(target) = internal_ref(obj)
                && seen.insert(target)
            {
                pending.extend(self.doc.pointer(target));
            }
            pending.extend(children(obj, "").into_iter().map(|(_, child, _)| child));
        }
        false
    }

    /// `obj`'s value mark, a malformed one diagnosed once and read as
    /// unmarked.
    fn marked(&mut self, obj: &Map<String, Value>, ptr: &str) -> bool {
        sensitive_value(obj).unwrap_or_else(|e| {
            if self.reported.insert(ptr.to_string()) {
                self.diags
                    .push(sensitive_mark_error(self.file_id, format!("{ptr}: {e}")));
            }
            false
        })
    }

    /// Follows internal component references, diagnosing cycles.
    fn resolve(&mut self, mut value: &'a Value, mut ptr: String) -> (&'a Value, String) {
        let mut seen = HashSet::new();
        while let Some(target) = value.as_object().and_then(internal_ref) {
            if !seen.insert(target) {
                if self.reported.insert(ptr.clone()) {
                    self.diags.push(file_error(
                        self.file_id,
                        format!("{ptr}: cyclic component reference to #{target}"),
                    ));
                }
                break;
            }
            let Some(resolved) = self.doc.pointer(target) else {
                break;
            };
            value = resolved;
            ptr = format!("#{target}");
        }
        (value, ptr)
    }
}

/// The JSON pointer an internal `$ref` names, without its leading `#`.
fn internal_ref(obj: &Map<String, Value>) -> Option<&str> {
    obj.get("$ref")?.as_str()?.strip_prefix('#')
}

/// The subschemas of `obj` (at `ptr`) a value can sit in.
fn children<'a>(obj: &'a Map<String, Value>, ptr: &str) -> Vec<(Edge<'a>, &'a Value, String)> {
    let mut out = Vec::new();
    if let Some(props) = obj.get("properties").and_then(Value::as_object) {
        for (key, schema) in props {
            out.push((
                Edge::Field(key),
                schema,
                format!("{ptr}/properties/{}", escape(key)),
            ));
        }
    }
    match obj.get("items") {
        Some(Value::Array(items)) => {
            for (i, schema) in items.iter().enumerate() {
                out.push((Edge::Items, schema, format!("{ptr}/items/{i}")));
            }
        }
        Some(schema) => out.push((Edge::Items, schema, format!("{ptr}/items"))),
        None => {}
    }
    if let Some(list) = obj.get("prefixItems").and_then(Value::as_array) {
        for (i, schema) in list.iter().enumerate() {
            out.push((Edge::Items, schema, format!("{ptr}/prefixItems/{i}")));
        }
    }
    for key in ["allOf", "oneOf", "anyOf"] {
        if let Some(list) = obj.get(key).and_then(Value::as_array) {
            for (i, schema) in list.iter().enumerate() {
                out.push((Edge::Same, schema, format!("{ptr}/{key}/{i}")));
            }
        }
    }
    for key in ["if", "then", "else", "not"] {
        if let Some(schema) = obj.get(key) {
            out.push((Edge::Same, schema, format!("{ptr}/{key}")));
        }
    }
    for key in ["dependentSchemas", "dependencies"] {
        if let Some(schemas) = obj.get(key).and_then(Value::as_object) {
            for (name, schema) in schemas {
                if schema.is_object() {
                    out.push((Edge::Same, schema, format!("{ptr}/{key}/{}", escape(name))));
                }
            }
        }
    }
    for key in ["contains", "unevaluatedItems"] {
        if let Some(schema) = obj.get(key) {
            out.push((Edge::Items, schema, format!("{ptr}/{key}")));
        }
    }
    for key in ["additionalProperties", "unevaluatedProperties"] {
        if let Some(schema) = obj.get(key) {
            out.push((Edge::MapValue, schema, format!("{ptr}/{key}")));
        }
    }
    if let Some(patterns) = obj.get("patternProperties").and_then(Value::as_object) {
        for (pattern, schema) in patterns {
            out.push((
                Edge::MapValue,
                schema,
                format!("{ptr}/patternProperties/{}", escape(pattern)),
            ));
        }
    }
    if let Some(schema) = obj.get("propertyNames") {
        out.push((Edge::MapKey, schema, format!("{ptr}/propertyNames")));
    }
    out
}

/// Whether `media` is a form: `application/x-www-form-urlencoded`,
/// parameters ignored.
fn is_form(media: &str) -> bool {
    let essence = media.split(';').next().unwrap_or_default().trim();
    essence.eq_ignore_ascii_case("application/x-www-form-urlencoded")
}

/// Where a Request Body or Response object's content holds Sensitive Values.
#[derive(Default)]
struct Content {
    /// Paths into its JSON media types, and whether it has any.
    json: Vec<JsonFieldPath>,
    takes_json: bool,
    /// The form fields holding one, if it takes a form.
    form: Option<Vec<String>>,
    /// A root or wildcard path makes the entire form sensitive.
    whole_form: bool,
    /// Sensitive content whose body rules cannot be derived.
    omit: bool,
}

/// Whether `media` is a JSON media type: `application/json`, or any
/// `+json` structured syntax suffix, parameters ignored.
fn is_json(media: &str) -> bool {
    let essence = media
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    essence == "application/json" || (essence.contains('/') && essence.ends_with("+json"))
}

/// `key` escaped as a JSON pointer token.
pub(super) fn escape(key: &str) -> String {
    key.replace('~', "~0").replace('/', "~1")
}
