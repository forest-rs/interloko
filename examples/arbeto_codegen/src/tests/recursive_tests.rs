extern crate std;

use super::{Trace, compare};
use crate::json;
use arbeto::{Grammar, ReduceError, Span};
use std::{format, string::String, vec::Vec};

mod forwarded {
    include!(concat!(env!("OUT_DIR"), "/forwarded.rs"));
}

#[test]
fn recursive_forwarding_keeps_distinct_arguments_and_one_declaration() {
    let grammar = crate::languages::forwarded();
    let mut parser = forwarded::Parser::default();
    for source in ["((name))", "(+)", "(4)", "((4))", "((!", "(())"] {
        let expected = grammar.parser().parse("root", source, 7);
        let generated = parser.parse(source, 7);
        assert_eq!(
            expected.as_ref().ok().map(|t| t.root()),
            generated.as_ref().ok().map(|t| t.root()),
            "{source}"
        );
        compare(&grammar, "root", source, forwarded::reduce);
    }
}

mod prefixes {
    include!(concat!(env!("OUT_DIR"), "/prefixes.rs"));
}

#[test]
fn optional_prefixes_preserve_retries_trivia_and_recursive_calls() {
    let grammar = crate::languages::prefixes();
    for (source, accepted) in [
        ("()", true),
        ("((rel))", true),
        ("(custom REL.target)", true),
        ("custom @a@bREL", true),
        (":x .name", true),
        ("(rel.)", false),
        ("custom", false),
        ("@a", false),
    ] {
        let expected = grammar.parser().parse("root", source, 7);
        assert_eq!(expected.is_ok(), accepted, "{source}");
        let actual = prefixes::parse(source, 7);
        assert_eq!(
            actual.as_ref().ok().map(|t| t.root()),
            expected.as_ref().ok().map(|t| t.root()),
            "{source}"
        );
        compare(&grammar, "root", source, prefixes::reduce);
    }
}

mod shapes {
    include!(concat!(env!("OUT_DIR"), "/shapes.rs"));
}

#[test]
fn inline_rules_keep_children_and_reducer_callbacks_without_reserving_nodes() {
    let grammar = crate::languages::shapes();
    for source in ["((next))", "(new)", "newly", "#x41", " ( ! ) ", "?", "+"] {
        let tree = shapes::parse(source, 20).unwrap();
        let expected = grammar.parser().parse("root", source, 20).unwrap();
        assert_eq!(tree.root(), expected.root());
        compare(&grammar, "root", source, shapes::reduce);
    }

    // The failed keyword and both direct and recursive inline helpers
    // contributed no speculative entries. The requested root survives.
    let tree = shapes::parse("((next))", 0).unwrap();
    assert_eq!(tree.metrics.nodes_recorded, tree.root().subtree_len());
    assert!(tree.matched().unwrap().is_rule("root"));
}

#[test]
fn excluded_text_checks_whole_direct_and_recursive_matches() {
    let grammar = crate::languages::shapes();
    let mut parser = shapes::Parser::default();
    for s in [
        "10",
        "12",
        "for",
        "foray",
        " (blocked)",
        "(blockedx)",
        "(for)",
        "new",
    ] {
        let expected = grammar.parser().parse("root", s, 0);
        assert_eq!(parser.parse(s, 0).is_ok(), expected.is_ok(), "{s}");
        compare(&grammar, "root", s, shapes::reduce);
    }
}

#[test]
fn closing_brace_skips_an_impossible_member_call() {
    for source in ["{ }", "[{}, {}]"] {
        let tree = json::parse(source, 0).unwrap();
        // Every rule called here belongs to the winning tree. In particular
        // the empty object never enters member at '}'.
        let retained = tree
            .root()
            .walk()
            .filter(|node| node.name().is_some())
            .count();
        assert_eq!(tree.metrics.rule_attempts, retained, "{source}");
    }
}

#[test]
fn json_reports_a_bad_first_value_inside_the_container() {
    let grammar = Grammar::compile(include_str!("../../json.arbeto")).unwrap();
    let mut parser = grammar.parser();
    for text in [r#"{"a":?}"#, "[ ? ]", r#"[{"key": [ ? ]}]"#] {
        let at = 17 + text.find('?').unwrap();
        let failure = parser.explain("document", text, 17).unwrap();
        assert_eq!(failure.error.span, Span::new(at, at + 1), "{text}");
        assert!(matches!(
            json::parse(text, 17),
            Err(ReduceError::NoMatch { .. })
        ));
    }
}

#[test]
fn json_matches_the_interpreter_including_labels_spans_and_parent_marks() {
    let grammar = Grammar::compile(include_str!("../../json.arbeto")).unwrap();
    for text in [
        "true",
        "false",
        "null",
        " [ ] ",
        "{}",
        "-1.234E+56",
        r#"["α🌲",{"a":true,"b":[12,0,-7.1e-8,null,false]}]"#,
        r#"{"quote":"\"","esc":"\b\n\t\/\\\f\r\u00A0"}"#,
        r#"{"x":1,"x":2}"#,
    ] {
        json::reduce(text, 0, &mut ()).unwrap();
        let tree = json::parse(text, 10).unwrap();
        let expected = grammar.parser().parse("document", text, 10).unwrap();
        assert_eq!(tree.root(), expected.root());
        for (i, ch) in text.char_indices() {
            compare(&grammar, "document", &text[..i], json::reduce);
            let mut changed = String::from(text);
            changed.replace_range(i..i + ch.len_utf8(), "?");
            compare(&grammar, "document", &changed, json::reduce);
        }
        compare(&grammar, "document", text, json::reduce);
    }
    for text in [
        "[1,]",
        "{1:2}",
        "{\"a\":}",
        "01",
        "1.",
        "1E",
        "+2",
        "null true",
        "true//",
        "\x0c[]",
        r#""\u1AF""#,
        r#""\q""#,
        "\"a\nb\"",
    ] {
        assert!(
            matches!(
                json::reduce(text, 0, &mut ()),
                Err(ReduceError::NoMatch { .. })
            ),
            "{text:?}"
        );
        compare(&grammar, "document", text, json::reduce);
    }
}

#[test]
fn recursive_prefix_keeps_the_previous_record_on_failure() {
    let mut trace = Trace::default();
    let mut parser = json::Parser::default();
    let mut rest = r#"[{}] {"items":[true,false,0.25]} tail"#;
    json::reduce_prefix(&mut rest, 100, &mut trace).unwrap();
    assert_eq!(rest, r#"{"items":[true,false,0.25]} tail"#);
    let saved = trace.0.clone();
    let mut copy = rest;
    let work = json::reduce_prefix(&mut copy, 105, &mut ()).unwrap();
    assert_eq!(copy, "tail");
    for limit in 0..work {
        let mut cursor = rest;
        let result = parser.reduce_prefix_with_limit(&mut cursor, 105, &mut trace, limit);
        assert!(
            matches!(result, Err(ReduceError::WorkLimit { .. })),
            "{limit}: {result:?}"
        );
        assert_eq!(cursor, rest);
        assert_eq!(trace.0, saved);
    }
    parser
        .reduce_prefix_with_limit(&mut rest, 105, &mut trace, work)
        .unwrap();
    assert_eq!(rest, "tail");
    let labels: Vec<_> = trace
        .0
        .iter()
        .filter_map(|(r, _)| r.alternative_name)
        .collect();
    assert_eq!(
        labels,
        [
            "object", "array", "true", "false", "number", "array", "object"
        ]
    );
}

#[test]
fn depth_is_independent_of_the_rust_call_stack() {
    std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(|| {
            let depth = 10_000;
            let mut input = format!("{}true{}", "[".repeat(depth), "]".repeat(depth));
            json::reduce(&input, 0, &mut ()).unwrap();
            let tree = json::parse(&input, 0).unwrap();
            assert_eq!(
                tree.root().walk().filter(|n| n.is_rule("array")).count(),
                depth
            );
            input.pop();
            assert!(matches!(
                json::reduce(&input, 0, &mut ()),
                Err(ReduceError::NoMatch { .. })
            ));
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn trivia_helpers_run_raw_and_leave_the_next_prefix_untouched() {
    let mut out = Trace::default();
    let mut cursor = "{ note enda; { next end b;";
    super::probe::reduce_prefix(&mut cursor, 10, &mut out).unwrap();
    assert_eq!(cursor, " { next end b;");
    assert_eq!(out.0.len(), 2);
    assert_eq!(out.0[0].0.text, "a");
    assert_eq!(out.0[1].0.text, "a;");
}

#[test]
fn generated_and_interpreted_trivia_keep_the_same_highlight_boundaries() {
    use arbeto::{Selectors, highlight};

    let grammar = crate::languages::probe();
    let roles = Selectors::highlights(&grammar, &[("", "trivia#comment @comment")]).unwrap();
    let source = " {πend{βend a; {γend ";
    let generated = super::probe::parse(source, 20).unwrap();
    let mut retained = Vec::new();
    highlight::visit_tree(generated.root(), &roles, |e, role| {
        retained.push((e.span, role));
    });
    let mut fresh = Vec::new();
    highlight::visit(&grammar, "record", source, 20, &roles, |e, role| {
        fresh.push((e.span, role));
    })
    .unwrap();
    assert_eq!(fresh, retained);
    assert_eq!(
        retained,
        [
            (Span::new(21, 27), "comment"),
            (Span::new(27, 33), "comment"),
            (Span::new(37, 43), "comment"),
        ]
    );
}

#[test]
fn a_non_ascii_start_still_tries_the_first_arm() {
    let mut out = Trace::default();
    super::probe::reduce("( λ )", 10, &mut out).unwrap();
    assert_eq!(out.0[0].0.rule, "symbol");
    assert_eq!(out.0[0].0.span, Span::new(12, 14));
    assert_eq!(out.0[1].0.origin.index, 0);
    assert_eq!(out.0[2].0.origin.index, 1);
}

mod cycle {
    include!(concat!(env!("OUT_DIR"), "/cycle.rs"));
}

#[test]
fn non_consuming_cycles_and_reducer_errors_cancel_the_whole_parse() {
    let mut out = Trace::default();
    assert_eq!(
        cycle::reduce("a zx", 12, &mut out),
        Err(ReduceError::Cycle { offset: 14 })
    );
    assert!(out.0.is_empty());
    assert_eq!(
        super::probe::reduce("( ( stop; ) )", 30, &mut out),
        Err(ReduceError::Output {
            span: Span::new(34, 38),
            error: "cancel"
        })
    );
    assert!(out.0.is_empty());
}

#[test]
fn nested_comments_share_the_budget_but_leave_one_trivia_leaf() {
    use crate::list;
    let grammar = crate::languages::lists();
    let mut parser = list::Parser::default();
    for source in [
        "#|α #|β|# γ|# (a (#||# b) . c) #|δ|#",
        "(a #|outer#|inner|# b)",
        "(#|bad",
        "(a#|#|λ|#|#b)",
    ] {
        let expected = grammar.parser().parse("list", source, 23);
        let actual = parser.parse(source, 23);
        match (expected, actual) {
            (Ok(a), Ok(b)) => assert_eq!(a.root(), b.root()),
            (Err(_), Err(ReduceError::NoMatch { .. })) => {}
            result => panic!("{source}: {result:?}"),
        }
        compare(&grammar, "list", source, list::reduce);
    }
    let deep = format!("(a {}λ{} b)", "#|".repeat(10_000), "|#".repeat(10_000));
    let mut out = Trace::default();
    assert!(matches!(
        parser.reduce_with_limit(&deep, 9, &mut out, 100),
        Err(ReduceError::WorkLimit { .. })
    ));
    assert!(out.0.is_empty());
    let tree = parser.parse(&deep, 9).unwrap();
    assert_eq!(
        tree.root()
            .leaves()
            .filter(|n| n.text().starts_with("#|"))
            .count(),
        1
    );
}

mod arithmetic {
    include!(concat!(env!("OUT_DIR"), "/arithmetic.rs"));
}

mod ordered {
    include!(concat!(env!("OUT_DIR"), "/ordered.rs"));
}

#[test]
fn growth_preserves_precedence_left_bindings_and_callback_marks() {
    let grammar = crate::languages::arithmetic();
    let mut parser = arithmetic::Parser::default();
    for text in [
        "1",
        " -2 * 3 + 4 ",
        "1 - 2 - 3",
        "1 + 2 * (3 - 4) = 5",
        "(1+2)*3",
        "1 +",
        "()",
        "(1=2",
        "1 * 2 =",
    ] {
        compare(&grammar, "expr", text, arithmetic::reduce);
        let expected = grammar.parser().parse("expr", text, 21);
        let actual = parser.parse(text, 21);
        assert_eq!(
            actual.as_ref().ok().map(|p| p.root()),
            expected.as_ref().ok().map(|p| p.root()),
            "{text}"
        );
    }
    let tree = parser.parse("1 - 2 - 3", 21).unwrap();
    let sum = tree.matched().unwrap().child_by_rule("sum").unwrap();
    assert_eq!(sum.child_by_binding("lhs").unwrap().text(), "1 - 2");
}

#[test]
fn growth_stops_at_the_winning_seed_and_discards_empty_tails() {
    let grammar = crate::languages::ordered();
    for text in ["a", "a!", "a?", "ac", "b", "b?!c?!", "bc", "xyy!", "?"] {
        compare(&grammar, "root", text, ordered::reduce);
        let expected = grammar.parser().parse("root", text, 7);
        let actual = ordered::parse(text, 7);
        assert_eq!(
            actual.as_ref().ok().map(|p| p.root()),
            expected.as_ref().ok().map(|p| p.root()),
            "{text}"
        );
    }
    assert!(ordered::parse("a?", 7).is_err());
    let chain = format!("b{}", "!".repeat(20_000));
    let tree = ordered::parse(&chain, 7).unwrap();
    assert_eq!(tree.root().leaves().count(), 20_001);
    assert_eq!(tree.matched().unwrap().text(), chain);
}

#[test]
fn growth_retries_share_the_budget_and_restore_the_initial_mark() {
    let mut out = Trace::default();
    let mut parser = arithmetic::Parser::default();
    parser.reduce("4", 3, &mut out).unwrap();
    let saved = out.0.clone();
    let text = "(1+2)*3-4";
    let work = parser.reduce(text, 3, &mut Trace::default()).unwrap();
    for limit in 0..work {
        let mut cursor = text;
        assert!(matches!(
            parser.reduce_prefix_with_limit(&mut cursor, 3, &mut out, limit),
            Err(ReduceError::WorkLimit { .. })
        ));
        assert_eq!(cursor, text);
        assert_eq!(out.0, saved);
    }
    let mut cursor = "1+2-";
    parser.reduce_prefix(&mut cursor, 3, &mut out).unwrap();
    assert_eq!(cursor, "-");
    assert_eq!(out.0.last().unwrap().1, saved.len());
}

#[test]
fn nested_comparison_reuses_the_grown_operand_on_fallback() {
    // At every level the comparison tries the same sum twice. Recomputing
    // it on fallback exhausts the allowance after a few parentheses.
    let source = format!("{}1+2*3{}", "(".repeat(30), ")".repeat(30));
    let actual = arithmetic::parse(&source, 23).unwrap();
    let grammar = crate::languages::arithmetic();
    let expected = grammar.parser().parse("expr", &source, 23).unwrap();
    assert_eq!(actual.root(), expected.root());
    assert!(actual.metrics.memo_hits >= 30);
    arithmetic::reduce(&source, 23, &mut ()).unwrap();
}

mod assignment {
    include!(concat!(env!("OUT_DIR"), "/assignment.rs"));
}

#[test]
fn assignment_fallback_reuses_the_atom_beneath_two_growth_rules() {
    // After trying the left-hand side, the value branch reaches the
    // same atom through the seeds of sum and term. Repeating that work
    // at every parenthesis would exhaust the default allowance.
    let grammar = crate::languages::assignment();
    let source = format!("{}1 := 2 + 3 * 4{}", "(".repeat(20), ")".repeat(20));
    let actual = assignment::parse(&source, 23).unwrap();
    let expected = grammar.parser().parse("expr", &source, 23).unwrap();
    assert_eq!(actual.root(), expected.root());
    assert!(actual.metrics.memo_hits >= 20);

    let mut expressions = Vec::new();
    let mut out =
        arbeto::CollectInto::new(&mut expressions, |m| (m.rule == "expr").then_some(m.text));
    assignment::reduce(&source, 23, &mut out).unwrap();
    assert_eq!(expressions.len(), 22);
    assert_eq!(expressions[0], "2 + 3 * 4");
    for (depth, expr) in expressions[1..].iter().rev().enumerate() {
        assert_eq!(*expr, &source[depth..source.len() - depth]);
    }
}

#[test]
fn nested_retries_share_large_subtrees_and_keep_the_winning_bindings() {
    let grammar = crate::languages::assignment();
    let mut parser = assignment::Parser::default();
    // Reuse the same parser after cancellation, a failed tail and a
    // successful retry. The outer atom may win as either a target or a value.
    let nested = format!("{}1 := 2 + 3 * 4{}", "( ".repeat(512), " )".repeat(512));
    let limited = arbeto::ParseLimits::default().with_work(10_000);
    assert!(matches!(
        parser.parse_with_limits(&nested, 23, limited),
        Err(ReduceError::WorkLimit { .. })
    ));
    let broken = format!("{nested} + ?");
    assert_eq!(
        parser.parse(&broken, 23).unwrap_err(),
        ReduceError::NoMatch {
            offset: 23 + broken.len() - 1
        }
    );
    for source in [
        format!("{nested} + 5 * 6"),
        format!("{nested} := 7"),
        format!("{nested} + {nested}"),
        "1".into(),
    ] {
        let expected = grammar.parser().parse("expr", &source, 23).unwrap();
        let retained = parser.parse(&source, 23).unwrap();
        assert_eq!(retained.root(), expected.root());
        parser
            .parse_scoped(&source, 23, |tree| {
                assert_eq!(tree.root(), expected.root());
            })
            .unwrap();
    }
}

#[test]
fn a_shared_operand_can_outgrow_the_replay_slot_before_the_first_retry() {
    // The innermost atom already contains hundreds of relocated headers.
    let source = format!(
        "{}{}1{}",
        "(".repeat(48),
        "2 + ".repeat(256),
        ")".repeat(48)
    );
    let grammar = crate::languages::assignment();
    let expected = grammar.parser().parse("expr", &source, 17).unwrap();
    let actual = assignment::parse(&source, 17).unwrap();
    assert_eq!(actual.root(), expected.root());
}

#[test]
fn failed_operands_report_the_innermost_error_and_reset_between_inputs() {
    let mut parser = assignment::Parser::default();
    let source = format!("{}1 + ?{}", "(".repeat(24), ")".repeat(24));
    let offset = 23 + source.find('?').unwrap();
    let valid = source.replace('?', "2");
    for _ in 0..2 {
        assert_eq!(
            parser.parse(&source, 23).unwrap_err(),
            ReduceError::NoMatch { offset }
        );
        let mut cursor = source.as_str();
        let mut values = Vec::new();
        let mut out = arbeto::CollectInto::new(&mut values, Some);
        assert_eq!(
            parser.reduce_prefix(&mut cursor, 23, &mut out),
            Err(ReduceError::NoMatch { offset })
        );
        assert_eq!(cursor, source);
        assert!(values.is_empty());
        parser.parse(&valid, 23).unwrap();
        parser.reduce(&valid, 23, &mut ()).unwrap();
    }
}

#[test]
fn ordinary_reducers_still_observe_callbacks_on_failed_retries() {
    // The missing ')' causes the first atom to fail after its child
    // expression succeeds. A reducer may cancel on the second attempt.
    struct CancelOnRetry(bool);
    impl arbeto::Reducer<'static, '_> for CancelOnRetry {
        type Error = ();
        fn mark(&self) -> usize {
            0
        }
        fn rollback(&mut self, _: usize) {}
        fn finish(&mut self, item: arbeto::Reduction<'static, '_>, _: usize) -> Result<(), ()> {
            if item.rule == "expr" && core::mem::replace(&mut self.0, true) {
                return Err(());
            }
            Ok(())
        }
    }
    assert!(matches!(
        assignment::reduce("(1", 23, &mut CancelOnRetry(false)),
        Err(ReduceError::Output { .. })
    ));
}

mod cuts {
    include!(concat!(env!("OUT_DIR"), "/cuts.rs"));
}

#[test]
fn cuts_commit_only_the_nearest_choice_in_both_call_paths() {
    let grammar = crate::languages::cuts();
    let mut parser = cuts::Parser::default();
    for (source, valid) in [
        // A cut inside a capture keeps the capture on success.
        ("d:word!", true),
        ("d:word", false),
        ("da!", true),
        ("da", false),
        ("db", true),
        ("r(a!)", true),
        ("r(a)", false),
        ("ra", false),
        // The last arm of a nested choice has nothing left to commit.
        ("dy", true),
        ("r(y)", true),
        ("dc?", false),
        ("dc", true),
        // A caller, optional, loop or negative predicate can still recover.
        ("oa", true),
        ("pa", true),
        ("sba!a", true),
        ("na", true),
        // Commit a seed or a tail, including one with a successful fallback.
        ("e!", false),
        ("e!2", true),
        ("e9-4-2", true),
        ("e1-", false),
        ("e1-λ", false),
        ("f1-", true),
        // Passing the same argument with and without a cut produces
        // distinct specializations. A forwarded cut stays in choose.
        ("ta:a!", true),
        ("ta:a", false),
        ("ua", false),
        ("ua!", true),
        ("va", true),
        ("w(a!)", false),
        ("w(a!)!", true),
    ] {
        let expected = grammar.parser().parse("root", source, 20);
        let actual = parser.parse(source, 20);
        assert_eq!(expected.is_ok(), valid, "{source}");
        assert_eq!(
            actual.as_ref().ok().map(|p| p.root()),
            expected.as_ref().ok().map(|p| p.root()),
            "{source}"
        );
        compare(&grammar, "root", source, cuts::reduce);
    }
}

#[test]
fn a_committed_operator_requires_an_operand_even_for_prefixes() {
    let grammar = crate::languages::cuts();
    let mut parser = cuts::Parser::default();
    let mut out = Trace::default();
    parser.reduce("e4", 0, &mut out).unwrap();
    let saved = out.0.clone();
    assert_eq!(
        parser.reduce("d:stop", 20, &mut out),
        Err(ReduceError::Output {
            span: Span::new(22, 26),
            error: "cancel"
        })
    );
    assert_eq!(out.0, saved);
    let mut rest = "e1-";
    assert_eq!(
        parser.reduce_prefix(&mut rest, 20, &mut out),
        Err(ReduceError::NoMatch { offset: 23 })
    );
    assert_eq!(rest, "e1-");
    assert_eq!(out.0, saved);
    let report = grammar.parser().explain("root", rest, 20).unwrap();
    assert_eq!(report.error.span, Span::new(23, 23));
    assert_eq!(report.context.last().unwrap().rule, "number");
    let mut rest = "e1-2;";
    parser.reduce_prefix(&mut rest, 20, &mut out).unwrap();
    assert_eq!(rest, ";");
}

#[test]
fn scoped_trees_lend_source_text_and_run_only_on_success() {
    let mut parser = json::Parser::default();
    let source = String::from(" [14, 3]");
    let retained = parser.parse(&source, 17).unwrap();
    assert_eq!(json::parse(&source, 17).unwrap(), retained);
    let first = parser
        .parse_scoped(&source, 17, |parsed| {
            assert_eq!(parsed, &retained);
            parsed.root().find_rule("number").unwrap().text()
        })
        .unwrap();
    assert!(matches!(
        parser.parse_scoped("[", 0, |_| panic!("incomplete input")),
        Err(ReduceError::NoMatch { .. })
    ));
    assert_eq!(
        parser.parse_scoped_with_limits(
            "[[]]",
            30,
            arbeto::ParseLimits::default().with_nesting(1),
            |_| panic!("cancelled parse"),
        ),
        Err(ReduceError::NestingLimit { offset: 31 })
    );
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = parser.parse_scoped("null", 0, |_| panic!("consumer panicked"));
    }));
    assert!(panic.is_err());
    let next = parser
        .parse_scoped("true", 45, |p| p.root().span())
        .unwrap();
    assert_eq!(next, Span::new(45, 49));
    assert_eq!(first, "14");
    assert_eq!(retained.root().text(), source);
}

mod numbers {
    include!(concat!(env!("OUT_DIR"), "/numbers.rs"));
}

mod words {
    include!(concat!(env!("OUT_DIR"), "/words.rs"));
}

#[test]
fn selected_reductions_keep_growth_marks_and_all_syntax() {
    let mut parser = numbers::Parser::default();
    let mut trace = Trace::default();
    let text = "1 + 2 * 3";
    parser.reduce(text, 20, &mut trace).unwrap();
    let items: Vec<_> = trace
        .0
        .iter()
        .map(|(m, from)| (m.rule, m.text, *from))
        .collect();
    // The first choice in expr tries an equality and rolls back. Term
    // grows from a seed while sum grows silently around its children.
    assert_eq!(
        items,
        [
            ("number", "1", 0),
            ("term", "1", 0),
            ("number", "2", 2),
            ("term", "2", 2),
            ("number", "3", 4),
            ("term", "2 * 3", 2),
        ]
    );
    assert_eq!(trace.0[4].0.span, Span::new(28, 29));
    let saved = trace.0.clone();
    assert!(parser.reduce("3 +", 32, &mut trace).is_err());
    assert_eq!(trace.0, saved);
    for input in [text, "3 - 4 - 5", "(1 + 2) * (3 - 4) = 6"] {
        let tree = parser.parse(input, 20).unwrap();
        let expected = arithmetic::parse(input, 20).unwrap();
        assert_eq!(tree.root(), expected.root());
    }
}

#[test]
fn selected_prefix_keeps_inline_parents_and_respects_opaque_tokens() {
    let mut rest = "((42)) next";
    let mut trace = Trace::default();
    words::reduce_prefix(words::Root::Root, &mut rest, 7, &mut trace).unwrap();
    assert_eq!(rest, " next");
    // The selected digit is inside a token. Its lexeme is never exposed.
    let names: Vec<_> = trace.0.iter().map(|(m, _)| m.rule).collect();
    assert_eq!(names, ["digits", "item", "item", "item"]);
    assert_eq!(trace.0[0].0.span, Span::new(9, 11));
    let saved = trace.0.clone();
    assert!(matches!(
        words::reduce(words::Root::Item, "stop", 20, &mut trace),
        Err(ReduceError::Output { .. })
    ));
    assert_eq!(trace.0, saved);
    assert!(words::reduce(words::Root::Root, "(blocked)", 0, &mut trace).is_err());
    assert_eq!(trace.0, saved);
    let tree = words::parse(words::Root::Root, "(!)", 7).unwrap();
    assert_eq!(tree.root(), shapes::parse("(!)", 7).unwrap().root());
}

#[test]
fn replay_of_an_unselected_prefix_keeps_its_selected_descendants() {
    let text = format!("{}1+2*3{}", "(".repeat(30), ")".repeat(30));
    let mut expected = Vec::new();
    let mut actual = Vec::new();
    arithmetic::reduce(
        &text,
        23,
        &mut arbeto::CollectInto::new(&mut expected, |m| {
            matches!(m.rule, "number" | "term").then_some(m)
        }),
    )
    .unwrap();
    numbers::reduce(&text, 23, &mut arbeto::CollectInto::new(&mut actual, Some)).unwrap();
    assert_eq!(actual, expected);
}
