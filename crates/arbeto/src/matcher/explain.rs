//! Trace the selected expectation as it propagates through diagnostic replay.
use super::{
    Grammar, Output, ParseContext, ParseError, ParseFailure, ParseStorage, ResolvedRule, Return,
    RuleUse, interpret_rule, match_region, repeated_item,
};
use crate::{DeclarationId, Span};
use alloc::vec::Vec;
use core::num::NonZeroU32;

/// One enclosing rule at a failure in the input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct RuleContext<'g> {
    /// Name of the invoked rule.
    pub rule: &'g str,
    /// Effective declaration, resolved with [`Grammar::declaration`].
    pub declaration: DeclarationId,
    /// Absolute input range from the start of this rule up to the error.
    /// The outermost range starts at the beginning of the region.
    pub span: Span,
}

/// A strict failure and the rules that led to it. See [`Parser::explain`](crate::Parser::explain).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ParseExplanation<'g> {
    /// The same diagnostic as [`Parser::parse`](crate::Parser::parse).
    pub error: ParseError<'g>,
    /// Outer to inner. When expectations merge, this shows one path for
    /// the first expectation. An unknown root has no frames.
    pub context: Vec<RuleContext<'g>>,
}

impl<'g> ParseExplanation<'g> {
    fn push(&mut self, target: &ResolvedRule<'_, 'g>, start: usize) {
        self.context.push(RuleContext {
            rule: target.rule.name,
            declaration: target.id,
            span: Span::new(start, self.error.span.start),
        });
    }
}

pub(super) fn explain<'p, 'g>(
    storage: &mut ParseStorage<'p, 'g>,
    grammar: &'p Grammar<'g>,
    root: &'g str,
    source: &str,
    offset: usize,
) -> Option<ParseExplanation<'g>> {
    let (matched, failure) = {
        let mut ctx = storage.start(source, offset, grammar);
        ctx.enable_retirement();
        match_region(&mut ctx, root)
    };
    let failure = failure?;
    let mut report = ParseExplanation {
        error: failure.error,
        context: Vec::new(),
    };
    let Some(target) = grammar.resolve_rule(root) else {
        return Some(report);
    };
    report.push(&target, offset);
    let (lookup, name) = if matched.is_some() {
        // A pure end-of-region error has no failing child. Otherwise
        // replay only the malformed item, in its author's scope.
        if report.error.span.start == failure.suffix {
            return Some(report);
        }
        let next = repeated_item(grammar, root).expect("deeper suffix diagnostic");
        report.push(
            &next.lookup.resolve_rule(next.item).expect("repeated rule"),
            failure.suffix,
        );
        (next.lookup, next.item)
    } else {
        (grammar, root)
    };
    let mut trace = Trace {
        offset: failure.suffix,
        report,
        paths: Vec::new(),
        capture_probe: matched.is_some(),
    };
    let prefix = trace.report.context.len();
    let result = {
        let mut ctx = storage.start(&source[failure.suffix - offset..], failure.suffix, grammar);
        ctx.explanation = Some(&mut trace);
        interpret_rule(&mut ctx, lookup, name, 0, RuleUse::Root)
    };
    if let Err(error) = result
        && let Some(root) = error.path
    {
        // The required operand wins ties with a discarded probe. The
        // replay root already has its absolute start above.
        trace.report.context.truncate(prefix);
        let mut path = trace.paths[root.get() as usize - 1].1;
        while let Some(id) = path {
            let (frame, next) = trace.paths[id.get() as usize - 1];
            trace.report.context.push(frame);
            path = next;
        }
    }
    Some(trace.report)
}

/// A probe that ends a repetition can have the exact same expectation
/// and position as a later required operand. Follow the failure that
/// actually propagates, sharing its inner frames across memo hits.
pub(super) struct Trace<'g> {
    offset: usize,
    report: ParseExplanation<'g>,
    paths: Vec<(RuleContext<'g>, Option<NonZeroU32>)>,
    capture_probe: bool,
}

impl<'g> Trace<'g> {
    fn matches(&self, failure: &ParseFailure<'g>) -> bool {
        self.report.error.span.start == self.offset + failure.span.start
            && self.report.error.expected.first() == failure.expected.first()
    }

    pub(super) fn enclose(
        &mut self,
        error: &mut ParseFailure<'g>,
        target: &ResolvedRule<'_, 'g>,
        start: usize,
    ) {
        if !self.matches(error) {
            return;
        }
        let frame = RuleContext {
            rule: target.rule.name,
            declaration: target.id,
            span: Span::new(self.offset + start, self.report.error.span.start),
        };
        self.paths.push((frame, error.path));
        error.path = NonZeroU32::new(
            self.paths
                .len()
                .try_into()
                .expect("explanation path overflow"),
        );
    }
}

impl<'g, 's, O: Output<'g, 's>> ParseContext<'_, '_, 'g, 's, O> {
    #[cold]
    pub(super) fn capture_context(&mut self, failure: &ParseFailure<'g>) {
        // A malformed suffix can be diagnosed by a probe that went
        // farther than the required operand. Keep that path as fallback.
        let Some(trace) = &mut self.explanation else {
            return;
        };
        if !trace.capture_probe || !trace.matches(failure) {
            return;
        }
        trace.capture_probe = false;
        let report = &mut trace.report;
        let mut applications = self.bindings.iter();
        for call in self.calls.iter() {
            let (target, start) = match &call.on_return {
                Return::Rule { rule, .. } => (&rule.target, rule.start),
                Return::Application => {
                    let frame = applications.next().expect("active application");
                    (&frame.resolved, frame.start)
                }
                Return::Argument(_) => continue,
            };
            report.push(target, self.source_offset + start);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{Grammar, Span};
    #[test]
    fn explain_follows_the_required_coordinate_past_a_digit_probe() {
        let grammar = Grammar::compile(
            "
            rule file = vector+
            rule vector = x y z
            rule x = number
            rule y = number
            rule z = number
            rule number token = [0-9]+
        ",
        )
        .unwrap();
        let mut parser = grammar.parser();
        for (src, byte, axis) in [("? 2 3", 0, "x"), ("1 ? 3", 2, "y"), ("1 2 ?", 4, "z")] {
            let report = parser.explain("vector", src, 20).unwrap();
            assert_eq!(report.error.span, Span::new(20 + byte, 21 + byte));
            assert!(
                report
                    .context
                    .iter()
                    .map(|c| c.rule)
                    .eq(["vector", axis, "number"])
            );
        }
        let report = parser.explain("file", "1 2 3 4 ? 6", 0).unwrap();
        assert!(
            report
                .context
                .iter()
                .map(|c| c.rule)
                .eq(["file", "vector", "y", "number"])
        );
    }

    #[test]
    fn a_memoized_failure_uses_the_required_caller() {
        let grammar = Grammar::compile(
            "
            rule root = optional? required
            rule optional = number
            rule required = number
            rule number token = [0-9]+
        ",
        )
        .unwrap();
        let report = grammar.parser().explain("root", "?", 0).unwrap();
        assert!(
            report
                .context
                .iter()
                .map(|c| c.rule)
                .eq(["root", "required", "number"])
        );
    }

    #[test]
    fn a_farther_probe_can_still_explain_a_broken_suffix() {
        let grammar = Grammar::compile(
            "
            rule file = row+
            rule row = `a` pair? `;`
            rule pair = `:` value
            rule value = [0-9]+
        ",
        )
        .unwrap();
        let report = grammar.parser().explain("file", "a; a:?", 0).unwrap();
        assert!(
            report
                .context
                .iter()
                .map(|c| c.rule)
                .eq(["file", "row", "pair", "value"])
        );
    }

    #[test]
    fn explain_the_strict_error_and_reuse_parser_storage() {
        let grammar = Grammar::compile(
            "
            rule root = list<item>
            rule list<t> = t (`,` t)*
            rule item = !probe `(` value `)`
            rule probe = `(` `a`
            rule value = [0-9]+
        ",
        )
        .unwrap();
        let mut parser = grammar.parser();
        let src = "(λ)";
        let error = parser.parse("root", src, 42).unwrap_err();
        let report = parser.explain("root", src, 42).unwrap();
        assert_eq!(report.error, error);
        assert_eq!(report.error.span, Span::new(43, 45));
        let names: alloc::vec::Vec<_> = report
            .context
            .iter()
            .map(|frame| {
                assert_eq!(
                    grammar.declaration(frame.declaration).unwrap().name,
                    frame.rule
                );
                frame.rule
            })
            .collect();
        assert_eq!(names, ["root", "list", "item", "value"]);
        assert!(parser.explain("root", "(1)", 0).is_none());
        assert_eq!(parser.explain("root", "(1)?", 0).unwrap().context.len(), 1);
        assert!(parser.explain("unknown", "", 0).unwrap().context.is_empty());
    }

    #[test]
    fn a_completed_number_is_outside_the_missing_delimiter_context() {
        let grammar = Grammar::compile(
            "
            rule file = record+
            rule record = `=` number `;`
            rule number token = [0-9]+
        ",
        )
        .unwrap();
        let mut parser = grammar.parser();
        let report = parser.explain("file", "=1; =2", 10).unwrap();
        assert_eq!(
            report.error.expected[0],
            crate::ExpectedFragment::Literal(";")
        );
        assert_eq!(report.context.len(), 2);
        assert_eq!(report.context[1].span, Span::new(14, 16));
        let report = parser.explain("file", "=1; =?", 10).unwrap();
        assert_eq!(report.context.last().unwrap().rule, "number");
    }
}
