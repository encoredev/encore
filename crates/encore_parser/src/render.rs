//! Rustc-style terminal rendering of [`Diagnostic`]s.
//!
//! Lives in the library (rather than in the `encore-parse` binary) so that
//! every consumer that surfaces diagnostics on a terminal — the CLI, the
//! daemon's run output — formats them identically.

use annotate_snippets::renderer::DecorStyle;
use annotate_snippets::{Annotation, AnnotationKind, Group, Level, Renderer, Snippet};

use crate::FileInput;
use crate::ir::{Diagnostic, ErrorCode, Lang, Severity, SourceRange};

/// Renders diagnostics rustc-style: the message as a titled header carrying the
/// `ENC####` code, followed by source snippets with carets/underlines pointing
/// at the offending code. Diagnostics with no range degrade to a title-only
/// header.
pub struct DiagnosticRenderer {
    renderer: Renderer,
    /// Attach each code's doc URL as an OSC-8 terminal hyperlink. Only safe
    /// when the output goes to a TTY — in a pipe the escape sequence leaks
    /// into the bytes.
    link: bool,
}

impl DiagnosticRenderer {
    /// Styled, Unicode, hyperlinked output for writing directly to a TTY.
    pub fn styled() -> Self {
        Self {
            renderer: Renderer::styled().decor_style(DecorStyle::Unicode),
            link: true,
        }
    }

    /// Plain ASCII output without hyperlinks, for pipes, logs, and CI.
    pub fn plain() -> Self {
        Self {
            renderer: Renderer::plain().decor_style(DecorStyle::Ascii),
            link: false,
        }
    }

    /// Render one diagnostic against the files it points into. `files` is
    /// indexed by the diagnostic's `file_id`, i.e. it must be in the same
    /// order the files were handed to [`crate::build_workspace`].
    pub fn render(&self, d: &Diagnostic, files: &[FileInput]) -> String {
        let level = match d.severity {
            Severity::Error => Level::ERROR,
            Severity::Warning => Level::WARNING,
        };

        // The diagnostic's own range, then any `related` notes. (The enclosing
        // `context` region is not an annotation — it only widens the displayed
        // window below, so its lines show as plain context.)
        let mut sites: Vec<Site> = Vec::new();
        if let Some(r) = &d.range {
            sites.push(Site {
                file_id: r.file_id,
                lo: r.lo,
                hi: r.hi,
                primary: true,
                label: d.label.as_deref(),
                context: d.context,
            });
        }
        for note in &d.related {
            if let Some(r) = &note.range {
                sites.push(Site {
                    file_id: r.file_id,
                    lo: r.lo,
                    hi: r.hi,
                    primary: false,
                    label: Some(&note.message),
                    context: note.context,
                });
            }
        }

        let mut title = level.primary_title(&d.message).id(d.code.as_str());
        if self.link {
            title = title.id_url(d.code.url());
        }

        if sites.is_empty() {
            return self.renderer.render(&[Group::with_title(title)]);
        }

        // Distinct files, in first-seen order (primary file leads), with their
        // display paths held alongside so the snippets can borrow them.
        let mut file_order: Vec<u32> = Vec::new();
        for s in &sites {
            if !file_order.contains(&s.file_id) {
                file_order.push(s.file_id);
            }
        }
        let path_strings: Vec<String> = file_order
            .iter()
            .map(|&fid| {
                files
                    .get(fid as usize)
                    .map(|f| f.path.clone())
                    .unwrap_or_else(|| format!("file#{fid}"))
            })
            .collect();

        // A single snippet per file keeps the path and folding between
        // distant sites. Only build a source map over the lines it can show.
        let mut group = Group::with_title(title);
        for (i, &fid) in file_order.iter().enumerate() {
            let Some(text) = files.get(fid as usize).map(|f| f.text.as_str()) else {
                continue;
            };
            let sites = sites.iter().filter(|s| s.file_id == fid);
            let (start, end, line) = snippet_bounds(text, sites.clone());
            let mut snippet = Snippet::source(&text[start..end])
                .path(path_strings[i].as_str())
                .line_start(line)
                .fold(true);
            for s in sites {
                // Keep the enclosing context lines visible without marking them.
                if let Some(c) = s.context {
                    let (lo, hi) = clamp_span(text, c.lo, c.hi);
                    snippet =
                        snippet.annotation(AnnotationKind::Visible.span(lo - start..hi - start));
                }
                let (lo, hi) = clamp_span(text, s.lo, s.hi);
                snippet = snippet.annotation(annotation(s, lo - start, hi - start));
            }
            group = group.element(snippet);
        }

        self.renderer.render(&[group])
    }
}

/// The rustc-style trailer pointing at the offline explainer, listing the
/// distinct error codes seen, or `None` when there are no diagnostics. The CLI
/// and daemon both surface it after rendering a batch of diagnostics so users
/// know `encore explain ENC####` exists.
pub fn explain_footer(diagnostics: &[Diagnostic]) -> Option<String> {
    let mut codes: Vec<&str> = diagnostics.iter().map(|d| d.code.as_str()).collect();
    codes.sort_unstable();
    codes.dedup();
    let first = *codes.first()?;
    Some(if codes.len() == 1 {
        format!("For more information about this error, try `encore explain {first}`.")
    } else {
        format!(
            "Some errors have detailed explanations: {}.\n\
             For more information about an error, try `encore explain {first}`.",
            codes.join(", ")
        )
    })
}

/// One annotated location within a diagnostic, resolved to a concrete file.
struct Site<'a> {
    file_id: u32,
    lo: u32,
    hi: u32,
    /// Whether this is the diagnostic's own range (underlined as primary) or a
    /// secondary `related` note (underlined as context).
    primary: bool,
    label: Option<&'a str>,
    /// An enclosing region to reveal as plain context lines around this site.
    context: Option<SourceRange>,
}

/// Keep complete lines around all annotations and visible context. The
/// renderer resolves both endpoints, even when the end starts a new line.
/// Keep the preceding line too so a point at EOF after a final newline
/// still lands on the last line of the file.
fn snippet_bounds<'a>(
    text: &str,
    sites: impl Iterator<Item = &'a Site<'a>>,
) -> (usize, usize, usize) {
    let mut lo = text.len();
    let mut hi = 0;
    for site in sites {
        let (start, end) = clamp_span(text, site.lo, site.hi);
        lo = lo.min(start);
        hi = hi.max(end);
        if let Some(c) = site.context {
            let (start, end) = clamp_span(text, c.lo, c.hi);
            lo = lo.min(start);
            hi = hi.max(end);
        }
    }
    let start = text[..lo]
        .rmatch_indices('\n')
        .nth(1)
        .map_or(0, |(i, _)| i + 1);
    let end = text[hi..].find('\n').map_or(text.len(), |i| hi + i + 1);
    let line = 1 + memchr::memchr_iter(b'\n', &text.as_bytes()[..start]).count();
    (start, end, line)
}

/// Build an annotation for a site, mapped into a snippet at byte range `lo..hi`.
fn annotation<'a>(site: &Site<'a>, lo: usize, hi: usize) -> Annotation<'a> {
    let kind = if site.primary {
        AnnotationKind::Primary
    } else {
        AnnotationKind::Context
    };
    let mut ann = kind.span(lo..hi);
    if let Some(label) = site.label {
        ann = ann.label(label);
    }
    ann
}

/// Clamp a byte range to `text`'s bounds and to char boundaries, so a stray or
/// stale offset can never panic the snippet renderer.
fn clamp_span(text: &str, lo: u32, hi: u32) -> (usize, usize) {
    let len = text.len();
    let mut lo = (lo as usize).min(len);
    let mut hi = (hi as usize).min(len);
    if hi < lo {
        std::mem::swap(&mut lo, &mut hi);
    }
    while lo > 0 && !text.is_char_boundary(lo) {
        lo -= 1;
    }
    while hi < len && !text.is_char_boundary(hi) {
        hi += 1;
    }
    (lo, hi)
}

// ---------------------------------------------------------------------------
// Error-code explanations (`encore explain ENC####`)
// ---------------------------------------------------------------------------

/// Renders an error code's extended explanation for the terminal, the way
/// `rustc --explain` does: a header line with the code and its docs URL,
/// followed by the explanation markdown rendered to styled text.
///
/// `color` enables ANSI styling (bold headings, a code-block gutter, colored
/// inline code, OSC-8 links); with it off the output is clean plain text safe
/// to pipe. The explanation's own markdown vocabulary is small and fixed
/// (headings, fenced code blocks, list items, inline code, the odd link), so
/// this renders that subset directly rather than pulling in a markdown engine.
pub fn explain(code: ErrorCode, lang: Lang, color: bool) -> String {
    let s = Style::new(color);
    let mut out = String::new();
    // Header: "ENC#### — title" then the docs URL, mirroring the diagnostic
    // header. The explanation body's own leading `# Title` is dropped below so
    // it doesn't repeat this line.
    out.push_str(&format!(
        "{}\n",
        s.bold
            .apply_to(format!("{} — {}", code.as_str(), code.title()))
    ));
    out.push_str(&format!("{}\n\n", s.dim.apply_to(code.url())));
    out.push_str(&render_markdown(&code.explanation(lang), &s));
    out
}

/// Renders an error code's extended explanation as clean Markdown, suitable
/// for LLMs and MCP `docs_get` responses: a header with the code, title,
/// documentation URL, and applicable languages, followed by the full markdown
/// explanation (preserving headings, fenced code blocks with language tags,
/// inline code, and links).
pub fn explain_markdown(code: ErrorCode, lang: Lang) -> String {
    let explanation = code.explanation(lang);
    let mut lines = explanation.lines().peekable();
    while lines.peek().is_some_and(|l| l.trim().is_empty()) {
        lines.next();
    }
    let title = if let Some(h1) = lines.peek().and_then(|l| l.strip_prefix("# ")) {
        let t = h1.trim().to_string();
        lines.next();
        while lines.peek().is_some_and(|l| l.trim().is_empty()) {
            lines.next();
        }
        t
    } else {
        code.title().to_string()
    };

    let body: String = lines.collect::<Vec<_>>().join("\n");
    let langs: Vec<&str> = code
        .langs()
        .iter()
        .map(|l| match l {
            Lang::TypeScript => "TypeScript",
            Lang::Go => "Go",
            Lang::Rust => "Rust",
            Lang::Python => "Python",
        })
        .collect();

    let mut out = format!("# {}: {title}\n\n", code.as_str());
    out.push_str(&format!("> Documentation: {}\n", code.url()));
    let retired =
        code.title().contains("(retired)") || code.title().contains("(no longer reported)");
    if retired {
        out.push_str("> Status: Retired (no longer reported by current versions of Encore)\n\n");
    } else if !langs.is_empty() {
        out.push_str(&format!("> Applies to: {}\n\n", langs.join(", ")));
    } else {
        out.push('\n');
    }
    out.push_str(body.trim_end());
    out.push('\n');
    out
}

/// Terminal styling for a render, resolved once.
///
/// Thin wrapper over [`console::Style`] so the escapes and their resets are the
/// crate's problem rather than ours — an unbalanced reset bleeds into the rest
/// of the terminal, and hand-written `format!`s are how that happens. `color`
/// is kept alongside them for the two places that need a different *shape*
/// rather than a different style: the code-block gutter and hyperlinks.
struct Style {
    color: bool,
    bold: console::Style,
    italic: console::Style,
    dim: console::Style,
    code: console::Style,
}

impl Style {
    fn new(color: bool) -> Self {
        // `force_styling` pins the decision to the caller's `color` flag rather
        // than letting `console` re-derive it from this process's streams: the
        // CLI has already decided, and the daemon cannot see the terminal at all.
        Style {
            color,
            bold: console::Style::new().bold().force_styling(color),
            italic: console::Style::new().italic().force_styling(color),
            dim: console::Style::new().dim().force_styling(color),
            code: console::Style::new().cyan().force_styling(color),
        }
    }
}

/// Render the supported markdown subset to styled terminal text.
fn render_markdown(md: &str, s: &Style) -> String {
    let mut out = String::new();
    let mut lines = md.lines().peekable();

    // Drop a leading `# Heading`: by convention each explanation opens with its
    // title, which the header line already shows.
    while lines.peek().is_some_and(|l| l.trim().is_empty()) {
        lines.next();
    }
    if lines.peek().is_some_and(|l| l.starts_with("# ")) {
        lines.next();
        while lines.peek().is_some_and(|l| l.trim().is_empty()) {
            lines.next();
        }
    }

    let mut in_code = false;
    for line in lines {
        // A fence opens or closes a code block; the language tag is ignored.
        if line.trim_start().starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if in_code {
            // A dim gutter bar in color mode; a plain 4-space indent otherwise
            // (which also keeps piped output valid markdown).
            if s.color {
                out.push_str(&format!("{} {line}\n", s.dim.apply_to("│")));
            } else {
                out.push_str(&format!("    {line}\n"));
            }
            continue;
        }
        if let Some(h) = line
            .strip_prefix("#### ")
            .or_else(|| line.strip_prefix("### "))
            .or_else(|| line.strip_prefix("## "))
            .or_else(|| line.strip_prefix("# "))
        {
            out.push_str(&format!("{}\n", s.bold.apply_to(inline(h, s))));
        } else if let Some(quote) = line
            .strip_prefix("> ")
            .or_else(|| (line == ">").then_some(""))
        {
            if s.color {
                out.push_str(&format!("{} {}\n", s.dim.apply_to("│"), inline(quote, s)));
            } else if quote.is_empty() {
                out.push_str(">\n");
            } else {
                out.push_str(&format!("> {}\n", inline(quote, s)));
            }
        } else if let Some((indent, item)) = split_bullet(line) {
            out.push_str(&format!(
                "{indent}{} {}\n",
                s.dim.apply_to("•"),
                inline(item, s)
            ));
        } else {
            out.push_str(&inline(line, s));
            out.push('\n');
        }
    }
    out
}

/// Match a top-level or indented `- ` bullet item, returning `(indent, body)`.
fn split_bullet(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim_start_matches(' ');
    let item = trimmed.strip_prefix("- ")?;
    let indent = &line[..line.len() - trimmed.len()];
    Some((indent, item))
}

/// Apply inline markdown — `` `code` `` spans, `**bold**`, `*italic*`, and
/// `[text](url)` links — within a single line of prose.
fn inline(text: &str, s: &Style) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find(['`', '[', '*']) {
        out.push_str(&rest[..start]);
        rest = &rest[start..];

        if let Some(after) = rest.strip_prefix('`') {
            if let Some(end) = after.find('`') {
                out.push_str(&format!("{}", s.code.apply_to(&after[..end])));
                rest = &after[end + 1..];
                continue;
            }
        } else if let Some((label, url, tail)) = parse_link(rest) {
            if s.color {
                // OSC-8 hyperlink: the label is clickable, the URL hidden.
                out.push_str(&format!("\x1b]8;;{url}\x1b\\{label}\x1b]8;;\x1b\\"));
            } else {
                out.push_str(&format!("{label} ({url})"));
            }
            rest = tail;
            continue;
        } else if let Some(after) = rest.strip_prefix("**") {
            if let Some(end) = after.find("**")
                && end > 0
                && !after.starts_with(' ')
                && !after[..end].ends_with(' ')
            {
                let inner = inline(&after[..end], s);
                out.push_str(&format!("{}", s.bold.apply_to(inner)));
                rest = &after[end + 2..];
                continue;
            }
        } else if let Some(after) = rest.strip_prefix('*') {
            // Only treat as italic when not followed by space or `*`, and closed
            // by a matching `*` that isn't preceded by space or followed by `*`.
            let prev_is_ident = out
                .chars()
                .last()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
            if !prev_is_ident
                && !after.starts_with([' ', '*'])
                && let Some(end) = find_italic_close(after)
            {
                let inner = inline(&after[..end], s);
                out.push_str(&format!("{}", s.italic.apply_to(inner)));
                rest = &after[end + 1..];
                continue;
            }
        }

        // Not a real construct — emit the delimiter literally and continue.
        let mut chars = rest.chars();
        let c = chars.next().unwrap();
        out.push(c);
        rest = chars.as_str();
    }
    out.push_str(rest);
    out
}

/// Find the closing `*` of an `*italic*` span (not preceded by space, not part
/// of `**`, and not inside inline code backticks).
fn find_italic_close(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut in_code = false;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'`' => in_code = !in_code,
            b'*' if !in_code => {
                let next_star = bytes.get(i + 1) == Some(&b'*');
                let prev_space = i == 0 || bytes[i - 1] == b' ';
                if next_star {
                    i += 2;
                    continue;
                }
                if !prev_space {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Parse a `[label](url)` link at the start of `s`, returning the label, URL,
/// and the unconsumed tail.
fn parse_link(s: &str) -> Option<(&str, &str, &str)> {
    let close = s.find("](")?;
    let label = &s[1..close];
    let after = &s[close + 2..];
    let paren = after.find(')')?;
    Some((label, &after[..paren], &after[paren + 1..]))
}

#[cfg(test)]
mod snippet_tests {
    use super::*;

    #[test]
    fn clipped_snippets_keep_line_numbers_context_and_related_locations() {
        let text = format!(
            "{}// context\r\nconst café = 1;\r\n{}old\r\n{}",
            "// skip\r\n".repeat(98),
            "// gap\r\n".repeat(12),
            "// tail\r\n".repeat(50)
        );
        let at = |s: &str| {
            let lo = text.find(s).unwrap() as u32;
            SourceRange::new(0, lo, lo + s.len() as u32)
        };
        let d = Diagnostic::error(ErrorCode::DuplicateResource, "duplicate", Some(at("café")))
            .with_context(SourceRange::new(0, at("// context").lo, at("1;").hi))
            .with_note("previous", Some(at("old")), None);
        let files = [FileInput::typescript("app.ts", text)];
        let rendered = DiagnosticRenderer::plain().render(&d, &files);
        assert!(rendered.contains("app.ts:100:7"), "{rendered}");
        assert!(rendered.contains("99 | // context"), "{rendered}");
        assert!(rendered.contains("113 | old"), "{rendered}");
        assert!(!rendered.contains("// tail"));
    }

    #[test]
    fn a_stale_point_after_a_final_newline_stays_on_the_last_line() {
        let files = [FileInput::typescript("app.ts", "one\ntwo\nthree\n")];
        let d = Diagnostic::error(
            ErrorCode::DuplicateResource,
            "duplicate",
            Some(SourceRange::new(0, 100, 100)),
        );
        let rendered = DiagnosticRenderer::plain().render(&d, &files);
        assert!(rendered.contains("app.ts:3:"), "{rendered}");
        assert!(rendered.contains("3 | three"), "{rendered}");
    }
}

#[cfg(test)]
mod explain_tests {
    use super::*;

    const MD: &str = "# Invalid config\n\nUse a `literal` value, see [docs](http://x).\n\n```ts\nconst a = 1;\n```\n\n- first\n- second\n";

    #[test]
    fn plain_strips_markdown_syntax_and_has_no_escapes() {
        let out = render_markdown(MD, &Style::new(false));
        assert!(!out.contains('\x1b'), "plain output must have no escapes");
        assert!(!out.contains("```"), "fences should be removed");
        assert!(!out.contains("# Invalid"), "leading H1 should be dropped");
        // Inline code keeps its text without the backticks.
        assert!(out.contains("a literal value"));
        // Links degrade to "label (url)".
        assert!(out.contains("docs (http://x)"));
        // Code blocks are indented; list items get a bullet.
        assert!(out.contains("    const a = 1;"));
        assert!(out.contains("• first"));
    }

    #[test]
    fn color_styles_headings_and_keeps_no_fences() {
        let out = render_markdown(MD, &Style::new(true));
        assert!(out.contains('\x1b'), "color output should be styled");
        assert!(!out.contains("```"));
        // The code-block gutter bar is present.
        assert!(out.contains('│'));
    }

    #[test]
    fn explain_header_carries_code_and_url() {
        let out = explain(ErrorCode::DuplicateResource, Lang::TypeScript, false);
        assert!(out.contains("ENC0005 — "));
        assert!(out.contains("https://encore.dev/docs/errors/ENC0005"));
        assert!(!out.contains('\x1b'));
    }

    #[test]
    fn renders_subheadings_emphasis_nested_lists_and_blockquotes() {
        let md = "# Title\n\n### Workaround\n\nUse **bold** and *italic* with `a * b`.\n\n- top\n  - nested\n\n> Note: check docs.\n";
        let plain = render_markdown(md, &Style::new(false));
        assert!(!plain.contains("### "));
        assert!(plain.contains("Workaround\n"));
        assert!(plain.contains("Use bold and italic with a * b."));
        assert!(plain.contains("• top\n"));
        assert!(plain.contains("  • nested\n"));
        assert!(plain.contains("> Note: check docs.\n"));
        assert!(!plain.contains('\x1b'));
    }

    #[test]
    fn explain_markdown_preserves_fences_and_metadata() {
        let md = explain_markdown(ErrorCode::DuplicateResource, Lang::TypeScript);
        assert!(md.starts_with("# ENC0005: Duplicate resource\n"));
        assert!(md.contains("> Documentation: https://encore.dev/docs/errors/ENC0005\n"));
        assert!(md.contains("> Applies to: "));
        assert!(md.contains("```ts"));
        assert!(!md.contains('\x1b'));
    }
}
