//! Plain shared types produced by the language frontends and consumed by the
//! salsa queries. No parser types, and no salsa *logic* — only a `#[derive(salsa::Update)]`
//! so the types can be stored in tracked structs / returned from tracked
//! queries. Kept otherwise dependency-light so this module can later be
//! extracted into its own `encore_parser_ir` crate.

mod api;
mod clients;
mod definitions;
mod domain;
mod errors;
mod frontend;
mod gateway;
mod objects;
mod policy;
mod resources;
mod service;
mod suite;
mod usage;

pub use api::*;
pub use clients::*;
pub use definitions::*;
pub use domain::*;
pub use errors::*;
pub use frontend::*;
pub use gateway::*;
pub use objects::*;
pub use policy::*;
pub use resources::*;
pub use service::*;
pub use suite::*;
pub use usage::*;

use serde::Serialize;

/// The language a source file is written in. Lives in `ir` (rather than the
/// salsa `queries` layer) because it is a plain shared type the error registry
/// keys on; `queries` re-exports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Lang {
    TypeScript,
    Go,
    Rust,
    Python,
}

/// A salsa-free source location, used only for diagnostics. Replaces the
/// parsers' `Span` types. `file_id` identifies the source file; `lo`/`hi` are
/// byte offsets.
///
/// Source ranges deliberately do NOT participate in the span-free summary IR's
/// identity, so cosmetic edits that merely shift offsets don't invalidate
/// downstream derived data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, salsa::Update)]
pub struct SourceRange {
    pub file_id: u32,
    pub lo: u32,
    pub hi: u32,
}

impl SourceRange {
    pub fn new(file_id: u32, lo: u32, hi: u32) -> Self {
        Self { file_id, lo, hi }
    }
}

/// A stable, span-independent identifier for an AST expression: its pre-order
/// index within the module (assigned by `crate::ts::assign_ids`). Because the
/// index depends only on the *shape* of the tree, an expression keeps its id
/// across edits that merely shift byte positions. This is the join key that lets
/// the span-free summary be re-correlated with freshly-parsed positions after the
/// structural query has backdated; it never appears in output metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, salsa::Update)]
pub struct NodeId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, salsa::Update)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Error,
    Warning,
}

/// A secondary location attached to a [`Diagnostic`], e.g. the earlier
/// definition pointed at by a "previously defined here" note on a duplicate.
#[derive(Debug, Clone, PartialEq, Serialize, salsa::Update)]
pub struct RelatedInfo {
    pub message: String,
    pub range: Option<SourceRange>,
    /// An enclosing region to show as context around `range` (like
    /// [`Diagnostic::context`], but for this note). Omitted when absent.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub context: Option<SourceRange>,
}

/// A diagnostic emitted while parsing or validating a source file.
#[derive(Debug, Clone, PartialEq, Serialize, salsa::Update)]
pub struct Diagnostic {
    /// The stable [`ErrorCode`] this diagnostic carries, linking it to an
    /// extended explanation. Serialized first, as the `ENC####` string.
    pub code: ErrorCode,
    pub severity: Severity,
    pub message: String,
    pub range: Option<SourceRange>,
    /// What to say at `range`, under the code it underlines. Omitted from
    /// serialization when absent.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub label: Option<String>,
    /// An enclosing region to show for context (e.g. the whole config object
    /// around an offending field), rendered as unlabelled context lines so the
    /// reader sees the surroundings while only `range` is underlined. Always
    /// contains `range`. Omitted from serialization when absent.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub context: Option<SourceRange>,
    /// Secondary locations giving context for the diagnostic (e.g. where a
    /// duplicate was previously defined). Omitted from serialization when empty.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub related: Vec<RelatedInfo>,
}

impl Diagnostic {
    pub fn error(code: ErrorCode, message: impl Into<String>, range: Option<SourceRange>) -> Self {
        Self {
            code,
            severity: Severity::Error,
            message: message.into(),
            range,
            label: None,
            context: None,
            related: Vec::new(),
        }
    }

    pub fn warning(
        code: ErrorCode,
        message: impl Into<String>,
        range: Option<SourceRange>,
    ) -> Self {
        Self {
            code,
            severity: Severity::Warning,
            message: message.into(),
            range,
            label: None,
            context: None,
            related: Vec::new(),
        }
    }

    /// Say `label` at `range`, under the code it underlines, builder-style.
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Attach an enclosing region to show as context around `range`, builder-style.
    pub fn with_context(mut self, context: SourceRange) -> Self {
        self.context = Some(context);
        self
    }

    /// Attach a secondary location to this diagnostic, builder-style, with an
    /// optional enclosing region to show as context around it.
    pub fn with_note(
        mut self,
        message: impl Into<String>,
        range: Option<SourceRange>,
        context: Option<SourceRange>,
    ) -> Self {
        self.related.push(RelatedInfo {
            message: message.into(),
            range,
            context,
        });
        self
    }
}

/// A span-free diagnostic produced by the (span-free) module walk. Its location
/// is a [`NodeId`] rather than a [`SourceRange`]: the salsa layer resolves it to
/// a range from the freshly-parsed positions, so the walk can backdate on span
/// churn while the rendered diagnostic still tracks the current source position.
/// `node_id` is `None` when the error has no expression to point at (a rare edge,
/// e.g. a malformed binding pattern), yielding a diagnostic with no location.
#[derive(Debug, Clone, PartialEq, salsa::Update)]
pub struct DiagDescriptor {
    /// The stable [`ErrorCode`] carried up to the resolved [`Diagnostic`].
    pub code: ErrorCode,
    pub message: String,
    pub node_id: Option<NodeId>,
}

/// The positional facts recovered for one expression id (see `crate::ts::positions`):
/// its current source range, and — for resource constructor expressions — its
/// preceding doc comment. Indexed by [`NodeId`] (which is a contiguous pre-order
/// index, so a `Vec<PositionEntry>` is the lookup table).
#[derive(Debug, Clone, PartialEq, salsa::Update)]
pub struct PositionEntry {
    pub range: SourceRange,
    pub doc: Option<String>,
}
