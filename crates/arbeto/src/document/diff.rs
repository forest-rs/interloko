//! Compare both trees while the replacement still borrows parser scratch.

use crate::{Span, SyntaxKind, SyntaxNode};
use alloc::vec::Vec;

/// The most significant difference between two parses of one record.
///
/// This describes syntax. A host may still attach meaning to comments or
/// need to revalidate a changed literal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum SyntaxChangeKind {
    /// Only grammar trivia changed. Explicit whitespace tokens count as syntax.
    Trivia,
    /// The same non-trivia tree and alternatives, with different leaf text.
    Spelling,
    /// Non-trivia nodes, nesting, bindings, origins or recovery markers changed.
    Structure,
}

/// One region's text edit and its effect on syntax.
///
/// The two byte ranges exclude the longest common UTF-8 prefix and then
/// the longest remaining common suffix. Each is in its own revision's
/// file coordinates. Multiple edits form a single window. A changed
/// alternative may affect syntax well outside that window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SyntaxChange {
    /// Text removed from the previous revision.
    pub old: Span,
    /// Text inserted in the new revision.
    pub new: Span,
    /// Classification across the entire record.
    pub kind: SyntaxChangeKind,
}

pub(super) struct Replacement<'a> {
    pub text: &'a str,
    pub start: usize,
    pub compare: bool,
    pub work: Option<&'a crate::WorkBudget<'a>>,
}

impl Replacement<'_> {
    pub fn difference(
        &self,
        old: SyntaxNode<'_, '_, '_>,
        new: SyntaxNode<'_, '_, '_>,
    ) -> Option<SyntaxChange> {
        if !self.compare {
            return None;
        }
        let a = old.text();
        let b = new.text();
        let prefix = a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
        let prefix = a.floor_char_boundary(prefix);
        let suffix = a[prefix..]
            .bytes()
            .rev()
            .zip(b[prefix..].bytes().rev())
            .take_while(|(x, y)| x == y)
            .count();
        let suffix = a.len() - a.ceil_char_boundary(a.len() - suffix);
        let start = self.start + prefix;
        Some(SyntaxChange {
            old: Span::new(start, self.start + a.len() - suffix),
            new: Span::new(start, self.start + b.len() - suffix),
            kind: classify(old, new),
        })
    }
}

// Depth plus preorder distinguishes reparenting even when every name and
// spelling stays the same. Raw subtree lengths would also count trivia.
fn significant<'a, 'g, 's>(
    root: SyntaxNode<'a, 'g, 's>,
) -> impl Iterator<Item = (usize, SyntaxNode<'a, 'g, 's>)> {
    let mut ends = Vec::new();
    root.walk().enumerate().filter_map(move |(i, node)| {
        while ends.last() == Some(&i) {
            ends.pop();
        }
        if matches!(node.element().kind, SyntaxKind::Trivia { .. }) {
            return None;
        }
        let depth = ends.len();
        if node.subtree_len() > 1 {
            ends.push(i + node.subtree_len());
        }
        Some((depth, node))
    })
}

fn classify(old: SyntaxNode<'_, '_, '_>, new: SyntaxNode<'_, '_, '_>) -> SyntaxChangeKind {
    let mut kind = SyntaxChangeKind::Trivia;
    let mut before = significant(old);
    let mut after = significant(new);
    loop {
        let ((da, a), (db, b)) = match (before.next(), after.next()) {
            (Some(a), Some(b)) => (a, b),
            (None, None) => return kind,
            _ => return SyntaxChangeKind::Structure,
        };
        let left = a.element();
        let right = b.element();
        if da != db
            || left.kind != right.kind
            || left.origin != right.origin
            || left.binding_name != right.binding_name
            || left.alternative_name != right.alternative_name
            || a.from_editing_layer() != b.from_editing_layer()
        {
            return SyntaxChangeKind::Structure;
        }
        if !matches!(left.kind, SyntaxKind::Rule { .. } | SyntaxKind::Region)
            && left.text != right.text
        {
            kind = SyntaxChangeKind::Spelling;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Document, Grammar};

    #[test]
    fn edits_keep_file_coordinates_and_compare_only_significant_syntax() {
        let grammar = Grammar::compile(
            "rule file = item+\nrule item = name `;`\nrule name token = [a-zα-ω]+",
        )
        .unwrap();
        for mut doc in [
            Document::new(grammar.parser(), "file"),
            Document::recovering(grammar.parser(), "file"),
            Document::with_subtrees(grammar.parser(), "file", "item").unwrap(),
            Document::recovering_with_subtrees(grammar.parser(), "file", "item").unwrap(),
        ] {
            doc.update(
                0,
                "x;|a; α;|b;",
                &[Span::new(0, 2), Span::new(3, 9), Span::new(10, 12)],
            )
            .unwrap();
            let (_, unchanged) = doc.replace_region_with_diff(1, 1, "a; α;").unwrap();
            assert_eq!(unchanged, None);
            let (_, spacing) = doc.replace_region_with_diff(2, 1, "a;   α;").unwrap();
            assert_eq!(
                spacing,
                Some(SyntaxChange {
                    old: Span::new(6, 6),
                    new: Span::new(6, 8),
                    kind: SyntaxChangeKind::Trivia,
                })
            );
            let (_, rename) = doc.replace_region_with_diff(3, 1, "a;   βeta;").unwrap();
            assert_eq!(
                rename,
                Some(SyntaxChange {
                    old: Span::new(8, 10),
                    new: Span::new(8, 13),
                    kind: SyntaxChangeKind::Spelling,
                })
            );
            let (_, add) = doc.replace_region_with_diff(4, 1, "a;   βeta; c;").unwrap();
            assert_eq!(add.unwrap().kind, SyntaxChangeKind::Structure);
            let (_, damage) = doc.replace_region_with_diff(5, 1, "a;   βeta; c").unwrap();
            assert_eq!(damage.unwrap().kind, SyntaxChangeKind::Structure);
            assert!(doc.region(1).unwrap().root().contains_recovery());
            assert_eq!(doc.region(2).unwrap().root().text(), "b;");
        }
    }

    #[test]
    fn a_shared_trailing_byte_cannot_split_a_scalar() {
        let grammar = Grammar::compile("rule name token = [α-ωа-я]+").unwrap();
        let mut doc = Document::new(grammar.parser(), "name");
        doc.update(0, "α", &[Span::new(0, 2)]).unwrap();
        // Greek alpha and Cyrillic be have the same final UTF-8 byte.
        let (_, change) = doc.replace_region_with_diff(1, 0, "б").unwrap();
        assert_eq!(change.unwrap().old, Span::new(0, 2));
    }
}
