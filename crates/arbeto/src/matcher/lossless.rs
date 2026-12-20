//! Restore trivia only between children of the winning parse. Speculative
//! matches in lookahead or discarded branches never become syntax leaves.

use alloc::vec::Vec;

use super::{MemoKey, ParseContext, RuleMatch, SyntaxElement, inspect_region_with, recovery_node};
use crate::{
    CompiledGrammar, Parse, ParseError, ParseReport, RuleNode, RuleNodeKind, Span, TriviaPolicy,
};

/// Parses a complete region, keeping whitespace and comments as syntax leaves.
///
/// The root is a [`RuleNodeKind::Region`] covering the full input. Its only
/// named child is the requested rule, with its original span and captures.
/// Outer trivia surrounds that child. Interior trivia belongs to the smallest
/// enclosing rule. A custom trivia rule contributes one leaf per successful
/// match, with its branch label in [`RuleNode::alternative_name`].
///
/// Use [`RuleNode::leaves`] for source-order reconstruction. Callers that
/// don't need trivia can use [`crate::interpret_region_compiled`] to skip
/// this pass and keep their original child indices.
pub fn interpret_region_lossless<'g, 's>(
    grammar: &CompiledGrammar<'g>,
    root_rule: &'g str,
    source: &'s str,
    source_offset: usize,
) -> Result<Parse<'g, 's>, ParseError<'g>> {
    inspect_region_lossless(grammar, root_rule, source, source_offset).into_result()
}

/// Preserves the full source even when [`interpret_region_lossless`] would fail.
///
/// Like [`crate::inspect_region_compiled`], reports the original error and
/// keeps any matched prefix. A [`RuleNodeKind::RecoveryError`] leaf holds
/// unparsed input, including the entire input if the root failed. A region
/// wrapper is always present. Check [`ParseReport::is_success`] before
/// interpreting actions.
#[must_use]
pub fn inspect_region_lossless<'g, 's>(
    grammar: &CompiledGrammar<'g>,
    root_rule: &'g str,
    source: &'s str,
    source_offset: usize,
) -> ParseReport<'g, 's> {
    grammar
        .parser()
        .parse_lossless(root_rule, source, source_offset)
}

pub(super) fn inspect<'g, 's>(
    context: &mut ParseContext<'_, 'g, 's>,
    root_rule: &'g str,
) -> ParseReport<'g, 's> {
    let source = context.source;
    let source_offset = context.source_offset;
    let mut report = inspect_region_with(context, root_rule);
    let mut children = Vec::new();
    if let Some(root) = report.root.take() {
        children.push(root);
    }
    if let Some(error) = &report.error {
        // A failed root has no committed prefix. After a successful root,
        // EndOfRegion points at the first unconsumed non-trivia byte.
        let start = if children.is_empty() {
            0
        } else {
            error.span.start - source_offset
        };
        children.push(recovery_node(source, source_offset, start, source.len()));
    }
    let mut root = RuleNode {
        kind: RuleNodeKind::Region,
        span: Span::new(source_offset, source_offset + source.len()),
        text: source,
        children,
        alternative_name: None,
        binding_name: None,
    };
    context.restore_trivia(&mut root);
    report.root = Some(root);
    report.metrics = context.finish_metrics();
    report
}

impl<'g, 's> ParseContext<'_, 'g, 's> {
    fn restore_trivia(&mut self, node: &mut RuleNode<'g, 's>) {
        if node.children.is_empty()
            && (!matches!(node.kind, RuleNodeKind::Rule { .. }) || node.span.is_empty())
        {
            return;
        }
        let mut cursor = node.span.start;
        let mut gaps = false;
        for child in &mut node.children {
            self.restore_trivia(child);
            gaps |= cursor < child.span.start;
            cursor = child.span.end;
        }
        if !gaps && cursor == node.span.end {
            return;
        }
        let mut children = Vec::with_capacity(node.children.len() + 1);
        cursor = node.span.start;
        for child in node.children.drain(..) {
            self.append_trivia(cursor, child.span.start, &mut children);
            cursor = child.span.end;
            children.push(child);
        }
        self.append_trivia(cursor, node.span.end, &mut children);
        node.children = children;
    }

    fn append_trivia(&mut self, start: usize, end: usize, children: &mut Vec<RuleNode<'g, 's>>) {
        self.trivia_between(start, end, |t| {
            children.push(RuleNode {
                kind: t.kind,
                span: t.span,
                text: t.text,
                alternative_name: t.alternative_name,
                binding_name: None,
                children: Vec::new(),
            })
        });
    }

    pub(super) fn trivia_between(
        &mut self,
        start: usize,
        end: usize,
        mut emit: impl FnMut(SyntaxElement<'g, 's>),
    ) {
        let mut pos = start - self.source_offset;
        let limit = end - self.source_offset;
        while pos < limit {
            let (next, rule, label) = match self.root_lookup.trivia_policy() {
                TriviaPolicy::Default => {
                    let (len, label) = super::default_trivia_piece(&self.source[pos..limit])
                        .expect("only default trivia can separate matched tokens");
                    (pos + len, None, Some(label))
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
                    (node.end, Some(name), node.alternative_name)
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
            });
            pos = next;
        }
    }
}
