//! Recursive matching must fit ordinary host thread stacks in debug builds.

use arbeto::{CompiledGrammar, Span, SyntaxEvent, parse_grammar_source};

#[test]
fn consuming_recursion_fits_a_two_megabyte_stack() {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let grammar = "grammar nested\nrule root = `(` root `)` | `x`\nend\n";
            let rules = parse_grammar_source(grammar);
            let source = format!("{}x{}", "(".repeat(96), ")".repeat(96));
            let parsed = CompiledGrammar::compile(rules)
                .parser()
                .parse("root", &source, 37)
                .expect("nested source");
            assert_eq!(parsed.root().text(), source);
            assert_eq!(parsed.root().span(), Span::new(37, 37 + source.len()));
        })
        .expect("spawn parsing thread")
        .join()
        .expect("parsing thread completed");
}

#[test]
fn deep_left_associative_tree_emits_and_drops_without_recursive_visits() {
    let g = CompiledGrammar::compile(parse_grammar_source(
        "rule sum = sum `+` digit | digit
         rule digit token = [0-9]",
    ));
    let mut parser = g.parser();
    let count = 20_000;
    let mut source = "1+".repeat(count - 1);
    source.push('1');
    let tree = parser
        .parse_syntax("sum", &source, 7)
        .into_result()
        .unwrap();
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
    assert!(parser.parse_syntax("sum", "2", 0).errors.is_empty());
}

#[test]
fn a_panicking_visitor_does_not_leave_open_branches() {
    let g = CompiledGrammar::compile(parse_grammar_source(
        "rule pair = word word
         rule word token = [a-z]",
    ));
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
    let fresh = g.parser().parse_syntax("word", "c", 17);
    assert_eq!(parser.parse_syntax("word", "c", 17), fresh);
}
