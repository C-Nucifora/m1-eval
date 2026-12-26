// SPDX-License-Identifier: GPL-3.0-or-later
//! Source locations shared by expression traces and decision counts.

use m1_core::Node;

#[derive(Default)]
pub(crate) struct Expansions(Vec<Expansion>);

impl Expansions {
    pub(crate) fn original_offset(&self, depth: u32, mut offset: usize) -> usize {
        // An inline callee has its own source, independent of its caller's expand.
        for expansion in self.0.iter().rev().take_while(|e| e.depth == depth) {
            offset = expansion.original_offset(offset);
        }
        offset
    }

    pub(crate) fn enter(&mut self, depth: u32, body: &Node, needle: &str, replacement: &str) {
        let mut ends = Vec::new();
        let (mut generated, mut original) = (0, 0);
        for (start, _) in body.text().match_indices(needle) {
            generated += start - original + replacement.len();
            original = start + needle.len();
            ends.push((generated, original));
        }
        self.0.push(Expansion {
            depth,
            parent_start: body.byte_range().start,
            ends,
        });
    }

    pub(crate) fn leave(&mut self) {
        self.0.pop();
    }
}

/// An expand body is reparsed on its own after substitution. Save the byte
/// positions immediately after each replacement in both versions of its text.
struct Expansion {
    depth: u32,
    parent_start: usize,
    ends: Vec<(usize, usize)>,
}

impl Expansion {
    fn original_offset(&self, offset: usize) -> usize {
        let before = self.ends.partition_point(|&(end, _)| end <= offset);
        let (generated, original) = self.ends[..before].last().copied().unwrap_or_default();
        self.parent_start + original + (offset - generated)
    }
}
