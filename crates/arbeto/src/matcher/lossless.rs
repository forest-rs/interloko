//! Restore trivia only between children of the winning parse. Speculative
//! matches in lookahead or discarded branches never become syntax leaves.

use alloc::vec::Vec;

use super::{MemoKey, ParseContext, RuleMatch, SyntaxElement, SyntaxEvent, events, match_region};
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
    let (root, error) = match_region(context, root_rule);
    let mut open = Vec::<RuleNode>::new();
    events::emit_region(
        context,
        root,
        error.as_ref(),
        |_| false,
        |event, capacity| {
            let node = match event {
                SyntaxEvent::Start(element) | SyntaxEvent::Token(element) => RuleNode {
                    kind: element.kind,
                    span: element.span,
                    text: element.text,
                    alternative_name: element.alternative_name,
                    binding_name: element.binding_name,
                    children: Vec::with_capacity(capacity),
                },
                SyntaxEvent::Finish => open.pop().expect("balanced region"),
            };
            if matches!(event, SyntaxEvent::Start(_)) || open.is_empty() {
                open.push(node);
            } else {
                open.last_mut().unwrap().children.push(node);
            }
        },
    );
    debug_assert_eq!(open.len(), 1);
    ParseReport {
        root: open.pop(),
        error,
        metrics: context.finish_metrics(),
    }
}

impl<'g, 's> ParseContext<'_, 'g, 's> {
    pub(super) fn trivia_between(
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
