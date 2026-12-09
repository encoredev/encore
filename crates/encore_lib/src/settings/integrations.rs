//! The optional integrations a build compiles into an app's runtime: a cloud's
//! clients. Named `category:name` (`cloud:aws`), chosen by `encore build
//! --include` or the `build.include` setting.

use std::collections::BTreeSet;
use std::fmt;

/// An optional integration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Integration {
    /// `cloud:aws`: S3 buckets, SNS/SQS Pub/Sub, CloudWatch metrics.
    Aws,
    /// `cloud:gcp`: GCS buckets, GCP Pub/Sub, Cloud Monitoring metrics.
    Gcp,
}

impl Integration {
    pub const ALL: [Integration; 2] = [Integration::Aws, Integration::Gcp];

    pub fn category(self) -> &'static str {
        match self {
            Integration::Aws | Integration::Gcp => "cloud",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Integration::Aws => "aws",
            Integration::Gcp => "gcp",
        }
    }
}

impl fmt::Display for Integration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.category(), self.name())
    }
}

/// A spec that names no integration.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum IntegrationError {
    #[error(
        "unknown integration {0:?}: expected `all`, `none`, or one of {}",
        known()
    )]
    Unknown(String),
    #[error("`none` cannot be combined with other integrations")]
    NoneWithOthers,
}

fn known() -> String {
    let names: Vec<String> = Integration::ALL.iter().map(|i| format!("`{i}`")).collect();
    names.join(", ")
}

/// Reads integration specs, each `all`, `none` or `category:name`, and each of
/// those possibly a comma-separated
/// list. `all` is every integration; `none` is none and stands alone.
pub fn parse_integrations<S: AsRef<str>>(
    specs: impl IntoIterator<Item = S>,
) -> Result<BTreeSet<Integration>, IntegrationError> {
    let mut out = BTreeSet::new();
    let mut none = false;
    let mut count = 0;
    for spec in specs {
        for spec in spec
            .as_ref()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            count += 1;
            match spec {
                "all" => out.extend(Integration::ALL),
                "none" => none = true,
                _ => {
                    let (category, name) = spec
                        .split_once(':')
                        .ok_or_else(|| IntegrationError::Unknown(spec.to_string()))?;
                    let integration = Integration::ALL
                        .into_iter()
                        .find(|i| i.category() == category && i.name() == name)
                        .ok_or_else(|| IntegrationError::Unknown(spec.to_string()))?;
                    out.insert(integration);
                }
            }
        }
    }
    if none && count > 1 {
        return Err(IntegrationError::NoneWithOthers);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Integration::*;

    fn parse(specs: &[&str]) -> Result<Vec<Integration>, IntegrationError> {
        parse_integrations(specs).map(|set| set.into_iter().collect())
    }

    #[test]
    fn integrations_are_named_by_category() {
        assert_eq!(parse(&["cloud:aws"]), Ok(vec![Aws]));
        assert_eq!(parse(&["cloud:gcp", "cloud:aws"]), Ok(vec![Aws, Gcp]));
        assert_eq!(parse(&["cloud:gcp,cloud:aws"]), Ok(vec![Aws, Gcp]));
        assert_eq!(parse(&["cloud:aws", "cloud:aws"]), Ok(vec![Aws]));
    }

    #[test]
    fn all_and_none() {
        assert_eq!(parse(&["all"]), Ok(Integration::ALL.to_vec()));
        assert_eq!(parse(&["all", "cloud:aws"]), Ok(Integration::ALL.to_vec()));
        assert_eq!(parse(&["none"]), Ok(vec![]));
        assert_eq!(parse(&[]), Ok(vec![]));
        assert_eq!(
            parse(&["none", "cloud:aws"]),
            Err(IntegrationError::NoneWithOthers)
        );
    }

    #[test]
    fn an_unknown_or_miscategorized_integration_is_an_error() {
        for spec in [
            "aws",
            "cloud:azure",
            "cloud:datadog",
            "observability:datadog",
            "cloud",
        ] {
            assert_eq!(
                parse(&[spec]),
                Err(IntegrationError::Unknown(spec.to_string())),
                "{spec}"
            );
        }
        let message = parse(&["cloud:azure"]).unwrap_err().to_string();
        assert!(
            message.contains("one of `cloud:aws`, `cloud:gcp`"),
            "{message}"
        );
    }

    #[test]
    fn integrations_print_as_they_are_named() {
        assert_eq!(Gcp.to_string(), "cloud:gcp");
    }
}
