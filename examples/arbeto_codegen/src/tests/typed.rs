use super::{ReduceError, Span, Trace, Vec};
use crate::languages;

mod generated {
    include!(concat!(env!("OUT_DIR"), "/typed.rs"));
}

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
