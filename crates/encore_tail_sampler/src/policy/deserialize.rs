use serde::{Deserialize, Deserializer, de::Error};

use super::{SamplingPolicy, SamplingRule};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rules {
    rules: Vec<RuleObject>,
}

#[derive(Deserialize)]
#[serde(transparent)]
struct RuleObject(#[serde(deserialize_with = "object")] SamplingRule);

// Derived structs also accept positional arrays; require maps for rule objects.
pub(super) fn object<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    input: D,
) -> Result<T, D::Error> {
    use serde::de::{MapAccess, Visitor, value::MapAccessDeserializer};
    struct Object<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> Visitor<'de> for Object<T> {
        type Value = T;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an object")
        }
        fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<T, M::Error> {
            T::deserialize(MapAccessDeserializer::new(map))
        }
    }
    input.deserialize_map(Object(std::marker::PhantomData))
}

pub(super) fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    input: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(input).map(Some)
}

impl<'de> Deserialize<'de> for SamplingPolicy {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        let Rules { rules } = object(input)?;
        Self::new(rules.into_iter().map(|RuleObject(rule)| rule).collect())
            .map_err(D::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn json_rules_share_complexity_and_utf8_budgets() {
        let make = |field: &str, value: &str, count| {
            let clause = json!({"comparison":{"field":field,"op":"eq","value":value}});
            json!({"rules":[{"filter":{"and":vec![clause;count]},"rate":0},{"rate":1}]}).to_string()
        };
        let accepts = |json: String| serde_json::from_str::<SamplingPolicy>(&json).is_ok();
        assert!(accepts(make("scope.name", "a", 253)));
        assert!(!accepts(make("scope.name", "a", 254)));
        let field = "span.attributes.x";
        let value = "é".repeat((16384 - 2 * field.len()) / 4);
        assert!(accepts(make(field, &value, 2)));
        assert!(!accepts(make(field, &(value + "é"), 2)));
    }
}
