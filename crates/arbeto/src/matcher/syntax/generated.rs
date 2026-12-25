//! Write directly into the same preorder index as interpreted syntax.
//! A retry simply truncates the speculative suffix. Inline and collapsed
//! nodes leave holes so closing a rule never moves a deep subtree.

use super::{Entry, Parse, ParseMetrics, RecoveryReport, SyntaxKind, Vec};
use crate::{Reduction, RuleShape};

#[derive(Default)]
struct Replay {
    start: usize,
    end: usize,
    entries: Vec<Entry<'static>>,
}

/// Speculative syntax storage used by the generated parser.
#[derive(Default)]
pub struct Tree {
    entries: Vec<Entry<'static>>,
    pub(in crate::matcher) root: usize,
    open: Vec<(usize, usize)>,
    // Only scoped parses with collapsed branches or relocated headers
    // need a second reusable buffer.
    compacted: Vec<Entry<'static>>,
    needs_compaction: bool,
    metrics: ParseMetrics,
    replay: Vec<Replay>,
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
            self.leaf(SyntaxKind::Region, 0, None);
        }
    }

    pub(in crate::matcher) fn leaf(
        &mut self,
        kind: SyntaxKind<'static>,
        width: usize,
        label: Option<&'static str>,
    ) {
        self.metrics.nodes_recorded += 1;
        self.entries.push(Entry {
            kind,
            width,
            subtree_len: 1,
            alternative_name: label,
            origin: None,
            binding_name: None,
        });
    }

    pub(in crate::matcher) fn trivia(&mut self, matched: Reduction<'static, '_>) {
        self.leaf(
            SyntaxKind::Trivia {
                rule: Some(matched.rule),
            },
            matched.text.len(),
            matched.alternative_name,
        );
        self.entries.last_mut().unwrap().origin = Some(matched.origin);
    }

    pub(in crate::matcher) fn bind(&mut self, mut from: usize, binding: &'static str) {
        while let Some(entry) = self.entries.get_mut(from) {
            if entry.subtree_len != 0 && !matches!(entry.kind, SyntaxKind::Trivia { .. }) {
                entry.binding_name = Some(binding);
            }
            from += entry.subtree_len.max(1);
        }
    }

    // A successful tail makes the previous root its first child. Moving
    // all earlier children on each operator would make long chains quadratic.
    // Instead stash the old header after the tail, followed by a relative
    // back-link to its owning root. Both survive replay and suffix truncation.
    pub(in crate::matcher) fn wrap(&mut self, from: usize, binding: Option<&'static str>) {
        let mut previous = self.entries[from];
        previous.kind = SyntaxKind::Region;
        previous.binding_name = binding;
        self.entries.push(previous);
        self.leaf(SyntaxKind::Region, 0, None);
        let len = self.entries.len() - from;
        self.entries.last_mut().unwrap().subtree_len = len;
        self.needs_compaction = true;
    }

    pub(in crate::matcher) fn close(
        &mut self,
        from: usize,
        matched: Reduction<'static, '_>,
        shape: RuleShape,
    ) {
        let name = matched.rule;
        let width = matched.text.len();
        if shape == RuleShape::Token {
            // A token owns all interior trivia.
            self.entries.truncate(from);
            self.leaf(SyntaxKind::Token { name }, width, matched.alternative_name);
            self.entries[from].origin = Some(matched.origin);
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
                            && entry.binding_name.is_none()
                            && child + entry.subtree_len == self.entries.len()
                            && !matches!(entry.kind, SyntaxKind::Trivia { .. })
                    }))
            {
                // A later rollback can make this conservative. A replay
                // of these entries still needs compaction until the next input.
                self.needs_compaction = true;
                self.entries[from].subtree_len = 0;
                self.entries[from].width = child - from;
                return;
            }
        }
        self.entries[from] = Entry {
            kind: SyntaxKind::Rule { name },
            width,
            origin: Some(matched.origin),
            alternative_name: matched.alternative_name,
            binding_name: None,
            subtree_len: self.entries.len() - from,
        };
    }

    pub(in crate::matcher) fn replay(
        &mut self,
        slot: usize,
        position: usize,
    ) -> Option<(usize, usize)> {
        self.metrics.memo_probes += usize::from(slot < self.replay.len());
        if let Some(hit) = self.replay.get(slot)
            && hit.start == position
            && !hit.entries.is_empty()
        {
            self.metrics.rule_attempts += 1;
            self.metrics.memo_hits += 1;
            self.entries.extend_from_slice(&hit.entries);
            return Some((hit.end, hit.entries.len()));
        }
        self.metrics.memo_misses += 1;
        None
    }

    pub(in crate::matcher) fn remember(
        &mut self,
        slot: usize,
        from: usize,
        start: usize,
        end: usize,
    ) {
        let entries = &self.entries[from..];
        // Bound both retained storage and copying under deep nesting.
        // The emitter assigns at most eight slots to any one grammar.
        if entries.is_empty() || entries.len() > 512 {
            return;
        }
        if slot >= self.replay.len() {
            self.replay.resize_with(slot + 1, Replay::default);
        }
        let saved = &mut self.replay[slot];
        if saved.entries.is_empty() {
            self.metrics.memo_entries += 1;
        }
        saved.entries.clear();
        saved.entries.extend_from_slice(entries);
        saved.start = start;
        saved.end = end;
    }

    /// Start a fresh region, retaining the speculative buffers.
    pub fn start(&mut self) {
        self.needs_compaction = false;
        self.entries.clear();
        for saved in &mut self.replay {
            saved.entries.clear();
        }
        self.metrics = ParseMetrics::default();
        self.leaf(SyntaxKind::Region, 0, None);
    }

    /// Produce an independent, exactly sized index.
    pub fn finish<'s>(&mut self, source: &'s str, offset: usize) -> Parse<'static, 's> {
        self.complete(source, offset, false)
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
            .filter(|e| e.subtree_len != 0 && !(e.kind == SyntaxKind::Region && e.origin.is_none()))
            .count()
            + 1
    }

    // Pair each branch's end in scratch with its start in the output
    // to compute subtree lengths without revisiting any descendants.
    fn compact(&mut self, entries: &mut Vec<Entry<'static>>) {
        entries.clear();
        for (i, &entry) in self.entries.iter().enumerate() {
            if entry.subtree_len != 0 && (i == 0 || entry.kind != SyntaxKind::Region) {
                let mut node = entry;
                loop {
                    let end = i + node.subtree_len;
                    if node.subtree_len > 1 {
                        self.open.push((end, entries.len()));
                    }
                    entries.push(node);
                    let link = &self.entries[end - 1];
                    if node.subtree_len <= 1
                        || link.kind != SyntaxKind::Region
                        || link.subtree_len != node.subtree_len
                    {
                        break;
                    }
                    node = self.entries[end - 2];
                    node.kind = entry.kind;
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
