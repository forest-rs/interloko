//! Capture one stack only after strict matching has selected the diagnostic.
use super::{
    Grammar, Output, ParseContext, ParseError, ParseFailure, ParseStorage, ResolvedRule, Return,
    RuleUse, interpret_rule, match_region, repeated_item,
};
use crate::{DeclarationId, Span};
use alloc::vec::Vec;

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
    {
        let mut ctx = storage.start(&source[failure.suffix - offset..], failure.suffix, grammar);
        ctx.explanation = Some(&mut report);
        let _ = interpret_rule(&mut ctx, lookup, name, 0, RuleUse::Root);
    }
    Some(report)
}

impl<'g, 's, O: Output<'g, 's>> ParseContext<'_, '_, 'g, 's, O> {
    #[cold]
    pub(super) fn capture_context(&mut self, failure: &ParseFailure<'g>) {
        let Some(report) = &self.explanation else {
            return;
        };
        if report.error.span.start != self.source_offset + failure.span.start
            || !report
                .error
                .expected
                .first()
                .is_some_and(|f| failure.expected.contains(f))
        {
            return;
        }
        let report = self.explanation.take().unwrap();
        let mut applications = self.bindings.iter();
        for call in self.calls.iter() {
            let (target, start) = match &call.on_return {
                Return::Rule { rule, .. } => (&rule.target, rule.start),
                Return::Scan { target, start, .. } => (target, *start),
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
