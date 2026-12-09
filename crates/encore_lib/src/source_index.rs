//! Building and resolving the deduped path table ([`sourcepb::Index`]).
//!
//! Paths in the metadata aren't stored inline. They are interned into a
//! [`source.v1.Index`](sourcepb::Index): a list of de-duplicated path
//! `segments`, and a list of `paths` nodes that each name one segment and point
//! at their parent node, so a path is a chain from a node back to a root.
//! References elsewhere (e.g. [`ServiceDef.root_dir`]) are a [`PathRef`] holding
//! the index of the leaf node.
//!
//! [`IndexBuilder`] interns paths into that structure (sharing common prefixes),
//! and [`resolve`] walks a [`PathRef`] back to a [`PathBuf`]. The two round-trip:
//! `resolve(builder.finish(), builder.intern(p)) == normalised p`.
//!
//! Source positions (e.g. a usage record's `recorded_at`) are interned the same
//! way: a deduplicated list of `spans`, each naming its file by path node, and
//! referenced by a [`SpanRef`].
//!
//! [`ServiceDef.root_dir`]: crate::metapb::ServiceDef::root_dir

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::sourcepb::{Index, PathNode, PathRef, SourceSpan, SpanRef};

/// Interns filesystem paths into a [`sourcepb::Index`], de-duplicating both the
/// path segments and the path nodes so that paths sharing a prefix share nodes.
///
/// [`sourcepb::Index`]: crate::sourcepb::Index
#[derive(Debug, Default)]
pub struct IndexBuilder {
    segments: Vec<String>,
    /// segment string -> index into `segments`.
    segment_idx: HashMap<String, u32>,
    paths: Vec<PathNode>,
    /// (parent node, segment) -> index into `paths`.
    node_idx: HashMap<(Option<u32>, u32), u32>,
    spans: Vec<SourceSpan>,
    /// (path node, line start, column start, line end, column end) -> index
    /// into `spans`.
    span_idx: HashMap<(u32, u32, u32, u32, u32), u32>,
}

/// A source position to intern: 1-based lines and 1-based columns (counted in
/// bytes), both ends inclusive of the range's first and last line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub line_start: u32,
    pub column_start: u32,
    pub line_end: u32,
    pub column_end: u32,
}

impl IndexBuilder {
    /// Creates an empty builder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Interns `path`, returning a [`PathRef`] to its leaf node, or `None` if the
    /// path has no components (e.g. an empty string).
    ///
    /// Each component (including a leading root, which preserves an absolute
    /// path's leading separator) becomes a node chained onto the previous one;
    /// identical `(parent, segment)` pairs reuse an existing node, so two paths
    /// under the same directory share every node up to where they diverge.
    pub fn intern(&mut self, path: impl AsRef<Path>) -> Option<PathRef> {
        let mut parent_idx: Option<u32> = None;
        let mut leaf: Option<u32> = None;
        for component in path.as_ref().components() {
            let segment = component.as_os_str().to_string_lossy();
            let segment_idx = self.intern_segment(&segment);
            let node_idx = self.intern_node(parent_idx, segment_idx);
            parent_idx = Some(node_idx);
            leaf = Some(node_idx);
        }
        leaf.map(|path_idx| PathRef { path_idx })
    }

    /// Interns a source span in the file at `path`, returning a [`SpanRef`] to
    /// it, or `None` if the path has no components. Identical spans share an
    /// entry.
    pub fn intern_span(&mut self, path: impl AsRef<Path>, span: Span) -> Option<SpanRef> {
        let path_idx = self.intern(path)?.path_idx;
        let key = (
            path_idx,
            span.line_start,
            span.column_start,
            span.line_end,
            span.column_end,
        );
        if let Some(&span_idx) = self.span_idx.get(&key) {
            return Some(SpanRef { span_idx });
        }
        let span_idx = self.spans.len() as u32;
        self.spans.push(SourceSpan {
            path_idx,
            line_start: span.line_start,
            line_end: Some(span.line_end),
            column_start: Some(span.column_start),
            column_end: Some(span.column_end),
        });
        self.span_idx.insert(key, span_idx);
        Some(SpanRef { span_idx })
    }

    /// Whether nothing has been interned yet.
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    /// Consumes the builder, producing the [`Index`].
    pub fn finish(self) -> Index {
        Index {
            segments: self.segments,
            paths: self.paths,
            spans: self.spans,
        }
    }

    fn intern_segment(&mut self, segment: &str) -> u32 {
        if let Some(&idx) = self.segment_idx.get(segment) {
            return idx;
        }
        let idx = self.segments.len() as u32;
        self.segments.push(segment.to_string());
        self.segment_idx.insert(segment.to_string(), idx);
        idx
    }

    fn intern_node(&mut self, parent_idx: Option<u32>, segment_idx: u32) -> u32 {
        let key = (parent_idx, segment_idx);
        if let Some(&idx) = self.node_idx.get(&key) {
            return idx;
        }
        let idx = self.paths.len() as u32;
        self.paths.push(PathNode {
            parent_idx,
            segment_idx,
        });
        self.node_idx.insert(key, idx);
        idx
    }
}

/// Resolves a [`PathRef`] against `index`, reconstructing the filesystem path.
///
/// Returns `None` if the ref (or any node/segment it reaches) is out of range,
/// or if the parent chain is malformed (longer than the node count, i.e. cyclic).
pub fn resolve(index: &Index, path_ref: &PathRef) -> Option<PathBuf> {
    // Collect segments leaf-first, walking up the parent chain.
    let mut segments: Vec<&str> = Vec::new();
    let mut cursor = Some(path_ref.path_idx);
    while let Some(idx) = cursor {
        // A well-formed chain visits each node at most once.
        if segments.len() > index.paths.len() {
            return None;
        }
        let node = index.paths.get(idx as usize)?;
        let segment = index.segments.get(node.segment_idx as usize)?;
        segments.push(segment);
        cursor = node.parent_idx;
    }

    let mut path = PathBuf::new();
    for segment in segments.iter().rev() {
        path.push(segment);
    }
    Some(path)
}

/// Rewrites `index` so the paths under `root` are relative to it: `root`
/// itself becomes `.`, and every path beneath it loses the `root` prefix.
/// Paths elsewhere are left as they are.
///
/// Every [`PathRef`] and [`SpanRef`] into the index stays valid, since only
/// nodes' parents and segments change. Nothing changes if no path is under
/// `root`.
pub fn make_relative(index: &mut Index, root: &Path) {
    // Find `root`'s node by following its components down from the top.
    let mut root_idx: Option<u32> = None;
    for component in root.components() {
        let segment = component.as_os_str().to_string_lossy();
        let Some(segment_idx) = index.segments.iter().position(|s| *s == segment) else {
            return;
        };
        let node = index
            .paths
            .iter()
            .position(|node| node.parent_idx == root_idx && node.segment_idx == segment_idx as u32);
        let Some(node) = node else {
            return;
        };
        root_idx = Some(node as u32);
    }
    let Some(root_idx) = root_idx else {
        return;
    };

    for node in &mut index.paths {
        if node.parent_idx == Some(root_idx) {
            node.parent_idx = None;
        }
    }
    let dot = match index.segments.iter().position(|s| s == ".") {
        Some(idx) => idx as u32,
        None => {
            index.segments.push(".".to_string());
            (index.segments.len() - 1) as u32
        }
    };
    index.paths[root_idx as usize] = PathNode {
        parent_idx: None,
        segment_idx: dot,
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::MAIN_SEPARATOR_STR;

    #[test]
    fn paths_under_the_root_become_relative_to_it() {
        let mut b = IndexBuilder::new();
        let file = b.intern("/src/app/users/users.go").unwrap();
        let root = b.intern("/src/app").unwrap();
        let outside = b.intern("/opt/sdk/go/log.go").unwrap();
        let sibling = b.intern("/src/apps/other.go").unwrap();
        let span = b
            .intern_span(
                "/src/app/users/users.go",
                Span {
                    line_start: 1,
                    column_start: 1,
                    line_end: 1,
                    column_end: 2,
                },
            )
            .unwrap();
        let mut index = b.finish();

        make_relative(&mut index, Path::new("/src/app"));

        assert_eq!(
            resolve(&index, &file),
            Some(PathBuf::from("users/users.go"))
        );
        assert_eq!(resolve(&index, &root), Some(PathBuf::from(".")));
        assert_eq!(
            resolve(&index, &outside),
            Some(PathBuf::from("/opt/sdk/go/log.go"))
        );
        assert_eq!(
            resolve(&index, &sibling),
            Some(PathBuf::from("/src/apps/other.go"))
        );
        let span_file = PathRef {
            path_idx: index.spans[span.span_idx as usize].path_idx,
        };
        assert_eq!(
            resolve(&index, &span_file),
            Some(PathBuf::from("users/users.go"))
        );
    }

    #[test]
    fn an_index_with_nothing_under_the_root_is_unchanged() {
        let mut b = IndexBuilder::new();
        b.intern("/src/app/users.go").unwrap();
        let mut index = b.finish();
        let before = index.clone();
        make_relative(&mut index, Path::new("/elsewhere"));
        assert_eq!(index, before);
    }

    #[test]
    fn round_trips_relative_and_absolute_paths() {
        let mut b = IndexBuilder::new();
        let rel = b.intern("users/sub").expect("non-empty path");
        let abs = b.intern("/abs/app/users").expect("non-empty path");
        let index = b.finish();

        assert_eq!(resolve(&index, &rel), Some(PathBuf::from("users/sub")));
        assert_eq!(resolve(&index, &abs), Some(PathBuf::from("/abs/app/users")));
    }

    #[test]
    fn shares_nodes_for_common_prefixes() {
        let mut b = IndexBuilder::new();
        let users = b.intern("/app/users").unwrap();
        let billing = b.intern("/app/billing").unwrap();
        let index = b.finish();

        // Segments: the root, "app", "users", "billing" — deduped. The root
        // is spelled as the platform spells it: `\` on Windows.
        assert_eq!(
            index.segments,
            vec![MAIN_SEPARATOR_STR, "app", "users", "billing"]
        );
        // Nodes: "/", "/app", "/app/users", "/app/billing" — the first two shared.
        assert_eq!(index.paths.len(), 4);
        assert_eq!(resolve(&index, &users), Some(PathBuf::from("/app/users")));
        assert_eq!(
            resolve(&index, &billing),
            Some(PathBuf::from("/app/billing"))
        );
    }

    #[test]
    fn interning_the_same_path_twice_is_stable() {
        let mut b = IndexBuilder::new();
        let first = b.intern("/app/users").unwrap();
        let second = b.intern("/app/users").unwrap();
        assert_eq!(first.path_idx, second.path_idx);
        assert_eq!(b.finish().paths.len(), 3); // "/", "/app", "/app/users"
    }

    #[test]
    fn empty_path_interns_to_nothing() {
        let mut b = IndexBuilder::new();
        assert!(b.intern("").is_none());
        assert!(b.is_empty());
    }

    #[test]
    fn spans_name_their_file_and_are_deduplicated() {
        let mut b = IndexBuilder::new();
        let span = Span {
            line_start: 3,
            column_start: 5,
            line_end: 3,
            column_end: 20,
        };
        let first = b.intern_span("/app/users/users.go", span).unwrap();
        let again = b.intern_span("/app/users/users.go", span).unwrap();
        let other = b
            .intern_span(
                "/app/users/users.go",
                Span {
                    line_end: 4,
                    ..span
                },
            )
            .unwrap();
        assert_eq!(first, again);
        assert_ne!(first, other);

        let index = b.finish();
        assert_eq!(index.spans.len(), 2);
        let recorded = &index.spans[first.span_idx as usize];
        assert_eq!(
            resolve(
                &index,
                &PathRef {
                    path_idx: recorded.path_idx
                }
            ),
            Some(PathBuf::from("/app/users/users.go"))
        );
        assert_eq!(
            (
                recorded.line_start,
                recorded.column_start,
                recorded.line_end,
                recorded.column_end
            ),
            (3, Some(5), Some(3), Some(20))
        );
    }

    #[test]
    fn resolving_an_out_of_range_ref_is_none() {
        let index = Index::default();
        assert_eq!(resolve(&index, &PathRef { path_idx: 0 }), None);
    }
}
