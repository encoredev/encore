//! Doc comments: the text above a declaration, a field, or a resource.
//!
//! Comments are trivia — they are not in the AST — so they are read off the
//! parse's comment list and matched to a position by line. That makes this the
//! one thing in the layer that needs the source text as well as the tree, which
//! is why it is its own module: the lowering takes a built [`DocComments`] and
//! asks it about positions.
//!
//! Ported from `tsparser`'s `doc_comments_before`, and shared by everything
//! above: the semantic layer's declarations and fields, the API analysis's
//! endpoints, and `encore_parser`'s resources all mean the same thing by "the
//! doc comment on this".

use std::collections::{HashMap, HashSet};

use oxc_ast::ast;
use oxc_span::Span;

/// A module's leading comments, indexed for lookup by position.
#[derive(Debug, Default)]
pub struct DocComments {
    /// Byte offset of the start of each line.
    line_starts: Vec<u32>,
    /// Leading comments, keyed by the start of the token each precedes (oxc's
    /// `Comment::attached_to`), in source order per key.
    leading: HashMap<u32, Vec<CommentInfo>>,
    sensitive: HashSet<u32>,
}

#[derive(Debug)]
struct CommentInfo {
    is_block: bool,
    /// The full comment span, delimiters included.
    span: Span,
    /// The comment's content (delimiters stripped).
    text: String,
}

impl DocComments {
    /// Indexes `program`'s leading comments against `text`.
    pub fn build(text: &str, program: &ast::Program) -> Self {
        let mut leading: HashMap<u32, Vec<CommentInfo>> = HashMap::new();
        let mut sensitive = HashSet::new();
        for c in &program.comments {
            let content = c.content_span().source_text(text);
            if c.is_block() && content.starts_with('*') && content.lines().any(sensitive_tag) {
                // oxc can classify `; /** ... */\n field` as trailing.
                // The marker describes the next token, not the preceding one.
                let tail = &text[c.span.end as usize..];
                let next = text.len() - tail.trim_start().len();
                sensitive.insert(if c.is_leading() {
                    c.attached_to
                } else {
                    next as u32
                });
            }
            if c.is_leading() {
                leading.entry(c.attached_to).or_default().push(CommentInfo {
                    is_block: c.is_block(),
                    span: c.span,
                    text: content.to_string(),
                });
            }
        }
        Self {
            line_starts: compute_line_starts(text),
            leading,
            sensitive,
        }
    }

    /// An index over no comments, for callers that have a tree but no text.
    pub fn none() -> Self {
        Self::default()
    }

    /// Whether JSDoc attached to this token has an `@sensitive` block tag.
    pub(crate) fn marks_sensitive(&self, pos: u32) -> bool {
        self.sensitive.contains(&pos)
    }

    /// The doc comment on the line(s) immediately preceding `pos` (a byte
    /// offset), or `None`.
    pub fn preceding(&self, pos: u32) -> Option<String> {
        let line = self.lookup_line(pos);

        // Comments attach to the token they precede. The node asked about
        // usually isn't that token (`export const x = new Topic(...)` puts the
        // comment on `export`), so fall back to whatever starts the line.
        let candidates = self.leading.get(&pos).or_else(|| {
            let start_pos = self.line_starts.get(line)?;
            self.leading.get(start_pos)
        })?;

        // The candidate list includes all consecutive comments, even across
        // blank lines. Only keep the ones directly attached to the node.
        let mut comments = Vec::new();
        for (i, c) in candidates.iter().rev().enumerate() {
            if i > 0 && c.is_block {
                break;
            }
            let Some(start_pos_ith_line) = line
                .checked_sub(i + 1)
                .and_then(|l| self.line_starts.get(l))
            else {
                break;
            };
            if c.span.end >= *start_pos_ith_line {
                comments.push(c);
            } else {
                break;
            }
            if c.is_block {
                break;
            }
        }

        if comments.is_empty() {
            return None;
        }

        let mut result = String::new();
        for comment in comments.iter().rev() {
            let is_jsdoc = comment.is_block && comment.text.starts_with('*');
            for line in comment.text.lines() {
                let mut trimmed = line.trim();
                if is_jsdoc {
                    if let Some(rest) = trimmed.strip_prefix("/**") {
                        trimmed = rest.trim_start();
                    } else if let Some(rest) = trimmed.strip_prefix("*/") {
                        trimmed = rest.trim_start();
                    } else if let Some(rest) = trimmed.strip_prefix('*') {
                        trimmed = rest.trim_start();
                    }
                }
                result.push_str(trimmed);
                result.push('\n');
            }
        }

        let trimmed = result.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }

    /// The 0-based index of the line containing `pos`.
    fn lookup_line(&self, pos: u32) -> usize {
        // Largest line index whose start is <= pos.
        match self.line_starts.binary_search(&pos) {
            Ok(idx) => idx,
            Err(idx) => idx.saturating_sub(1),
        }
    }
}

fn sensitive_tag(line: &str) -> bool {
    line.trim_start()
        .trim_start_matches('*')
        .split_whitespace()
        .next()
        == Some("@sensitive")
}

/// Byte offsets of the start of each line.
fn compute_line_starts(text: &str) -> Vec<u32> {
    let mut starts = vec![0];
    for (i, b) in text.bytes().enumerate() {
        if b == b'\n' {
            starts.push(i as u32 + 1);
        }
    }
    starts
}
