//! Emit only the winning derivation. The consumer owns the output format.

use super::{ChildLink, Decision, Hit, MemoKey, NodeId, ParseContext, RuleMatch, match_region};
use crate::{AlternativeId, ParseError, ParseMetrics, Span, SyntaxKind, TriviaPolicy};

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
    pub kind: SyntaxKind<'g>,
    /// Half-open byte range including the caller's source offset.
    pub span: Span,
    /// Exact input spelling, including interior trivia for a branch.
    pub text: &'s str,
    /// Authored top-level branch for a retained rule, token or custom trivia.
    /// Resolve with [`crate::Grammar::declaration`] on the same grammar stack.
    /// Synthetic wrappers, unparsed bytes and anonymous terminals have no origin.
    /// This is independent of the optional label and any semantic action.
    pub origin: Option<AlternativeId>,
    /// Label of the winning alternative.
    pub alternative_name: Option<&'g str>,
    /// Binding on the incoming edge, if any.
    pub binding_name: Option<&'g str>,
}

/// One step in [`Parser::visit`](crate::Parser::visit).
/// Concatenate the [`Token`](Self::Token) texts to recover the original source.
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

pub(super) enum Stream<'a, 'g, 's> {
    Checking,
    Discarded,
    Replay {
        header: super::syntax::BatchRoot<'g>,
        end: usize,
        cursor: Option<usize>,
        emit: &'a mut dyn FnMut(SyntaxEvent<'g, 's>),
    },
}

impl<'g, 's> Stream<'_, 'g, 's> {
    pub(super) fn commit(
        &mut self,
        ctx: &mut ParseContext<'_, '_, 'g, 's>,
        start: usize,
        end: usize,
    ) {
        let Self::Replay {
            header,
            end: root_end,
            cursor,
            emit,
        } = self
        else {
            *self = Self::Discarded;
            return;
        };
        let mut at = cursor.unwrap_or_else(|| {
            let start = ctx.source_offset + start;
            header.open(ctx, start, *root_end, &mut **emit);
            start
        });
        for i in 0..ctx.arena.pending.len() {
            at = ctx.visit_tree(ctx.arena.pending[i], at, None, emit);
        }
        let through = ctx.source_offset + end;
        ctx.trivia_between(at, through, |t| emit(SyntaxEvent::Token(t)));
        *cursor = Some(through);
    }
}

pub(super) fn visit<'a, 'g, 's>(
    context: &mut ParseContext<'a, '_, 'g, 's>,
    root_rule: &'g str,
    batch_size: Option<usize>,
    emit: &'a mut impl FnMut(SyntaxEvent<'g, 's>),
) -> Result<ParseMetrics, ParseError<'g>> {
    let header = batch_size.and_then(|_| super::syntax::BatchRoot::for_root(context, root_rule));
    if let (Some(size), Some(_)) = (batch_size, &header) {
        context.output.flush_at = size;
        context.stream = Some(Stream::Checking);
    } else {
        context.enable_retirement();
    }
    let (root, error) = match_region(context, root_rule);
    if let Some(error) = error {
        return Err(error.error);
    }
    let (Some(header), Some(Stream::Discarded)) = (header, context.stream.take()) else {
        emit_region(context, root, None, None, emit);
        return Ok(context.finish_metrics());
    };

    // Once the whole region is known to match we can replay the same
    // immutable source and emit each committed group without buffering it.
    let end = context.source_offset + context.node_end(root.expect("matched region"));
    context.metrics = context.finish_metrics();
    context.clear_matches();
    context.stream = Some(Stream::Replay {
        header,
        end,
        cursor: None,
        emit,
    });
    let (root, error) = match_region(context, root_rule);
    debug_assert!(error.is_none());
    let root = root.expect("verified root");
    let Some(Stream::Replay {
        cursor: Some(mut at),
        mut emit,
        ..
    }) = context.stream.take()
    else {
        unreachable!("replay reached the same batch boundary")
    };
    for i in context.arena.children(root) {
        at = context.visit_tree(context.arena.links[i], at, None, &mut emit);
    }
    context.trivia_between(at, end, |t| emit(SyntaxEvent::Token(t)));
    emit(SyntaxEvent::Finish);
    end_region(context, true, end, None, &mut emit);
    Ok(context.finish_metrics())
}

/// A tree builder can accept the match IDs directly, before we resolve
/// spellings for public events. An editor may instead reuse a whole subtree.
pub(super) trait Sink<'g, 's> {
    fn event(&mut self, event: SyntaxEvent<'g, 's>);

    // Accept just this entry. The walker still emits its children and Finish.
    fn matched(
        &mut self,
        _decision: Decision<'g>,
        _width: usize,
        _binding: Option<&'g str>,
    ) -> bool {
        false
    }

    // Accept the complete subtree. No more events are due for this node.
    fn subtree(&mut self, _node: NodeId, _element: SyntaxElement<'g, 's>) -> bool {
        false
    }
}

impl<'g, 's, F: FnMut(SyntaxEvent<'g, 's>)> Sink<'g, 's> for F {
    fn event(&mut self, event: SyntaxEvent<'g, 's>) {
        self(event);
    }
}

/// The stream API emits only complete regions. Tree builders also retain
/// failed regions, with a single leaf for any unparsed suffix.
/// A winning recovery rule replaces its entire subtree with one error leaf.
pub(super) fn emit_region<'g, 's>(
    context: &mut ParseContext<'_, '_, 'g, 's>,
    root: Option<NodeId>,
    error: Option<&super::RegionFailure<'g>>,
    recover: Option<super::syntax::Recovery<'_, 'g>>,
    emit: &mut impl Sink<'g, 's>,
) {
    emit.event(begin_region(context));
    let start = context.source_offset;
    let cursor = if let Some(node) = root {
        context.visit_tree(
            ChildLink {
                node,
                binding: None,
            },
            start,
            recover,
            emit,
        )
    } else {
        start
    };
    if !context.stopped() {
        end_region(context, root.is_some(), cursor, error, emit);
    }
}

pub(super) fn begin_region<'g, 's>(context: &ParseContext<'_, '_, 'g, 's>) -> SyntaxEvent<'g, 's> {
    let source = context.source;
    let start = context.source_offset;
    let end = start + source.len();
    SyntaxEvent::Start(SyntaxElement {
        kind: SyntaxKind::Region,
        span: Span::new(start, end),
        text: source,
        alternative_name: None,
        origin: None,
        binding_name: None,
    })
}

pub(super) fn end_region<'g, 's>(
    context: &mut ParseContext<'_, '_, 'g, 's>,
    matched: bool,
    cursor: usize,
    error: Option<&super::RegionFailure<'g>>,
    emit: &mut impl Sink<'g, 's>,
) {
    let source = context.source;
    let start = context.source_offset;
    let end = start + source.len();
    // A failed root owns no prefix. In particular, leading whitespace
    // before the first mismatch belongs to the error leaf in that case.
    let suffix = match (matched, error) {
        (false, _) => start,
        (_, Some(error)) => error.suffix,
        _ => end,
    };
    context.trivia_between(cursor, suffix, |t| emit.event(SyntaxEvent::Token(t)));
    if error.is_some() {
        emit.event(SyntaxEvent::Token(SyntaxElement {
            kind: SyntaxKind::RecoveryError,
            span: Span::new(suffix, end),
            text: &source[suffix - start..],
            alternative_name: None,
            origin: None,
            binding_name: None,
        }));
    }
    emit.event(SyntaxEvent::Finish);
}

impl<'g, 's> ParseContext<'_, '_, 'g, 's> {
    pub(super) fn visit_tree(
        &mut self,
        mut link: ChildLink<'g>,
        mut cursor: usize,
        mut recover: Option<super::syntax::Recovery<'_, 'g>>,
        emit: &mut impl Sink<'g, 's>,
    ) -> usize {
        loop {
            let node = &self.arena.nodes[link.node];
            let span = Span::new(
                self.source_offset + node.start,
                self.source_offset + node.end,
            );
            if self.budget.is_some_and(|work| !work.charge(span.start, 1)) {
                return cursor;
            }
            self.trivia_between(cursor, span.start, |t| emit.event(SyntaxEvent::Token(t)));
            if self.emit_entry(link, span, recover.as_mut(), emit) {
                cursor = span.start;
                self.arena.ancestors.push(Ancestor {
                    remaining: self.arena.children(link.node),
                    end: span.end,
                });
            } else {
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
                self.trivia_between(cursor, end, |t| emit.event(SyntaxEvent::Token(t)));
                emit.event(SyntaxEvent::Finish);
                cursor = end;
            }
        }
    }

    // Return whether the walker must descend and close this branch.
    fn emit_entry(
        &self,
        link: ChildLink<'g>,
        span: Span,
        recover: Option<&mut super::syntax::Recovery<'_, 'g>>,
        emit: &mut impl Sink<'g, 's>,
    ) -> bool {
        let node = &self.arena.nodes[link.node];
        let decision = self.arena.decision(link.node);
        // Only named matches can carry a recovery annotation. A direct
        // match needs neither a source slice nor a lookup by declaration.
        if (recover.is_none() || matches!(decision, Decision::Terminal(_)))
            && emit.matched(decision, node.end - node.start, link.binding)
        {
            return matches!(decision, Decision::Rule(..));
        }

        let (kind, origin, alternative_name) = match decision {
            Decision::Rule(id, label) | Decision::Token(id, label) => {
                let name = self
                    .root_lookup
                    .declaration(id.declaration)
                    .expect("matched declaration")
                    .name;
                let kind = if matches!(decision, Decision::Rule(..)) {
                    SyntaxKind::Rule { name }
                } else {
                    SyntaxKind::Token { name }
                };
                (kind, Some(id), label)
            }
            Decision::Terminal(id) => (self.root_lookup.terminal_kind(id), None, None),
            Decision::Leaf(kind) => (kind, None, None),
            Decision::Inline => {
                unreachable!("inline children are spliced into their parent")
            }
        };
        let element = SyntaxElement {
            kind,
            span,
            text: &self.source[node.start..node.end],
            alternative_name,
            origin,
            binding_name: link.binding,
        };
        let recovery =
            recover.and_then(|recovery| recovery.token(self.root_lookup, self.budget, element));
        if recovery.is_none() && emit.subtree(link.node, element) {
            false
        } else if recovery.is_none() && matches!(element.kind, SyntaxKind::Rule { .. }) {
            emit.event(SyntaxEvent::Start(element));
            true
        } else {
            let token = SyntaxElement {
                kind: recovery.unwrap_or(element.kind),
                ..element
            };
            emit.event(SyntaxEvent::Token(token));
            false
        }
    }

    fn trivia_node(&mut self, pos: usize, name: &'g str) -> NodeId {
        // The output walk is monotonic. Discard trivia from abandoned
        // alternatives or inside opaque tokens as we pass it.
        if pos < self.memo.base {
            loop {
                let id = self.arena.trivia.pop_front().expect("retired trivia");
                if self.arena.nodes[id].start >= pos {
                    debug_assert_eq!(self.arena.nodes[id].start, pos);
                    break id;
                }
            }
        } else {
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
            let Some((_, &RuleMatch::Matched(Hit::Node(id)))) =
                self.memo
                    .rules
                    .get(pos - self.memo.base, &key, &mut self.metrics.memo_probes)
            else {
                unreachable!("matched trivia")
            };
            id
        }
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
            let (next, rule, label, origin) = match self.root_lookup.trivia_policy() {
                TriviaPolicy::Default => {
                    let (len, label) = super::default_trivia_piece(&self.source[pos..limit])
                        .expect("only default trivia can separate matched tokens");
                    (pos + len, None, Some(label), None)
                }
                TriviaPolicy::Rule(name) => {
                    let id = self.trivia_node(pos, name);
                    let node = &self.arena.nodes[id];
                    let Decision::Token(id, label) = self.arena.decision(id) else {
                        unreachable!("custom trivia matches as a token");
                    };
                    (node.end, Some(name), label, Some(id))
                }
                TriviaPolicy::None => unreachable!("trivia disabled"),
            };
            assert!(pos < next && next <= limit);
            emit(SyntaxElement {
                kind: SyntaxKind::Trivia { rule },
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
