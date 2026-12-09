//! Node ids by byte range, for a frontend's walk to address the nodes it finds.
//!
//! A file's positions ([`PositionEntry`], indexed by [`NodeId`]) already hold
//! every addressable node's range, so the index is made from them rather than
//! from a walk of its own — and only the first time something is looked up:
//! most files declare and use nothing, and are never looked in.

use std::cell::OnceCell;

use crate::ir::{NodeId, PositionEntry};

pub struct SpanIndex<'p> {
    positions: &'p [PositionEntry],
    /// Every node's range and id, sorted: by range, then by id.
    spans: OnceCell<Vec<(u32, u32, NodeId)>>,
}

impl<'p> SpanIndex<'p> {
    /// The index of the nodes `positions` places.
    pub fn new(positions: &'p [PositionEntry]) -> Self {
        Self {
            positions,
            spans: OnceCell::new(),
        }
    }

    fn spans(&self) -> &[(u32, u32, NodeId)] {
        self.spans.get_or_init(|| {
            let mut spans: Vec<(u32, u32, NodeId)> = self
                .positions
                .iter()
                .enumerate()
                .map(|(id, p)| (p.range.lo, p.range.hi, NodeId(id as u32)))
                .collect();
            // Pre-order is close to sorted already: parents start where or
            // before their children do.
            spans.sort_unstable();
            spans
        })
    }

    /// The id of the node at exactly `lo..hi` — the innermost one there,
    /// where several share the range — or else of the smallest node around
    /// it. `None` only when nothing is around it.
    pub fn lookup(&self, lo: u32, hi: u32) -> Option<NodeId> {
        let spans = self.spans();
        // Past the last entry at exactly `lo..hi`, so the one before it is
        // that entry, if there is one.
        let end = spans.partition_point(|&(elo, ehi, _)| (elo, ehi) <= (lo, hi));
        if let Some(&(elo, ehi, id)) = end.checked_sub(1).map(|i| &spans[i])
            && (elo, ehi) == (lo, hi)
        {
            return Some(id);
        }
        spans
            .iter()
            .filter(|(elo, ehi, _)| *elo <= lo && hi <= *ehi)
            .min_by_key(|(elo, ehi, _)| ehi - elo)
            .map(|(_, _, id)| *id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::SourceRange;

    fn at(start: u32, end: u32) -> PositionEntry {
        PositionEntry {
            range: SourceRange::new(0, start, end),
            doc: None,
        }
    }

    /// As a map from range to id kept it: the innermost of nodes sharing a
    /// range, and else the smallest node around the range, the outermost of
    /// those that share it.
    #[test]
    fn an_exact_range_is_the_innermost_node_and_else_the_smallest_around_it() {
        // 0: 0..10, 1: 2..8, 2: 2..8 (nested, same range), 3: 4..6
        let positions = [at(0, 10), at(2, 8), at(2, 8), at(4, 6)];
        let index = SpanIndex::new(&positions);
        assert_eq!(index.lookup(2, 8), Some(NodeId(2)));
        assert_eq!(index.lookup(4, 6), Some(NodeId(3)));
        assert_eq!(index.lookup(3, 7), Some(NodeId(1)));
        assert_eq!(index.lookup(0, 9), Some(NodeId(0)));
        assert_eq!(index.lookup(11, 12), None);
    }
}
