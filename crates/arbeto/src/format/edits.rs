//! Collect whitespace replacements from the two parses already checked by the formatter.

use crate::{Parse, Parser, Span, SyntaxNode};

use super::{
    Error, checked,
    layout::{Doc, Docs},
    whitespace,
};
use alloc::{string::String, vec::Vec};

/// Which edge of new whitespace should keep a cursor at an insertion point
/// or inside a replaced gap?
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Affinity {
    /// Stay with the preceding token.
    Before,
    /// Stay with the following token.
    After,
}

struct Change {
    old: Span,
    // The output position after this edit includes all earlier edits.
    new_end: usize,
    replacement: core::ops::Range<usize>,
}

/// Checked formatting edits against one immutable UTF-8 file.
/// Hosts choose complete syntax regions and submit them in source order.
/// Omitted regions, including damaged or suppressed code, stay byte-identical.
pub struct FormatEdits<'s> {
    source: &'s str,
    through: usize,
    changes: Vec<Change>,
    replacements: String,
}

impl<'s> FormatEdits<'s> {
    /// Start an empty batch in the coordinates of `source`.
    pub fn new(source: &'s str) -> Self {
        Self {
            source,
            through: 0,
            changes: Vec::new(),
            replacements: String::new(),
        }
    }

    /// Format one complete region. The parse must refer to the original file
    /// at its absolute byte offset. An error leaves the batch unchanged.
    pub fn format<'g>(
        &mut self,
        parser: &mut Parser<'_, 'g>,
        rule: &'g str,
        parsed: &Parse<'g, '_>,
        width: usize,
        build: impl for<'a, 't> Fn(SyntaxNode<'a, 'g, 't>) -> (Docs<'t>, Doc),
    ) -> Result<(), Error> {
        self.collect(parser, rule, super::intact(parsed)?, width, build)
    }

    /// Format an independently parseable, unbound rule already present in a
    /// syntax tree. The caller chooses a boundary that needs no outside
    /// lookahead. Only changed output is parsed, using the same rule.
    pub fn format_node<'g>(
        &mut self,
        parser: &mut Parser<'_, 'g>,
        node: SyntaxNode<'_, 'g, '_>,
        width: usize,
        build: impl for<'a, 't> Fn(SyntaxNode<'a, 'g, 't>) -> (Docs<'t>, Doc),
    ) -> Result<(), Error> {
        let crate::SyntaxKind::Rule { name } = node.element().kind else {
            return Err(Error::Unnamed);
        };
        if node.element().binding_name.is_some()
            || node
                .walk()
                .any(|n| n.element().kind.role() == crate::SyntaxRole::RecoveryError)
        {
            return Err(Error::BoundOrDamaged);
        }
        self.collect(parser, name, node, width, build)
    }

    fn collect<'g>(
        &mut self,
        parser: &mut Parser<'_, 'g>,
        rule: &'g str,
        root: SyntaxNode<'_, 'g, '_>,
        width: usize,
        build: impl for<'a, 't> Fn(SyntaxNode<'a, 'g, 't>) -> (Docs<'t>, Doc),
    ) -> Result<(), Error> {
        let span = root.span();
        if span.start < self.through || self.source.get(span.start..span.end) != Some(root.text()) {
            return Err(Error::SourceMismatch);
        }
        checked(parser, rule, root, width, build, |after| {
            // Structural equivalence pairs repeated tokens unambiguously.
            // Keep the exact comments and spellings between the gaps.
            for (old, new) in gaps(root).zip(gaps(after)) {
                let replacement = after.text_at(new).unwrap();
                if self.source[old.start..old.end] == *replacement {
                    continue;
                }
                let start = self.replacements.len();
                self.replacements.push_str(replacement);
                let new_end = self.shift(old.start) + replacement.len();
                self.changes.push(Change {
                    old,
                    new_end,
                    replacement: start..self.replacements.len(),
                });
            }
        })?;
        self.through = span.end;
        Ok(())
    }

    /// Replacements in ascending original byte order. Apply in reverse
    /// when mutating an existing buffer in place.
    pub fn edits(&self) -> impl DoubleEndedIterator<Item = (Span, &str)> + ExactSizeIterator {
        self.changes
            .iter()
            .map(|c| (c.old, &self.replacements[c.replacement.clone()]))
    }

    /// Apply all edits in one pass over the original source.
    pub fn apply(&self) -> String {
        let mut output = String::with_capacity(self.shift(self.source.len()));
        let mut start = 0;
        for (span, replacement) in self.edits() {
            output.push_str(&self.source[start..span.start]);
            output.push_str(replacement);
            start = span.end;
        }
        output.push_str(&self.source[start..]);
        output
    }

    // Position after the final edit, used while appending and sizing output.
    fn shift(&self, byte: usize) -> usize {
        self.changes
            .last()
            .map_or(byte, |c| c.new_end + (byte - c.old.end))
    }

    /// Map an original UTF-8 boundary to the formatted file in logarithmic time.
    /// The edges of a nonempty gap stay attached to their respective tokens.
    /// Invalid byte positions return `None`.
    pub fn map_cursor(&self, byte: usize, affinity: Affinity) -> Option<usize> {
        if !self.source.is_char_boundary(byte) {
            return None;
        }
        // Only an insertion at this exact position depends on affinity.
        let n = self.changes.partition_point(|c| {
            c.old.start < byte
                || (c.old.start == byte && c.old.is_empty() && affinity == Affinity::After)
        });
        let Some(change) = self.changes[..n].last() else {
            return Some(byte);
        };
        if byte >= change.old.end {
            return Some(change.new_end + (byte - change.old.end));
        }
        // Strictly inside replaced whitespace.
        Some(match affinity {
            Affinity::Before => change.new_end - change.replacement.len(),
            Affinity::After => change.new_end,
        })
    }
}

// Include the leading and trailing gaps. Zero-width nodes carry no spelling.
fn gaps(root: SyntaxNode<'_, '_, '_>) -> impl Iterator<Item = Span> {
    let span = root.span();
    let mut end = span.start;
    root.leaves()
        .filter(|&n| !whitespace(n) && !n.span().is_empty())
        .map(|n| n.span())
        .chain(core::iter::once(Span::new(span.end, span.end)))
        .map(move |next| {
            let gap = Span::new(end, next.start);
            end = next.end;
            gap
        })
}

#[cfg(test)]
mod tests {
    use super::{Affinity::*, *};
    use crate::Grammar;
    use alloc::borrow::ToOwned;

    fn grammar() -> Grammar<'static> {
        Grammar::compile(
            "grammar letters
            rule trivia raw = [ \\t\\n]+ #whitespace
            rule item = letter letter
            rule letter token = [a-z]",
        )
        .unwrap()
    }

    fn output<'s>(text: &'s str) -> (Docs<'s>, Doc) {
        let mut docs = Docs::default();
        let root = docs.text(text);
        (docs, root)
    }

    #[test]
    fn formatting_cannot_wrap_a_valid_input_span() {
        let grammar = grammar();
        let mut parser = grammar.parser();
        let parsed = parser.parse("item", "ab", usize::MAX - 2).unwrap();
        assert_eq!(parsed.root().span().end, usize::MAX);
        let result = crate::format::render(&mut parser, "item", &parsed, 80, |_| output("a b"));
        assert_eq!(result, Err(Error::OffsetOverflow));
    }

    #[test]
    fn a_layout_limit_on_either_pass_leaves_the_batch_unchanged() {
        let grammar = grammar();
        let mut parser = grammar.parser();
        let source = "   ab";
        let parsed = parser.parse("item", "ab", 3).unwrap();
        let mut edits = FormatEdits::new(source);
        for limit_on in ["ab", "a b"] {
            let error = edits
                .format(&mut parser, "item", &parsed, 80, |root| {
                    if root.text() == limit_on {
                        let (mut docs, mut doc) = output("ab");
                        for _ in 0..1024 {
                            doc = docs.nest(1, doc);
                        }
                        (docs, doc)
                    } else {
                        output("a b")
                    }
                })
                .unwrap_err();
            assert_eq!(
                error,
                Error::LayoutLimit {
                    span: Span::new(3, 5)
                }
            );
            assert_eq!(edits.apply(), source);
        }
    }

    #[test]
    fn cursors_keep_their_side_of_insertions_and_replacements() {
        let grammar = grammar();
        let mut parser = grammar.parser();
        let source = "πab|a   b|ab";
        let mut edits = FormatEdits::new(source);
        for (start, end) in [(2, 4), (5, 10)] {
            let parsed = parser.parse("item", &source[start..end], start).unwrap();
            edits
                .format(&mut parser, "item", &parsed, 80, |_| output("a b"))
                .unwrap();
        }
        assert_eq!(
            edits.edits().collect::<Vec<_>>(),
            [(Span::new(3, 3), " "), (Span::new(6, 9), " ")]
        );
        assert_eq!(edits.apply(), "πa b|a b|ab");
        let both = |i| (edits.map_cursor(i, Before), edits.map_cursor(i, After));
        assert_eq!(both(1), (None, None));
        assert_eq!(both(3), (Some(3), Some(4)));
        assert_eq!(both(6), (Some(7), Some(7)));
        assert_eq!(both(7), (Some(7), Some(8)));
        assert_eq!(both(9), (Some(8), Some(8)));
        assert_eq!(both(source.len()), (Some(12), Some(12)));
        assert_eq!(both(source.len() + 1), (None, None));
    }

    #[test]
    fn include_edge_gaps_and_replay_edits_backwards() {
        let grammar = grammar();
        let mut parser = grammar.parser();
        let input = "  a b ";
        let mut edits = FormatEdits::new(input);
        let parsed = parser.parse("item", input, 0).unwrap();
        edits
            .format(&mut parser, "item", &parsed, 80, |_| output("ab\n"))
            .unwrap();
        let mut text = input.to_owned();
        for (span, new) in edits.edits().rev() {
            text.replace_range(span.start..span.end, new);
        }
        assert_eq!(text, "ab\n");
        assert_eq!(edits.apply(), text);
    }

    #[test]
    fn stale_damaged_or_overlapping_regions_cannot_corrupt_the_batch() {
        let grammar = grammar();
        let mut parser = grammar.parser();
        let mut edits = FormatEdits::new("ab**cd");
        let parsed = parser.parse("item", "ab", 0).unwrap();
        edits
            .format(&mut parser, "item", &parsed, 80, |_| output("a b"))
            .unwrap();
        for invalid in [
            parsed,
            parser.inspect("item", "**", 2),
            parser.parse("item", "xx", 4).unwrap(),
        ] {
            assert!(
                edits
                    .format(&mut parser, "item", &invalid, 80, |_| output("x x"))
                    .is_err()
            );
        }
        let valid = parser.parse("item", "cd", 4).unwrap();
        assert!(
            edits
                .format(&mut parser, "item", &valid, 80, |_| output("d c"))
                .is_err()
        );
        assert_eq!(edits.apply(), "a b**cd");
        edits
            .format(&mut parser, "item", &valid, 80, |_| output("c d"))
            .unwrap();
        assert_eq!(edits.apply(), "a b**c d");
    }
    #[test]
    fn a_subtree_cannot_move_trivia_to_its_parent() {
        let grammar = grammar();
        let mut parser = grammar.parser();
        let parsed = parser.parse("item", "ab", 0).unwrap();
        let mut edits = FormatEdits::new("ab");
        let node = parsed.matched().unwrap();
        let error = edits
            .format_node(&mut parser, node, 80, |_| output(" a b"))
            .unwrap_err();
        assert_eq!(error, Error::BoundaryChanged);
        assert!(
            edits
                .format_node(&mut parser, node, 80, |_| output("b a"))
                .is_err()
        );
        assert_eq!(edits.edits().len(), 0);
        edits
            .format_node(&mut parser, node, 80, |_| output("a b"))
            .unwrap();
        assert_eq!(edits.apply(), "a b");
    }
}
