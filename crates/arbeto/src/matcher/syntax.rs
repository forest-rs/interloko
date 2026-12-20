//! Retain a region in preorder. Child widths partition the parent's text,
//! and subtree lengths let a cursor skip descendants in constant time.

use alloc::vec::Vec;

use super::{ParseContext, SyntaxElement, SyntaxEvent, events, match_region};
use crate::tree::Selector;
use crate::{CompiledGrammar, GrammarAction, ParseError, ParseMetrics, RuleNodeKind, Span};

#[derive(Debug, PartialEq, Eq)]
struct Entry<'g> {
    kind: RuleNodeKind<'g>,
    origin: Option<crate::AlternativeId>,
    alternative_name: Option<&'g str>,
    binding_name: Option<&'g str>,
    width: usize,
    // During construction this is the previous open branch's index.
    // Finish replaces it with the number of entries including this one.
    subtree_len: usize,
}

/// A lossless region stored in one flat buffer, including any unparsed bytes.
///
/// Create with [`Parser::parse_syntax`](crate::Parser::parse_syntax). The tree
/// borrows grammar names and source text and can outlive the parser. A failed
/// parse still has a region root and a [`RuleNodeKind::RecoveryError`] leaf.
#[derive(Debug, PartialEq, Eq)]
pub struct SyntaxTree<'g, 's> {
    entries: Vec<Entry<'g>>,
    source: &'s str,
    offset: usize,
    /// Recovered failures in source order followed by any unparsed suffix
    /// or root mismatch. Spans use the original source coordinates.
    pub errors: Vec<ParseError<'g>>,
    /// Work performed while matching and restoring trivia, excluding diagnostic queries.
    pub metrics: ParseMetrics,
}

impl<'g, 's> SyntaxTree<'g, 's> {
    /// Require an error-free tree, returning the first diagnostic on failure.
    /// Keep the tree instead to inspect all errors and any partial syntax.
    pub fn into_result(self) -> Result<Self, ParseError<'g>> {
        if self.errors.is_empty() {
            Ok(self)
        } else {
            Err(self.errors.into_iter().next().unwrap())
        }
    }

    /// Visits the region at the source offset supplied to the parser.
    #[must_use]
    pub fn root(&self) -> SyntaxCursor<'_, 'g, 's> {
        SyntaxCursor {
            entries: &self.entries,
            text: self.source,
            offset: self.offset,
        }
    }

    /// Views this region at a different byte offset without rewriting the tree.
    /// Returns `None` if its end would overflow. Only cursor spans move.
    /// [`Self::errors`] retain their original coordinates.
    #[must_use]
    pub fn root_at(&self, offset: usize) -> Option<SyntaxCursor<'_, 'g, 's>> {
        offset.checked_add(self.source.len())?;
        Some(SyntaxCursor {
            offset,
            ..self.root()
        })
    }
}

/// A borrowed subtree of a [`SyntaxTree`]. Copying a cursor copies no nodes.
#[derive(Clone, Copy, Debug)]
pub struct SyntaxCursor<'a, 'g, 's> {
    entries: &'a [Entry<'g>],
    text: &'s str,
    offset: usize,
}

impl<'a, 'g, 's> SyntaxCursor<'a, 'g, 's> {
    /// Returns the kind, spelling, absolute span, binding and alternative label.
    #[must_use]
    pub fn element(self) -> SyntaxElement<'g, 's> {
        let entry = &self.entries[0];
        SyntaxElement {
            kind: entry.kind,
            origin: entry.origin,
            text: self.text,
            span: self.span(),
            alternative_name: entry.alternative_name,
            binding_name: entry.binding_name,
        }
    }

    /// The rule or token name. Anonymous terminals, trivia and errors have none.
    #[must_use]
    pub fn name(self) -> Option<&'g str> {
        self.entries[0].kind.name()
    }

    /// Whether this subtree is a rule or token with the given name.
    #[must_use]
    pub fn is_rule(self, name: &str) -> bool {
        self.name() == Some(name)
    }

    /// Borrow the action from the declaration that contributed this rule
    /// or token. Pass the same grammar stack used to create the tree.
    /// Recovery leaves and trivia never dispatch actions.
    #[must_use]
    pub fn action<'b>(self, grammar: &'b CompiledGrammar<'g>) -> Option<&'b GrammarAction<'g>> {
        self.name()?;
        grammar
            .declaration(self.entries[0].origin?.declaration)?
            .action
            .as_ref()
    }

    /// Select the direct children captured by a named action argument.
    /// The grammar distinguishes rule names from bindings and single
    /// captures from repetitions. An absent optional capture iterates zero
    /// times. A missing or non-capture argument returns `None`.
    pub fn captures(
        self,
        action: &GrammarAction<'g>,
        argument: &str,
    ) -> Option<impl Iterator<Item = Self>> {
        let (selector, limit) = Selector::from_term(action.argument(argument)?)?;
        Some(
            self.children()
                .filter(move |child| selector.matches(child.name(), child.entries[0].binding_name))
                .take(limit),
        )
    }

    /// Exact spelling including all interior trivia.
    #[must_use]
    pub fn text(self) -> &'s str {
        self.text
    }

    /// Half-open byte range at this cursor's current base offset.
    #[must_use]
    pub fn span(self) -> Span {
        Span::new(self.offset, self.offset + self.text.len())
    }

    /// Read an absolute span within this subtree at UTF-8 boundaries.
    #[must_use]
    pub fn text_at(self, span: Span) -> Option<&'s str> {
        self.text
            .get(span.start.checked_sub(self.offset)?..span.end.checked_sub(self.offset)?)
    }

    /// Visit this subtree in preorder without allocating a traversal stack.
    /// Only leaves advance the source position. The next entry after a
    /// nonempty branch is its first child, starting at the same byte.
    pub fn walk(self) -> impl Iterator<Item = Self> {
        let mut pos = 0;
        self.entries.iter().enumerate().map(move |(i, entry)| {
            let cursor = Self {
                entries: &self.entries[i..i + entry.subtree_len],
                text: &self.text[pos..pos + entry.width],
                offset: self.offset + pos,
            };
            if entry.subtree_len == 1 {
                pos += entry.width;
            }
            cursor
        })
    }

    /// Walk from this cursor to the innermost child containing a byte,
    /// skipping unrelated subtrees. End offsets are exclusive. Empty
    /// matches contain no bytes and never mask the next sibling.
    pub fn path_to_offset(self, offset: usize) -> impl Iterator<Item = Self> {
        core::iter::successors(
            (!self.text.is_empty() && self.span().contains_offset(offset)).then_some(self),
            move |cursor| {
                cursor
                    .children()
                    .find(|child| !child.text.is_empty() && child.span().contains_offset(offset))
            },
        )
    }

    /// Visit childless elements in source order, including zero-width ones.
    pub fn leaves(self) -> impl Iterator<Item = Self> {
        self.walk().filter(|node| node.entries.len() == 1)
    }

    /// First named rule or token in this subtree, including the cursor itself.
    #[must_use]
    pub fn find_rule(self, name: &str) -> Option<Self> {
        self.walk().find(|node| node.is_rule(name))
    }

    /// Immediate rules and named tokens, excluding punctuation and trivia
    /// unless explicitly matched by a named rule.
    pub fn named_children(self) -> impl Iterator<Item = Self> {
        self.children().filter(|child| child.name().is_some())
    }

    /// Iterates immediate children in source order, including trivia and
    /// zero-width matches. Skipping a subtree visits none of its descendants.
    pub fn children(self) -> impl Iterator<Item = Self> {
        let mut entries = &self.entries[1..];
        let mut text = self.text;
        let mut offset = self.offset;
        core::iter::from_fn(move || {
            let first = entries.first()?;
            let (child, rest) = entries.split_at(first.subtree_len);
            let (spelling, remaining) = text.split_at(first.width);
            let cursor = Self {
                entries: child,
                text: spelling,
                offset,
            };
            entries = rest;
            text = remaining;
            offset += first.width;
            Some(cursor)
        })
    }
}

pub(super) fn parse<'g, 's>(
    context: &mut ParseContext<'_, 'g, 's>,
    rule: &'g str,
    editing: Option<&CompiledGrammar<'g>>,
) -> SyntaxTree<'g, 's> {
    let (root, error) = match_region(context, rule);
    // Recorded matches include speculative nodes and omit default trivia.
    // Bound the estimate by the winning prefix so a failed parse or a large
    // unparsed suffix cannot reserve a second copy of the match arena.
    let capacity = root.map_or(2, |id| {
        1 + context.arena.nodes.len().min(context.node_end(id))
    });
    let mut entries = Vec::<Entry>::with_capacity(capacity);
    let mut open = usize::MAX;
    let mut errors = Vec::new();
    let recover = |element: SyntaxElement<'g, 's>| {
        let (Some(grammar), Some(origin)) = (editing, element.origin) else {
            return false;
        };
        let Some(target) = grammar
            .declaration(origin.declaration)
            .and_then(|rule| rule.annotation_value("recover"))
        else {
            return false;
        };
        errors.push(crate::interpret_rule_error_compiled(
            grammar,
            target,
            element.text,
            0,
            element.span.start,
        ));
        true
    };
    events::emit_region(
        context,
        root,
        error.as_ref(),
        recover,
        |event| match event {
            SyntaxEvent::Start(element) | SyntaxEvent::Token(element) => {
                let subtree_len = if matches!(event, SyntaxEvent::Start(_)) {
                    core::mem::replace(&mut open, entries.len())
                } else {
                    1
                };
                // The hint is usually close. Grow geometrically without
                // doubling the retained buffer for a few extra trivia leaves.
                if entries.len() == entries.capacity() {
                    entries.reserve_exact(1 + entries.len() / 4);
                }
                entries.push(Entry {
                    kind: element.kind,
                    origin: element.origin,
                    alternative_name: element.alternative_name,
                    binding_name: element.binding_name,
                    width: element.text.len(),
                    subtree_len,
                });
            }
            SyntaxEvent::Finish => {
                let len = entries.len() - open;
                open = core::mem::replace(&mut entries[open].subtree_len, len);
            }
        },
    );
    debug_assert_eq!(open, usize::MAX);
    errors.extend(error);
    SyntaxTree {
        entries,
        source: context.source,
        offset: context.source_offset,
        errors,
        metrics: context.finish_metrics(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CompiledGrammar, parse_grammar_source};

    #[test]
    fn relocation_preserves_trivia_empty_siblings_and_damaged_regions() {
        let g = CompiledGrammar::compile(parse_grammar_source(
            "rule trivia raw = [ ]+ #space | [#] [a-z]+ #comment
             rule pair = left:word empty right:word #both => emit()
             rule word raw token = [λa]+
             rule empty = [!]?",
        ));
        let mut parser = g.parser();
        for text in [" λ #note a ", " λ a ?", " λ", "", " #only "] {
            let tree = parser.parse_syntax("pair", text, 13);
            assert_eq!(tree.errors.is_empty(), text == " λ #note a ", "{text:?}");
            let moved = parser.parse_syntax("pair", text, 71);
            parser.release_storage();
            let cursor = tree.root_at(71).unwrap();
            assert_eq!(tree.metrics, moved.metrics);
            assert!(
                cursor
                    .walk()
                    .map(|n| n.element())
                    .eq(moved.root().walk().map(|n| n.element()))
            );
            assert_eq!(
                cursor
                    .leaves()
                    .map(|n| n.text())
                    .collect::<alloc::string::String>(),
                text
            );
            assert!(cursor.path_to_offset(71 + text.len()).next().is_none());
            for leaf in cursor.leaves().filter(|c| !c.text().is_empty()) {
                assert_eq!(
                    cursor
                        .path_to_offset(leaf.span().start)
                        .last()
                        .unwrap()
                        .element(),
                    leaf.element()
                );
            }
            for n in cursor.walk() {
                assert_eq!(cursor.text_at(n.span()), Some(n.text()));
            }
            assert_eq!(cursor.text_at(Span::new(70, 71)), None);
            if text.starts_with(" λ") {
                assert_eq!(cursor.text_at(Span::new(72, 73)), None);
            }
            assert_eq!(tree.root().element().span.start, 13);
            assert_eq!(tree.root_at(usize::MAX).is_some(), text.is_empty());
        }
    }
}

#[cfg(test)]
mod origins {
    use crate::{CompiledGrammar, RuleNodeKind, parse_grammar_source, parse_grammar_source_full};
    use alloc::vec::Vec;

    #[test]
    fn edited_tokens_retain_unlabeled_origins_after_backtracking_and_relocation() {
        let g = CompiledGrammar::compose(
            parse_grammar_source_full(
                "grammar base
                rule root = field:item
                rule item token = `x` #remove | `y` | `z`
                end",
            ),
            [
                parse_grammar_source_full(
                    "grammar middle extends base
                rule item += `yy` | `a`
                end",
                ),
                parse_grammar_source_full(
                    "grammar leaf extends middle
                rule item -= remove
                end",
                ),
            ],
        )
        .unwrap();
        let ids = g
            .alternative_ids(g.rule_id("item").unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            ids.iter().map(|id| id.index).collect::<Vec<_>>(),
            [0, 1, 1, 2]
        );
        assert_ne!(ids[1].declaration, ids[2].declaration);
        for (text, expected) in ["yy", "a", "y", "z"].into_iter().zip(ids) {
            let source = alloc::format!(" {text} ?");
            let tree = g.parser().parse_syntax("root", &source, 12);
            assert!(!tree.errors.is_empty());
            let mut children = tree.root_at(90).unwrap().children();
            assert_eq!(children.next().unwrap().element().origin, None);
            let token = children
                .next()
                .unwrap()
                .children()
                .next()
                .unwrap()
                .element();
            assert_eq!(token.origin, Some(expected));
            assert_eq!(token.binding_name, Some("field"));
            assert_eq!(token.span.start, 91);
            let error = children.last().unwrap().element();
            assert_eq!(error.kind, RuleNodeKind::RecoveryError);
            assert_eq!(error.origin, None);
        }
    }

    #[test]
    fn recovery_uses_the_winning_declaration_and_keeps_original_diagnostics() {
        let g = CompiledGrammar::compose(
            parse_grammar_source_full(
                "grammar base
                rule item = [0-9]
                rule fallback @recover=item = `x`
                end",
            ),
            [parse_grammar_source_full(
                "grammar editing extends base
                rule fallback += `y`
                rule list = (item | fallback)*
                end",
            )],
        )
        .unwrap();
        let mut parser = g.parser();
        let source = "x y 3 x ?";
        let plain = parser.parse_syntax("list", source, 10);
        let tree = parser.parse_recovering("list", source, 10);
        assert_eq!(plain.errors.len(), 1);
        assert_eq!(tree.errors.last(), plain.errors.first());
        assert_eq!(
            tree.errors.iter().map(|e| e.span.start).collect::<Vec<_>>(),
            [10, 16, 18]
        );
        let root = tree.root_at(100).unwrap();
        let list = root.children().next().unwrap();
        let nodes = list
            .children()
            .filter(|c| !matches!(c.element().kind, RuleNodeKind::Trivia { .. }))
            .map(|c| c.element())
            .collect::<Vec<_>>();
        assert_eq!(nodes[0].kind, RuleNodeKind::RecoveryError);
        assert_eq!(nodes[0].origin, nodes[3].origin);
        assert_eq!(nodes[0].span.start, 100);
        assert_eq!(nodes[1].kind.name(), Some("fallback"));
        assert_ne!(nodes[0].origin, nodes[1].origin);
        assert_eq!(nodes[2].kind.name(), Some("item"));
        assert_eq!(root.children().last().unwrap().element().origin, None);
        assert!(parser.parse_recovering("list", "3", 0).errors.is_empty());
    }

    #[test]
    fn cursor_actions_follow_the_author_and_captures_follow_edges() {
        let g = CompiledGrammar::compose(
            parse_grammar_source_full(
                "grammar base
                rule name token = [a-z]
                rule pair = left:name right:name => old(first: left, second: right)
                end",
            ),
            [parse_grammar_source_full(
                "grammar child extends base
                rule pair += other:name `!` => new(value: other)
                end",
            )],
        )
        .unwrap();
        let mut p = g.parser();
        for (text, expected, argument, value) in [
            ("a b", "old", "first", "a"),
            ("a b", "old", "second", "b"),
            ("x!", "new", "value", "x"),
        ] {
            let tree = p.parse_syntax("pair", text, 0).into_result().unwrap();
            let node = tree.root().find_rule("pair").unwrap();
            let action = node.action(&g).unwrap();
            assert_eq!(action.name, expected);
            assert!(
                node.captures(action, argument)
                    .unwrap()
                    .map(|c| c.text())
                    .eq([value])
            );
            assert!(node.captures(action, "missing").is_none());
        }
    }

    #[test]
    fn each_left_recursive_growth_step_retains_its_own_branch() {
        let g = CompiledGrammar::compile(parse_grammar_source(
            "rule expr = expr `+` digit | expr `-` digit | digit
             rule digit token = [0-9]",
        ));
        let tree = g.parser().parse_syntax("expr", "1+2-3", 0);
        assert!(tree.errors.is_empty());
        let mut node = tree.root();
        for index in [1, 0, 2] {
            node = node.children().next().unwrap();
            assert_eq!(node.element().origin.unwrap().index, index);
        }
    }
}
