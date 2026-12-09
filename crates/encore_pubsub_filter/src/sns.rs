//! A filter as Amazon SNS takes it: a subscription's `FilterPolicy`, with
//! the `FilterPolicyScope` `MessageAttributes`.
//!
//! A policy's keys are attributes, each with a list of matchers of which one
//! must match; its keys must all match, and `"$or"` takes alternative
//! policies. SNS has no general negation, and cannot match one attribute
//! against two matchers that must both hold. So a filter is expanded into
//! the alternatives of its tests that must all hold (its disjunctive normal
//! form), each a policy of its own under `"$or"`, and in each:
//!
//! - an attribute is tested at most once, besides a test of its presence;
//! - a negated test is `anything-but`, which does not match a message
//!   without the attribute, with `{"exists": false}` beside it, which does;
//!   but without it where the attribute must also be present.
//!
//! SNS counts a policy's combinations as the products of its keys' matcher
//! counts, summed over its `"$or"` alternatives: what the expansion makes
//! plain. An `anything-but` with several values is taken as one matcher.

use std::collections::BTreeSet;

use serde_json::{Map, Value, json};

use crate::{Condition, Error, Expr, SNS_MAX_COMBINATIONS, Test};

/// A filter as an SNS filter policy.
#[derive(Debug, Clone, PartialEq)]
pub struct SnsPolicy {
    /// The `FilterPolicy` document.
    pub policy: Value,
    /// Its combinations of values, as SNS counts them against its limit.
    pub combinations: usize,
    /// How many attributes it names, against SNS's limit of keys.
    pub keys: usize,
}

pub(crate) fn render(expr: &Expr) -> Result<SnsPolicy, Error> {
    let mut alternatives = Vec::new();
    let mut combinations = 0;
    let mut keys = BTreeSet::new();
    for term in dnf(expr)? {
        let (policy, count) = conjunction(&term)?;
        combinations += count;
        keys.extend(policy.keys().cloned());
        alternatives.push(Value::Object(policy));
    }
    let policy = if alternatives.len() == 1 {
        alternatives.pop().expect("one")
    } else {
        json!({ "$or": alternatives })
    };
    Ok(SnsPolicy {
        policy,
        combinations,
        keys: keys.len(),
    })
}

fn too_complex() -> Error {
    Error::new(format!(
        "the filter is too complex for Amazon SNS: it has more than {SNS_MAX_COMBINATIONS} \
         combinations of tests that must all hold, and SNS takes at most \
         {SNS_MAX_COMBINATIONS} combinations of values"
    ))
}

/// The alternatives of tests that must all hold, which `expr` is the OR of.
/// Each alternative is at least one combination, so more than SNS takes is
/// an error before they are all made.
fn dnf(expr: &Expr) -> Result<Vec<Vec<&Test>>, Error> {
    match expr {
        Expr::Test(test) => Ok(vec![vec![test]]),
        Expr::AnyOf(exprs) => {
            let mut out = Vec::new();
            for expr in exprs {
                out.extend(dnf(expr)?);
                if out.len() > SNS_MAX_COMBINATIONS {
                    return Err(too_complex());
                }
            }
            Ok(out)
        }
        Expr::AllOf(exprs) => {
            let mut acc: Vec<Vec<&Test>> = vec![Vec::new()];
            for expr in exprs {
                let terms = dnf(expr)?;
                if acc.len() * terms.len() > SNS_MAX_COMBINATIONS {
                    return Err(too_complex());
                }
                acc = acc
                    .iter()
                    .flat_map(|prefix| {
                        terms.iter().map(move |term| {
                            let mut joined = prefix.clone();
                            joined.extend(term.iter().copied());
                            joined
                        })
                    })
                    .collect();
            }
            Ok(acc)
        }
    }
}

/// The policy for tests that must all hold, and its combinations.
fn conjunction(tests: &[&Test]) -> Result<(Map<String, Value>, usize), Error> {
    // By attribute, in the order they first appear.
    let mut groups: Vec<(&str, Vec<&Test>)> = Vec::new();
    for &test in tests {
        match groups.iter_mut().find(|(name, _)| *name == test.attribute) {
            Some((_, group)) if group.contains(&test) => {}
            Some((_, group)) => group.push(test),
            None => groups.push((&test.attribute, vec![test])),
        }
    }

    let mut policy = Map::new();
    let mut combinations = 1;
    for (name, group) in groups {
        let present = group
            .iter()
            .find(|t| t.condition == Condition::Present && !t.negated);
        let absent = group
            .iter()
            .find(|t| t.condition == Condition::Present && t.negated);
        let values: Vec<&&Test> = group
            .iter()
            .filter(|t| t.condition != Condition::Present)
            .collect();
        if let [first, second, ..] = values.as_slice() {
            return Err(Error::new(format!(
                "`{first}` and `{second}` must both hold, and Amazon SNS cannot test one \
                 attribute twice where both tests must hold"
            )));
        }
        let matchers = match (values.first(), present, absent) {
            (_, Some(present), Some(absent)) => {
                return Err(Error::new(format!(
                    "`{present}` and `{absent}` must both hold, which they never do"
                )));
            }
            (Some(test), _, Some(absent)) if !test.negated => {
                return Err(Error::new(format!(
                    "`{test}` and `{absent}` must both hold, which they never do"
                )));
            }
            // Without the attribute, a negated test holds.
            (_, None, Some(_)) => vec![json!({ "exists": false })],
            (None, Some(_), None) => vec![json!({ "exists": true })],
            (Some(test), present, None) => matchers(test, present.is_some()),
            (None, None, None) => unreachable!("a group has a test"),
        };
        combinations *= matchers.len();
        policy.insert(name.to_string(), Value::Array(matchers));
    }
    Ok((policy, combinations))
}

/// The matchers for a test of a value, where the attribute must be present
/// when `present`.
fn matchers(test: &Test, present: bool) -> Vec<Value> {
    let mut out = match (&test.condition, test.negated) {
        (Condition::In(values), false) => values.iter().map(|v| json!(v)).collect(),
        (Condition::HasPrefix(prefix), false) => vec![json!({ "prefix": prefix })],
        (Condition::In(values), true) => vec![json!({ "anything-but": values })],
        (Condition::HasPrefix(prefix), true) => {
            vec![json!({ "anything-but": { "prefix": prefix } })]
        }
        (Condition::Present, _) => unreachable!("presence is not a value's test"),
    };
    if test.negated && !present {
        out.push(json!({ "exists": false }));
    }
    out
}
