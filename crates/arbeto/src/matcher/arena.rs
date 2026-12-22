//! Store only the metadata each candidate needs. Most matches name a
//! declaration or terminal in the grammar. Materialize the rest on output.

use super::{AlternativeId, Decision, DeclarationId, MatchArena, NodeId, TerminalId};
use core::ops::Range;

pub(super) struct Record {
    pub(super) start: usize,
    pub(super) end: usize,
    tag: Tag,
}

#[derive(Clone, Copy)]
enum Tag {
    Rule {
        declaration: u32,
        first: u32,
        end: u32,
    },
    Token(DeclarationId),
    Terminal(TerminalId),
    Inline {
        first: u32,
        end: u32,
    },
    Extra(usize),
}

impl<'g> MatchArena<'g> {
    /// Byte offsets always retain their full width. Wide grammar and
    /// link indices use the same side table as labels and recovery.
    #[inline]
    pub(super) fn record(
        &mut self,
        decision: Decision<'g>,
        start: usize,
        end: usize,
        children: Range<usize>,
    ) -> NodeId {
        let tag = match decision {
            Decision::Rule(id, None)
                if id.index == 0
                    && u32::try_from(id.declaration.0).is_ok()
                    && u32::try_from(children.end).is_ok() =>
            {
                Tag::Rule {
                    declaration: id.declaration.0 as u32,
                    first: children.start as u32,
                    end: children.end as u32,
                }
            }
            Decision::Token(id, None) if id.index == 0 => Tag::Token(id.declaration),
            Decision::Terminal(id) => Tag::Terminal(id),
            Decision::Inline if u32::try_from(children.end).is_ok() => Tag::Inline {
                first: children.start as u32,
                end: children.end as u32,
            },
            _ => {
                let index = self.extra.len();
                self.extra.push((decision, children));
                Tag::Extra(index)
            }
        };
        let id = self.nodes.len();
        self.nodes.push(Record { start, end, tag });
        id
    }

    pub(super) fn inline(&self, node: NodeId) -> bool {
        match self.nodes[node].tag {
            Tag::Inline { .. } => true,
            Tag::Extra(index) => matches!(self.extra[index].0, Decision::Inline),
            _ => false,
        }
    }

    pub(super) fn children(&self, node: NodeId) -> Range<usize> {
        match self.nodes[node].tag {
            Tag::Rule { first, end, .. } | Tag::Inline { first, end } => {
                first as usize..end as usize
            }
            Tag::Extra(index) => self.extra[index].1.clone(),
            _ => 0..0,
        }
    }

    pub(super) fn decision(&self, node: NodeId) -> Decision<'g> {
        let first = |declaration| AlternativeId {
            declaration,
            index: 0,
        };
        match self.nodes[node].tag {
            Tag::Rule { declaration, .. } => {
                Decision::Rule(first(DeclarationId(declaration as usize)), None)
            }
            Tag::Token(declaration) => Decision::Token(first(declaration), None),
            Tag::Terminal(id) => Decision::Terminal(id),
            Tag::Inline { .. } => Decision::Inline,
            Tag::Extra(index) => self.extra[index].0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Grammar, SyntaxKind, parse_grammar_source};

    #[test]
    fn terminals_keep_their_spelling_across_grammar_layers() {
        let grammar = Grammar::compose(
            parse_grammar_source(
                "grammar base
                rule left = i`word` [!]
                end",
            ),
            [parse_grammar_source(
                "grammar extra extends base
                rule root = left `(` until(`)`) `)`
                end",
            )],
        )
        .unwrap();
        let parsed = grammar
            .parser()
            .parse("root", "WORD!(x)", usize::MAX - 8)
            .unwrap();
        let mut leaves = parsed
            .root()
            .walk()
            .filter(|node| node.name().is_none())
            .skip(1);
        for expected in [
            SyntaxKind::Literal { value: "word" },
            SyntaxKind::CharacterClass { value: "!" },
            SyntaxKind::Literal { value: "(" },
            SyntaxKind::OpaqueRegion { delimiter: ")" },
            SyntaxKind::Literal { value: ")" },
        ] {
            assert_eq!(leaves.next().unwrap().element().kind, expected);
        }
        assert!(leaves.next().is_none());
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn wide_offsets_and_indices_survive_recording() {
        let mut arena = MatchArena::new();
        let big = u32::MAX as usize + 42;
        for (decision, children) in [
            (Decision::Inline, 1..big),
            (
                Decision::Rule(
                    AlternativeId {
                        declaration: DeclarationId(big),
                        index: 0,
                    },
                    None,
                ),
                2..4,
            ),
            (
                Decision::Rule(
                    AlternativeId {
                        declaration: DeclarationId(0),
                        index: 0,
                    },
                    None,
                ),
                big..big + 7,
            ),
            (
                Decision::Token(
                    AlternativeId {
                        declaration: DeclarationId(5),
                        index: 2,
                    },
                    Some("number"),
                ),
                0..0,
            ),
        ] {
            let id = arena.record(decision, big, big + 3, children.clone());
            assert_eq!(arena.decision(id), decision);
            assert_eq!(arena.children(id), children);
            assert_eq!(arena.inline(id), decision == Decision::Inline);
            assert_eq!((arena.nodes[id].start, arena.nodes[id].end), (big, big + 3));
        }
    }
}
