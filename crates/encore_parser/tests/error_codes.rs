//! Invariants for the error-code registry (`crate::ir::errors`).
//!
//! The `include_str!`s in the registry already make a missing `common.md` or a
//! missing `examples` language file a *compile* error. These tests cover the
//! invariants the compiler can't: code-string shape and uniqueness, language
//! applicability across all four SDKs, markdown structure, cross-references,
//! orphaned files on disk, and MCP response-size budgets.

use std::collections::HashSet;
use std::path::Path;

use encore_parser::Lang;
use encore_parser::ir::{ErrorCode, split_related_section};
use encore_parser::render::explain_markdown;

const LANGS: &[Lang] = &[Lang::TypeScript, Lang::Go, Lang::Rust, Lang::Python];

fn lang_heading(lang: Lang) -> &'static str {
    match lang {
        Lang::TypeScript => "## TypeScript",
        Lang::Go => "## Go",
        Lang::Rust => "## Rust",
        Lang::Python => "## Python",
    }
}

fn lang_file(lang: Lang) -> &'static str {
    match lang {
        Lang::TypeScript => "typescript.md",
        Lang::Go => "go.md",
        Lang::Rust => "rust.md",
        Lang::Python => "python.md",
    }
}

#[test]
fn codes_are_well_formed_and_unique() {
    let mut seen = HashSet::new();
    for code in ErrorCode::ALL {
        let s = code.as_str();
        assert!(
            s.len() == 7 && s.starts_with("ENC") && s[3..].chars().all(|c| c.is_ascii_digit()),
            "code {s:?} must match ENC####"
        );
        assert!(seen.insert(s), "duplicate error code {s:?}");
        assert!(!code.title().is_empty(), "{s} has an empty title");
        assert!(code.url().ends_with(s), "{s} url should end with its code");
    }
}

#[test]
fn every_code_has_a_well_formed_common_explanation() {
    for code in ErrorCode::ALL {
        let common = code.common_explanation();
        assert!(
            !common.trim().is_empty(),
            "{} has an empty common.md",
            code.as_str()
        );
        assert!(
            common.starts_with("# "),
            "{}/common.md must start with an `# H1` title",
            code.as_str()
        );
    }
}

#[test]
fn tailored_explanations_only_exist_for_applicable_languages() {
    for code in ErrorCode::ALL {
        for &lang in LANGS {
            if let Some(extra) = code.lang_explanation(lang) {
                assert!(
                    code.langs().contains(&lang),
                    "{} has a {lang:?} explanation but does not apply to {lang:?}",
                    code.as_str()
                );
                let expected = lang_heading(lang);
                assert!(
                    extra.trim_start().starts_with(expected),
                    "{}/{} must start with `{expected}`",
                    code.as_str(),
                    lang_file(lang)
                );
            }
        }
    }
}

#[test]
fn explanation_includes_the_common_body_and_any_tailored_section() {
    for code in ErrorCode::ALL {
        let (before, related) = split_related_section(code.common_explanation());
        for &lang in LANGS {
            let full = code.explanation(lang);
            assert!(
                full.contains(before.trim()),
                "{} explanation for {lang:?} dropped the common body",
                code.as_str()
            );
            if let Some(rel) = related {
                assert!(
                    full.contains(rel.trim()),
                    "{} explanation for {lang:?} dropped the Related section",
                    code.as_str()
                );
            }
            if let Some(extra) = code.lang_explanation(lang) {
                let extra_pos = full.find(extra.trim()).unwrap_or_else(|| {
                    panic!(
                        "{} explanation for {lang:?} dropped its tailored section",
                        code.as_str()
                    )
                });
                if let Some(rel) = related {
                    let rel_pos = full.find(rel.trim()).unwrap();
                    assert!(
                        extra_pos < rel_pos,
                        "{} explanation for {lang:?} placed examples after `## Related`",
                        code.as_str()
                    );
                }
            }
        }
    }
}

#[test]
fn no_unregistered_markdown_files_on_disk() {
    let errors_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ir/errors");
    for code in ErrorCode::ALL {
        let dir = errors_dir.join(code.as_str());
        for &lang in LANGS {
            let file = dir.join(lang_file(lang));
            if file.exists() {
                assert!(
                    code.lang_explanation(lang).is_some(),
                    "{}/{} exists on disk but `{lang:?}` is missing from `examples` in errors.rs",
                    code.as_str(),
                    lang_file(lang)
                );
            }
        }
    }
}

#[test]
fn every_enc_cross_reference_resolves() {
    let check_text = |where_: &str, text: &str| {
        let bytes = text.as_bytes();
        let mut i = 0;
        while i + 7 <= bytes.len() {
            if &bytes[i..i + 3] == b"ENC" && bytes[i + 3..i + 7].iter().all(|b| b.is_ascii_digit())
            {
                let before_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
                let after_ok = i + 7 == bytes.len() || !bytes[i + 7].is_ascii_alphanumeric();
                if before_ok && after_ok {
                    let candidate = &text[i..i + 7];
                    assert!(
                        ErrorCode::from_code(candidate).is_some(),
                        "{where_} references unknown error code {candidate}"
                    );
                }
            }
            i += 1;
        }
    };

    for code in ErrorCode::ALL {
        check_text(
            &format!("{}/common.md", code.as_str()),
            code.common_explanation(),
        );
        for &lang in LANGS {
            if let Some(extra) = code.lang_explanation(lang) {
                check_text(&format!("{}/{}", code.as_str(), lang_file(lang)), extra);
            }
        }
    }
}

#[test]
fn explain_markdown_fits_mcp_response_budget() {
    // Matches `MAX_TEXT` (24 KiB) in `encore_cli::daemon::mcp`.
    const MAX_MCP_BYTES: usize = 24 * 1024;
    for code in ErrorCode::ALL {
        for &lang in LANGS {
            let md = explain_markdown(*code, lang);
            assert!(
                md.len() <= MAX_MCP_BYTES,
                "{} ({lang:?}) markdown explanation is {} bytes (limit {MAX_MCP_BYTES})",
                code.as_str(),
                md.len()
            );
        }
    }
}

/// The codes expose rules report keep their numbers: a gateway nobody
/// declared (`ENC0022`), an endpoint exposed without naming a gateway
/// (`ENC0028`), two routes a gateway can't share (`ENC0029`), and a rule
/// that can't be resolved (`ENC0068`).
#[test]
fn expose_rule_codes_keep_their_numbers() {
    for (code, s) in [
        (ErrorCode::UnknownGateway, "ENC0022"),
        (ErrorCode::DefaultGateway, "ENC0028"),
        (ErrorCode::ConflictingGatewayRoutes, "ENC0029"),
        (ErrorCode::InvalidExposeRule, "ENC0068"),
    ] {
        assert_eq!(code.as_str(), s);
        assert!(ErrorCode::ALL.contains(&code), "{s}");
    }
}
