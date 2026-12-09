//! Parsing the `<app-id>#<worktree-name>` reference used to address a specific
//! worktree of an app.
//!
//! A bare `<app-id>` (no `#`) refers to the app's `"default"` worktree.

use crate::daemon::run::namespace::DEFAULT_WORKTREE;

/// A parsed worktree reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppRef {
    /// The app id (platform or local id).
    pub app_id: String,
    /// The worktree/workspace name (`"default"` when the reference omits it).
    pub worktree: String,
}

/// An error parsing an [`AppRef`].
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ParseError {
    /// The reference was empty.
    #[error("empty app reference")]
    Empty,
    /// The reference had an empty app-id or worktree segment.
    #[error("invalid app reference {0:?}; expected \"<app-id>#<worktree-name>\"")]
    Malformed(String),
}

/// Parses an `<app-id>#<worktree-name>` reference. A bare `<app-id>` resolves to
/// the app's `"default"` worktree. Both segments must be non-empty.
pub fn parse(reference: &str) -> Result<AppRef, ParseError> {
    let reference = reference.trim();
    if reference.is_empty() {
        return Err(ParseError::Empty);
    }
    match reference.split_once('#') {
        // Both segments present and non-empty.
        Some((app_id, worktree)) if !app_id.is_empty() && !worktree.is_empty() => Ok(AppRef {
            app_id: app_id.to_string(),
            worktree: worktree.to_string(),
        }),
        // A `#` with an empty side ("#wt", "app#", "#").
        Some(_) => Err(ParseError::Malformed(reference.to_string())),
        // No `#`: a bare app id targeting the default worktree.
        None => Ok(AppRef {
            app_id: reference.to_string(),
            worktree: DEFAULT_WORKTREE.to_string(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_reference() {
        assert_eq!(
            parse("my-app-ab12#feature-x").unwrap(),
            AppRef {
                app_id: "my-app-ab12".to_string(),
                worktree: "feature-x".to_string(),
            }
        );
    }

    #[test]
    fn bare_app_id_targets_default_worktree() {
        assert_eq!(
            parse("  my-app-ab12  ").unwrap(),
            AppRef {
                app_id: "my-app-ab12".to_string(),
                worktree: DEFAULT_WORKTREE.to_string(),
            }
        );
    }

    #[test]
    fn rejects_empty_and_empty_segments() {
        assert_eq!(parse(""), Err(ParseError::Empty));
        assert_eq!(parse("   "), Err(ParseError::Empty));
        assert!(matches!(parse("#wt"), Err(ParseError::Malformed(_))));
        assert!(matches!(parse("app#"), Err(ParseError::Malformed(_))));
        assert!(matches!(parse("#"), Err(ParseError::Malformed(_))));
    }
}
