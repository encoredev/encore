//! Object preconditions (port of `cloudstorage.Conditions` usage, `parseConds`
//! and `validateConds`).

use std::collections::HashMap;

use http::StatusCode;

use super::error::{Error, Result};
use super::types::Object;

/// Conditions that gate an operation, mirroring `cloud.google.com/go/storage`'s
/// `Conditions`. A zero value for a `*Match`/`*NotMatch` field means "not set".
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Conditions {
    pub generation_match: i64,
    pub generation_not_match: i64,
    pub metageneration_match: i64,
    pub metageneration_not_match: i64,
    pub does_not_exist: bool,
}

/// Parses precondition query parameters (port of `parseConds`).
pub fn parse_conds(params: &HashMap<String, String>) -> Result<Conditions> {
    let mut ret = Conditions::default();

    // (param name, target, is the special ifGenerationMatch slot)
    let specs: [(&str, &mut i64, bool); 4] = [
        ("ifGenerationMatch", &mut ret.generation_match, true),
        ("ifGenerationNotMatch", &mut ret.generation_not_match, false),
        (
            "ifMetagenerationMatch",
            &mut ret.metageneration_match,
            false,
        ),
        (
            "ifMetagenerationNotMatch",
            &mut ret.metageneration_not_match,
            false,
        ),
    ];

    let mut does_not_exist = None;
    for (name, target, is_generation_match) in specs {
        let Some(v) = params.get(name) else { continue };
        if v.is_empty() {
            continue;
        }
        let val: i64 = v
            .parse()
            .map_err(|e| Error::bad_request(format!("failed to parse {name}={v}: {e}")))?;
        *target = val;
        if is_generation_match {
            // Special case: ifGenerationMatch=0 means "must not exist".
            does_not_exist = Some(val == 0);
        }
    }
    if let Some(dne) = does_not_exist {
        ret.does_not_exist = dne;
    }

    Ok(ret)
}

/// Validates the conditions against the (possibly absent) existing object (port
/// of `validateConds`). Returns a 412 / 304 error on a failed precondition.
pub fn validate_conds(obj: Option<&Object>, cond: &Conditions) -> Result<()> {
    let empty = Conditions::default();
    let does_not_exist = Conditions {
        does_not_exist: true,
        ..Default::default()
    };

    let Some(obj) = obj else {
        // The only way a nil object can succeed is if the conds are exactly
        // equal to empty or doesNotExist.
        if *cond == empty || *cond == does_not_exist {
            return Ok(());
        }
        return Err(Error::http(
            StatusCode::PRECONDITION_FAILED,
            "precondition failed",
        ));
    };

    if cond.does_not_exist {
        return Err(Error::http(
            StatusCode::PRECONDITION_FAILED,
            "precondition failed",
        ));
    }
    if cond.generation_match != 0 && obj.generation != cond.generation_match {
        return Err(Error::http(
            StatusCode::PRECONDITION_FAILED,
            "precondition failed",
        ));
    }
    if cond.generation_not_match != 0 && obj.generation == cond.generation_not_match {
        // not-match failures use a different code
        return Err(Error::http(StatusCode::NOT_MODIFIED, "precondition failed"));
    }
    if cond.metageneration_match != 0 && obj.metageneration != cond.metageneration_match {
        return Err(Error::http(
            StatusCode::PRECONDITION_FAILED,
            "precondition failed",
        ));
    }
    if cond.metageneration_not_match != 0 && obj.metageneration == cond.metageneration_not_match {
        return Err(Error::http(StatusCode::NOT_MODIFIED, "precondition failed"));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn if_generation_match_zero_means_must_not_exist() {
        let c = parse_conds(&params(&[("ifGenerationMatch", "0")])).unwrap();
        assert!(c.does_not_exist);
        // An existing object fails the does-not-exist precondition.
        let obj = Object {
            generation: 5,
            ..Default::default()
        };
        assert!(validate_conds(Some(&obj), &c).is_err());
        // A missing object satisfies it.
        assert!(validate_conds(None, &c).is_ok());
    }

    #[test]
    fn empty_conditions_always_pass() {
        let obj = Object {
            generation: 5,
            ..Default::default()
        };
        assert!(validate_conds(Some(&obj), &Conditions::default()).is_ok());
        assert!(validate_conds(None, &Conditions::default()).is_ok());
    }

    #[test]
    fn generation_match() {
        let obj = Object {
            generation: 5,
            ..Default::default()
        };
        let ok = parse_conds(&params(&[("ifGenerationMatch", "5")])).unwrap();
        assert!(validate_conds(Some(&obj), &ok).is_ok());
        let bad = parse_conds(&params(&[("ifGenerationMatch", "6")])).unwrap();
        let err = validate_conds(Some(&obj), &bad).unwrap_err();
        assert_eq!(err.status(), StatusCode::PRECONDITION_FAILED);
    }

    #[test]
    fn metageneration_not_match_uses_304() {
        let obj = Object {
            metageneration: 2,
            ..Default::default()
        };
        let c = parse_conds(&params(&[("ifMetagenerationNotMatch", "2")])).unwrap();
        let err = validate_conds(Some(&obj), &c).unwrap_err();
        assert_eq!(err.status(), StatusCode::NOT_MODIFIED);
    }
}
