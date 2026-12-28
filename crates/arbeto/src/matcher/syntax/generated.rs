//! Write directly into the same preorder index as interpreted syntax.
//! A retry truncates the speculative suffix. An elided wrapper can give
//! its slot to a single leaf. Larger subtrees stay put until compaction.

use super::{Entry, Parse, ParseMetrics, RecoveryReport, Table, Vec, symbol::Kind};
use crate::matcher::generated::replay::{Hit, Slot};
use crate::{Reduction, RuleShape};

/// Speculative syntax storage used by the generated parser.
#[derive(Default)]
pub struct Tree {
    table: Table<'static>,
    entries: Vec<Entry>,
    pub(in crate::matcher) root: usize,
    open: Vec<(usize, usize)>,
    // Only scoped parses with collapsed branches or relocated headers
    // need a second reusable buffer.
    compacted: Vec<Entry>,
    needs_compaction: bool,
    metrics: ParseMetrics,
    replay: Vec<Slot<Entry>>,
}

impl Tree {
    pub(in crate::matcher) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(in crate::matcher) fn rollback(&mut self, from: usize) {
        self.entries.truncate(from);
    }

    pub(in crate::matcher) fn open(&mut self, emit: bool) {
        self.metrics.rule_attempts += 1;
        if emit {
            self.leaf(Kind::Region, 0, 0, None);
        }
    }

    #[inline]
    fn leaf(&mut self, kind: Kind, id: usize, width: usize, label: Option<usize>) {
        self.metrics.nodes_recorded += 1;
        let code = self.table.fixed_code(kind, id, 0, label);
        self.entries.push(Entry {
            code,
            width,
            subtree_len: 1,
        });
    }

    pub(in crate::matcher) fn trivia_piece(&mut self, width: usize, label: usize) {
        self.leaf(Kind::Trivia, 0, width, Some(label));
    }

    pub(in crate::matcher) fn literal(&mut self, id: usize, width: usize) {
        self.leaf(Kind::Literal, id, width, None);
    }

    pub(in crate::matcher) fn class(&mut self, id: usize, width: usize) {
        self.leaf(Kind::Class, id, width, None);
    }

    pub(in crate::matcher) fn opaque(&mut self, id: usize, width: usize) {
        self.leaf(Kind::Opaque, id, width, None);
    }

    pub(in crate::matcher) fn trivia(
        &mut self,
        matched: Reduction<'static, '_>,
        label: Option<usize>,
    ) {
        self.metrics.nodes_recorded += 1;
        let code = self.table.fixed_code(
            Kind::CustomTrivia,
            matched.origin.declaration.index(),
            matched.origin.index,
            label,
        );
        self.entries.push(Entry {
            code,
            width: matched.text.len(),
            subtree_len: 1,
        });
    }

    pub(in crate::matcher) fn bind(&mut self, mut from: usize, binding: usize) {
        while let Some(entry) = self.entries.get_mut(from) {
            if entry.subtree_len != 0 && !entry.code.trivia(&self.table) {
                self.table.bind(&mut entry.code, Some(binding));
            }
            from += entry.subtree_len.max(1);
        }
    }

    // A successful tail makes the previous root its first child. Moving
    // all earlier children on each operator would make long chains quadratic.
    // Instead stash the old header after the tail, followed by a relative
    // back-link to its owning root. Both survive replay and suffix truncation.
    pub(in crate::matcher) fn wrap(&mut self, from: usize, binding: Option<usize>) {
        let mut previous = self.entries[from];
        self.table.bind(&mut previous.code, binding);
        self.entries.push(previous);
        self.leaf(Kind::Region, 0, 0, None);
        let len = self.entries.len() - from;
        self.entries.last_mut().unwrap().subtree_len = len;
        self.needs_compaction = true;
    }

    pub(in crate::matcher) fn close(
        &mut self,
        from: usize,
        matched: Reduction<'static, '_>,
        shape: RuleShape,
        label: Option<usize>,
    ) {
        let width = matched.text.len();
        if shape == RuleShape::Token {
            // A token owns all interior trivia.
            self.entries.truncate(from);
            self.metrics.nodes_recorded += 1;
            let code = self.table.fixed_code(
                Kind::Token,
                matched.origin.declaration.index(),
                matched.origin.index,
                label,
            );
            self.entries.push(Entry {
                code,
                width,
                subtree_len: 1,
            });
            return;
        }
        if from != self.root && matched.alternative_name.is_none() {
            // Empty inline nodes can disappear immediately. Every other
            // elided slot points past the run of elided slots that follows.
            // This makes a chain of collapsing rules linear in its depth.
            let first = from + 1;
            let child = match self.entries.get(first) {
                None if shape == RuleShape::Inline => {
                    self.entries.pop();
                    return;
                }
                Some(entry) if entry.subtree_len == 0 => first + entry.width,
                _ => first,
            };
            if shape == RuleShape::Inline
                || (shape == RuleShape::Collapse
                    && self.entries.get(child).is_some_and(|entry| {
                        entry.width == width
                            && entry.code.unbound(&self.table)
                            && child + entry.subtree_len == self.entries.len()
                            && !entry.code.trivia(&self.table)
                    }))
            {
                // A single leaf can take its wrapper's slot immediately.
                // Moving larger subtrees here could make deep chains quadratic.
                if child == first && first + 1 == self.entries.len() {
                    self.entries.swap_remove(from);
                    return;
                }
                // A later rollback can make this conservative. A replay
                // of these entries still needs compaction until the next input.
                self.needs_compaction = true;
                self.entries[from].subtree_len = 0;
                self.entries[from].width = child - from;
                return;
            }
        }
        self.entries[from] = Entry {
            code: self.table.fixed_code(
                Kind::Rule,
                matched.origin.declaration.index(),
                matched.origin.index,
                label,
            ),
            width,
            subtree_len: self.entries.len() - from,
        };
    }

    pub(in crate::matcher) fn replay(&mut self, slot: usize, position: usize) -> Option<Hit> {
        self.metrics.memo_probes += usize::from(slot < self.replay.len());
        if let Some(saved) = self.replay.get(slot)
            && let Some(hit) = saved.probe(position)
        {
            self.metrics.rule_attempts += 1;
            self.metrics.memo_hits += 1;
            self.entries.extend_from_slice(&saved.records);
            return Some(hit);
        }
        self.metrics.memo_misses += 1;
        None
    }

    pub(in crate::matcher) fn remember(
        &mut self,
        slot: usize,
        from: usize,
        start: usize,
        end: Option<usize>,
    ) {
        let entries = if end.is_some() {
            &self.entries[from..]
        } else {
            &[]
        };
        // Bound both retained storage and copying under deep nesting.
        // The emitter assigns at most eight slots to any one grammar.
        if entries.len() <= 512 && Slot::store(&mut self.replay, slot, start, end, entries) {
            self.metrics.memo_entries += 1;
        }
    }

    /// Evaluate the grammar's role table at Rust compile time.
    pub const fn kinds<const N: usize>(
        names: &'static [&'static str],
        declarations: usize,
    ) -> [crate::SyntaxKind<'static>; N] {
        let mut kinds = [crate::SyntaxKind::Region; N];
        let mut i = 0;
        while i <= names.len() {
            let row = crate::grammar::symbols::row(names, declarations, i);
            kinds[i * 3] = row[0];
            kinds[i * 3 + 1] = row[1];
            kinds[i * 3 + 2] = row[2];
            i += 1;
        }
        kinds
    }

    /// Start a fresh region, retaining the speculative buffers.
    pub fn start(
        &mut self,
        names: &'static [&'static str],
        kinds: &'static [crate::SyntaxKind<'static>],
    ) {
        self.table = Table::fixed(names, kinds);
        self.needs_compaction = false;
        self.entries.clear();
        for saved in &mut self.replay {
            saved.reset();
        }
        self.metrics = ParseMetrics::default();
        self.leaf(Kind::Region, 0, 0, None);
    }

    /// Produce an independent, exactly sized index.
    pub fn finish<'s>(&mut self, source: &'s str, offset: usize) -> Parse<'static, 's> {
        self.complete(source, offset, false)
    }

    /// Finish a one-shot parse. The parser is about to be dropped, so a
    /// contiguous index can move into the result without cloning its entries.
    pub fn into_parse<'s>(mut self, source: &'s str, offset: usize) -> Parse<'static, 's> {
        if self.needs_compaction {
            return self.finish(source, offset);
        }
        let mut parsed = self.complete(source, offset, true);
        parsed.entries.shrink_to_fit();
        parsed
    }

    /// Lend the winning entries for one inspection. A panic simply drops
    /// the loaned vector. The next start resets all speculative state.
    pub fn scoped<'s, T>(
        &mut self,
        source: &'s str,
        offset: usize,
        inspect: impl FnOnce(&Parse<'static, 's>) -> T,
    ) -> T {
        let parsed = self.complete(source, offset, true);
        let result = inspect(&parsed);
        if self.needs_compaction {
            self.compacted = parsed.entries;
        } else {
            self.entries = parsed.entries;
        }
        result
    }

    fn complete<'s>(&mut self, source: &'s str, offset: usize, scoped: bool) -> Parse<'static, 's> {
        self.entries[0].width = source.len();
        self.entries[0].subtree_len = self.entries.len();
        let entries = if self.needs_compaction {
            let mut output = if scoped {
                core::mem::take(&mut self.compacted)
            } else {
                Vec::with_capacity(self.compact_len())
            };
            self.compact(&mut output);
            output
        } else if scoped {
            core::mem::take(&mut self.entries)
        } else {
            self.entries.clone()
        };
        Parse {
            table: self.table.clone(),
            entries,
            source,
            offset,
            errors: Vec::new(),
            metrics: self.metrics,
            recovery: RecoveryReport::new(0),
        }
    }

    fn compact_len(&self) -> usize {
        // A relocated header contributes one entry. The adjacent
        // back-link and the ordinary holes left by collapsed rules do not.
        self.entries
            .iter()
            .filter(|e| e.subtree_len != 0 && !e.code.marker())
            .count()
            + 1
    }

    // Pair each branch's end in scratch with its start in the output
    // to compute subtree lengths without revisiting any descendants.
    fn compact(&mut self, entries: &mut Vec<Entry>) {
        entries.clear();
        for (i, &entry) in self.entries.iter().enumerate() {
            // A stored header is followed by its back-link. Elided slots
            // also use region markers but have zero subtree length.
            let relocated = self
                .entries
                .get(i + 1)
                .is_some_and(|next| next.subtree_len != 0 && next.code.marker());
            if entry.subtree_len != 0 && (i == 0 || (!entry.code.marker() && !relocated)) {
                let mut node = entry;
                loop {
                    let end = i + node.subtree_len;
                    if node.subtree_len > 1 {
                        self.open.push((end, entries.len()));
                    }
                    entries.push(node);
                    let link = &self.entries[end - 1];
                    if node.subtree_len <= 1
                        || !link.code.marker()
                        || link.subtree_len != node.subtree_len
                    {
                        break;
                    }
                    node = self.entries[end - 2];
                }
            }
            while let Some(&(end, start)) = self.open.last() {
                if end != i + 1 {
                    break;
                }
                entries[start].subtree_len = entries.len() - start;
                self.open.pop();
            }
        }
        debug_assert!(self.open.is_empty());
        debug_assert_eq!(entries.len(), self.compact_len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AlternativeId, DeclarationId, Span};

    #[test]
    fn nested_wrappers_leave_a_contiguous_leaf_for_replay_and_rollback() {
        const NAMES: &[&str] = &["wrapper", "λ"];
        const KINDS: &[crate::SyntaxKind<'static>] = &Tree::kinds::<9>(NAMES, 1);
        let mut tree = Tree::default();
        tree.start(NAMES, KINDS);
        let matched = Reduction {
            rule: "wrapper",
            span: Span::new(7, 9),
            text: "λ",
            origin: AlternativeId {
                declaration: DeclarationId(0),
                index: 0,
            },
            alternative_name: None,
        };
        let start = tree.len();
        tree.open(true);
        tree.open(true);
        tree.literal(1, 2);
        tree.close(start + 1, matched, RuleShape::Collapse, None);
        tree.close(start, matched, RuleShape::Inline, None);
        assert_eq!(tree.len(), start + 1);
        assert!(!tree.needs_compaction);

        tree.remember(0, start, 0, Some(2));
        tree.rollback(start);
        assert!(tree.replay(0, 0).is_some());
        let result = tree.finish("λ", 7);
        let leaf = result.root().children().next().unwrap();
        assert_eq!(leaf.span(), matched.span);
        assert_eq!(
            leaf.element().kind,
            crate::SyntaxKind::Literal { value: "λ" }
        );
    }
}
