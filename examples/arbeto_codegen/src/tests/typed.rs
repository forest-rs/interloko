use super::{ReduceError, Span, Trace, Vec};
use crate::languages;

use crate::arithmetic as generated;

use generated::{Label, Parser, Reducer, Reduction, Root, Rule};

#[derive(Default)]
struct Output<'s>(Vec<(Reduction<'s>, usize)>);

impl<'s> Reducer<'s> for Output<'s> {
    type Error = &'static str;

    fn mark(&self) -> usize {
        self.0.len()
    }

    fn rollback(&mut self, mark: usize) {
        self.0.truncate(mark);
    }

    fn finish(&mut self, item: Reduction<'s>, from: usize) -> Result<(), Self::Error> {
        self.0.push((item, from));
        if item.rule == Rule::Number && item.text == "99" {
            return Err("cancel");
        }
        Ok(())
    }
}

#[test]
fn typed_reductions_preserve_filtered_postorder_and_inherited_origins() {
    let grammar = languages::arithmetic();
    let mut parser = Parser::default();
    for text in ["1 + 2 - 3", "-1 = (2 * 3)", "3 - 1 = 2", "1 + ?"] {
        let mut expected = Trace::default();
        let mut out = Output::default();
        let result = grammar.parser().reduce("expr", text, 42, &mut expected);
        let actual = parser.reduce(Root::Expr, text, 42, &mut out);
        assert_eq!(actual.is_ok(), result.is_ok());
        let retained = |n| {
            expected.0[..n]
                .iter()
                .filter(|(m, _)| m.rule != "atom")
                .count()
        };
        assert_eq!(out.0.len(), retained(expected.0.len()));
        let selected = expected.0.iter().filter(|(m, _)| m.rule != "atom");
        for ((m, from), (raw, start)) in out.0.iter().zip(selected) {
            assert_eq!(m.rule.name(), raw.rule);
            assert_eq!(m.label.map(Label::name), raw.alternative_name);
            assert_eq!((m.origin, m.text, m.span), (raw.origin, raw.text, raw.span));
            assert_eq!(*from, retained(*start));
        }
    }
    assert_eq!(Rule::from_name("atom"), None);
    assert_eq!(Label::from_name("subtract"), Some(Label::Subtract));
}

#[test]
fn prefix_and_failure_restore_the_callers_mark() {
    let mut out = Output::default();
    let mut source = "24;more";
    generated::reduce_prefix(Root::Number, &mut source, 100, &mut out).unwrap();
    assert_eq!(source, ";more");
    assert_eq!(out.0[0].0.span, Span::new(100, 102));
    let original = out.0.clone();
    assert!(matches!(
        generated::reduce(Root::Expr, "1 + 99", 0, &mut out),
        Err(ReduceError::Output {
            error: "cancel",
            ..
        })
    ));
    assert!(generated::reduce_with_limit(Root::Expr, "1 + 2", 0, &mut out, 1).is_err());
    assert_eq!(out.0, original);
}

#[derive(Default)]
struct Captures<'s>(Vec<generated::Capture<'s>>);

impl<'s> Reducer<'s> for Captures<'s> {
    type Error = &'static str;

    fn mark(&self) -> usize {
        self.0.len()
    }

    fn rollback(&mut self, mark: usize) {
        self.0.truncate(mark);
    }

    fn finish(&mut self, _: Reduction<'s>, _: usize) -> Result<(), Self::Error> {
        Ok(())
    }

    fn capture(&mut self, item: generated::Capture<'s>) -> Result<(), Self::Error> {
        let stop = item.text == "99";
        self.0.push(item);
        if stop { Err("cancel") } else { Ok(()) }
    }
}

#[test]
fn captures_follow_the_winning_branch_and_bound_left_operand() {
    use generated::Binding::{Lhs, Rhs};
    let mut out = Captures::default();
    let mut parser = Parser::default();
    parser.reduce(Root::Expr, "1+2-3", 40, &mut out).unwrap();
    let captures: Vec<_> = out
        .0
        .iter()
        .map(|c| (c.binding, c.text, c.span, c.marks.clone()))
        .collect();
    assert_eq!(
        captures,
        [
            (Rhs, "2", Span::new(42, 43), 0..0),
            (Lhs, "1", Span::new(40, 41), 0..0),
            (Rhs, "3", Span::new(44, 45), 2..2),
            (Lhs, "1+2", Span::new(40, 43), 0..2),
        ]
    );
    let before = out.0.clone();
    let mut input = "1=99";
    let err = parser
        .reduce_prefix(Root::Expr, &mut input, 20, &mut out)
        .unwrap_err();
    assert!(
        matches!(err, ReduceError::Output { span, error: "cancel" } if span == Span::new(22,24))
    );
    assert_eq!(out.0, before);
    assert_eq!(input, "1=99");
}

#[test]
fn shared_allowance_rolls_back_prefixes_and_typed_output_at_every_cutoff() {
    use arbeto::{ParseLimits, WorkBudget};
    let mut parser = Parser::default();
    let mut out = Output::default();
    let source = "1 + 2 - 3";
    let limits = ParseLimits::default();
    let budget = WorkBudget::new(10000);
    parser
        .reduce_with_budget(Root::Expr, source, 31, &mut out, limits, &budget)
        .unwrap();
    let len = out.0.len();
    assert!(len > 0);
    for limit in 0..10000 - budget.remaining() {
        let mut input = source;
        let work = WorkBudget::new(limit);
        let result =
            parser.reduce_prefix_with_budget(Root::Expr, &mut input, 31, &mut out, limits, &work);
        if let Err(error) = result {
            assert!(matches!(error, ReduceError::WorkLimit { .. }));
            assert_eq!(input, source);
            assert_eq!(out.0.len(), len);
        } else {
            assert!(input.is_empty());
            out.0.truncate(len);
        }
    }
    let mut input = source;
    let polls = core::cell::Cell::new(0);
    let cancelled = || {
        polls.set(polls.get() + 1);
        polls.get() == 12
    };
    let work = WorkBudget::new(10000).with_cancellation(1, &cancelled);
    let error = parser
        .reduce_prefix_with_budget(Root::Expr, &mut input, 31, &mut out, limits, &work)
        .unwrap_err();
    assert!(matches!(error, ReduceError::Cancelled { .. }));
    assert_eq!(input, source);
    assert_eq!(out.0.len(), len);
}
