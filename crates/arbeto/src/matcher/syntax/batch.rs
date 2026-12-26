//! A top-level repetition cannot backtrack over its successful iterations.
//! Emit their syntax while the root is still open, then reuse match storage.

use super::{
    Builder, Parse, ParseError, RecoveryReport, SyntaxElement, SyntaxEvent, recovery_token,
};
use crate::expr::RuleExpression;
use crate::matcher::{ChildLink, NodeId, ParseContext, RuleFrame, events, match_input};
use crate::{AlternativeId, RuleShape, Span, SyntaxKind};
use alloc::{boxed::Box, vec::Vec};

// Amortize the flush across thousands of match nodes. This is a trigger,
// not a limit on the size of an iteration or its lookahead.
pub(in crate::matcher) const BATCH_SIZE: usize = 8192;

pub(in crate::matcher) struct Batch<'g> {
    builder: Builder<'g>,
    errors: Vec<ParseError<'g>>,
    recovery: Option<RecoveryReport<'g>>,
    header: BatchRoot<'g>,
    cursor: usize,
}

/// A single root repetition whose completed iterations cannot be undone.
pub(in crate::matcher) struct BatchRoot<'g> {
    name: &'g str,
    label: Option<&'g str>,
    origin: AlternativeId,
}

impl<'g> BatchRoot<'g> {
    pub(in crate::matcher) fn for_root(
        ctx: &ParseContext<'_, '_, 'g, '_>,
        name: &'g str,
    ) -> Option<Self> {
        if ctx.reads.is_some() || ctx.edit.is_some() {
            return None;
        }
        let target = ctx.root_lookup.resolve_rule(name)?;
        let rule = target.rule;
        let [branch] = rule.expression.alternatives() else {
            return None;
        };
        let (body, label) = match_input(branch);
        let origin = target.branch(0).0;
        let declaration = ctx.root_lookup.declaration(origin.declaration)?;
        if !matches!(
            body,
            RuleExpression::ZeroOrMore(_) | RuleExpression::OneOrMore(_)
        ) || rule.shape == RuleShape::Token
            || !rule.excluded_text.is_empty()
            || !rule.params.is_empty()
            || declaration.annotation_value("recover").is_some()
            || target.program().1.growth.is_some()
        {
            return None;
        }
        Some(Self {
            name: declaration.name,
            label,
            origin,
        })
    }

    pub(in crate::matcher) fn open<'s>(
        &self,
        ctx: &mut ParseContext<'_, '_, 'g, 's>,
        start: usize,
        end: usize,
        mut emit: impl FnMut(SyntaxEvent<'g, 's>),
    ) {
        emit(events::begin_region(ctx));
        ctx.trivia_between(ctx.source_offset, start, |t| emit(SyntaxEvent::Token(t)));
        emit(SyntaxEvent::Start(SyntaxElement {
            kind: SyntaxKind::Rule { name: self.name },
            span: Span::new(start, end),
            text: &ctx.source[start - ctx.source_offset..end - ctx.source_offset],
            origin: Some(self.origin),
            alternative_name: self.label,
            binding_name: None,
        }));
    }
}

impl<'g> Batch<'g> {
    pub(super) fn prepare(
        ctx: &ParseContext<'_, '_, 'g, '_>,
        name: &'g str,
        limit: Option<usize>,
    ) -> Option<Box<Self>> {
        if ctx.source.len() < BATCH_SIZE {
            return None;
        }
        let header = BatchRoot::for_root(ctx, name)?;
        Some(Box::new(Self {
            builder: Builder {
                entries: Vec::new(),
                table: super::Table::new(ctx.root_lookup.symbols()),
                open: usize::MAX,
            },
            errors: Vec::new(),
            recovery: limit.map(RecoveryReport::new),
            header,
            cursor: 0,
        }))
    }

    pub(super) fn started(&self) -> bool {
        !self.builder.entries.is_empty()
    }

    pub(in crate::matcher) fn commit(
        ctx: &mut ParseContext<'_, '_, 'g, '_>,
        root: &RuleFrame<'_, 'g>,
        end: usize,
    ) {
        let mut batch = ctx.output.batch.take().unwrap();
        let first = !batch.started();
        if first {
            let start = ctx.source_offset + root.start;
            batch.cursor = start;
            batch
                .builder
                .entries
                .reserve_exact(ctx.arena.nodes.len().min(end));
            batch
                .header
                .open(ctx, start, start, |event| batch.builder.push(event));
        }
        let before = batch.builder.entries.len();
        // Match nodes omit trivia. Sample the first batch while there is
        // still spare capacity, before emitting the rest of the winning links.
        let count = ctx.arena.pending.len();
        let sample = if first { count / 2 } else { 0 };
        for i in 0..sample {
            batch.emit(ctx, ctx.arena.pending[i]);
        }
        if sample != 0 {
            batch.reserve_tail(ctx, 2);
        }
        for i in sample..count {
            batch.emit(ctx, ctx.arena.pending[i]);
        }
        batch.through(ctx, end);
        let entries = &batch.builder.entries;
        if entries.capacity() - entries.len() < entries.len() - before {
            batch.reserve_tail(ctx, 1);
        }
        ctx.output.batch = Some(batch);
    }

    // A short, dense prefix may precede a sparse or invalid suffix.
    // Limit speculation to a multiple of the syntax already emitted.
    fn reserve_tail(&mut self, ctx: &ParseContext<'_, '_, 'g, '_>, limit: usize) {
        let end = self.cursor - ctx.source_offset;
        let entries = &mut self.builder.entries;
        let len = entries.len();
        if let Some(extra) = len.saturating_mul(ctx.source.len() - end).checked_div(end) {
            // Allow a small density variation between rows. Even a single
            // unanticipated trivia leaf would otherwise force 25% growth.
            if extra > entries.capacity() - len {
                entries.reserve_exact(extra.min(len.saturating_mul(limit)) + len / 100);
            }
        }
    }

    fn emit(&mut self, ctx: &mut ParseContext<'_, '_, 'g, '_>, link: ChildLink<'g>) {
        let grammar = ctx.root_lookup;
        self.cursor = ctx.visit_tree(
            link,
            self.cursor,
            &mut |element| {
                recovery_token(
                    grammar,
                    &mut self.recovery.as_mut(),
                    &mut self.errors,
                    element,
                )
            },
            &mut |event| self.builder.push(event),
        );
    }

    fn through(&mut self, ctx: &mut ParseContext<'_, '_, 'g, '_>, end: usize) {
        let absolute = ctx.source_offset + end;
        ctx.trivia_between(self.cursor, absolute, |t| {
            self.builder.push(SyntaxEvent::Token(t))
        });
        self.cursor = absolute;
    }

    pub(super) fn finish<'s>(
        mut self,
        ctx: &mut ParseContext<'_, '_, 'g, 's>,
        root: NodeId,
        error: Option<crate::matcher::RegionFailure<'g>>,
    ) -> Parse<'g, 's> {
        let end = ctx.node_end(root);
        for i in ctx.arena.children(root) {
            self.emit(ctx, ctx.arena.links[i]);
        }
        self.through(ctx, end);
        self.builder.entries[self.builder.open].width = end - ctx.arena.nodes[root].start;
        self.builder.push(SyntaxEvent::Finish);
        events::end_region(ctx, true, self.cursor, error.as_ref(), |e| {
            self.builder.push(e)
        });
        self.errors.extend(error.map(|failure| failure.error));
        self.builder.finish(
            ctx,
            self.errors,
            self.recovery
                .unwrap_or_else(|| RecoveryReport::new(usize::MAX)),
        )
    }
}

#[cfg(test)]
mod tests {
    use crate::Grammar;
    use crate::matcher::{ParseStorage, RecoveryReport, match_region, syntax::render};
    use alloc::format;

    // Run the same matcher with whole-region storage as a reference. Only
    // the final number of retained memo entries may differ.
    fn compare(grammar: &str, input: &str, errors: usize, retired: bool) {
        let g = Grammar::compile(grammar).unwrap();
        let mut storage = ParseStorage::new();
        let mut ctx = storage.start(input, 47, &g);
        let mut recovery = RecoveryReport::new(2);
        let (root, suffix) = match_region(&mut ctx, "root");
        let (builder, diagnostics) = render(&mut ctx, root, suffix, Some(&mut recovery));
        let expected = builder.finish(&ctx, diagnostics, recovery);
        assert_eq!(expected.errors.len(), errors, "{:?}", expected.errors);

        let mut parser = g.parser();
        parser.set_recovery_limit(2);
        for _ in 0..2 {
            let mut actual = parser.parse_recovering("root", input, 47);
            assert_eq!(
                actual.metrics.memo_entries < expected.metrics.memo_entries,
                retired
            );
            actual.metrics.memo_entries = expected.metrics.memo_entries;
            assert_eq!(actual.metrics, expected.metrics);
            assert_eq!(actual.errors, expected.errors);
            assert_eq!(actual.recovery, expected.recovery);
            assert!(actual.entries == expected.entries);
        }
    }

    #[test]
    fn dense_trivia_does_not_leave_a_growth_step_of_spare_entries() {
        let grammar = Grammar::compile(
            "rule root = pair+
             rule pair = key `:` number `;`
             rule key token = [a-z]+
             rule number token = [0-9]+",
        )
        .unwrap();
        let source = "word : 12 ;\r\n".repeat(2048);
        let tree = grammar.parser().parse("root", &source, 90).unwrap();
        assert_eq!(tree.entries.len(), 2 + 9 * 2048);
        assert!(tree.entries.capacity() < tree.entries.len() * 11 / 10);
    }

    #[test]
    fn batches_preserve_trivia_bindings_recovery_budget_and_suffix() {
        let chunk = "λ; #note ".repeat(3000);
        compare(
            "rule trivia raw = [ ]+ #space | [#] [a-z]+ #comment
             rule root = (field:word `;` | broken)* #list
             rule word token = [λa]
             rule broken @recover=word = `?`",
            &format!(" #start ? {chunk}? {chunk}? #end !"),
            4,
            true,
        );
    }

    #[test]
    fn nested_repeats_and_applications_finish_before_retiring_their_matches() {
        compare(
            "rule root = item+
             rule item inline = pair<letter>+ `;`
             rule pair<t> = left:t `=` right:t
             rule letter raw token = [a-z]",
            &"a=b c=d; ".repeat(3000),
            0,
            true,
        );
    }

    #[test]
    fn lookahead_keeps_matches_at_the_next_iteration_live() {
        compare(
            "rule root raw = item*
             rule item raw = &(part part?) part
             rule part raw = `::`",
            &"::".repeat(10000),
            0,
            true,
        );
    }

    #[test]
    fn a_backtrackable_repetition_keeps_the_whole_region() {
        compare(
            "rule root = part* `!` | part*
             rule part = `::`",
            &"::".repeat(10000),
            0,
            false,
        );
    }
}
