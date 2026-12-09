use base64::{Engine, engine::general_purpose::STANDARD};
use encore_tail_sampler::{Rejection, SamplingPolicy, TenantId};
use http::{HeaderMap, HeaderValue, header::AUTHORIZATION};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use std::time::{SystemTime, UNIX_EPOCH};

const DENY: &str = "invalid telemetry credentials";
const PEM_PREFIX: &[u8] = &[
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

pub(super) struct Verifier(DecodingKey);

pub(super) enum PolicyClaim {
    V1,
    V2(PolicyV2),
    Unsupported,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PolicyV2 {
    // The enum deserializer already checked the tag.
    #[serde(rename = "version")]
    _version: serde::de::IgnoredAny,
    pub revision: u64,
    #[serde(default, deserialize_with = "present_sampling")]
    pub sampling: Option<SamplingPolicy>,
    pub destinations: Option<Vec<super::config::Selection>>,
}

fn present_sampling<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<SamplingPolicy>, D::Error> {
    SamplingPolicy::deserialize(input).map(Some)
}

impl<'de> Deserialize<'de> for PolicyClaim {
    fn deserialize<D: serde::Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        use serde::de::Error;

        #[derive(Deserialize)]
        struct Version {
            version: u64,
        }

        let raw = <&RawValue>::deserialize(input)?;
        if !raw.get().starts_with('{') {
            return Err(Error::custom("expected policy object"));
        }
        let version: Version =
            serde_json::from_str(raw.get()).map_err(|_| Error::custom("invalid policy version"))?;
        match version.version {
            1 => Ok(Self::V1),
            2 => serde_json::from_str(raw.get())
                .map(Self::V2)
                .map_err(|_| Error::custom("invalid policy claim")),
            _ => Ok(Self::Unsupported),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Claims {
    iss: String,
    aud: Value,
    app_id: String,
    env_id: String,
    #[serde(default, rename = "env_type")]
    _env_type: Option<String>,
    telemetry_policy: Option<PolicyClaim>,
    #[serde(default, deserialize_with = "unix_seconds")]
    exp: Option<u64>,
    #[serde(default, deserialize_with = "unix_seconds")]
    nbf: Option<u64>,
    #[serde(default, deserialize_with = "unix_seconds")]
    iat: Option<u64>,
}

fn unix_seconds<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<u64>, D::Error> {
    u64::deserialize(input).map(Some)
}

impl Verifier {
    pub(super) fn new(pem: &[u8]) -> Result<Self, String> {
        let der = strict_public_key(pem)?;
        if der.len() != PEM_PREFIX.len() + 32 || !der.starts_with(PEM_PREFIX) {
            return Err("invalid Ed25519 public key".into());
        }
        DecodingKey::from_ed_pem(pem)
            .map(Self)
            .map_err(|_| "invalid public key".into())
    }

    pub(super) fn verify(
        &self,
        headers: &HeaderMap,
    ) -> Result<(TenantId, Option<PolicyClaim>, HeaderValue), Rejection> {
        let mut values = headers.get_all(AUTHORIZATION).iter();
        let value = values.next().ok_or_else(denied)?;
        if values.next().is_some() {
            return Err(denied());
        }
        let value = value.to_str().map_err(|_| denied())?;
        let (scheme, token) = value.split_once(' ').ok_or_else(denied)?;
        if !scheme.eq_ignore_ascii_case("bearer")
            || token.is_empty()
            || token.len() > 4096
            || !token.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(denied());
        }
        let parts: Vec<_> = token.split('.').collect();
        if parts.len() != 3 {
            return Err(denied());
        }
        let raw_header = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(parts[0])
            .map_err(|_| denied())?;
        let header: JwtHeader = serde_json::from_slice(&raw_header).map_err(|_| denied())?;
        if header.alg != "EdDSA" || header.typ.as_deref().is_some_and(|typ| typ != "JWT") {
            return Err(denied());
        }
        let parsed = decode_header(token).map_err(|_| denied())?;
        if parsed.alg != Algorithm::EdDSA {
            return Err(denied());
        }
        let mut validation = Validation::new(Algorithm::EdDSA);
        validation.required_spec_claims.clear();
        validation.set_issuer(&["telemetry-ingestion"]);
        validation.set_audience(&["telemetry-ingestion"]);
        validation.validate_nbf = true;
        validation.validate_exp = false;
        validation.leeway = 0;
        let claims: Claims = decode(token, &self.0, &validation)
            .map_err(|_| denied())?
            .claims;
        let time = now();
        if claims.iss != "telemetry-ingestion"
            || !audience_only(&claims.aud)
            || claims.iat.is_some_and(|iat| iat > time)
            || claims.exp.is_some_and(|exp| exp <= time)
            || claims.nbf.is_some_and(|nbf| nbf > time)
            || !canonical_eid(&claims.app_id, "app_")
            || !canonical_eid(&claims.env_id, "env_")
        {
            return Err(denied());
        }

        let mut credential = value.parse::<HeaderValue>().map_err(|_| denied())?;
        credential.set_sensitive(true);
        let tenant = TenantId::new(format!("{}:{}", claims.app_id, claims.env_id));
        Ok((tenant, claims.telemetry_policy, credential))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JwtHeader {
    alg: String,
    #[serde(default)]
    typ: Option<String>,
}
fn strict_public_key(pem: &[u8]) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(pem).map_err(|_| "invalid public key".to_owned())?;
    let text = text.trim().replace("\r\n", "\n");
    let prefix = "-----BEGIN PUBLIC KEY-----\n";
    let suffix = "\n-----END PUBLIC KEY-----";
    let body = text
        .strip_prefix(prefix)
        .and_then(|s| s.strip_suffix(suffix))
        .ok_or_else(|| "invalid public key".to_owned())?;
    if body.is_empty()
        || body.contains("-----")
        || body.bytes().any(|b| {
            !(b.is_ascii_alphanumeric()
                || b == b'+'
                || b == b'/'
                || b == b'='
                || b == b'\n'
                || b == b'\r')
        })
    {
        return Err("invalid public key".into());
    }
    let compact: String = body.chars().filter(|c| *c != '\n' && *c != '\r').collect();
    STANDARD
        .decode(compact)
        .map_err(|_| "invalid public key".to_owned())
}
fn denied() -> Rejection {
    Rejection::Unauthenticated(DENY.into())
}
fn audience_only(aud: &Value) -> bool {
    aud == "telemetry-ingestion"
        || aud
            .as_array()
            .is_some_and(|a| a.len() == 1 && a[0] == "telemetry-ingestion")
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
pub(super) fn canonical_eid(value: &str, prefix: &str) -> bool {
    let Some(id) = value.strip_prefix(prefix) else {
        return false;
    };
    id.len() == 20
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'v').contains(&b))
        && id.bytes().any(|b| b != b'0')
        && matches!(id.as_bytes()[19], b'0' | b'g')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_claim_dispatches_by_numeric_version() {
        let parse = serde_json::from_str::<PolicyClaim>;
        assert!(matches!(
            parse(r#"{"revision":null,"destinations":false,"sampling":[1,2],"version":1}"#),
            Ok(PolicyClaim::V1)
        ));
        assert!(matches!(
            parse(r#"{"version":2,"revision":0}"#),
            Ok(PolicyClaim::V2(PolicyV2 { revision: 0, .. }))
        ));
        assert!(matches!(
            parse(r#"{"version":3}"#),
            Ok(PolicyClaim::Unsupported)
        ));
        for invalid in [
            r#"{"version":1,"version":2}"#,
            r#"{"version":"1"}"#,
            r#"{"revision":0}"#,
            r#"[1]"#,
            r#"{"version":2,"revision":0,"unknown":true}"#,
        ] {
            assert!(parse(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn signed_claim_skips_unknown_versions_and_validates_version_two() {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let verifier = Verifier::new(key.public_key_pem().as_bytes()).unwrap();
        let signing =
            jsonwebtoken::EncodingKey::from_ed_pem(key.serialize_pem().as_bytes()).unwrap();
        let v1 = r#"{"probabilistic":{"percent":25}}"#;
        let v2 = r#"{"rules":[{"rate":0.25}]}"#;
        let claims = |version, sampling: Option<&str>| {
            let sampling = sampling.map_or_else(String::new, |s| format!(r#""sampling":{s},"#));
            // Version follows sampling; preserve duplicate keys in signed JSON.
            let raw = format!(
                r#"{{"iss":"telemetry-ingestion","aud":"telemetry-ingestion",
                "app_id":"app_0000000000000000000g","env_id":"env_0000000000000000000g",
                "telemetry_policy":{{{sampling}"revision":42,"version":{version}}}}}"#
            );
            let raw = RawValue::from_string(raw).unwrap();
            let token =
                jsonwebtoken::encode(&jsonwebtoken::Header::new(Algorithm::EdDSA), &raw, &signing)
                    .unwrap();
            let mut headers = HeaderMap::new();
            headers.insert(AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
            verifier
                .verify(&headers)
                .map(|(_, policy, _)| match policy.unwrap() {
                    PolicyClaim::V2(policy) => policy.sampling,
                    PolicyClaim::V1 | PolicyClaim::Unsupported => None,
                })
        };
        assert_eq!(
            claims(2, Some(v2)).unwrap(),
            Some(SamplingPolicy::rate(0.25).unwrap())
        );
        assert_eq!(claims(2, None).unwrap(), None);
        assert_eq!(claims(1, None).unwrap(), None);
        assert_eq!(claims(1, Some(v1)).unwrap(), None);
        assert_eq!(claims(1, Some("null")).unwrap(), None);
        assert_eq!(claims(3, Some(v2)).unwrap(), None);
        for sampling in [v1, "null"] {
            assert!(claims(2, Some(sampling)).is_err(), "version 2, {sampling}");
        }
        for sampling in [
            r#"{"status_code":["error"]}"#,
            r#"{"latency":{"threshold_ms":500}}"#,
            r#"{"span_match":{"span_kind":"server"}}"#,
            r#"{"and":[{"status_code":["error"]}]}"#,
            r#"{"or":[{"status_code":["error"]}]}"#,
            r#"{"rules":[{"filter":{"span_match":{"span_kind":"server"}},"rate":0},{"rate":1}]}"#,
            r#"{"rules":[]}"#,
            r#"{"rules":[{"filter":{"comparison":{"field":"span.kind","op":"eq","value":{"intValue":"2"}}},"rate":0}]}"#,
            r#"{"rules":[{"rate":-0.1}]}"#,
            r#"{"rules":[{"rate":1.1}]}"#,
            r#"{"rules":[{"rate":"1"}]}"#,
            r#"{"rules":[{"rate":0,"rate":1}]}"#,
            r#"{"rules":[{"rate":0,"unknown":1}]}"#,
            r#"{"rules":[{"rate":0,"scope":"span"}]}"#,
            r#"{"rules":[{"rate":0,"filter":null}]}"#,
            r#"{"rules":[{"rate":0,"keep_errors":true}]}"#,
            r#"{"rules":[{"rate":0,"keep_slower_than_ms":500}]}"#,
            r#"[[{"rate":0}]]"#,
            r#"{"rules":[[{"comparison":{"field":"span.kind","op":"eq","value":2}},0],{"rate":1}]}"#,
        ] {
            assert!(claims(2, Some(sampling)).is_err(), "{sampling}");
        }
        for filter in [
            r#"{"and":[]}"#,
            r#"{"and":[{"and":[]}]}"#,
            r#"{"or":[]}"#,
            r#"{"not":{}}"#,
            r#"{"comparison":["span.kind","eq",2]}"#,
            r#"{"comparison":{"field":"span.kind","op":"gt","value":2}}"#,
            r#"{"comparison":{"field":"span.kind","op":"eq","value":"2"}}"#,
            r#"{"comparison":{"field":"span.kind","op":"eq","value":{"intValue":"2"}}}"#,
            r#"{"comparison":{"field":"span.attributes.","op":"eq","value":"x"}}"#,
            r#"{"comparison":{"field":"resource.attributes.foo","op":"eq","value":null}}"#,
            r#"{"comparison":{"field":"scope.name","op":"eq","value":""}}"#,
            r#"{"comparison":{"field":"span.status.code","op":"eq","value":"UNKNOWN"}}"#,
            r#"{"comparison":{"field":"trace.is_error","op":"gte","value":true}}"#,
            r#"{"comparison":{"field":"trace.duration","op":"gte","value":"0.5"}}"#,
            r#"{"comparison":{"field":"span.duration","op":"gte","value":-0.5}}"#,
        ] {
            let sampling = format!(r#"{{"rules":[{{"filter":{filter},"rate":0}},{{"rate":1}}]}}"#);
            assert!(claims(2, Some(&sampling)).is_err(), "{sampling}");
        }
    }
}
