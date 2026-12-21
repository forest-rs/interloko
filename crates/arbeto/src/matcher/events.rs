//! Emit only the winning derivation. The consumer owns the output format.

use super::{ChildLink, MemoKey, NodeId, ParseContext, RuleMatch, match_region};
use crate::{
    AlternativeId, CompiledGrammar, ParseError, ParseMetrics, RuleNodeKind, Span, TriviaPolicy,
};

/// Where to resume after emitting a child. A long left-associative chain
/// can have a deep winning tree even when matching uses little stack.
pub(super) struct Ancestor {
    remaining: core::ops::Range<usize>,
    end: usize,
}

/// Metadata shared by branch starts and tokens. Text borrows the input,
/// while names and literal spellings borrow the grammar.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SyntaxElement<'g, 's> {
    /// Matched rule (including action origin), region, or token kind.
    pub kind: RuleNodeKind<'g>,
    /// Half-open byte range including the caller's source offset.
    pub span: Span,
    /// Exact input spelling, including interior trivia for a branch.
    pub text: &'s str,
    /// Authored top-level branch for a retained rule, token or custom trivia.
    /// Resolve with [`CompiledGrammar::declaration`] on the same grammar stack.
    /// Synthetic wrappers, unparsed bytes and anonymous terminals have no origin.
    /// This is independent of the optional label and any semantic action.
    pub origin: Option<AlternativeId>,
    /// Label of the winning alternative.
    pub alternative_name: Option<&'g str>,
    /// Binding on the incoming edge, if any.
    pub binding_name: Option<&'g str>,
}

/// One step in a lossless traversal of a completed match.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SyntaxEvent<'g, 's> {
    /// Open a region or retained branch, including an empty one.
    Start(SyntaxElement<'g, 's>),
    /// Emit a terminal, named token or trivia. Concatenating the text of
    /// these events reconstructs the input. A `token` rule emits just this
    /// event, with its name, span and any binding or alternative label.
    Token(SyntaxElement<'g, 's>),
    /// Close the most recent unmatched start.
    Finish,
}

/// Send a successful region directly to a host tree builder or consumer.
///
/// Matching finishes before the first event. Failure (including trailing
/// input) emits nothing. Events include an outer region and original trivia.
/// This uses the match arena without constructing a [`crate::SyntaxTree`] tree.
/// Use [`crate::Parser::parse_syntax`] for partial trees on failure.
pub fn visit_region_lossless<'g, 's>(
    grammar: &CompiledGrammar<'g>,
    root_rule: &'g str,
    source: &'s str,
    source_offset: usize,
    emit: impl FnMut(SyntaxEvent<'g, 's>),
) -> Result<ParseMetrics, ParseError<'g>> {
    grammar
        .parser()
        .visit_lossless(root_rule, source, source_offset, emit)
}

pub(super) fn visit<'g, 's>(
    context: &mut ParseContext<'_, 'g, 's>,
    root_rule: &'g str,
    emit: impl FnMut(SyntaxEvent<'g, 's>),
) -> Result<ParseMetrics, ParseError<'g>> {
    let (root, error) = match_region(context, root_rule);
    if let Some(error) = error {
        return Err(error);
    }
    emit_region(context, root, None, |_| false, emit);
    Ok(context.finish_metrics())
}

/// The stream API emits only complete regions. Tree builders also retain
/// failed regions, with a single leaf for any unparsed suffix.
/// A winning recovery rule replaces its entire subtree with one error leaf.
pub(super) fn emit_region<'g, 's>(
    context: &mut ParseContext<'_, 'g, 's>,
    root: Option<NodeId>,
    error: Option<&ParseError<'g>>,
    mut recover: impl FnMut(SyntaxElement<'g, 's>) -> bool,
    mut emit: impl FnMut(SyntaxEvent<'g, 's>),
) {
    let source = context.source;
    let start = context.source_offset;
    let end = start + source.len();
    emit(SyntaxEvent::Start(SyntaxElement {
        kind: RuleNodeKind::Region,
        span: Span::new(start, end),
        text: source,
        alternative_name: None,
        origin: None,
        binding_name: None,
    }));
    let mut cursor = start;
    if let Some(node) = root {
        cursor = context.visit_tree(node, &mut recover, &mut emit);
    }
    // A failed root owns no prefix. In particular, leading whitespace
    // before the first mismatch belongs to the error leaf in that case.
    let suffix = match (root, error) {
        (None, _) => start,
        (_, Some(error)) => error.span.start,
        _ => end,
    };
    context.trivia_between(cursor, suffix, |t| emit(SyntaxEvent::Token(t)));
    if error.is_some() {
        emit(SyntaxEvent::Token(SyntaxElement {
            kind: RuleNodeKind::RecoveryError,
            span: Span::new(suffix, end),
            text: &source[suffix - start..],
            alternative_name: None,
            origin: None,
            binding_name: None,
        }));
    }
    emit(SyntaxEvent::Finish);
}

impl<'g, 's> ParseContext<'_, 'g, 's> {
    fn visit_tree(
        &mut self,
        root: NodeId,
        recover: &mut impl FnMut(SyntaxElement<'g, 's>) -> bool,
        emit: &mut impl FnMut(SyntaxEvent<'g, 's>),
    ) -> usize {
        let mut link = ChildLink {
            node: root,
            binding: None,
        };
        let mut cursor = self.source_offset;
        loop {
            let node = &self.arena.nodes[link.node];
            let children = node.children.clone();
            let span = Span::new(
                self.source_offset + node.start,
                self.source_offset + node.end,
            );
            let element = SyntaxElement {
                kind: node.kind,
                span,
                text: &self.source[node.start..node.end],
                alternative_name: node.alternative_name,
                origin: node.origin,
                binding_name: link.binding,
            };
            self.trivia_between(cursor, span.start, |t| emit(SyntaxEvent::Token(t)));
            let damaged = element.kind.name().is_some() && recover(element);
            if !damaged && matches!(element.kind, RuleNodeKind::Rule { .. }) {
                emit(SyntaxEvent::Start(element));
                cursor = span.start;
                self.arena.ancestors.push(Ancestor {
                    remaining: children,
                    end: span.end,
                });
            } else {
                let token = if damaged {
                    SyntaxElement {
                        kind: RuleNodeKind::RecoveryError,
                        ..element
                    }
                } else {
                    element
                };
                emit(SyntaxEvent::Token(token));
                cursor = span.end;
            }

            // Descend into the next sibling or close exhausted branches,
            // including zero-width rules with no children.
            loop {
                let Some(parent) = self.arena.ancestors.last_mut() else {
                    return cursor;
                };
                if let Some(index) = parent.remaining.next() {
                    link = self.arena.links[index];
                    break;
                }
                let end = parent.end;
                self.arena.ancestors.pop();
                self.trivia_between(cursor, end, |t| emit(SyntaxEvent::Token(t)));
                emit(SyntaxEvent::Finish);
                cursor = end;
            }
        }
    }

    fn trivia_between(
        &mut self,
        start: usize,
        end: usize,
        mut emit: impl FnMut(SyntaxElement<'g, 's>),
    ) {
        let mut pos = start - self.source_offset;
        let limit = end - self.source_offset;
        while pos < limit {
            let (next, rule, label, origin) = match self.root_lookup.trivia_policy() {
                TriviaPolicy::Default => {
                    let (len, label) = super::default_trivia_piece(&self.source[pos..limit])
                        .expect("only default trivia can separate matched tokens");
                    (pos + len, None, Some(label), None)
                }
                TriviaPolicy::Rule(name) => {
                    // The skip loop already memoized each positive step in
                    // trivia mode. Read the winning label without re-parsing.
                    let target = self
                        .root_lookup
                        .resolve_rule(name)
                        .expect("matched trivia rule");
                    let key = MemoKey {
                        id: target.id,
                        in_trivia: true,
                    };
                    let Some(&RuleMatch::Matched(id)) =
                        self.memo
                            .rules
                            .get(pos, &key, &mut self.metrics.memo_probes)
                    else {
                        unreachable!("matched trivia")
                    };
                    let node = &self.arena.nodes[id];
                    (node.end, Some(name), node.alternative_name, node.origin)
                }
                TriviaPolicy::None => unreachable!("trivia disabled"),
            };
            assert!(pos < next && next <= limit);
            emit(SyntaxElement {
                kind: RuleNodeKind::Trivia { rule },
                span: Span::new(self.source_offset + pos, self.source_offset + next),
                text: &self.source[pos..next],
                binding_name: None,
                alternative_name: label,
                origin,
            });
            pos = next;
        }
    }
}
