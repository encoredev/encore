//! Resolving a [`pb::SecretData`] to the bytes it stands for.
//!
//! Every process that reads a secret out of its runtime config resolves it
//! here: the SDK for an application's secrets, the gateway for the keys it
//! signs and verifies calls with, and the supervisor for the env vars it sets
//! ([`crate::env_vars`]). One implementation, so a secret the SDK can read
//! the gateway and the supervisor can too.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::io::{Read as _, Write as _};

use base64::{Engine as _, engine::general_purpose};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use serde_json::value::RawValue;

use crate::pb;
use pb::secret_data::{Encoding, Source, SubPath};

const BASE64: general_purpose::GeneralPurpose = general_purpose::STANDARD;

/// Why a secret could not be resolved.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ResolveError {
    EnvVarNotFound,
    JsonKeyNotFound,
    JsonValueNotString,
    InvalidBase64,
    InvalidJSON,
    InvalidJSONValue,
    InvalidGzip,
    InvalidSecretSource,
    UnknownEncoding,
    /// The secret is backed by an external provider (see
    /// `Infrastructure.Resources.secret_providers`) and was not fetched: the
    /// container supervisor fetches the ones a process it runs is given, at
    /// start, and puts their values in its slice in place of the reference.
    ProviderNotSupported,
}

impl std::error::Error for ResolveError {}

impl Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ResolveError::EnvVarNotFound => write!(f, "environment variable not found"),
            ResolveError::JsonKeyNotFound => write!(f, "JSON key not found"),
            ResolveError::JsonValueNotString => write!(f, "JSON value is not a string"),
            ResolveError::InvalidBase64 => write!(f, "invalid base64"),
            ResolveError::InvalidGzip => write!(f, "invalid gzip data"),
            ResolveError::InvalidJSON => write!(f, "invalid JSON"),
            ResolveError::InvalidJSONValue => write!(f, "invalid JSON value encoding"),
            ResolveError::InvalidSecretSource => write!(f, "invalid secret source"),
            ResolveError::UnknownEncoding => write!(f, "unknown encoding"),
            ResolveError::ProviderNotSupported => {
                write!(
                    f,
                    "provider-backed secret was not fetched: it is fetched by the container \
                     supervisor at start, for the services it runs"
                )
            }
        }
    }
}

/// The bytes `data` stands for: read from where its source says, decoded as
/// its encoding says, and narrowed to its sub-path.
pub fn resolve(data: &pb::SecretData) -> Result<Vec<u8>, ResolveError> {
    resolve_with(data, |name| std::env::var(name).ok())
}

/// [`resolve`], reading a variable of the environment through `lookup`: what
/// resolves a secret in an environment other than this process's, as the
/// supervisor does in the one it plans with.
pub fn resolve_with(
    data: &pb::SecretData,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Vec<u8>, ResolveError> {
    let value = match &data.source {
        Some(Source::Embedded(data)) => data.clone(),
        Some(Source::Env(name)) => {
            let value = lookup(name).ok_or(ResolveError::EnvVarNotFound)?;
            value.into_bytes()
        }
        // Fetching from an external provider needs async I/O and credentials,
        // which the supervisor has (`encore_supervisor::secrets`): a process
        // it runs holds the fetched value, embedded, instead.
        Some(Source::Provider(_)) => Err(ResolveError::ProviderNotSupported)?,
        None => Err(ResolveError::InvalidSecretSource)?,
    };

    // Shall we decode this?
    let encoding = Encoding::try_from(data.encoding).map_err(|_| ResolveError::UnknownEncoding)?;
    let value = decode(value, encoding)?;

    // Is there a subpath?
    match &data.sub_path {
        None => Ok(value),

        Some(SubPath::JsonKey(json_key)) => {
            // Escape the JSON key since we use gjson.
            let json_key = escape_gjson_key(json_key);

            let str_value = std::str::from_utf8(&value).map_err(|_| ResolveError::InvalidJSON)?;
            let value = gjson::get(str_value, &json_key);
            match value.kind() {
                gjson::Kind::String => {
                    // Use the string as-is.
                    Ok(value.str().as_bytes().to_vec())
                }

                gjson::Kind::Object => {
                    // Iterate over the keys to find the first "bytes" or "string" key.
                    let mut result: Option<Result<Vec<u8>, ResolveError>> = None;
                    let iter = |key: gjson::Value, value: gjson::Value| {
                        match key.str() {
                            "bytes" => {
                                // Decode the bytes from base64.
                                let res = BASE64
                                    .decode(value.str())
                                    .map_err(|_| ResolveError::InvalidBase64);
                                result = Some(res);
                            }
                            "string" => {
                                // Use the string as-is.
                                result = Some(Ok(value.str().as_bytes().to_vec()));
                            }
                            _ => {}
                        }
                        result.is_some()
                    };
                    value.each(iter);
                    result.unwrap_or(Err(ResolveError::InvalidJSONValue))
                }

                gjson::Kind::Null => Err(ResolveError::JsonKeyNotFound),
                _ => Err(ResolveError::JsonValueNotString),
            }
        }
    }
}

/// `value` decoded as `encoding` says.
fn decode(value: Vec<u8>, encoding: Encoding) -> Result<Vec<u8>, ResolveError> {
    Ok(match encoding {
        Encoding::None => value,
        Encoding::Gzip => {
            let compressed = BASE64
                .decode(value)
                .map_err(|_| ResolveError::InvalidBase64)?;
            let mut decoder = GzDecoder::new(&compressed[..]);
            let mut decompressed = Vec::new();
            decoder
                .read_to_end(&mut decompressed)
                .map_err(|_| ResolveError::InvalidGzip)?;
            decompressed
        }
        Encoding::Base64 => BASE64
            .decode(&value)
            .map_err(|_| ResolveError::InvalidBase64)?,
    })
}

/// `value` encoded as `encoding` says: what [`resolve`] decodes to `value`.
pub fn encode(value: &[u8], encoding: Encoding) -> Vec<u8> {
    match encoding {
        Encoding::None => value.to_vec(),
        Encoding::Gzip => {
            let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
            encoder
                .write_all(value)
                .expect("writing to a Vec does not fail");
            let compressed = encoder.finish().expect("writing to a Vec does not fail");
            BASE64.encode(compressed).into_bytes()
        }
        Encoding::Base64 => BASE64.encode(value).into_bytes(),
    }
}

/// `value`, a JSON object encoded as `encoding` says, without the keys
/// `keys`, and encoded the same way: a secret read from it with a `json_key`
/// sub-path resolves as before, unless its key is one of `keys`, which no
/// longer resolves. The other keys' values are kept byte for byte.
///
/// How the supervisor keeps some of the secrets in a variable from a process
/// while handing it the rest.
pub fn without_keys(
    value: &str,
    encoding: Encoding,
    keys: &BTreeSet<&str>,
) -> Result<String, ResolveError> {
    let decoded = decode(value.as_bytes().to_vec(), encoding)?;
    let mut object: BTreeMap<String, Box<RawValue>> =
        serde_json::from_slice(&decoded).map_err(|_| ResolveError::InvalidJSON)?;
    object.retain(|key, _| !keys.contains(key.as_str()));
    let json = serde_json::to_vec(&object).expect("a map of JSON values serializes");
    Ok(String::from_utf8(encode(&json, encoding)).expect("JSON and base64 are UTF-8"))
}

/// Why a request header's value could not be resolved.
#[derive(Debug, thiserror::Error)]
pub enum HeaderError {
    #[error("header {name}: {source}")]
    Resolve { name: String, source: ResolveError },
    #[error("header {name}: value is not UTF-8")]
    NotUtf8 { name: String },
}

/// `headers` with their values resolved, as text.
pub fn resolve_headers<'a>(
    headers: impl IntoIterator<Item = (&'a String, &'a pb::SecretData)>,
) -> Result<Vec<(String, String)>, HeaderError> {
    headers
        .into_iter()
        .map(|(name, data)| {
            let value = resolve(data).map_err(|source| HeaderError::Resolve {
                name: name.clone(),
                source,
            })?;
            let value = String::from_utf8(value)
                .map_err(|_| HeaderError::NotUtf8 { name: name.clone() })?;
            Ok((name.clone(), value))
        })
        .collect()
}

fn escape_gjson_key(key: &str) -> String {
    fn is_safe_path_key_char(c: char) -> bool {
        c.is_ascii_lowercase()
            || c.is_ascii_uppercase()
            || c.is_ascii_digit()
            || c <= ' '
            || c > '~'
            || c == '_'
            || c == '-'
            || c == ':'
    }

    let mut escaped = String::with_capacity(key.len());
    for c in key.chars() {
        if is_safe_path_key_char(c) {
            escaped.push(c);
        } else {
            escaped.push('\\');
            escaped.push(c);
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(source: Source, encoding: Encoding, sub_path: Option<SubPath>) -> pb::SecretData {
        pb::SecretData {
            source: Some(source),
            sub_path,
            encoding: encoding as i32,
        }
    }

    fn embedded(value: &[u8]) -> Source {
        Source::Embedded(value.to_vec())
    }

    #[test]
    fn embedded_values_decode_as_their_encoding_says() {
        let plain = data(embedded(b"hello"), Encoding::None, None);
        assert_eq!(resolve(&plain).unwrap(), b"hello");

        let base64 = data(embedded(b"aGVsbG8="), Encoding::Base64, None);
        assert_eq!(resolve(&base64).unwrap(), b"hello");

        let undecoded = data(embedded(b"aGVsbG8="), Encoding::None, None);
        assert_eq!(resolve(&undecoded).unwrap(), b"aGVsbG8=");
    }

    #[test]
    fn env_values_are_read_when_resolved() {
        let name = "ENCORE_RUNTIMECFG_SECRETDATA_TEST";
        let secret = data(Source::Env(name.to_string()), Encoding::None, None);
        assert_eq!(resolve(&secret), Err(ResolveError::EnvVarNotFound));

        // SAFETY: only this test reads or writes its variable, and nothing in
        // this test binary reads the environment in a way that races a write.
        unsafe { std::env::set_var(name, "hello") };
        assert_eq!(resolve(&secret).unwrap(), b"hello");
    }

    #[test]
    fn a_json_key_picks_a_string_or_bytes_value() {
        let key = |k: &str| Some(SubPath::JsonKey(k.to_string()));

        let string = data(embedded(br#"{"foo": "hello"}"#), Encoding::None, key("foo"));
        assert_eq!(resolve(&string).unwrap(), b"hello");

        let bytes = br#"{"foo": {"bytes": "aGVsbG8="}}"#;
        let missing = data(embedded(bytes), Encoding::None, key("bar"));
        assert_eq!(resolve(&missing), Err(ResolveError::JsonKeyNotFound));

        let present = data(embedded(bytes), Encoding::None, key("foo"));
        assert_eq!(resolve(&present).unwrap(), b"hello");
    }

    #[test]
    fn without_keys_leaves_the_other_secrets_resolving_as_before() {
        let key = |k: &str| Some(SubPath::JsonKey(k.to_string()));
        let json = r#"{"app": "a", "auth": {"bytes": "aGVsbG8="}, "sql": "s"}"#;
        let withheld = BTreeSet::from(["auth", "sql"]);
        for encoding in [Encoding::None, Encoding::Base64, Encoding::Gzip] {
            let value = String::from_utf8(encode(json.as_bytes(), encoding)).unwrap();
            let rewritten = without_keys(&value, encoding, &withheld).unwrap();

            let read = |k: &str| resolve(&data(embedded(rewritten.as_bytes()), encoding, key(k)));
            assert_eq!(read("app").unwrap(), b"a", "{encoding:?}");
            assert_eq!(
                read("auth"),
                Err(ResolveError::JsonKeyNotFound),
                "{encoding:?}"
            );
            assert_eq!(
                read("sql"),
                Err(ResolveError::JsonKeyNotFound),
                "{encoding:?}"
            );
        }
    }

    #[test]
    fn without_keys_refuses_what_is_not_a_json_object() {
        let none = BTreeSet::new();
        assert_eq!(
            without_keys("secret", Encoding::None, &none),
            Err(ResolveError::InvalidJSON)
        );
        assert_eq!(
            without_keys(r#"["a"]"#, Encoding::None, &none),
            Err(ResolveError::InvalidJSON)
        );
        assert_eq!(
            without_keys("{}", Encoding::Base64, &none),
            Err(ResolveError::InvalidBase64)
        );
    }

    #[test]
    fn headers_resolve_to_text() {
        let name = "ENCORE_RUNTIMECFG_HEADER_TEST";
        // SAFETY: as in `env_values_are_read_when_resolved`.
        unsafe { std::env::set_var(name, "Bearer x") };
        let headers = std::collections::HashMap::from([
            (
                "authorization".to_string(),
                data(Source::Env(name.to_string()), Encoding::None, None),
            ),
            (
                "x-team".to_string(),
                data(embedded(b"t"), Encoding::None, None),
            ),
        ]);
        let mut resolved = resolve_headers(&headers).unwrap();
        resolved.sort();
        assert_eq!(
            resolved,
            [
                ("authorization".to_string(), "Bearer x".to_string()),
                ("x-team".to_string(), "t".to_string()),
            ]
        );

        let unset = std::collections::HashMap::from([(
            "authorization".to_string(),
            data(
                Source::Env("ENCORE_RUNTIMECFG_HEADER_UNSET".into()),
                Encoding::None,
                None,
            ),
        )]);
        assert_eq!(
            resolve_headers(&unset).unwrap_err().to_string(),
            "header authorization: environment variable not found"
        );

        let binary = std::collections::HashMap::from([(
            "x-bin".to_string(),
            data(embedded(&[0xff]), Encoding::None, None),
        )]);
        assert_eq!(
            resolve_headers(&binary).unwrap_err().to_string(),
            "header x-bin: value is not UTF-8"
        );
    }

    #[test]
    fn provider_secrets_are_refused_not_panicked_on() {
        let secret = data(
            Source::Provider(pb::secret_data::ProviderRef::default()),
            Encoding::None,
            None,
        );
        assert_eq!(resolve(&secret), Err(ResolveError::ProviderNotSupported));
    }
}
