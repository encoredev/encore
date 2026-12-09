//! The Request Context fields the app declares (parser ADR 0009), from the
//! runtime config's `Deployment.reqctx_fields`: how each travels, whichever
//! process declares it, so a field a process only binds by name travels as
//! declared.
//!
//! Pub/Sub is handled here: a message is published with the fields declared
//! with `pubsub` and no others, and a delivered message's handler sees only
//! those. The SDKs hand the core every field their context holds, and take
//! every field a delivered message carries.
//!
//! [`Values`] are a context's fields in their wire form, as the Rust SDK
//! keeps them in an [`opentelemetry::Context`]: each field's name, and its
//! value as it travels, base64url (without padding) of its JSON. The other
//! SDKs keep the same form in their own contexts. Reading a field decodes
//! it; moving fields between a request, its context and its calls costs
//! nothing.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use opentelemetry::{Context, KeyValue};

use encore_telemetry::propagation::CONTEXT_ATTRIBUTE_PREFIX;
pub use encore_telemetry::propagation::{
    CONTEXT_ATTRIBUTE_PREFIX as ATTRIBUTE_PREFIX, CONTEXT_HEADER_PREFIX as HEADER_PREFIX,
};

use crate::encore::runtime::v1 as runtimepb;

/// The span attribute a field declared with `trace` is, before its name.
pub const SPAN_ATTRIBUTE_PREFIX: &str = "encore.ctx.";

/// The most bytes one field's encoded value may have.
pub const MAX_VALUE_SIZE: usize = 4096;

/// The most bytes all of a context's fields' encoded values may have
/// together.
pub const MAX_SIZE: usize = 8192;

/// The most bytes a field's encoded value may have on a Pub/Sub message:
/// 1 KiB, GCP Pub/Sub's limit on an attribute's value. The SDKs check it
/// where a field declared with `pubsub` is set.
pub const MAX_MESSAGE_VALUE_SIZE: usize = 1024;

/// Whether `name` can be a field's: what the parser lets a declaration have,
/// kebab-case, 1 to 63 lowercase letters, digits and hyphens, starting with
/// a letter and ending with a letter or digit. The parser checks the
/// declarations; this only keeps what a request or message carries to names
/// a field could have.
pub fn valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    let (Some(first), Some(last)) = (bytes.first(), bytes.last()) else {
        return false;
    };
    bytes.len() <= 63
        && first.is_ascii_lowercase()
        && (last.is_ascii_lowercase() || last.is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// The span attribute of the Request Context field `encore-test` whose wire
/// form is `value`: `encore.test.id`, the test's id as it is, where another
/// field's is `encore.ctx.<name>` with its JSON. One name and one form,
/// whichever SDK's process records the span, is what a test's spans are
/// found by. `None` for a value that is no JSON string.
pub fn test_id_attribute(value: &str) -> Option<KeyValue> {
    let id: String = serde_json::from_slice(&decode(value).ok()?).ok()?;
    Some(KeyValue::new(
        encore_telemetry::semconv::attr::ENCORE_TEST_ID,
        id,
    ))
}

/// A JSON value's wire form.
pub fn encode(json: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(json)
}

/// The JSON a field's wire form holds. Says where it is wrong, never what it
/// holds: a field may hold who a request is made for.
pub fn decode(value: &str) -> Result<Vec<u8>, DecodeError> {
    URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|_| DecodeError::NotBase64)
}

/// A field's value that does not decode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    NotBase64,
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::NotBase64 => f.write_str("it is not base64url without padding"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// A value too big to set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SizeError {
    /// The value encodes to more than [`MAX_VALUE_SIZE`].
    Value(usize),
    /// The value of a field carried on Pub/Sub messages encodes to more than
    /// [`MAX_MESSAGE_VALUE_SIZE`].
    MessageValue(usize),
    /// The fields would encode to more than [`MAX_SIZE`].
    Total(usize),
}

impl std::fmt::Display for SizeError {
    /// What the value does, after "the value": the SDKs say which field.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SizeError::Value(n) => write!(
                f,
                "encodes to {n} bytes, more than the {MAX_VALUE_SIZE} a field may"
            ),
            SizeError::MessageValue(n) => write!(
                f,
                "encodes to {n} bytes, more than the {MAX_MESSAGE_VALUE_SIZE} a field carried \
                 on Pub/Sub messages may"
            ),
            SizeError::Total(n) => write!(
                f,
                "makes the request's fields encode to {n} bytes, more than the {MAX_SIZE} they \
                 may"
            ),
        }
    }
}

impl std::error::Error for SizeError {}

/// A context's fields, by name, in their wire form. Cheap to clone; a
/// change makes a copy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Values(Arc<BTreeMap<String, String>>);

impl Values {
    /// The fields of `cx`.
    pub fn of(cx: &Context) -> Values {
        cx.get::<Values>().cloned().unwrap_or_default()
    }

    /// The fields of the current context.
    pub fn current() -> Values {
        Context::map_current(Values::of)
    }

    /// Exactly `fields`, as they are: names and sizes unchecked, as when
    /// they come from a trusted hop.
    pub fn from_map(fields: BTreeMap<String, String>) -> Values {
        Values(Arc::new(fields))
    }

    /// A copy of `cx` holding these fields, in place of its own.
    pub fn in_context(self, cx: &Context) -> Context {
        cx.with_value(self)
    }

    /// A copy of `cx` with each of these fields set, over the value it had
    /// for it: a field `cx` has and these do not is kept. The limits on
    /// size are checked where a field is set ([`with`](Values::with)), not
    /// here: fields read off the wire are taken as they are.
    pub fn over(self, cx: &Context) -> Context {
        if self.is_empty() {
            return cx.clone();
        }
        match cx.get::<Values>() {
            Some(had) if !had.is_empty() => {
                let mut fields = (*had.0).clone();
                fields.extend(self.0.iter().map(|(k, v)| (k.clone(), v.clone())));
                Values(Arc::new(fields)).in_context(cx)
            }
            _ => self.in_context(cx),
        }
    }

    /// The value of the field `name`, in its wire form.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// The fields, by name.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// How many bytes the fields' values encode to together.
    pub fn size(&self) -> usize {
        self.0.values().map(String::len).sum()
    }

    /// These fields with `name` set to `value`, an encoded value, if it fits
    /// the limits: those of a field carried on Pub/Sub messages when
    /// `config` says it is.
    pub fn with(
        &self,
        name: &str,
        value: String,
        config: FieldConfig,
    ) -> Result<Values, SizeError> {
        if value.len() > MAX_VALUE_SIZE {
            return Err(SizeError::Value(value.len()));
        }
        if config.pubsub && value.len() > MAX_MESSAGE_VALUE_SIZE {
            return Err(SizeError::MessageValue(value.len()));
        }
        let mut fields = (*self.0).clone();
        fields.insert(name.to_string(), value);
        let size = fields.values().map(String::len).sum();
        if size > MAX_SIZE {
            return Err(SizeError::Total(size));
        }
        Ok(Values(Arc::new(fields)))
    }

    /// These fields without `name`.
    pub fn without(&self, name: &str) -> Values {
        if !self.0.contains_key(name) {
            return self.clone();
        }
        let mut fields = (*self.0).clone();
        fields.remove(name);
        Values(Arc::new(fields))
    }

    /// The fields a request's headers carry: the first value of each header
    /// named for a valid field.
    pub fn from_headers(headers: &http::HeaderMap) -> Values {
        let mut fields = BTreeMap::new();
        for (name, value) in headers {
            // Header names are lowercase in `http`.
            let Some(field) = name.as_str().strip_prefix(HEADER_PREFIX) else {
                continue;
            };
            if !valid_name(field) || fields.contains_key(field) {
                continue;
            }
            if let Ok(value) = value.to_str() {
                fields.insert(field.to_string(), value.to_string());
            }
        }
        Values(Arc::new(fields))
    }

    /// Sets the fields on a request's headers, in place of any it has.
    pub fn to_headers(&self, headers: &mut http::HeaderMap) {
        let stale: Vec<_> = headers
            .keys()
            .filter(|k| k.as_str().starts_with(HEADER_PREFIX))
            .cloned()
            .collect();
        for key in stale {
            headers.remove(key);
        }
        for (name, value) in self.iter() {
            let (Ok(key), Ok(value)) = (
                http::HeaderName::try_from(format!("{HEADER_PREFIX}{name}")),
                http::HeaderValue::from_str(value),
            ) else {
                continue;
            };
            headers.insert(key, value);
        }
    }

    /// Sets the fields as a message's attributes, in place of any it has:
    /// the runtime publishes the message with those the app declares with
    /// `pubsub` ([`Fields::retain_published`]).
    pub fn to_attributes(&self, attrs: &mut HashMap<String, String>) {
        attrs.retain(|key, _| !key.starts_with(ATTRIBUTE_PREFIX));
        for (name, value) in self.iter() {
            attrs.insert(format!("{ATTRIBUTE_PREFIX}{name}"), value.to_string());
        }
    }

    /// Takes the fields a delivered message carries out of its attributes.
    /// Of those, only ones under a valid name and within the limit of a
    /// field carried on messages are kept; the runtime has already dropped
    /// those the app does not declare with `pubsub`
    /// ([`Fields::retain_delivered`]).
    pub fn take_attributes(attrs: &mut HashMap<String, String>) -> Values {
        let mut fields = BTreeMap::new();
        attrs.retain(|key, value| {
            let Some(name) = key.strip_prefix(ATTRIBUTE_PREFIX) else {
                return true;
            };
            if valid_name(name) && value.len() <= MAX_MESSAGE_VALUE_SIZE {
                fields.insert(name.to_string(), std::mem::take(value));
            }
            false
        });
        Values(Arc::new(fields))
    }
}

/// How a declared field travels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FieldConfig {
    /// Carried on the Pub/Sub messages published with it set.
    pub pubsub: bool,
    /// Put on the request's spans, as the attribute `encore.ctx.<name>`.
    pub trace: bool,
}

/// The fields the app declares, by name.
#[derive(Debug, Clone, Default)]
pub struct Fields(Arc<HashMap<String, FieldConfig>>);

impl Fields {
    pub fn new(declared: &[runtimepb::ReqctxField]) -> Self {
        Self(Arc::new(
            declared
                .iter()
                .map(|f| {
                    let config = FieldConfig {
                        pubsub: f.pubsub,
                        trace: f.trace,
                    };
                    (f.name.clone(), config)
                })
                .collect(),
        ))
    }

    /// Fields declared with `pubsub` alone, named `names`, for tests.
    #[cfg(test)]
    pub(crate) fn with_pubsub(names: &[&str]) -> Self {
        let declared: Vec<_> = names
            .iter()
            .map(|name| runtimepb::ReqctxField {
                name: name.to_string(),
                pubsub: true,
                trace: false,
            })
            .collect();
        Self::new(&declared)
    }

    /// The field `name`'s config, if the app declares it.
    pub fn get(&self, name: &str) -> Option<FieldConfig> {
        self.0.get(name).copied()
    }

    /// The span attributes of the fields of `values` declared with `trace`:
    /// `encore.ctx.<name>`, the value's JSON as a string. Encore's own field
    /// under test, the id of the test a request is made for, is
    /// `encore.test.id`, the id as it is: see [`test_id_attribute`].
    pub fn span_attributes(&self, values: &Values) -> Vec<KeyValue> {
        values
            .iter()
            .filter(|(name, _)| self.get(name).is_some_and(|f| f.trace))
            .filter_map(|(name, value)| {
                if name == encore_telemetry::propagation::TEST_FIELD {
                    return test_id_attribute(value);
                }
                let json = String::from_utf8(decode(value).ok()?).ok()?;
                Some(KeyValue::new(
                    format!("{SPAN_ATTRIBUTE_PREFIX}{name}"),
                    json,
                ))
            })
            .collect()
    }

    /// Keeps of a message's attributes, of the Request Context ones, those
    /// of the fields declared with `pubsub`: the SDKs publish with every
    /// field their context holds. One over the size a message's field may
    /// have is dropped, with a warning; the SDKs refuse to set such a value.
    pub fn retain_published(&self, attrs: &mut HashMap<String, String>) {
        attrs.retain(|key, value| {
            let Some(name) = key.strip_prefix(CONTEXT_ATTRIBUTE_PREFIX) else {
                return true;
            };
            if !self.get(name).is_some_and(|f| f.pubsub) {
                return false;
            }
            if value.len() > MAX_MESSAGE_VALUE_SIZE {
                tracing::warn!(
                    "request context field {name} encodes to {} bytes, more than the {MAX_MESSAGE_VALUE_SIZE} a field carried on Pub/Sub messages may; the message is published without it",
                    value.len()
                );
                return false;
            }
            true
        });
    }

    /// Keeps of a delivered message's attributes, of the Request Context
    /// ones, those of fields declared with `pubsub`, within the size a
    /// message's field may have. A message's attributes are its publisher's
    /// to write, and nothing signs them, so a forged attribute can at most
    /// claim a field the app chose to carry on messages.
    pub fn retain_delivered(&self, attrs: &mut HashMap<String, String>) {
        attrs.retain(
            |key, value| match key.strip_prefix(CONTEXT_ATTRIBUTE_PREFIX) {
                Some(name) => {
                    self.get(name).is_some_and(|f| f.pubsub)
                        && value.len() <= MAX_MESSAGE_VALUE_SIZE
                }
                None => true,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields() -> Fields {
        Fields::new(&[
            runtimepb::ReqctxField {
                name: "user".into(),
                pubsub: true,
                trace: true,
            },
            runtimepb::ReqctxField {
                name: "tenant".into(),
                pubsub: false,
                trace: true,
            },
        ])
    }

    fn attrs(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn names_are_kebab_case() {
        // As the parser has them.
        for name in [
            "user",
            "tenant-id",
            "plan2",
            "a",
            "feature-flags-v2",
            "a--b",
        ] {
            assert!(valid_name(name), "{name}");
        }
        let long = "a".repeat(64);
        for name in [
            "",
            "User",
            "tenant_id",
            "2fa",
            "-user",
            "user-",
            "üser",
            long.as_str(),
        ] {
            assert!(!valid_name(name), "{name}");
        }
    }

    #[test]
    fn a_value_round_trips_in_url_safe_characters_without_padding() {
        let json = "{\"name\":\"Åsa\",\"tags\":[\"a?b\"]}".as_bytes();
        let encoded = encode(json);
        assert!(
            encoded
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
        assert_eq!(decode(&encoded).unwrap(), json);
        assert_eq!(decode("not base64!"), Err(DecodeError::NotBase64));
    }

    #[test]
    fn values_live_in_a_context_and_a_change_is_a_copy() {
        let set = Values::default()
            .with("user", "e30".into(), FieldConfig::default())
            .unwrap();
        let cx = set.clone().in_context(&Context::new());
        assert_eq!(Values::of(&cx).get("user"), Some("e30"));
        let cleared = Values::of(&cx).without("user");
        assert!(cleared.is_empty());
        assert_eq!(set.get("user"), Some("e30"));
        assert!(Values::of(&Context::new()).is_empty());
    }

    #[test]
    fn limits_are_checked_where_a_value_is_set() {
        let none = FieldConfig::default();
        let pubsub = FieldConfig {
            pubsub: true,
            trace: false,
        };
        let v = Values::default();
        assert_eq!(
            v.with("a", "a".repeat(MAX_VALUE_SIZE + 1), none),
            Err(SizeError::Value(MAX_VALUE_SIZE + 1))
        );
        assert!(v.with("a", "a".repeat(MAX_VALUE_SIZE), none).is_ok());
        assert_eq!(
            v.with("a", "a".repeat(MAX_MESSAGE_VALUE_SIZE + 1), pubsub),
            Err(SizeError::MessageValue(MAX_MESSAGE_VALUE_SIZE + 1))
        );
        let v = v
            .with("a", "a".repeat(4000), none)
            .unwrap()
            .with("b", "b".repeat(4000), none)
            .unwrap();
        assert_eq!(
            v.with("c", "c".repeat(200), none),
            Err(SizeError::Total(8200))
        );
        // Replacing a value counts the new one alone.
        assert!(v.with("a", "a".repeat(4096), none).is_ok());
        assert_eq!(
            SizeError::Value(5000).to_string(),
            "encodes to 5000 bytes, more than the 4096 a field may"
        );
    }

    #[test]
    fn fields_set_over_a_context_keep_its_others() {
        let had = Values::from_map(
            [("plan", "pro"), ("tenant", "globex")]
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .into(),
        )
        .in_context(&Context::new());
        let set = Values::from_map([("tenant".to_string(), "acme".to_string())].into());
        let cx = set.clone().over(&had);
        assert_eq!(
            Values::of(&cx).iter().collect::<Vec<_>>(),
            [("plan", "pro"), ("tenant", "acme")]
        );
        // The context given is as it was, and none set leave its fields.
        assert_eq!(Values::of(&had).get("tenant"), Some("globex"));
        assert_eq!(
            Values::default().over(&had).get::<Values>().unwrap().len(),
            2
        );
        // A context without fields holds the ones set.
        let cx = set.clone().over(&Context::new());
        assert_eq!(
            Values::of(&cx).iter().collect::<Vec<_>>(),
            [("tenant", "acme")]
        );

        // Fields read are taken as they are: together they may be more than
        // setting a field would let them be.
        let full = Values::from_map([("big".to_string(), "x".repeat(MAX_SIZE))].into())
            .in_context(&Context::new());
        let cx = set.over(&full);
        assert_eq!(Values::of(&cx).len(), 2);
        assert!(Values::of(&cx).size() > MAX_SIZE);
    }

    #[test]
    fn headers_carry_fields_and_injecting_replaces_them() {
        let mut headers = http::HeaderMap::new();
        headers.append("X-Encore-Meta-Ctx-User", "e30".parse().unwrap());
        headers.append("x-encore-meta-ctx-user", "second".parse().unwrap());
        headers.append("x-encore-meta-ctx-Bad_Name", "e30".parse().unwrap());
        headers.append("x-encore-meta-caller", "x".parse().unwrap());
        let values = Values::from_headers(&headers);
        assert_eq!(values.iter().collect::<Vec<_>>(), [("user", "e30")]);

        let mut out = http::HeaderMap::new();
        out.insert("x-encore-meta-ctx-stale", "e30".parse().unwrap());
        out.insert("accept", "*/*".parse().unwrap());
        values.to_headers(&mut out);
        assert_eq!(out.get("x-encore-meta-ctx-user").unwrap(), "e30");
        assert!(out.get("x-encore-meta-ctx-stale").is_none());
        assert!(out.get("accept").is_some());
    }

    #[test]
    fn messages_carry_fields_as_attributes() {
        let values = Values::default()
            .with("user", "e30".into(), FieldConfig::default())
            .unwrap();
        let mut published = attrs(&[("encore_ctx_forged", "e30"), ("customer", "alice")]);
        values.to_attributes(&mut published);
        assert_eq!(
            published,
            attrs(&[("encore_ctx_user", "e30"), ("customer", "alice")])
        );

        let big = "a".repeat(MAX_MESSAGE_VALUE_SIZE + 1);
        let mut delivered = attrs(&[
            ("encore_ctx_user", "e30"),
            ("encore_ctx_Bad", "e30"),
            ("encore_ctx_big", &big),
            ("customer", "alice"),
        ]);
        let taken = Values::take_attributes(&mut delivered);
        assert_eq!(taken.iter().collect::<Vec<_>>(), [("user", "e30")]);
        assert_eq!(delivered, attrs(&[("customer", "alice")]));
    }

    #[test]
    fn traced_fields_are_span_attributes_of_their_json() {
        let values = Values::default()
            .with("user", encode(b"{\"id\":1}"), FieldConfig::default())
            .unwrap()
            .with("tenant", encode(b"\"a\""), FieldConfig::default())
            .unwrap()
            .with("undeclared", encode(b"1"), FieldConfig::default())
            .unwrap();
        let attrs = fields().span_attributes(&values);
        // `user` is declared with `trace` too.
        assert_eq!(
            attrs,
            [
                KeyValue::new("encore.ctx.tenant", "\"a\""),
                KeyValue::new("encore.ctx.user", "{\"id\":1}"),
            ]
        );
    }

    #[test]
    fn a_field_is_looked_up_by_name() {
        let fields = fields();
        assert_eq!(
            fields.get("user"),
            Some(FieldConfig {
                pubsub: true,
                trace: true
            })
        );
        assert_eq!(fields.get("nope"), None);
    }

    #[test]
    fn a_message_is_published_with_the_fields_declared_with_pubsub() {
        let mut published = attrs(&[
            ("encore_ctx_user", "e30"),
            ("encore_ctx_tenant", "ImEi"),
            ("encore_ctx_undeclared", "e30"),
            ("customer", "alice"),
        ]);
        fields().retain_published(&mut published);
        assert_eq!(
            published,
            attrs(&[("encore_ctx_user", "e30"), ("customer", "alice")])
        );
    }

    #[test]
    fn a_field_too_big_for_a_message_is_left_off_it() {
        let big = "a".repeat(MAX_MESSAGE_VALUE_SIZE + 1);
        let mut published = attrs(&[("encore_ctx_user", &big)]);
        fields().retain_published(&mut published);
        assert!(published.is_empty());
    }

    #[test]
    fn a_handler_sees_only_the_fields_declared_with_pubsub() {
        let big = "a".repeat(MAX_MESSAGE_VALUE_SIZE + 1);
        let mut delivered = attrs(&[
            ("encore_ctx_user", "e30"),
            ("encore_ctx_tenant", "ImEi"),
            ("encore_ctx_forged", "e30"),
            ("customer", "alice"),
        ]);
        fields().retain_delivered(&mut delivered);
        assert_eq!(
            delivered,
            attrs(&[("encore_ctx_user", "e30"), ("customer", "alice")])
        );

        let mut too_big = attrs(&[("encore_ctx_user", &big)]);
        fields().retain_delivered(&mut too_big);
        assert!(too_big.is_empty());
    }
}
