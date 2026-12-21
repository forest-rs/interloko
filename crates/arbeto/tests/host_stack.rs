//! Recursive matching must fit ordinary host thread stacks in debug builds.

use arbeto::{Grammar, Span, SyntaxEvent};

#[test]
fn ordinary_calls_and_diagnostic_replay_use_bounded_host_stack() {
    on_small_stack(|| {
        let grammar = Grammar::compile(
            "rule trivia raw = [_]+
                 rule root = `(` root `)` | `x`",
        )
        .unwrap();
        let mut parser = grammar.parser();
        let count = 20_000;
        let prefix = "(_".repeat(count);
        let source = format!("{prefix}x{}", ")".repeat(count));
        assert!(parser.reduce("root", &source, 37, &mut ()).is_ok());
        let parsed = parser.parse("root", &source, 37).unwrap();
        assert_eq!(parsed.root().text(), source);
        assert_eq!(parsed.root().span(), Span::new(37, 37 + source.len()));
        assert_eq!(
            parsed.root().walk().filter(|n| n.is_rule("root")).count(),
            count + 1
        );

        let damaged = format!("{prefix}?");
        let error = parser.parse("root", &damaged, 37).unwrap_err();
        assert_eq!(error.span.start, 37 + prefix.len());
        assert_eq!(grammar.diagnose("root", &damaged, 0, 37).span, error.span);
        assert_eq!(
            parser.inspect("root", "x", 9),
            grammar.parser().inspect("root", "x", 9)
        );
    });
}

#[test]
fn recursive_applications_forward_the_argument_through_every_caller() {
    on_small_stack(|| {
        // Commit after the opener so failure exercises one deep forwarding
        // chain, without retrying the entire chain for every outer prefix.
        let grammar = Grammar::compile(
            "rule root = nested<`x`>
             rule nested<value> token = ^`(` nested<value> `)` | value",
        )
        .unwrap();
        let mut parser = grammar.parser();
        let count = 10_000;
        let source = format!("{}x{}", "(".repeat(count), ")".repeat(count));
        let tree = parser.parse("root", &source, 0).unwrap();
        assert_eq!(tree.matched().unwrap().text(), source);
        let mut calls = 0;
        let traced = parser.inspect_with_reads("root", &source, 0, |_| calls += 1);
        assert_eq!(traced, tree);
        assert_eq!(calls, count + 2);

        let damaged = source.replace('x', "?");
        assert_eq!(
            parser.parse("root", &damaged, 13).unwrap_err().span.start,
            count + 13
        );
        assert_eq!(
            parser.inspect("root", "(x)", 0),
            grammar.parser().inspect("root", "(x)", 0)
        );
    });
}

#[test]
fn nested_growth_can_suspend_in_both_seed_and_tail() {
    on_small_stack(|| {
        let grammar = Grammar::compile(
            // Commit to each operator so a failed operand propagates all
            // the way out instead of ending growth at a valid prefix.
            "rule expr = expr ^`+` primary #sum | (expr ^`*` primary | primary) #product
             rule primary = ^`(` expr `)` | [0-9]",
        )
        .unwrap();
        let mut parser = grammar.parser();
        let count = 10_000;
        for prefix in ["(", "1+(", "2*("] {
            let opens = prefix.repeat(count);
            let source = format!("{opens}3{}", ")".repeat(count));
            parser.reduce("expr", &source, 0, &mut ()).unwrap();
            let parsed = parser.parse("expr", &source, 0).unwrap();
            let root = parsed.matched().unwrap();
            assert_eq!(root.text(), source);
            assert_eq!(
                root.element().alternative_name,
                Some(if prefix == "1+(" { "sum" } else { "product" })
            );
            assert_eq!(
                root.walk()
                    .filter(|n| n.text() == "3" && n.is_rule("primary"))
                    .count(),
                1
            );
            let damaged = format!("{opens}?");
            assert!(matches!(
                parser.reduce("expr", &damaged, 0, &mut ()),
                Err(arbeto::ReduceError::NoMatch { .. })
            ));
            assert_eq!(
                parser.parse("expr", &damaged, 0).unwrap_err().span.start,
                opens.len()
            );
        }
    });
}

fn on_small_stack(test: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(test)
        .expect("spawn parsing thread")
        .join()
        .expect("parsing thread completed");
}

#[test]
fn deep_left_associative_tree_emits_and_drops_without_recursive_visits() {
    let g = Grammar::compile(
        "rule sum = sum `+` digit | digit
         rule digit token = [0-9]",
    )
    .unwrap();
    let mut parser = g.parser();
    let count = 20_000;
    let mut source = "1+".repeat(count - 1);
    source.push('1');
    let tree = parser.parse("sum", &source, 7).unwrap();
    let root = tree.root();
    assert_eq!(root.walk().filter(|n| n.is_rule("sum")).count(), count);
    assert_eq!(root.path_to_offset(7).count(), count + 2);
    assert_eq!(root.leaves().map(|n| n.text()).collect::<String>(), source);
    let mut depth = 0;
    parser
        .visit_lossless("sum", &source, 0, |event| match event {
            SyntaxEvent::Start(_) => depth += 1,
            SyntaxEvent::Finish => depth -= 1,
            SyntaxEvent::Token(_) => assert!(depth > 0),
        })
        .unwrap();
    assert_eq!(depth, 0);
    assert!(parser.inspect("sum", "2", 0).errors.is_empty());
}

#[test]
fn a_panicking_visitor_does_not_leave_open_branches() {
    let g = Grammar::compile(
        "rule pair = word word
         rule word token = [a-z]",
    )
    .unwrap();
    let mut parser = g.parser();
    let aborted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        parser
            .visit_lossless("pair", "a b", 0, |event| {
                if matches!(event, SyntaxEvent::Token(_)) {
                    panic!("stop in the middle of a branch");
                }
            })
            .unwrap();
    }));
    assert!(aborted.is_err());
    let fresh = g.parser().inspect("word", "c", 17);
    assert_eq!(parser.inspect("word", "c", 17), fresh);
}

#[test]
fn a_panicking_read_callback_does_not_leak_dependencies_between_regions() {
    let grammar = Grammar::compile(
        "rule root = &item item
         rule item raw = [a-z]+",
    )
    .unwrap();
    let mut parser = grammar.parser();
    let aborted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        parser.inspect_with_reads("root", "long", 0, |_| panic!("stop before the memo hit"));
    }));
    assert!(aborted.is_err());
    let mut calls = Vec::new();
    let parsed = parser.inspect_with_reads("root", "a!", 17, |read| calls.push(read));
    assert_eq!(parsed, grammar.parser().inspect("root", "a!", 17));
    assert_eq!(calls.len(), 2);
    for call in calls {
        assert_eq!(call.examined, Span::new(17, 19));
        assert!(!call.read_eof);
    }
}
