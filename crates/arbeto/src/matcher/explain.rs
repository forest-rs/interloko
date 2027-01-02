//! Trace the selected expectation as it propagates through diagnostic replay.
use super::{
    BodyFrame, Grammar, Guard, Op, Output, ParseContext, ParseError, ParseFailure, ParseStorage,
    ResolvedRule, Return, RuleUse, interpret_rule, match_region, repeated_item,
};
use crate::{AlternativeId, DeclarationId, Span};
use alloc::vec::Vec;
use core::num::NonZeroU32;

/// One enclosing rule at a failure in the input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct RuleContext<'g> {
    /// Name of the invoked rule.
    pub rule: &'g str,
    /// Effective declaration, which may be the latest edit to this rule.
    pub declaration: DeclarationId,
    /// Authored branch that led to the first expectation, when known.
    /// Resolve its declaration with [`Grammar::declaration`]. A region
    /// boundary or discarded probe may have no identifiable branch.
    pub origin: Option<AlternativeId>,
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
            origin: None,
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
    budget: Option<&super::WorkBudget<'_>>,
) -> Option<ParseExplanation<'g>> {
    let (matched, failure) = {
        let mut ctx = storage.start(source, offset, grammar);
        ctx.budget = budget;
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
        ctx.budget = budget;
        ctx.explanation = Some(&mut trace);
        interpret_rule(&mut ctx, lookup, name, 0, RuleUse::Root)
    };
    if let Err(error) = result
        && let Some(root) = error.path
    {
        // The required operand wins ties with a discarded probe. The
        // replay root already has its absolute start above.
        trace.report.context.truncate(prefix);
        let (frame, mut path) = trace.frame(root);
        trace.report.context[prefix - 1].origin = frame.origin;
        while let Some(id) = path {
            let (frame, next) = trace.frame(id);
            trace.report.context.push(frame);
            path = next;
        }
    }
    Some(trace.report)
}

// Attach the branch before failures merge, then resolve it in the
// enclosing rule. Keep this state out of ordinary parse failures.
#[derive(Clone, Copy)]
enum Step<'g> {
    Branch(usize),
    Rule(RuleContext<'g>),
}

/// A probe that ends a repetition can have the exact same expectation
/// and position as a later required operand. Follow the failure that
/// actually propagates, sharing its inner frames across memo hits.
pub(super) struct Trace<'g> {
    offset: usize,
    report: ParseExplanation<'g>,
    paths: Vec<(Step<'g>, Option<NonZeroU32>)>,
    capture_probe: bool,
}

impl<'g> Trace<'g> {
    fn matches(&self, failure: &ParseFailure<'g>) -> bool {
        // An enclosing label is only known when the rule returns. Track
        // candidates at that byte until the winning failure propagates.
        let first = self.report.error.expected.first();
        self.report.error.span.start == self.offset + failure.span.start
            && (matches!(first, Some(crate::ExpectedFragment::Label(_)))
                || first == failure.expected.first())
    }

    fn frame(&self, id: NonZeroU32) -> (RuleContext<'g>, Option<NonZeroU32>) {
        let (Step::Rule(frame), next) = self.paths[id.get() as usize - 1] else {
            unreachable!("an enclosing rule consumes each branch");
        };
        (frame, next)
    }

    fn push(&mut self, error: &mut ParseFailure<'g>, step: Step<'g>) {
        self.paths.push((step, error.path));
        error.path = NonZeroU32::new(
            self.paths
                .len()
                .try_into()
                .expect("explanation path overflow"),
        );
    }

    // A failed arm never reaches its commit instruction. Recover the
    // same index success would have used before merging the alternatives.
    pub(super) fn choice(
        &mut self,
        error: &mut ParseFailure<'g>,
        frame: &BodyFrame<'_, 'g>,
        guard: Guard,
    ) {
        if !self.matches(error) {
            return;
        }
        let branch = |pc| match frame.env.program.op(pc) {
            Op::Commit { branch, .. } => branch,
            _ => None,
        };
        let index = match guard {
            Guard::Retry(dest) => branch(dest - 1),
            Guard::Last => branch(frame.end - 1),
            // A cut replaces the retry address.
            Guard::Committed => (frame.pc..frame.end).find_map(branch),
            _ => None,
        };
        if let Some(index) = index {
            self.push(error, Step::Branch(index));
        }
    }

    pub(super) fn branch(&mut self, error: &mut ParseFailure<'g>, index: usize) {
        if self.matches(error) {
            self.push(error, Step::Branch(index));
        }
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
        let origin = match error.path.map(|id| self.paths[id.get() as usize - 1]) {
            Some((Step::Branch(index), next)) => {
                error.path = next;
                Some(target.branch(index).0)
            }
            _ if target.rule.expression.alternatives().len() == 1 => Some(target.branch(0).0),
            _ => None,
        };
        let frame = RuleContext {
            rule: target.rule.name,
            declaration: target.id,
            origin,
            span: Span::new(self.offset + start, self.report.error.span.start),
        };
        self.push(error, Step::Rule(frame));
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
        if !trace.capture_probe
            || !trace.matches(failure)
            || trace.report.error.expected.first() != failure.expected.first()
        {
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
    fn explain_follows_the_author_of_a_failed_branch_through_edits() {
        use crate::parse_grammar_source as source;
        let base = "grammar base
            rule item = `v` number #vector | `p` number #point
            rule number = [0-9]+";
        let child = "grammar child extends base
            rule item += `f` number #flag
            rule file = item";
        let grammar = Grammar::compose(source(base), [source(child)]).unwrap();
        for (input, text, branch) in [
            ("v ?", base, "`v` number #vector"),
            ("p ?", base, "`p` number #point"),
            ("f ?", child, "`f` number #flag"),
        ] {
            for root in ["item", "file"] {
                let report = grammar.parser().explain(root, input, 20).unwrap();
                let frame = report.context.iter().find(|f| f.rule == "item").unwrap();
                let origin = frame.origin.unwrap();
                let rule = grammar.declaration(origin.declaration).unwrap();
                let span = rule.alternative_span(origin.index).unwrap();
                assert_eq!(&text[span.start..span.end], branch);
                assert_eq!(
                    frame.declaration,
                    grammar.effective_rule("item").unwrap().declaration_id
                );
            }
        }
    }

    #[test]
    fn committed_growth_and_tied_expectations_keep_their_branch() {
        let grammar = Grammar::compile(
            "
            rule expr = expr ^`-` number #sub | number #atom | `x` #name
            rule number = [0-9]+
        ",
        )
        .unwrap();
        for (input, index) in [("1-", 0), ("?", 1)] {
            let report = grammar.parser().explain("expr", input, 0).unwrap();
            assert_eq!(report.context[0].origin.unwrap().index, index);
        }
    }

    #[test]
    fn cut_and_boundary_failures_have_distinct_origins() {
        let grammar = Grammar::compile(
            "
            rule entry = ^`v` (`x` | `y`) #value | `v` #empty
        ",
        )
        .unwrap();
        let mut parser = grammar.parser();
        let report = parser.explain("entry", "v ?", 0).unwrap();
        assert_eq!(report.context[0].origin.unwrap().index, 0);
        let report = parser.explain("entry", "vx ?", 0).unwrap();
        assert_eq!(report.context[0].origin, None);
    }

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
