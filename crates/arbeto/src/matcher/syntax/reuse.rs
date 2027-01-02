//! Keep only successful calls that actually contributed one visible subtree.
//! All offsets are local to a region. No arena or prior source survives an edit.

use alloc::vec::Vec;

use super::{Builder, LocalSyntax, SyntaxElement, SyntaxEvent, events};
use crate::DeclarationId;
use crate::matcher::{Decision, MatchArena, NodeId};

#[derive(Clone, Copy)]
pub(crate) struct IndexedRule {
    pub id: DeclarationId,
    pub recover: bool,
}

#[derive(Clone, Copy, Debug)]
struct Anchor {
    position: usize,
    // One past the source length includes an EOF dependency.
    examined: usize,
    entry: usize,
}

#[derive(Default, Debug)]
pub(crate) struct Index {
    anchors: Vec<Anchor>,
}

#[derive(Default)]
pub(crate) struct Scratch {
    entries: Vec<super::Entry>,
    index: Index,
    candidates: Vec<Candidate>,
    pub(crate) reused: usize,
    pub(crate) nodes: usize,
}

impl Scratch {
    pub(in crate::matcher) fn take_index(&mut self) -> Index {
        core::mem::take(&mut self.index)
    }

    // One growing source buffer and two alternating sets of syntax entries.
    // Unlike a general edit, we know exactly which bytes were preserved.
    pub(crate) fn append<'g>(
        &mut self,
        parser: &mut crate::Parser<'_, 'g>,
        root: &'g str,
        item: DeclarationId,
        tree: &mut LocalSyntax<'g>,
        index: &mut Index,
        chunk: &str,
    ) -> (
        Vec<crate::ParseError<'g>>,
        crate::ParseMetrics,
        crate::RecoveryReport<'g>,
    ) {
        let prefix = tree.source.len();
        tree.source.push_str(chunk);
        let previous = Previous {
            tree,
            index,
            prefix,
            suffix: 0,
            len: tree.source.len(),
        };
        self.nodes = 0;
        self.reused = 0;
        let (parse, next) = parser
            .inspect_edit(
                root,
                &tree.source,
                None,
                IndexedRule {
                    id: item,
                    recover: false,
                },
                self,
                Some(previous),
            )
            .expect("unbudgeted append");
        tree.table = parse.table;
        self.entries = core::mem::replace(&mut tree.entries, parse.entries);
        self.entries.clear();
        self.index = core::mem::replace(index, next);
        self.index.anchors.clear();
        (parse.errors, parse.metrics, parse.recovery)
    }

    // Recognition and emission need the old tree intact. Once both are
    // done, copy from the shared output into each region's own allocation.
    // Swapping allocations would pass large buffers to unrelated regions.
    pub(crate) fn replace<'g>(
        &mut self,
        tree: &mut LocalSyntax<'g>,
        index: &mut Index,
        parse: super::Parse<'g, '_>,
        next: Index,
    ) -> (
        Vec<crate::ParseError<'g>>,
        crate::ParseMetrics,
        crate::RecoveryReport<'g>,
    ) {
        tree.overwrite(&parse);
        self.entries = parse.entries;
        self.entries.clear();
        index.anchors.clear();
        index.anchors.reserve_exact(next.anchors.len());
        index.anchors.extend_from_slice(&next.anchors);
        self.index = next;
        self.index.anchors.clear();
        (parse.errors, parse.metrics, parse.recovery)
    }
}

impl Index {
    pub(crate) fn compact(&mut self) {
        self.anchors.shrink_to_fit();
    }

    pub(in crate::matcher) fn finish(&mut self, parse: &super::Parse<'_, '_>) {
        // Anchors are still in preorder. Never skip a diagnostic or its
        // recovery charge by copying an enclosing branch on the next edit.
        // A single forward scan handles nested candidates and empty leaves.
        if !parse.errors.is_empty() {
            let mut damaged = parse
                .entries
                .iter()
                .enumerate()
                .filter_map(|(i, e)| {
                    matches!(
                        parse.table.decode(e.code).kind,
                        crate::SyntaxKind::RecoveryError | crate::SyntaxKind::Missing { .. }
                    )
                    .then_some(i)
                })
                .peekable();
            self.anchors.retain(|anchor| {
                while damaged.peek().is_some_and(|&i| i < anchor.entry) {
                    damaged.next();
                }
                let end = anchor.entry + parse.entries[anchor.entry].subtree_len;
                damaged.peek().is_none_or(|&i| i >= end)
            });
        }
        self.anchors.sort_unstable_by_key(|a| a.position);
    }
}

pub(crate) struct Previous<'a, 'g> {
    tree: &'a LocalSyntax<'g>,
    index: &'a Index,
    prefix: usize,
    suffix: usize,
    len: usize,
}

impl<'a, 'g> Previous<'a, 'g> {
    pub(crate) fn edit(tree: &'a LocalSyntax<'g>, index: &'a Index, source: &str) -> Self {
        let prefix = tree
            .source
            .bytes()
            .zip(source.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        let suffix = tree
            .source
            .bytes()
            .rev()
            .zip(source.bytes().rev())
            .take_while(|(a, b)| a == b)
            .count();
        Previous {
            tree,
            index,
            prefix: source.floor_char_boundary(prefix),
            suffix,
            len: source.len(),
        }
    }

    fn find(&self, position: usize) -> Option<usize> {
        // Anchor a suffix call at its distance from EOF. Prefix calls
        // have to fit completely before the first differing scalar.
        let suffix = self.suffix != 0 && self.len - position <= self.suffix;
        let old = if suffix {
            self.tree.source.len() - (self.len - position)
        } else if position < self.prefix {
            position
        } else {
            return None;
        };
        let anchors = &self.index.anchors;
        let i = anchors.binary_search_by_key(&old, |a| a.position).ok()?;
        let anchor = &anchors[i];
        (suffix || anchor.examined <= self.prefix).then_some(i)
    }
}

struct Candidate {
    node: NodeId,
    position: usize,
    examined: usize,
    reused: Option<usize>,
}

pub(in crate::matcher) struct Edit<'a, 'g> {
    pub(in crate::matcher) rule: DeclarationId,
    pub(in crate::matcher) cyclic: bool,
    previous: Option<Previous<'a, 'g>>,
    // Memo results can be speculative. Join them to syntax by arena node
    // only when the winning derivation is emitted.
    scratch: &'a mut Scratch,
    output: &'a mut Index,
}

impl<'a, 'g> Edit<'a, 'g> {
    pub(in crate::matcher) fn new(
        rule: DeclarationId,
        scratch: &'a mut Scratch,
        previous: Option<Previous<'a, 'g>>,
        output: &'a mut Index,
    ) -> Self {
        scratch.candidates.clear();
        Self {
            rule,
            previous,
            cyclic: false,
            scratch,
            output,
        }
    }

    pub(in crate::matcher) fn lookup(
        &self,
        rule: DeclarationId,
        position: usize,
        start: usize,
        arena: &mut MatchArena<'g>,
    ) -> Option<(NodeId, usize, usize)> {
        if self.rule != rule {
            return None;
        }
        let old = self.previous.as_ref()?;
        let index = old.find(position)?;
        let anchor = &old.index.anchors[index];
        let entry = &old.tree.entries[anchor.entry];
        let examined = position + (anchor.examined - anchor.position);
        let detail = old.tree.table.decode(entry.code);
        let decision = match (detail.kind, detail.origin) {
            (crate::SyntaxKind::Rule { .. }, Some(id)) => {
                Decision::Rule(id, detail.alternative_name)
            }
            (crate::SyntaxKind::Token { .. }, Some(id)) => {
                Decision::Token(id, detail.alternative_name)
            }
            (kind, _) => Decision::Leaf(kind),
        };
        let node = arena.record(decision, start, start + entry.width, 0..0);
        Some((node, index, examined))
    }

    pub(in crate::matcher) fn record(
        &mut self,
        node: NodeId,
        position: usize,
        examined: usize,
        reused: Option<usize>,
    ) {
        self.scratch.candidates.push(Candidate {
            node,
            position,
            examined,
            reused,
        });
    }

    pub(super) fn take_entries(&mut self) -> Vec<super::Entry> {
        if self.previous.is_some() {
            core::mem::take(&mut self.scratch.entries)
        } else {
            Vec::new()
        }
    }

    pub(super) fn sink<'b>(
        &'b mut self,
        builder: &'b mut Builder<'g>,
    ) -> impl for<'s> events::Sink<'g, 's> {
        if !self.scratch.candidates.is_empty() {
            let hint = self
                .previous
                .as_ref()
                .map_or(self.scratch.candidates.len(), |old| {
                    old.index.anchors.len().min(old.len)
                });
            self.output.anchors.reserve_exact(hint);
        }
        self.scratch.candidates.sort_unstable_by_key(|c| c.node);
        Edited {
            edit: self,
            builder,
        }
    }
}

struct Edited<'b, 'a, 'g> {
    edit: &'b mut Edit<'a, 'g>,
    builder: &'b mut Builder<'g>,
}

impl<'g, 's> events::Sink<'g, 's> for Edited<'_, '_, 'g> {
    fn event(&mut self, event: SyntaxEvent<'g, 's>) {
        self.builder.push(event);
    }

    fn subtree(&mut self, node: NodeId, element: SyntaxElement<'g, 's>) -> bool {
        let candidates = &self.edit.scratch.candidates;
        let Ok(i) = candidates.binary_search_by_key(&node, |c| c.node) else {
            return false;
        };
        let call = &candidates[i];
        let output = &mut self.edit.output;
        let entry = self.builder.entries.len();
        output.anchors.push(Anchor {
            position: call.position,
            examined: call.examined,
            entry,
        });
        let Some(old) = call.reused else {
            return false;
        };
        let previous = self.edit.previous.as_ref().unwrap();
        let anchors = &previous.index.anchors;
        let outer = &anchors[old];
        let tree = &previous.tree.entries;
        let len = tree[outer.entry].subtree_len;
        self.builder
            .entries
            .extend_from_slice(&tree[outer.entry..outer.entry + len]);

        // Preserve inner candidates for a later edit inside this copy.
        // A speculative call that yielded a shared node can have probed
        // further than the outer call. Keep only covered dependencies.
        for inner in &anchors[old + 1..] {
            if inner.entry >= outer.entry + len {
                break;
            }
            if inner.entry > outer.entry && inner.examined <= outer.examined {
                output.anchors.push(Anchor {
                    entry: entry + (inner.entry - outer.entry),
                    position: call.position + (inner.position - outer.position),
                    examined: call.position + (inner.examined - outer.position),
                });
            }
        }
        // A different caller can bind this same match to another name.
        let mut detail = previous.tree.table.decode(tree[outer.entry].code);
        detail.binding_name = element.binding_name;
        self.builder.entries[entry].code = self.builder.table.encode(detail);
        if previous.tree.table.has_other() {
            for node in &mut self.builder.entries[entry + 1..entry + len] {
                node.code = match node.code {
                    super::Code::Entry { .. } => continue,
                    super::Code::Other(_) => self
                        .builder
                        .table
                        .keep(previous.tree.table.decode(node.code)),
                    super::Code::Repair(_) => self
                        .builder
                        .table
                        .repair(previous.tree.table.decode(node.code)),
                };
            }
        }
        self.edit.scratch.reused += 1;
        self.edit.scratch.nodes += len;
        true
    }
}
